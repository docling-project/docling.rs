//! A backend's flat nodes, lowered from its item tree by a walk of the tree
//! (#1426).
//!
//! A backend that builds docling's item tree takes the nodes the
//! node-reading exports want (Markdown, LaTeX, Typst, text, the chunkers)
//! from that tree here — one walk of the source, not two that have to agree.
//!
//! The walk is the docling-JSON reader's (`docling_json.rs`: what an item
//! becomes, how a list numbers its items, where a caption goes, which layer
//! an item lands on), read off the tree itself rather than off the JSON the
//! tree would be written as. Going through that JSON is what
//! [`super::lower`] did for every tree at first: on a 486 KB Markdown
//! document the `serde_json::Value` cost five times the whole conversion
//! and three times its memory (`docs/PERFORMANCE.md`).
//!
//! [`Flavor::Docling`] is that reader exactly — `tree_parity.rs` holds the
//! two to the same nodes on every tree-bearing fixture — provenance and
//! pages ([`nodes_paged`]), footnotes and tracks included. A tree whose
//! links do not hold answers `None`, and the caller goes through the JSON.
//!
//! The other flavors keep what docling's item model is too lossy for,
//! because a document converted to Markdown should not come out rewritten:
//!
//! * [`Flavor::Markdown`], for a Markdown document's own tree
//!   (`md_tree.rs`): the markers neighbouring runs share are written once
//!   ([`merged_runs`]: `A *b **c** d* e`, where docling-core's per-run
//!   serializer writes `A *b* ***c*** *d* e`); a link's destination and a
//!   fence's language are the ones written (`TreeItem::href_source`,
//!   `language_hint`); a code item's entities are decoded as docling-core's
//!   Markdown serializer prints them; a table cell that holds a formula or
//!   a picture keeps its blocks. `markdown.rs`'s
//!   `the_tree_lowers_to_what_the_flat_walk_builds` holds the result to the
//!   flat walk on a list of probes.
//! * [`Flavor::Html`], for an HTML page's tree (`html_tree.rs`): the nodes
//!   the HTML backend's flat walk built, which carry more than the reader's
//!   — an inline group as [`Node::InlineGroup`] with its runs (underline
//!   and sub/superscript, which a Markdown line cannot hold, and one chunk
//!   item per run, as the JSON has them); furniture as layered nodes (a
//!   list item keeps its layer itself, so a list stays one list); a list
//!   item's pictures folded into its text, where docling's Markdown prints
//!   them; a rich cell's raw text and its blocks; a caption as plain text
//!   with its link beside it; the marker and the code language as the page
//!   wrote them; a field region. `html.rs`'s
//!   `the_tree_lowers_to_what_the_flat_walk_builds` holds it to the flat
//!   walk on every HTML fixture.
//! * [`Flavor::Office`], for a Word or OpenDocument file's tree
//!   (`docx_tree.rs`, `odf_tree.rs`): the
//!   same structured nodes, with a numbered item as the DOCX flat walk
//!   built it — a plain `N.` an ordered item under its marker, any other
//!   marker (`1.1.`, `a)`, `第九条`) docling-core's bullet with the marker
//!   kept ahead of the text, and the ordered item of the clean text in
//!   `dclx` for the exports that number lists themselves; a table without
//!   a structure unless a cell spans; a chart's own data table.
//!   a track with its cover and media. These two backends have no other
//!   walk: the lowering was held to their flat walks on every fixture, a
//!   generated wrapper × container matrix and 136 converted files before
//!   those walks were deleted.
//! * [`Flavor::Backend`], for a backend whose own nodes were the reader's
//!   shape (PPTX, Keynote, Numbers, JATS, WebVTT, YouTube, calendar, RIS):
//!   the reader's nodes plus what a round trip through the JSON does not
//!   hand back — a track's cover and media, a rich cell's blocks, furniture
//!   as layered nodes, an inline group's runs, the code language as
//!   written, a linked list item's link on the item.
//!
//! The lowering is total for a backend's flavor: past the depth bound it
//! writes what lies below flat ([`Lowering::flatten_below`]) rather than
//! give up, and a tree's own convention about its Markdown — what is
//! escaped — rides on the tree (`ItemTree::text_escape`).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use docling_core::tree::{Formatting, ItemTree, TreeFlavor as Flavor, TreeItem, TreeKind};
use docling_core::{
    CaptionParent, ContentLayer, DoclingDocument, Node, Script, Table, TableStructure,
};

use super::markdown::escape_text;

/// Deepest item nesting walked — the docling-JSON reader's bound.
const MAX_DEPTH: usize = 256;

/// The nodes `tree` lowers to; `None` when it holds something this walk
/// does not read (or, for [`Flavor::Markdown`], is not a Markdown
/// document's own tree).
#[cfg(test)]
pub(super) fn nodes(tree: &ItemTree, flavor: Flavor) -> Option<Vec<Node>> {
    nodes_paged(tree, flavor, &[])
}

/// Whether [`nodes`] reads `tree` in `flavor` — its answer without the
/// walk, for a backend that defers its nodes and must know now whether to
/// take its flat walk instead.
pub(super) fn reads(tree: &ItemTree, flavor: Flavor) -> bool {
    if tree.body.iter().any(|&id| id >= tree.items.len()) {
        return false;
    }
    match flavor {
        Flavor::Markdown => {
            tree.flavor == Flavor::Markdown
                && tree.inline_whitespace
                && readable_markdown(tree)
                && markdown_cells_read(tree)
        }
        Flavor::Docling | Flavor::Backend | Flavor::Html | Flavor::Office => readable(tree, flavor),
    }
}

/// Whether every rich cell of a Markdown tree is one `markdown_cell`
/// reads — runs, pictures and inline groups of them: the one thing the
/// Markdown walk finds out only on the way.
fn markdown_cells_read(tree: &ItemTree) -> bool {
    fn read(tree: &ItemTree, id: usize, depth: usize) -> bool {
        let Some(item) = tree.items.get(id) else {
            return false;
        };
        match &item.kind {
            TreeKind::Text { .. } | TreeKind::Code { .. } | TreeKind::Picture { .. } => true,
            TreeKind::Group { label, .. } if label == "inline" && depth < MAX_DEPTH => {
                live_children(tree, item).all(|c| read(tree, c, depth + 1))
            }
            _ => false,
        }
    }
    fn live_children<'t>(
        tree: &'t ItemTree,
        item: &'t TreeItem,
    ) -> impl Iterator<Item = usize> + 't {
        item.children
            .iter()
            .copied()
            .filter(|&c| tree.items.get(c).is_some_and(|i| !i.deleted))
    }
    let foreign = foreign_items(tree);
    let own = tree.items.iter().zip(&foreign).filter(|(_, &f)| !f);
    own.map(|(i, _)| i).filter(|i| !i.deleted).all(|item| {
        let TreeKind::Table { rich_cells, .. } = &item.kind else {
            return true;
        };
        rich_cells.iter().all(|&(_, _, group)| {
            tree.items
                .get(group)
                .is_some_and(|g| live_children(tree, g).all(|c| read(tree, c, 0)))
        })
    })
}

/// [`nodes`] of a tree whose items sit on pages: `pages` is the document's
/// page list as its flat nodes' [`Node::PageInfo`] markers give it —
/// `(page_no, width, height)` — which the tree, holding items and not
/// pages, does not carry. Each item's provenance is attached the way the
/// reader attaches it (#899): a page marker ahead of the first item of a
/// page, the exact box around the node, the location grid inside it.
pub(super) fn nodes_paged(
    tree: &ItemTree,
    flavor: Flavor,
    pages: &[(usize, f32, f32)],
) -> Option<Vec<Node>> {
    lower(tree, flavor, pages, None)
}

/// [`nodes_paged`] in pieces (#1448): the nodes are handed to `sink` as the
/// walk produces them — a few dozen at a time, in order, their
/// concatenation the list [`nodes_paged`] returns — so that a writer can
/// read a document's nodes without the whole list ever existing. `false`,
/// with nothing handed over, for a tree [`reads`] says the walk does not
/// read; a caller checks that first.
///
/// A piece ends only where the walk will not come back to what it has
/// written: never inside a list group or a track, whose nodes are settled
/// when the group closes.
pub(super) fn stream(
    tree: &ItemTree,
    flavor: Flavor,
    pages: &[(usize, f32, f32)],
    piece: usize,
    sink: &mut dyn FnMut(Vec<Node>),
) -> bool {
    if !reads(tree, flavor) {
        return false;
    }
    // `reads` said yes, so the walk goes through: what it has not handed
    // over when it ends is the last piece.
    let rest = lower(tree, flavor, pages, Some((piece.max(1), &mut *sink)));
    debug_assert!(
        rest.is_some(),
        "the walk gave up on a tree `reads` accepted"
    );
    if let Some(rest) = rest.filter(|r| !r.is_empty()) {
        sink(rest);
    }
    true
}

/// Where a streamed lowering sends its pieces, and how many nodes make one.
type Sink<'s> = (usize, &'s mut dyn FnMut(Vec<Node>));

/// Stack one item level may take in the lowering: some 4 KB measured in a
/// release build (a table in a table's cell), with a wide margin; a debug
/// build's frames are not optimized.
const STACK_PER_LEVEL: usize = if cfg!(debug_assertions) {
    160 << 10
} else {
    20 << 10
};

/// How many levels of `tree`'s items the lowering descends: the walk stops
/// at [`MAX_DEPTH`] and hands a table there to `subtree_text`, which goes as
/// far again. Counted iteratively, each item once.
fn levels(tree: &ItemTree) -> usize {
    let mut seen = vec![false; tree.items.len()];
    let mut open: Vec<(usize, usize)> = tree.body.iter().map(|&id| (id, 1)).collect();
    let mut deepest = 0;
    while let Some((id, level)) = open.pop() {
        let Some(item) = tree.items.get(id) else {
            continue;
        };
        if std::mem::replace(&mut seen[id], true) {
            continue;
        }
        deepest = deepest.max(level);
        if deepest >= 2 * MAX_DEPTH {
            return 2 * MAX_DEPTH;
        }
        open.extend(item.children.iter().map(|&c| (c, level + 1)));
        if let TreeKind::Table { rich_cells, .. } = &item.kind {
            open.extend(rich_cells.iter().map(|&(_, _, group)| (group, level + 1)));
        }
    }
    deepest
}

fn lower(
    tree: &ItemTree,
    flavor: Flavor,
    pages: &[(usize, f32, f32)],
    sink: Option<Sink<'_>>,
) -> Option<Vec<Node>> {
    super::deep_stack::run(levels(tree), STACK_PER_LEVEL, || {
        lower_here(tree, flavor, pages, sink)
    })
}

/// [`lower`], on a stack that holds the tree's nesting.
fn lower_here(
    tree: &ItemTree,
    flavor: Flavor,
    pages: &[(usize, f32, f32)],
    sink: Option<Sink<'_>>,
) -> Option<Vec<Node>> {
    if tree.body.iter().any(|&id| id >= tree.items.len()) {
        return None;
    }
    let tree = match flavor {
        Flavor::Markdown => {
            if tree.flavor != Flavor::Markdown
                || !tree.inline_whitespace
                || !readable_markdown(tree)
            {
                return None;
            }
            Cow::Borrowed(tree)
        }
        Flavor::Docling | Flavor::Backend | Flavor::Html | Flavor::Office => {
            if !readable(tree, flavor) {
                return None;
            }
            normalized(tree)
        }
    };
    let tree = tree.as_ref();
    let mut claimed = vec![false; tree.items.len()];
    let mut claimed_notes = vec![false; tree.items.len()];
    for item in tree.items.iter().filter(|i| !i.deleted) {
        // A footnote renders with the floating item listing it — a text,
        // table or picture item's `footnotes`, as the JSON writes them.
        if !matches!(item.kind, TreeKind::Group { .. } | TreeKind::Track { .. }) {
            for &f in footnotes_of(tree, item) {
                if let Some(slot) = claimed_notes.get_mut(f) {
                    *slot = true;
                }
            }
        }
        let (TreeKind::Picture { captions, .. }
        | TreeKind::Table { captions, .. }
        | TreeKind::Code { captions, .. }
        | TreeKind::Track { captions, .. }) = &item.kind
        else {
            continue;
        };
        for &c in captions {
            if let Some(slot) = claimed.get_mut(c) {
                *slot = true;
            }
        }
    }
    // The pages as the reader meets them in the JSON: the sizes rounded to
    // two decimals in a map by page number (a later marker of the same page
    // replaces an earlier one), and — for the export's clamp of every box
    // to its page — the sizes as the markers have them, the first per page.
    let r2 = |v: f64| (v * 100.0).round() / 100.0;
    let mut page_map = std::collections::BTreeMap::new();
    let mut clamp_sizes: HashMap<usize, (f64, f64)> = HashMap::new();
    for &(no, w, h) in pages.iter().filter(|p| p.0 > 0) {
        page_map.insert(no, (r2(w as f64) as f32, r2(h as f64) as f32));
        clamp_sizes.entry(no).or_insert((w as f64, h as f64));
    }
    let mut walk = Lowering {
        tree,
        flavor,
        claimed: &claimed,
        claimed_notes: &claimed_notes,
        pages: Rc::new(Pages {
            sizes: page_map,
            clamp: clamp_sizes,
        }),
        cur_page: 0,
        breaks: Default::default(),
        list_depth: 0,
        deferred: Vec::new(),
        seen_pages: std::collections::BTreeSet::new(),
        seen: vec![false; tree.items.len()],
        depth: 0,
        in_table_cell: false,
        // The tree's convention is a backend's; the reader has docling's.
        escape: match tree.text_escape {
            _ if flavor == Flavor::Docling => Escape::Docling,
            docling_core::tree::TextEscape::Docling => Escape::Docling,
            docling_core::tree::TextEscape::Underscores => Escape::Underscores,
            docling_core::tree::TextEscape::Stars => Escape::Stars,
        },
        nodes: Vec::new(),
        unreadable: false,
        piece: sink.as_ref().map_or(usize::MAX, |s| s.0),
        sink: sink.map(|s| s.1),
        hold: 0,
        last_list_level: None,
        list_cut: false,
        list_base: 0,
        link_anchors: Rc::new(linked_anchors(tree)),
        anchors_done: HashSet::new(),
        owed_anchors: Vec::new(),
    };
    for &id in &tree.body {
        if !tree.items[id].deleted {
            walk.walk(id, 0);
            walk.flush();
        }
    }
    // A page no body item sits on (a blank page, a furniture-only one) is
    // still a page of the document: its marker keeps it in the exported
    // `pages` map.
    let pages = walk.pages.clone();
    for (&page_no, &(width, height)) in &pages.sizes {
        if !walk.seen_pages.contains(&page_no) {
            walk.nodes.push(Node::PageInfo {
                page_no,
                width,
                height,
            });
        }
    }
    (!walk.unreadable).then_some(walk.nodes)
}

/// The link destinations ([`TreeItem::anchors`]: a DOCX bookmark, an HTML
/// `id`) that some internal link of the tree (`hyperlink: "#id"`) leads to
/// — the only ones lowered (#1629), as the HTML export writes only those.
fn linked_anchors(tree: &ItemTree) -> HashSet<String> {
    let live = || tree.items.iter().filter(|i| !i.deleted);
    if live().all(|i| i.anchors.is_empty() && cell_anchors(i).is_empty()) {
        return HashSet::new();
    }
    let targets: HashSet<&str> = live()
        .filter_map(|i| match &i.kind {
            TreeKind::Text { hyperlink, .. } | TreeKind::Code { hyperlink, .. } => {
                hyperlink.as_deref()?.trim().strip_prefix('#')
            }
            _ => None,
        })
        .filter(|f| !f.is_empty())
        .collect();
    live()
        .flat_map(|i| i.anchors.iter().chain(cell_anchors(i).iter().map(|a| &a.2)))
        .filter(|a| targets.contains(a.as_str()))
        .cloned()
        .collect()
}

/// The link destinations in a table's cells ([`Table::cell_anchors`]).
fn cell_anchors(item: &TreeItem) -> &[(usize, usize, String)] {
    match &item.kind {
        TreeKind::Table { table, .. } => &table.cell_anchors,
        _ => &[],
    }
}

/// The footnotes an item lists, as the JSON writes its `footnotes`: the
/// float's own ([`TreeItem::footnotes`]), or a table's
/// ([`TreeKind::Table`]'s).
fn footnotes_of<'a>(tree: &ItemTree, item: &'a TreeItem) -> &'a [usize] {
    let _ = tree;
    if !item.footnotes.is_empty() {
        return &item.footnotes;
    }
    match &item.kind {
        TreeKind::Table { footnotes, .. } => footnotes,
        _ => &[],
    }
}

/// The document's pages (see [`nodes_paged`]).
struct Pages {
    /// By page number, as the reader reads them from the JSON's `pages`.
    sizes: std::collections::BTreeMap<usize, (f32, f32)>,
    /// What the export clamps a box to.
    clamp: HashMap<usize, (f64, f64)>,
}

/// An item's provenance entry as the JSON carries it to the reader: the box
/// rounded to two decimals and clamped to its page.
#[derive(Clone, Copy)]
struct Prov {
    page_no: usize,
    bbox: [f32; 4],
    bottom_left: bool,
    charspan: [usize; 2],
}

/// The tree as the JSON export writes it: docling-core's load-time fixes
/// applied (`separate_legacy_inline_runs` for a backend whose runs are
/// trimmed, `wrap_misplaced_list_items`) — on a copy, and only when there
/// is something to fix.
fn normalized(tree: &ItemTree) -> Cow<'_, ItemTree> {
    let misplaced = tree.items.iter().filter(|i| !i.deleted).any(|item| {
        matches!(&item.kind, TreeKind::Text { label, .. } if label == "list_item")
            && !item.parent.is_some_and(
                |p| matches!(&tree.items[p].kind, TreeKind::Group { label, .. } if label == "list"),
            )
    });
    if tree.inline_whitespace && !misplaced {
        return Cow::Borrowed(tree);
    }
    let mut tree = tree.clone();
    if !tree.inline_whitespace {
        tree.separate_legacy_inline_runs();
    }
    tree.wrap_misplaced_list_items();
    Cow::Owned(tree)
}

/// The links hold: every child, parent, caption and rich-cell group names
/// an item of the tree.
fn linked(tree: &ItemTree, item: &TreeItem) -> bool {
    let n = tree.items.len();
    let captions: &[usize] = match &item.kind {
        TreeKind::Picture { captions, .. }
        | TreeKind::Table { captions, .. }
        | TreeKind::Code { captions, .. }
        | TreeKind::Track { captions, .. } => captions,
        _ => &[],
    };
    let rich_ok = match &item.kind {
        TreeKind::Table {
            rich_cells,
            footnotes,
            ..
        } => rich_cells.iter().all(|&(_, _, g)| g < n) && footnotes.iter().all(|&f| f < n),
        _ => true,
    };
    item.children.iter().all(|&c| c < n)
        && item.footnotes.iter().all(|&f| f < n)
        && item.parent.is_none_or(|p| p < n)
        && captions.iter().all(|&c| c < n)
        && rich_ok
}

/// Whether the walk reads every live item: its links hold.
fn readable(tree: &ItemTree, flavor: Flavor) -> bool {
    tree.items.iter().filter(|i| !i.deleted).all(|item| {
        let _ = flavor;
        linked(tree, item)
    })
}

/// Which items belong to a subtree another backend made
/// ([`TreeItem::flavor`]): a Markdown document's raw HTML blocks (#1495),
/// read in the HTML flavor and not held to what Markdown can write.
fn foreign_items(tree: &ItemTree) -> Vec<bool> {
    let mut foreign = vec![false; tree.items.len()];
    let mut stack: Vec<usize> = (tree.items.iter().enumerate())
        .filter(|(_, i)| i.flavor.is_some())
        .map(|(id, _)| id)
        .collect();
    while let Some(id) = stack.pop() {
        if foreign
            .get_mut(id)
            .is_some_and(|f| !std::mem::replace(f, true))
        {
            stack.extend(&tree.items[id].children);
        }
    }
    foreign
}

/// Whether every live item is one `md_tree.rs` builds and
/// [`Flavor::Markdown`] reads: body-layer items without provenance, notes
/// or comments, of the labels Markdown has — but for the subtrees of
/// [`foreign_items`], whose links need only hold.
fn readable_markdown(tree: &ItemTree) -> bool {
    let foreign = foreign_items(tree);
    let live = |id: usize| tree.items.get(id).is_some_and(|i| !i.deleted);
    let is_text = |id: &usize| {
        tree.items
            .get(*id)
            .is_some_and(|i| !i.deleted && matches!(i.kind, TreeKind::Text { .. }))
    };
    let live_items = tree.items.iter().zip(&foreign).filter(|(i, _)| !i.deleted);
    live_items.into_iter().all(|(item, &foreign)| {
        if foreign {
            return linked(tree, item);
        }
        if item.layer.is_some()
            || item.prov.is_some()
            || !item.more_prov.is_empty()
            || !item.comments.is_empty()
            || item.source.is_some()
            || !item.footnotes.is_empty()
            || !linked(tree, item)
            || item.parent.is_some_and(|p| !live(p))
        {
            return false;
        }
        match &item.kind {
            TreeKind::Text { label, .. } => match label.as_str() {
                "title" | "section_header" | "text" | "paragraph" | "caption" | "formula"
                | "footnote" => true,
                // A list item outside a list group is one docling-core
                // wraps on export (`wrap_misplaced_list_items`).
                "list_item" => item.parent.is_some_and(|p| {
                    matches!(&tree.items[p].kind, TreeKind::Group { label, .. } if label == "list")
                }),
                _ => false,
            },
            TreeKind::Code { captions, .. } => captions.is_empty(),
            TreeKind::Group { label, .. } => {
                matches!(label.as_str(), "list" | "inline" | "unspecified")
            }
            TreeKind::Table {
                table,
                rich_cells,
                captions,
                footnotes,
            } => {
                captions.is_empty()
                    && footnotes.is_empty()
                    && !table.document_index
                    && table.cells.as_ref().is_some_and(|c| !c.is_empty())
                    && rich_cells.iter().all(|(_, _, group)| {
                        live(*group) && matches!(tree.items[*group].kind, TreeKind::Group { .. })
                    })
            }
            TreeKind::Picture {
                captions,
                classification,
                extra_classes,
                description,
                chart,
                ..
            } => {
                classification.is_none()
                    && extra_classes.is_empty()
                    && description.is_none()
                    && chart.is_none()
                    && captions.iter().all(is_text)
            }
            _ => false,
        }
    })
}

/// One inline run: a text, code or formula item.
struct Run<'a> {
    text: &'a str,
    code: bool,
    formula: bool,
    formatting: Option<&'a Formatting>,
    /// The link's destination: docling's reading of it, or — for a flavor
    /// that keeps the source's — as written where the tree kept that
    /// (`href_source`).
    href: Option<&'a str>,
    /// Written without Markdown escaping: the text of an HTML table cell,
    /// which docling keeps raw.
    escape: Escape,
    /// A checkbox item's state — `Some(true)` when selected.
    checkbox: Option<bool>,
}

/// What a run's text has escaped on its way into Markdown.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Escape {
    /// docling-core's `_` and HTML specials.
    Docling,
    /// Nothing: an HTML cell's text, which docling keeps raw.
    Raw,
    /// The tree's [`docling_core::tree::TextEscape`] conventions.
    Underscores,
    Stars,
}

impl<'a> Run<'a> {
    fn of(item: &'a TreeItem, flavor: Flavor, escape: Escape) -> Option<Self> {
        let checkbox = match &item.kind {
            TreeKind::Text { label, .. } if label == "checkbox_selected" => Some(true),
            TreeKind::Text { label, .. } if label == "checkbox_unselected" => Some(false),
            _ => None,
        };
        let (text, code, formula, formatting, hyperlink) = match &item.kind {
            TreeKind::Text {
                label,
                text,
                formatting,
                hyperlink,
                ..
            } => (
                text,
                label == "code",
                label == "formula",
                formatting,
                hyperlink,
            ),
            TreeKind::Code {
                text,
                formatting,
                hyperlink,
                ..
            } => (text, true, false, formatting, hyperlink),
            _ => return None,
        };
        Some(Run {
            text,
            code,
            formula,
            formatting: formatting.as_ref(),
            escape,
            checkbox,
            href: hyperlink.as_deref().map(|read| match flavor {
                Flavor::Docling | Flavor::Backend | Flavor::Html | Flavor::Office => read,
                Flavor::Markdown => item.href_source.as_deref().unwrap_or(read),
            }),
        })
    }

    fn bold(&self) -> bool {
        self.formatting.is_some_and(|f| f.bold)
    }

    fn italic(&self) -> bool {
        self.formatting.is_some_and(|f| f.italic)
    }

    fn strikethrough(&self) -> bool {
        self.formatting.is_some_and(|f| f.strikethrough)
    }

    /// Bold, italic or strikethrough: what Markdown has a marker for.
    fn marked(&self) -> bool {
        self.bold() || self.italic() || self.strikethrough()
    }

    /// The Markdown formatting fallback for what it has none for (#1205):
    /// `<u>`, then `<sub>` / `<sup>`.
    fn fallbacks(&self, res: String) -> String {
        let res =
            docling_core::fallback::underline(res, self.formatting.is_some_and(|f| f.underline));
        docling_core::fallback::script(res, self.formatting.map_or(Script::Baseline, |f| f.script))
    }

    /// docling-core's markers around `res`, which is Markdown already, in
    /// its order: bold, italic, `<u>`, strikethrough, `<sub>`/`<sup>`, the
    /// link.
    fn markers(&self, mut res: String) -> String {
        if self.bold() {
            res = format!("**{res}**");
        }
        if self.italic() {
            res = format!("*{res}*");
        }
        res = docling_core::fallback::underline(res, self.formatting.is_some_and(|f| f.underline));
        if self.strikethrough() {
            res = format!("~~{res}~~");
        }
        res = docling_core::fallback::script(
            res,
            self.formatting.map_or(Script::Baseline, |f| f.script),
        );
        if let Some(url) = self.href {
            res = docling_core::hyperlink::markdown_link(&res, url);
        }
        res
    }

    /// The run as a segment of a [`Node::InlineGroup`]; `None` for a
    /// whitespace-only one.
    fn inline_run(&self) -> Option<docling_core::InlineRun> {
        let text = self.text.trim();
        (!text.is_empty()).then(|| docling_core::InlineRun {
            text: text.to_string(),
            bold: self.bold(),
            italic: self.italic(),
            underline: self.formatting.is_some_and(|f| f.underline),
            strike: self.strikethrough(),
            script: self.formatting.map_or(Script::Baseline, |f| f.script),
            code: self.code,
            formula: self.formula,
            hyperlink: self.href.map(str::to_string),
        })
    }

    /// `text` escaped for Markdown, unless the run is written raw.
    fn escaped(&self, text: &str) -> String {
        match self.escape {
            Escape::Raw => text.to_string(),
            Escape::Docling => escape_text(text),
            Escape::Underscores => super::markdown::escape_underscores(text),
            Escape::Stars => escape_text(text).replace('*', "\\*"),
        }
    }

    /// The run alone, escaped, in its markers, the edge whitespace outside
    /// them (`hoist_decoration_whitespace`).
    fn formatted(&self) -> String {
        docling_core::inline::hoist(self.text, |core| self.markers(self.escaped(core)))
    }

    /// The run as docling-core's inline serializer writes it: code as a
    /// span and a formula as `$…$`, both unescaped; any other run
    /// [`Self::formatted`].
    fn inline(&self) -> String {
        if self.code && !self.text.is_empty() {
            self.markers(docling_core::code_span(self.text))
        } else if self.formula && !self.text.is_empty() {
            format!("${}$", self.text)
        } else if let Some(checked) = self.checkbox {
            // A checkbox among a line's runs (DocLang's `x <checkbox/> y`)
            // is the task-list line docling-core writes for the item,
            // marker and all: `x - [x] y`.
            let mark = if checked { "[x]" } else { "[ ]" };
            format!("- {mark} {}", self.formatted().trim())
        } else {
            self.formatted()
        }
    }
}

/// A marker a run sits in.
#[derive(Clone, PartialEq)]
enum Mark<'a> {
    Link(&'a str),
    Bold,
    Italic,
    Strike,
}

impl Mark<'_> {
    /// `inner` inside the marker, its edge whitespace kept outside.
    fn wrap(&self, inner: &str) -> String {
        docling_core::inline::hoist(inner, |core| match self {
            Mark::Bold => format!("**{core}**"),
            Mark::Italic => format!("*{core}*"),
            Mark::Strike => format!("~~{core}~~"),
            Mark::Link(url) => docling_core::hyperlink::markdown_link(core, url),
        })
    }
}

/// The runs of a line as Markdown, with the markers neighbouring runs share
/// written once ([`Flavor::Markdown`]).
///
/// docling's item model keeps formatting per run, and its serializer marks
/// each run up on its own: `A *b **c** d* e` comes back as
/// `A *b* ***c*** *d* e`, `[linked **bold**](u)` as `[linked](u)
/// [**bold**](u)`. They render the same, but the source's spans are what
/// the flat walk kept. So a marker stays open across the runs that carry
/// it: at each run, the markers it lacks are closed (and whatever was
/// opened inside them), the ones it adds are opened — the one that lasts
/// longest first, outermost.
///
/// What the model does not record is lost here too: of two markers that
/// open and close on the same runs, the link is written outside, then
/// strikethrough, italic, bold (docling-core's nesting of one run), and
/// two neighbouring links to one address are one span.
fn merged_runs(runs: &[Run]) -> String {
    let marks: Vec<Vec<Mark>> = runs
        .iter()
        .map(|run| {
            // A whitespace-only run is never decorated.
            if docling_core::inline::is_blank(run.text) {
                return Vec::new();
            }
            let mut marks = Vec::new();
            if let Some(url) = run.href {
                marks.push(Mark::Link(url));
            }
            if run.strikethrough() {
                marks.push(Mark::Strike);
            }
            if run.italic() {
                marks.push(Mark::Italic);
            }
            if run.bold() {
                marks.push(Mark::Bold);
            }
            marks
        })
        .collect();
    // The open markers, outermost first, each with what it holds so far.
    let mut open: Vec<(Mark, String)> = Vec::new();
    let mut out = String::new();
    fn close_to(open: &mut Vec<(Mark, String)>, out: &mut String, keep: usize) {
        while open.len() > keep {
            let (mark, inner) = open.pop().expect("an open marker");
            let wrapped = mark.wrap(&inner);
            match open.last_mut() {
                Some((_, parent)) => parent.push_str(&wrapped),
                None => out.push_str(&wrapped),
            }
        }
    }
    for (k, run) in runs.iter().enumerate() {
        let keep = open
            .iter()
            .position(|(m, _)| !marks[k].contains(m))
            .unwrap_or(open.len());
        close_to(&mut open, &mut out, keep);
        let mut added: Vec<&Mark> = marks[k]
            .iter()
            .filter(|m| !open.iter().any(|(o, _)| o == *m))
            .collect();
        // How many runs from here on carry the marker without a gap.
        let lasts = |m: &Mark| marks[k..].iter().take_while(|run| run.contains(m)).count();
        added.sort_by_key(|m| std::cmp::Reverse(lasts(m)));
        for mark in added {
            open.push((mark.clone(), String::new()));
        }
        // Code and formulas are written as they are, a code span's entities
        // included: code is literal, as the JSON has it. A space at its edge
        // (#1526) goes outside the backticks, as outside every other marker
        // — a reader of the nodes takes `` `get ` `` for a quotation mark.
        let rendered = if run.code && !run.text.is_empty() {
            docling_core::inline::hoist(run.text, docling_core::code_span)
        } else if run.formula && !run.text.is_empty() {
            format!("${}$", run.text)
        } else {
            docling_core::inline::hoist(run.text, |core| run.fallbacks(run.escaped(core)))
        };
        match open.last_mut() {
            Some((_, inner)) => inner.push_str(&rendered),
            None => out.push_str(&rendered),
        }
    }
    close_to(&mut open, &mut out, 0);
    out
}

/// How docling-core's Markdown serializer renders a list item's marker —
/// the docling-JSON reader's `marker_of`: a bullet or `12.` is printed as
/// it is, any other non-empty marker forces a bullet and is kept ahead of
/// the text when it holds a letter or a digit, none leaves the group to
/// decide.
enum Marker {
    Verbatim(Option<u64>),
    Bullet(Option<String>),
    FromGroup,
}

fn marker_of(raw: &str) -> Marker {
    if raw.is_empty() {
        return Marker::FromGroup;
    }
    if matches!(raw, "-" | "*" | "+") {
        return Marker::Verbatim(None);
    }
    if let Some(digits) = raw.strip_suffix('.') {
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return Marker::Verbatim(digits.parse().ok());
        }
    }
    // Python's `str.isalnum`, which is Unicode's: `（一）` and `①` are
    // markers to keep, as `a.` is (#1426 — the ASCII test dropped them).
    Marker::Bullet(
        raw.chars()
            .any(char::is_alphanumeric)
            .then(|| raw.to_string()),
    )
}

/// A Markdown table cell's inline content: its text runs and the pictures
/// among them, in order.
struct Cell {
    /// The cell's Markdown: the runs, a picture as its title and the image
    /// placeholder where it stands.
    text: String,
    /// The text without the pictures.
    rest: String,
    pictures: Vec<usize>,
    formula: bool,
}

struct Lowering<'a, 's> {
    tree: &'a ItemTree,
    flavor: Flavor,
    /// The captions a picture, table or code item lists: rendered with it,
    /// not where they sit.
    claimed: &'a [bool],
    /// The footnotes a text, table or picture item lists: rendered with it.
    claimed_notes: &'a [bool],
    pages: Rc<Pages>,
    /// The page the walk is on (`0` before the first item with one).
    cur_page: usize,
    breaks: super::docling_json::PageBreaks,
    /// The list groups open around the walk, and the hidden items met
    /// inside them, which follow the outermost list.
    list_depth: usize,
    deferred: Vec<Node>,
    seen_pages: std::collections::BTreeSet<usize>,
    /// Every item is walked once (a tree gives each one parent; this holds
    /// the walk to that whatever the links say).
    seen: Vec<bool>,
    depth: usize,
    /// Inside a rich table cell: a table there is flattened to its text
    /// (docling-core's `_collect_subtree_text`, #1231).
    in_table_cell: bool,
    /// What text has escaped on its way into Markdown: the tree's
    /// convention, nothing in an HTML cell.
    escape: Escape,
    nodes: Vec<Node>,
    /// Something the up-front check could not rule out turned up.
    unreadable: bool,
    /// The link destinations some internal link of the document leads to
    /// ([`linked_anchors`], #1629), and those already written: each goes
    /// out once, as a [`Node::Anchor`] ahead of its item's node.
    link_anchors: Rc<HashSet<String>>,
    anchors_done: HashSet<&'a str>,
    /// Destinations met inside a list ahead of any item to carry them
    /// ([`Self::anchor_line`]): the next item takes them.
    owed_anchors: Vec<String>,
    /// Streaming ([`stream`]): where finished nodes go, and how many make
    /// a piece worth handing over. `None` builds the whole list.
    sink: Option<&'s mut (dyn FnMut(Vec<Node>) + 's)>,
    piece: usize,
    /// Scopes open around the walk that come back to nodes they wrote (a
    /// list group, a track): nothing is handed over inside one.
    hold: usize,
    /// The level of the list item the last piece handed over ended on —
    /// what `nodes.last()` would say had the piece stayed.
    last_list_level: Option<u8>,
    /// A picture in a list item just cut the list ([`Flavor::Office`]), and
    /// the level the items after such a cut start from: they are written as
    /// a list of their own ([`Self::level_after_cut`]).
    list_cut: bool,
    list_base: u8,
}

impl<'a, 's> Lowering<'a, 's> {
    /// [`ItemTree::item_paragraphs`], which the JSON has no field for: the
    /// reader of docling's JSON runs the paragraphs together.
    fn item_paragraphs(&self) -> bool {
        self.tree.item_paragraphs && self.flavor != Flavor::Docling
    }

    fn children(&self, id: usize) -> impl Iterator<Item = usize> + 'a {
        let tree = self.tree;
        tree.items[id]
            .children
            .iter()
            .copied()
            .filter(move |&c| !tree.items[c].deleted)
    }

    fn label(&self, id: usize) -> &'a str {
        match &self.tree.items[id].kind {
            TreeKind::Text { label, .. } | TreeKind::Group { label, .. } => label,
            TreeKind::Code { .. } => "code",
            _ => "",
        }
    }

    /// Hand the nodes written so far to the sink, when streaming, outside
    /// any scope that still owns them, and when there are enough.
    fn flush(&mut self) {
        if self.hold > 0 || self.nodes.len() < self.piece {
            return;
        }
        let Some(sink) = self.sink.as_mut() else {
            return;
        };
        if let Some(last) = self.nodes.last() {
            self.last_list_level = match last {
                Node::ListItem { level, .. } => Some(*level),
                _ => None,
            };
        }
        sink(std::mem::take(&mut self.nodes));
    }

    /// The level of the list item the node list ends on, the pieces
    /// already handed over counted in.
    fn ends_on_list_item(&self) -> Option<u8> {
        match self.nodes.last() {
            Some(Node::ListItem { level, .. }) => Some(*level),
            Some(_) => None,
            None => self.last_list_level,
        }
    }

    /// The level an Office list item is written at. A picture in an item is a
    /// block of its own in the nodes, so the list goes on after it as a new
    /// one: the rest of a nested list starts at the margin, for left at its
    /// own level it would hang on an empty item nobody wrote (`1.  - b`,
    /// #1544).
    fn level_after_cut(&mut self, level: u8) -> u8 {
        self.list_base = if std::mem::take(&mut self.list_cut) {
            level
        } else {
            self.list_base.min(level)
        };
        level - self.list_base
    }

    fn is_inline_group(&self, id: usize) -> bool {
        matches!(&self.tree.items[id].kind, TreeKind::Group { label, .. } if label == "inline")
    }

    /// A backend's own nodes ([`Flavor::Html`], [`Flavor::Office`]): the
    /// structured ones its flat walk built — inline groups with their runs,
    /// furniture as layered nodes, a rich cell's blocks — where the reader
    /// has a paragraph, a furniture text and a cell's one line.
    fn structured(&self) -> bool {
        matches!(self.flavor, Flavor::Html | Flavor::Office)
    }

    /// Furniture as layered nodes, each kept with its provenance — every
    /// backend's own flavor; the reader has a furniture text alone.
    fn layered(&self) -> bool {
        self.flavor != Flavor::Docling
    }

    fn run(&self, id: usize) -> Option<Run<'a>> {
        Run::of(&self.tree.items[id], self.flavor, self.escape)
    }

    fn walk(&mut self, id: usize, level: u8) {
        if self.depth >= MAX_DEPTH {
            // The reader stops here and drops what lies deeper. A backend's
            // own lowering must not lose content: what lies below is
            // written out flat — its texts, pictures and tables, in
            // document order, without the nesting no export could show at
            // this depth anyway (a list level is a `u8`).
            if self.flavor != Flavor::Docling {
                self.flatten_below(id);
            }
            return;
        }
        if std::mem::replace(&mut self.seen[id], true) {
            return;
        }
        self.depth += 1;
        // A subtree another backend made is read as that backend's — in a
        // walk for the document's nodes, not in the reader's own flavor.
        let outer = self.flavor;
        self.implicit_page(id, self.label(id) == "list_item");
        self.push_anchors(id);
        if outer == Flavor::Markdown {
            self.flavor = self.tree.items[id].flavor.unwrap_or(outer);
        }
        self.walk_inner(id, level);
        self.flavor = outer;
        self.depth -= 1;
    }

    /// #1629: the link destinations of the item about to be lowered — its
    /// own, and its inline runs' (a formatted paragraph's first run, the
    /// runs a heading over an inline group is made of) — as
    /// [`Node::Anchor`]s ahead of its node, for the writers that read the
    /// nodes (LaTeX, Typst) to write the place an internal link leads to.
    /// Only destinations some link asks for ([`linked_anchors`]), so a
    /// document without internal links lowers as before. A list's are on
    /// its items instead (a node between two items would split it,
    /// [`Self::line_anchors`]), a table cell's on the table
    /// ([`Self::cell_anchors`]); the reader's flavor has none.
    fn push_anchors(&mut self, id: usize) {
        if self.list_depth == 0 && self.label(id) != "list_item" {
            self.push_anchors_of(id);
        }
    }

    fn push_anchors_of(&mut self, id: usize) {
        if !self.writes_anchors() {
            return;
        }
        let tree = self.tree;
        let mut stack = vec![id];
        while let Some(at) = stack.pop() {
            let item = &tree.items[at];
            for a in &item.anchors {
                if self.link_anchors.contains(a) && self.anchors_done.insert(a) {
                    self.nodes.push(Node::Anchor { id: a.clone() });
                }
            }
            // A caption or a footnote is part of the item it belongs to.
            if let TreeKind::Table { captions, .. }
            | TreeKind::Picture { captions, .. }
            | TreeKind::Code { captions, .. } = &item.kind
            {
                stack.extend(captions.iter().chain(footnotes_of(tree, item)).rev());
            }
            let inline = self.is_inline_group(at);
            let children: Vec<usize> = self.children(at).collect();
            let runs = children.iter().rev().copied().filter(|&c| {
                inline || (matches!(item.kind, TreeKind::Text { .. }) && self.is_inline_group(c))
            });
            // A text item's inline group is its runs only when it opens the
            // item (a heading over its runs); later children are content.
            let runs: Vec<usize> = if inline {
                runs.collect()
            } else {
                runs.filter(|&c| children.first() == Some(&c)).collect()
            };
            stack.extend(runs);
        }
    }

    /// Whether the walk keeps link destinations. The reader's flavor is
    /// the JSON reader's walk exactly, and the JSON export has none.
    fn writes_anchors(&self) -> bool {
        !self.link_anchors.is_empty() && self.flavor != Flavor::Docling
    }

    /// The link destinations at and under `id` that no node has yet, for the
    /// one node that has a place for them all: a list item (its sub-lists'
    /// items carry their own, a table in it its cells') or, with `cell`, a
    /// table's cell.
    fn subtree_anchors(&mut self, id: usize, cell: bool) -> Vec<String> {
        let mut found = Vec::new();
        if !self.writes_anchors() {
            return found;
        }
        let tree = self.tree;
        let mut stack = vec![id];
        while let Some(at) = stack.pop() {
            let item = &tree.items[at];
            let cells = if cell { cell_anchors(item) } else { &[] };
            for a in item.anchors.iter().chain(cells.iter().map(|c| &c.2)) {
                if self.link_anchors.contains(a) && self.anchors_done.insert(a) {
                    found.push(a.clone());
                }
            }
            if !cell && matches!(item.kind, TreeKind::Table { .. }) {
                continue;
            }
            let children: Vec<usize> = self
                .children(at)
                .filter(|&c| cell || !matches!(self.label(c), "list" | "ordered_list"))
                .collect();
            stack.extend(children.into_iter().rev());
        }
        found
    }

    /// A list item's link destinations ([`Node::ListItem::anchors`]), with
    /// those the lines before it left.
    fn line_anchors(&mut self, id: usize) -> Vec<String> {
        let mut anchors = std::mem::take(&mut self.owed_anchors);
        anchors.extend(self.subtree_anchors(id, false));
        anchors
    }

    /// The link destinations of a line of a list that is no item of it: the
    /// item before it carries them, or the next one.
    fn anchor_line(&mut self, id: usize) {
        let found = self.subtree_anchors(id, false);
        let item = self
            .nodes
            .iter_mut()
            .rev()
            .find(|n| !matches!(n, Node::ListText { .. }));
        match item {
            Some(Node::ListItem { anchors, .. }) => anchors.extend(found),
            _ => self.owed_anchors.extend(found),
        }
    }

    /// The link destinations in a table's cells ([`Table::cell_anchors`]):
    /// the plain cells' and those of the rich cells' items, for a walk's
    /// blocks have no place for them.
    fn table_anchors(
        &mut self,
        table: &Table,
        rich_cells: &[(usize, usize, usize)],
    ) -> Vec<(usize, usize, String)> {
        if !self.writes_anchors() {
            return Vec::new();
        }
        let mut found = Vec::new();
        for (row, col, id) in &table.cell_anchors {
            if self.link_anchors.contains(id) {
                found.push((*row, *col, id.clone()));
            }
        }
        for &(row, col, group) in rich_cells {
            let ids = self.subtree_anchors(group, true);
            found.extend(ids.into_iter().map(|id| (row, col, id)));
        }
        found
    }

    /// The subtree at `id`, flat: every item not walked yet, in document
    /// order, without recursion — the tree may be thousands of levels deep.
    fn flatten_below(&mut self, id: usize) {
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            if std::mem::replace(&mut self.seen[id], true) {
                continue;
            }
            let item = &self.tree.items[id];
            match &item.kind {
                TreeKind::Text { .. } | TreeKind::Code { .. } => {
                    if let Some(run) = self.run(id).filter(|r| !r.text.is_empty()) {
                        self.nodes.push(Node::Paragraph {
                            text: run.formatted(),
                        });
                    }
                }
                TreeKind::Picture { .. } => {
                    let picture = self.picture(id);
                    self.nodes.push(picture);
                    continue;
                }
                TreeKind::Table { table, .. } => {
                    let grid = docling_core::tree_table_grid(table);
                    let text = grid
                        .rows
                        .iter()
                        .map(|row| {
                            row.iter()
                                .map(|c| c.text.as_str())
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.trim().is_empty() {
                        self.nodes.push(Node::TextDump(text));
                    }
                }
                _ => {}
            }
            let tree = self.tree;
            stack.extend(
                item.children
                    .iter()
                    .rev()
                    .copied()
                    .filter(|&c| !tree.items[c].deleted),
            );
        }
    }

    fn walk_inner(&mut self, id: usize, level: u8) {
        let item = &self.tree.items[id];
        if item.layer == Some(ContentLayer::Furniture) && !self.layered() {
            // A furniture text item is kept as the furniture paragraph it
            // is (#1280): Markdown and the chunker leave it out, the JSON
            // export keeps it. Other furniture items are left out.
            if let Some(run) = self.run(id) {
                let prov = self.open_prov(id);
                self.nodes.push(Node::FurnitureText {
                    label: self.label(id).to_string(),
                    text: run.text.to_string(),
                });
                self.close_prov(prov);
            }
            return;
        }
        if self.claimed_notes[id] {
            // A footnote renders with the floating item listing it.
            return;
        }
        // A `notes`, `invisible` or `background` item stays on its layer.
        // The layer is the item's own: children are judged alone.
        let layer = item.layer;
        let start = self.nodes.len();
        match &item.kind {
            TreeKind::Text { .. } | TreeKind::Code { .. } => {
                // A heading without text of its own over an inline group —
                // docling-core's shape for a heading whose runs carry links
                // or formatting — is a heading of those runs.
                if let Some(runs) = self.heading_runs(id) {
                    if let Some(first) = self.children(id).next() {
                        self.seen[first] = true;
                    }
                    let prov = self.open_prov(id);
                    self.nodes.push(Node::Heading {
                        level: self.heading_level(id),
                        text: runs,
                    });
                    self.close_prov(prov);
                } else {
                    let prov = self.open_prov(id);
                    let location = prov.as_ref().and_then(|p| p.2);
                    self.text_node(id, level, location);
                    self.close_prov(prov);
                    if self.nodes.len() > start && self.label(id) != "list_item" {
                        self.push_continuations(id);
                    }
                }
                if self.claimed[id] {
                    // A claimed caption's runs were its floating item's
                    // caption text: not a line of their own.
                    if let Some(group) = self.caption_group(id) {
                        self.seen[group] = true;
                    }
                }
                self.move_to_layer(start, layer);
                if layer.is_some() && self.list_depth > 0 && self.item_blocks() {
                    // A hidden item inside a list (a comment under a list
                    // item) waits for the list's end: a node between two
                    // items would split the list the Markdown prints.
                    let hidden = self.nodes.split_off(start);
                    self.deferred.extend(hidden);
                }
                // docling nests a section's content under its heading and a
                // list item's sub-list under the item: a text item's
                // children are body content.
                for c in self.children(id) {
                    self.walk(c, level);
                    self.flush();
                }
            }
            TreeKind::Group { label, .. } => match label.as_str() {
                "list" | "ordered_list" => {
                    self.list_depth += 1;
                    self.hold += 1;
                    self.list_group(id, level);
                    self.hold -= 1;
                    self.list_depth -= 1;
                    self.move_to_layer(start, layer);
                    if self.list_depth == 0 {
                        let hidden = std::mem::take(&mut self.deferred);
                        self.nodes.extend(hidden);
                        // No item came to carry them.
                        for id in std::mem::take(&mut self.owed_anchors) {
                            self.nodes.push(Node::Anchor { id });
                        }
                    }
                }
                "inline" => {
                    // An inline group is one line of runs that carry their
                    // own whitespace.
                    let line = self.inline_text(id, 0);
                    let line = line.trim();
                    if let Some(level) = self.heading_group_level(id).filter(|_| !line.is_empty()) {
                        // A heading in several runs (a slide title with a
                        // bold word): docling's presentation backends make
                        // it an inline group of `title` runs, which
                        // docling-core prints as `# a # b`. One heading.
                        let text = if self.structured() {
                            line.to_string()
                        } else {
                            line.replace("  \n", "\n").replace('\n', " ")
                        };
                        self.nodes.push(Node::Heading { level, text });
                    } else if !line.is_empty() {
                        let node = match self.flavor {
                            Flavor::Html | Flavor::Office | Flavor::Backend => {
                                self.inline_group_node(id, line.to_string())
                            }
                            _ => Node::Paragraph {
                                text: line.to_string(),
                            },
                        };
                        self.nodes.push(node);
                    }
                    // A picture among the runs (`Before ![x](y.png) after`)
                    // follows the line it sits in.
                    for c in self.children(id) {
                        if matches!(self.tree.items[c].kind, TreeKind::Picture { .. }) {
                            self.walk(c, level);
                        }
                    }
                    self.move_to_layer(start, layer);
                }
                // section / chapter / unspecified / sheet … are transparent.
                _ => {
                    self.breaks.open();
                    for c in self.children(id) {
                        self.walk(c, level);
                        self.flush();
                    }
                    self.breaks.close(&mut self.nodes);
                }
            },
            TreeKind::Table {
                table,
                rich_cells,
                captions,
                ..
            } => {
                if self.in_table_cell {
                    // The nested table's grid as one run of text, its rich
                    // cells' subtrees included.
                    let text = self.subtree_text(id, 0);
                    if !text.is_empty() {
                        self.nodes.push(Node::TextDump(text));
                    }
                    return;
                }
                match self.flavor {
                    Flavor::Markdown => self.markdown_table(table, rich_cells),
                    Flavor::Docling | Flavor::Backend | Flavor::Html | Flavor::Office => {
                        let prov = self.open_prov(id);
                        self.table(id, table, rich_cells, captions);
                        self.close_prov(prov);
                    }
                }
                self.move_to_layer(start, layer);
            }
            TreeKind::Picture { .. } => {
                let prov = self.open_prov(id);
                let mut picture = self.picture(id);
                // The chart's box is its `<location>` in DocLang.
                if let Node::Chart { location, .. } = &mut picture {
                    *location = prov.as_ref().and_then(|p| p.2);
                }
                let stands_for = match (&picture, &item.kind) {
                    // An HTML `<signature>` / `<stamp>`: a picture standing
                    // for the element, which docling's Markdown names after
                    // the placeholder (`<!-- image -->`, then `Signature`).
                    (
                        Node::Picture { image: None, .. },
                        TreeKind::Picture {
                            classification: Some(class),
                            confidence: None,
                            ..
                        },
                    ) if self.flavor == Flavor::Html => {
                        let mut name = class.replace('_', " ");
                        if let Some(first) = name.get_mut(..1) {
                            first.make_ascii_uppercase();
                        }
                        Some(name)
                    }
                    _ => None,
                };
                self.nodes.push(picture);
                if let Some(text) = stands_for {
                    self.nodes.push(Node::Paragraph { text });
                }
                // A picture's footnotes as standalone `footnote` items
                // after it: the flat node carries no list of its own.
                self.push_footnotes(id);
                self.close_prov(prov);
                self.move_to_layer(start, layer);
            }
            TreeKind::FieldRegion { items } if self.flavor == Flavor::Html => {
                self.nodes.push(Node::FieldRegion {
                    items: items.clone(),
                });
                self.move_to_layer(start, layer);
            }
            // A backend's fact graph (XBRL) is a node of its own, which
            // Markdown marks and the JSON export writes back.
            TreeKind::KeyValueGraph { cells, links } if self.flavor != Flavor::Docling => {
                self.nodes.push(Node::KeyValueGraph {
                    cells: cells.clone(),
                    links: links.clone(),
                });
                self.move_to_layer(start, layer);
            }
            // The reader has no node for a field region or a key-value
            // graph.
            TreeKind::FieldRegion { .. } | TreeKind::KeyValueGraph { .. } => {}
            TreeKind::Track {
                captions,
                image,
                audio,
                video,
                ..
            } => {
                // A `TrackItem` (schema 1.12, docling-core#940): its cues,
                // read as the body items they were before it, kept under
                // one track node so the JSON export writes the track back.
                let prov = self.open_prov(id);
                let at = self.nodes.len();
                self.hold += 1;
                for c in self.children(id) {
                    self.walk(c, level);
                }
                self.hold -= 1;
                let children = self.nodes.split_off(at);
                // A backend's own track keeps its cover and its media, as
                // its flat walk had them; the reader reads the cues alone.
                let own = self.flavor != Flavor::Docling;
                self.nodes.push(Node::TrackItem {
                    caption: self.caption_of(captions),
                    cover: image.as_deref().cloned().filter(|_| own),
                    audio: audio.clone().filter(|_| own),
                    video: video.clone().filter(|_| own),
                    children,
                });
                self.close_prov(prov);
            }
        }
    }

    /// An item's `prov` entries as the JSON hands them to the reader: each
    /// box rounded to two decimals and clamped to its page (docling-core's
    /// `_clamp_provenance_bboxes_to_pages`); one with a non-finite
    /// coordinate — `null` in the JSON — does not read as an entry.
    fn provs(&self, id: usize) -> impl Iterator<Item = Option<Prov>> + use<'_, 'a, 's> {
        let item = &self.tree.items[id];
        let r2 = |v: f64| (v * 100.0).round() / 100.0;
        item.prov.iter().chain(&item.more_prov).map(move |p| {
            let mut bbox = p.bbox.map(r2);
            if bbox.iter().any(|v| !v.is_finite()) {
                return None;
            }
            if let Some(&(w, h)) = self.pages.clamp.get(&p.page_no) {
                for (v, hi) in bbox.iter_mut().zip([w, h, w, h]) {
                    *v = r2(v.clamp(0.0, hi.max(0.0)));
                }
            }
            Some(Prov {
                page_no: p.page_no,
                bbox: bbox.map(|v| v as f32),
                bottom_left: p.bottom_left,
                charspan: p.charspan,
            })
        })
    }

    /// The item's first `prov` entry (#899) — the page it sits on, its box
    /// and its character span.
    fn prov_of(&self, id: usize) -> Option<Prov> {
        self.provs(id).next().flatten()
    }

    /// Before an item on page `page_no`: the [`Node::PageInfo`] marker,
    /// once per change of page. `true` when the walk is on that page
    /// afterwards. A marker between two list items would split the list,
    /// so a list that runs onto the next page keeps that page's items in
    /// the list, without a location.
    fn enter_page(&mut self, page_no: usize, list_item: bool) -> bool {
        if page_no == 0 {
            return false;
        }
        if page_no == self.cur_page {
            self.breaks.item_on(page_no, &mut self.nodes);
            return true;
        }
        let Some(&(width, height)) = self.pages.sizes.get(&page_no) else {
            return false;
        };
        if list_item && self.ends_on_list_item().is_some() {
            return false;
        }
        // docling-core's `_iterate_items` yields a page break between two
        // items on different pages — after the group, for an item inside
        // one (`PageBreaks`). Not before the first item.
        self.breaks.item_on(page_no, &mut self.nodes);
        self.cur_page = page_no;
        self.seen_pages.insert(page_no);
        self.nodes.push(Node::PageInfo {
            page_no,
            width,
            height,
        });
        true
    }

    /// A provenance entry on the DocLang location grid (`[x0, y0, x1, y1]`
    /// on 0–511, top-left origin): docling-core's
    /// `_create_location_tokens_for_bbox` at resolution 512.
    fn grid_location(&self, prov: &Prov) -> Option<[u16; 4]> {
        let &(w, h) = self.pages.sizes.get(&prov.page_no)?;
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        // Python's `round`, half to even, of `xres * (v / page_w)`.
        let q = |v: f32, dim: f32| {
            ((512.0 * (v as f64 / dim as f64)).round_ties_even() as i64).clamp(0, 511) as u16
        };
        let [l, t, r, b] = prov.bbox;
        let (top, bottom) = if prov.bottom_left {
            (h - t, h - b)
        } else {
            (t, b)
        };
        Some([q(l, w), q(top, h), q(r, w), q(bottom, h)])
    }

    /// A DocLang item without a location still sits on the page between the
    /// source's page breaks (#1647). Emit that page's markers without giving
    /// the item a provenance box.
    fn implicit_page(&mut self, id: usize, list_item: bool) {
        let tree = self.tree;
        let item = &tree.items[id];
        // #1697: an inline group has no provenance of its own; its runs
        // carry it (PPTX's formatted paragraphs, #1641). The group's one
        // node stands for them, so it enters the page of its first located
        // run — else the marker waited for the next item and the paragraph
        // that opens a slide fell on the slide before.
        let page = match item.doclang_page {
            Some(page) => page,
            None if matches!(&item.kind, TreeKind::Group { label, .. } if label == "inline") => {
                let Some(page) = self
                    .children(id)
                    .find_map(|c| self.prov_of(c))
                    .map(|p| p.page_no)
                else {
                    return;
                };
                page
            }
            None => return,
        };
        if self.in_table_cell {
            return;
        }
        if item.deleted
            || item.prov.is_some()
            || self.claimed[id]
            || self.claimed_notes[id]
            || item.layer.is_some()
        {
            return;
        }
        let inline = self.is_inline_group(id);
        if matches!(item.kind, TreeKind::Group { .. }) && !inline {
            return;
        }
        if page > self.cur_page {
            self.enter_page(page, list_item);
        }
    }

    /// Ahead of the node(s) an item pushes: the item's provenance, the page
    /// marker it calls for, and where the item's first node will stand.
    /// [`Self::close_prov`] then wraps that node.
    fn open_prov(&mut self, id: usize) -> Option<(Prov, usize, Option<[u16; 4]>)> {
        let prov = self.prov_of(id)?;
        let list_item = self.label(id) == "list_item";
        let on_page = self.enter_page(prov.page_no, list_item);
        let grid = on_page.then(|| self.grid_location(&prov)).flatten();
        Some((prov, self.nodes.len(), grid))
    }

    /// Wrap the first node pushed since [`Self::open_prov`] in the item's
    /// provenance: the exact box for the JSON export ([`Node::Prov`],
    /// outside) around the location grid for DocLang ([`Node::Located`]).
    /// A list item keeps its place in the list: its grid is its `location`.
    fn close_prov(&mut self, open: Option<(Prov, usize, Option<[u16; 4]>)>) {
        let Some((prov, start, grid)) = open else {
            return;
        };
        if self.nodes.len() <= start || matches!(self.nodes[start], Node::ListItem { .. }) {
            return;
        }
        let inner = std::mem::replace(&mut self.nodes[start], Node::PageBreak);
        let inner = match grid {
            Some(location) => Node::Located {
                location,
                inner: Box::new(inner),
            },
            None => inner,
        };
        self.nodes[start] = Node::Prov {
            page_no: prov.page_no,
            bbox: prov.bbox,
            charspan: prov.charspan,
            bottom_left: prov.bottom_left,
            seq: None,
            inner: Box::new(inner),
        };
    }

    /// A text item's further `prov` entries — docling's merged paragraph,
    /// one per fragment (#1207) — as continuation markers after the item.
    fn push_continuations(&mut self, id: usize) {
        let provs: Vec<Prov> = self.provs(id).flatten().collect();
        for pair in provs.windows(2) {
            let (prev, p) = (&pair[0], &pair[1]);
            self.nodes.push(Node::ProvContinuation {
                location: self.grid_location(p).unwrap_or([0; 4]),
                prev_end: prev.charspan[1],
                span: p.charspan,
                page_skip: 0,
                exact: Some(docling_core::ContinuationProv {
                    page_no: p.page_no,
                    bbox: p.bbox,
                    bottom_left: p.bottom_left,
                }),
            });
        }
    }

    /// An item's footnotes, each note's plain text escaped — docling-core's
    /// `serialize_footnotes` prints `it.text` without the run's formatting.
    /// A note whose text lives in its inline runs (an empty item holding an
    /// inline group, a JATS table note) reads as those runs' Markdown.
    fn footnote_texts(&self, id: usize) -> Vec<String> {
        footnotes_of(self.tree, &self.tree.items[id])
            .iter()
            .map(|&f| &self.tree.items[f])
            .filter(|it| !it.deleted && it.layer != Some(ContentLayer::Furniture))
            .filter_map(|it| {
                let text = match &it.kind {
                    TreeKind::Text { text, .. } | TreeKind::Code { text, .. } => text.as_str(),
                    _ => "",
                };
                if !text.is_empty() {
                    return Some(escape_text(text));
                }
                let runs: String = it
                    .children
                    .iter()
                    .filter(|&&c| !self.tree.items[c].deleted)
                    .map(|&c| self.inline_text(c, 0))
                    .collect();
                let runs = runs.trim();
                (!runs.is_empty()).then(|| runs.to_string())
            })
            .collect()
    }

    /// Whether every footnote of the item is an empty item holding runs.
    fn footnotes_are_runs(&self, id: usize) -> bool {
        let notes: Vec<&TreeItem> = footnotes_of(self.tree, &self.tree.items[id])
            .iter()
            .map(|&f| &self.tree.items[f])
            .filter(|it| !it.deleted)
            .collect();
        !notes.is_empty()
            && notes.iter().all(|n| match &n.kind {
                TreeKind::Text { text, .. } | TreeKind::Code { text, .. } => text.is_empty(),
                _ => true,
            })
    }

    fn push_footnotes(&mut self, id: usize) {
        for text in self.footnote_texts(id) {
            self.nodes.push(Node::LabeledText {
                label: "footnote".into(),
                text,
                href: None,
                level: None,
            });
        }
    }

    /// Put the nodes pushed since `start` on `layer`.
    fn move_to_layer(&mut self, start: usize, layer: Option<ContentLayer>) {
        let Some(layer) = layer else {
            return;
        };
        let structured = self.layered();
        for node in &mut self.nodes[start..] {
            if matches!(
                node,
                Node::PageInfo { .. } | Node::ProvContinuation { .. } | Node::Furniture { .. }
            ) {
                continue;
            }
            // The HTML backend's list items carry their layer themselves:
            // the serializers group a list from adjacent items, and a
            // wrapper around each would split it.
            if structured {
                if let Node::ListItem { layer: own, .. } = node {
                    // An item's own layer (a hidden item of a shown list)
                    // stands.
                    own.get_or_insert(layer);
                    continue;
                }
            }
            let inner = std::mem::replace(node, Node::PageBreak);
            *node = Node::Furniture {
                layer,
                inner: Box::new(inner),
            };
        }
    }

    /// The heading level of an inline group whose runs are all heading
    /// items (`title`, `section_header`) — the first run's; `None` for any
    /// other group.
    fn heading_group_level(&self, group: usize) -> Option<u8> {
        let mut runs = self.children(group).peekable();
        let first = *runs.peek()?;
        runs.all(|c| {
            matches!(&self.tree.items[c].kind,
                TreeKind::Text { label, .. } if label == "title" || label == "section_header")
        })
        .then(|| self.heading_level(first))
    }

    /// A list item's blocks are printed in the item (docling-core 2.109,
    /// docling-core#830): a text under the item is a block of it, a code
    /// block or a picture folds into its text, a text in the list's group
    /// is a line of the list. The HTML flavor's — an HTML page's and an
    /// AsciiDoc document's nodes had them so; the reader walks an item's
    /// children as body content.
    fn item_blocks(&self) -> bool {
        matches!(self.flavor, Flavor::Html | Flavor::Backend)
    }

    /// The children of a list item after its own line, the item at `level`.
    fn item_children(&mut self, rest: &[usize], level: u8) {
        for &s in rest {
            // A footnote a list item holds is one more block of the item,
            // as docling-core's list serializer prints any text child.
            let plain_text = matches!(&self.tree.items[s].kind,
                TreeKind::Text { label, .. }
                    if label == "text" || label == "paragraph" || label == "footnote");
            // A child on a layer of its own (a comment on the notes layer)
            // is not a block of the item: it stays on its layer.
            let own_layer = self.tree.items[s].layer.is_some();
            // The reader prints an item's blocks too (docling-core 2.109).
            let blocks = self.item_blocks() || self.flavor == Flavor::Docling;
            if blocks && !own_layer && (plain_text || self.is_inline_group(s)) {
                if std::mem::replace(&mut self.seen[s], true) {
                    continue;
                }
                let text = if plain_text {
                    self.run(s).map_or_else(String::new, |r| r.formatted())
                } else {
                    self.inline_text(s, 0).trim().to_string()
                };
                if !text.is_empty() {
                    self.nodes.push(Node::ListText {
                        level,
                        text,
                        glue: false,
                        item_child: true,
                    });
                }
                if plain_text {
                    for g in self.children(s) {
                        self.walk(g, level.saturating_add(1));
                    }
                }
                continue;
            }
            if let (true, TreeKind::Code { text, captions, .. }) =
                (self.item_paragraphs(), &self.tree.items[s].kind)
            {
                if std::mem::replace(&mut self.seen[s], true) {
                    continue;
                }
                let blocks = [
                    Some(docling_core::code_fence("", text)),
                    self.caption_of(captions),
                ];
                for text in blocks.into_iter().flatten() {
                    self.nodes.push(Node::ListText {
                        level,
                        text,
                        glue: false,
                        item_child: true,
                    });
                }
                continue;
            }
            self.walk(s, level.saturating_add(1));
            self.list_cut |= self.cuts_list(s);
        }
    }

    /// Whether a list item's child is a picture block, which cuts the list.
    fn cuts_list(&self, id: usize) -> bool {
        self.flavor == Flavor::Office
            && matches!(self.tree.items[id].kind, TreeKind::Picture { .. })
    }

    fn heading_level(&self, id: usize) -> u8 {
        match &self.tree.items[id].kind {
            TreeKind::Text { label, .. } if label == "title" => 1,
            TreeKind::Text { level, .. } => level.unwrap_or(1).saturating_add(1),
            _ => 1,
        }
    }

    /// The Markdown of the inline group that opens a title or section
    /// header with no text of its own. A heading line cannot hold a break,
    /// so the runs' newlines collapse to spaces.
    fn heading_runs(&self, id: usize) -> Option<String> {
        let TreeKind::Text { label, text, .. } = &self.tree.items[id].kind else {
            return None;
        };
        if !matches!(label.as_str(), "title" | "section_header") || !text.is_empty() {
            return None;
        }
        let first = self.children(id).next()?;
        if !self.is_inline_group(first) {
            return None;
        }
        let runs = self
            .inline_text(first, 0)
            .replace("  \n", "\n")
            .replace('\n', " ")
            .trim()
            .to_string();
        (!runs.is_empty()).then_some(runs)
    }

    /// An inline group's runs in order, nested inline groups flattened.
    fn inline_runs(&self, group: usize, depth: usize, out: &mut Vec<Run<'a>>) {
        for c in self.children(group) {
            match &self.tree.items[c].kind {
                TreeKind::Group { label, .. } => {
                    if label == "inline" && depth < MAX_DEPTH {
                        self.inline_runs(c, depth + 1, out);
                    }
                }
                _ => out.extend(self.run(c)),
            }
        }
    }

    /// An inline group as docling's `InlineGroup` node: its Markdown line
    /// and the runs behind it, which carry what the line cannot (underline,
    /// sub/superscript) and give the chunker one item per run, as the JSON
    /// has them. A formula run is inline (`$…$`) however few runs the
    /// group has, as docling-core's inline serializer writes it.
    fn inline_group_node(&self, group: usize, md_text: String) -> Node {
        let mut runs = Vec::new();
        self.inline_runs(group, 0, &mut runs);
        let runs: Vec<docling_core::InlineRun> = runs.iter().filter_map(Run::inline_run).collect();
        // The group's docling parent is a heading or a text: no enclosing
        // `<text>` in DocLang.
        let unwrapped = self.tree.items[group]
            .parent
            .is_some_and(|p| matches!(self.tree.items[p].kind, TreeKind::Text { .. }));
        docling_core::inline_paragraph_node(md_text, runs, unwrapped)
    }

    /// An item's inline Markdown: an inline group's runs, a text item's own.
    fn inline_text(&self, id: usize, depth: usize) -> String {
        match &self.tree.items[id].kind {
            TreeKind::Group { label, .. } => {
                if label != "inline" || depth >= MAX_DEPTH {
                    return String::new();
                }
                match self.flavor {
                    Flavor::Markdown => {
                        let mut runs = Vec::new();
                        self.inline_runs(id, depth, &mut runs);
                        merged_runs(&runs)
                    }
                    // RIS wraps neighbouring runs of one style once
                    // (`**1. Sachverhalt:**`, not `**1.** **Sachverhalt:**`).
                    _ if self.escape == Escape::Stars => {
                        let mut runs = Vec::new();
                        self.inline_runs(id, depth, &mut runs);
                        merged_runs(&runs)
                    }
                    Flavor::Docling | Flavor::Backend | Flavor::Html | Flavor::Office => self
                        .children(id)
                        .map(|c| self.inline_text(c, depth + 1))
                        .collect(),
                }
            }
            _ => self
                .run(id)
                .map_or_else(String::new, |run| match self.flavor {
                    Flavor::Markdown => merged_runs(&[run]),
                    Flavor::Docling | Flavor::Backend | Flavor::Html | Flavor::Office => {
                        run.inline()
                    }
                }),
        }
    }

    fn text_node(&mut self, id: usize, level: u8, location: Option<[u16; 4]>) {
        let item = &self.tree.items[id];
        let Some(run) = self.run(id) else {
            return;
        };
        let label = self.label(id);
        // docling does not serialize empty text items; an undecoded formula
        // is the one exception.
        if run.text.is_empty() {
            if label == "formula" {
                self.nodes.push(Node::Formula {
                    latex: String::new(),
                    orig: self.orig(id).to_string(),
                    location,
                });
            }
            return;
        }
        match label {
            "title" | "section_header" => {
                let level = self.heading_level(id);
                // A linked heading keeps its link as the item's `hyperlink`
                // (#1397); a formatted one stays the line it prints as.
                match run.href {
                    Some(url) if !run.marked() => self.nodes.push(Node::LabeledText {
                        label: label.to_string(),
                        text: run.escaped(run.text),
                        href: Some(url.to_string()),
                        level: Some(level),
                    }),
                    _ => self.nodes.push(Node::Heading {
                        level,
                        // A heading line cannot hold a break: the HTML
                        // backend's `<br>` in one is a space, as its flat
                        // walk had it (the reader keeps the item's text).
                        text: match self.flavor {
                            Flavor::Html => run.formatted().replace('\n', " "),
                            _ => run.formatted(),
                        },
                    }),
                }
            }
            // A code span standing alone *with* formatting or a link
            // (``**`x`**``) stays the line it was written as in Markdown;
            // only a bare one is a code block.
            "code" if self.flavor == Flavor::Markdown && (run.marked() || run.href.is_some()) => {
                self.nodes.push(Node::Paragraph {
                    text: merged_runs(&[run]),
                })
            }
            // Code prints unescaped.
            "code" => {
                let (language, text) = match self.flavor {
                    // Under the language the fence named.
                    Flavor::Markdown => (
                        item.language_hint.clone().filter(|l| !l.is_empty()),
                        run.text.to_string(),
                    ),
                    // The language as the source names it, else the one
                    // the backend detected — in its own spelling (`mermaid`
                    // for a DrawingML diagram, which docling has no label
                    // for).
                    Flavor::Html | Flavor::Office | Flavor::Backend => (
                        item.language_hint.clone().or_else(|| match &item.kind {
                            TreeKind::Code { language, .. } => language.clone(),
                            _ => None,
                        }),
                        run.text.to_string(),
                    ),
                    // docling's label for the language.
                    Flavor::Docling => (
                        match &item.kind {
                            TreeKind::Code { language, .. } => Some(
                                language
                                    .as_deref()
                                    .map_or("unknown", docling_core::code_language_label),
                            )
                            .filter(|l| *l != "unknown" && !l.is_empty())
                            .map(String::from),
                            _ => None,
                        },
                        run.text.to_string(),
                    ),
                };
                self.nodes.push(Node::Code {
                    language,
                    text,
                    orig: None,
                    pretty: None,
                });
                // docling-core#675: the footnotes come right after the
                // code, ahead of its trailing captions.
                self.push_footnotes(id);
                // A code item is docling's only floating text item: its
                // captions come after its own text (`Listing 1: …` under
                // the fence).
                if let TreeKind::Code { captions, .. } = &item.kind {
                    if let Some(cap) = self.caption_of(captions) {
                        self.nodes.push(Node::Paragraph { text: cap });
                    }
                }
            }
            "list_item" => {
                let ordered =
                    matches!(&item.kind, TreeKind::Text { list: Some(l), .. } if l.enumerated);
                let anchors = if self.list_depth == 0 {
                    self.line_anchors(id)
                } else {
                    Vec::new()
                };
                self.nodes.push(Node::ListItem {
                    ordered,
                    number: 1,
                    first_in_list: true,
                    text: run.formatted(),
                    level,
                    marker: None,
                    location,
                    split: None,
                    anchors,
                    dclx: None,
                    href: None,
                    layer: None,
                });
            }
            // docling prefixes the task-list marker to a checkbox item.
            "checkbox_selected" => self.nodes.push(Node::CheckboxItem {
                checked: true,
                text: run.formatted(),
            }),
            "checkbox_unselected" => self.nodes.push(Node::CheckboxItem {
                checked: false,
                text: run.formatted(),
            }),
            // A linked formula is the link around it, as docling-core's
            // Markdown writes any linked item: `[$$E=mc^2$$](url)`.
            "formula" if run.href.is_some() => self.nodes.push(Node::Paragraph {
                text: docling_core::hyperlink::markdown_link(
                    &format!("$${}$$", run.text),
                    run.href.unwrap_or_default(),
                ),
            }),
            "formula" => self.nodes.push(Node::Formula {
                latex: run.text.to_string(),
                // A backend's formula is its LaTeX in both fields, as its
                // flat walk had it; the reader keeps the item's `orig`.
                orig: if self.structured() {
                    run.text.to_string()
                } else {
                    self.orig(id).to_string()
                },
                location,
            }),
            // A caption some table, picture or code item claims renders
            // with it; one nobody claims renders where it sits.
            "caption" => {
                if !self.claimed[id] {
                    let node = match self.flavor {
                        // An HTML caption is plain text, written as it is
                        // (docling's `_emit_caption`); its link is kept
                        // beside it.
                        Flavor::Html => Node::Caption {
                            text: run.text.to_string(),
                            href: run.href.map(str::to_string),
                        },
                        _ => Node::Caption {
                            text: run.formatted(),
                            href: None,
                        },
                    };
                    self.nodes.push(node);
                }
            }
            // A linked paragraph keeps its link as the item's `hyperlink`
            // (#1014), not baked into its text.
            _ => match run.href {
                Some(url) if !run.marked() => self.nodes.push(Node::LabeledText {
                    label: label.to_string(),
                    text: run.escaped(run.text),
                    href: Some(url.to_string()),
                    level: None,
                }),
                // One formatted run is an inline group of its own in the
                // HTML backend's nodes: the run carries what the Markdown
                // cannot (underline, sub/superscript).
                _ if self.structured() => {
                    let runs = run.inline_run().into_iter().collect();
                    let text = run.formatted();
                    self.nodes
                        .push(docling_core::inline_paragraph_node(text, runs, false));
                }
                // A backend's paragraph starts at its text: the whitespace
                // a cue opens with is not content (and four spaces of it
                // would be a code block). The reader keeps it, as
                // docling-core's Markdown does.
                _ if self.flavor == Flavor::Backend => self.nodes.push(Node::Paragraph {
                    text: run.formatted().trim_start().to_string(),
                }),
                _ => self.nodes.push(Node::Paragraph {
                    text: run.formatted(),
                }),
            },
        }
    }

    /// The item's `orig`: docling writes the text there when a backend
    /// kept none.
    fn orig(&self, id: usize) -> &'a str {
        match &self.tree.items[id].kind {
            TreeKind::Text { orig, text, .. } | TreeKind::Code { orig, text, .. } => {
                orig.as_deref().unwrap_or(text)
            }
            _ => "",
        }
    }

    /// A list group's items, nested lists at the next level.
    fn list_group(&mut self, group: usize, level: u8) {
        let tree = self.tree;
        let children: Vec<usize> = self.children(group).collect();
        let text_label = |id: usize| match &tree.items[id].kind {
            TreeKind::Text { label, .. } => Some(label.as_str()),
            _ => None,
        };
        let list_meta = |id: usize| match &tree.items[id].kind {
            TreeKind::Text { list, .. } => list.as_ref(),
            _ => None,
        };
        // docling-core's `first_item_is_enumerated`: computed markers are
        // numbers only when the group's first child is an enumerated item.
        let enumerated_group = children.first().is_some_and(|&c| {
            text_label(c) == Some("list_item") && list_meta(c).is_some_and(|l| l.enumerated)
        });
        // Where a list starts: with its group. The HTML backend marks a
        // start at the top level alone, as its flat walk did — a `<dd>` is
        // a list group of its own under its term, and LaTeX would open an
        // `itemize` for each one.
        let starts = self.flavor != Flavor::Html || level == 0;
        if level == 0 {
            (self.list_cut, self.list_base) = (false, 0);
        }
        let mut first = starts;
        for (pos, &c) in children.iter().enumerate() {
            if self.item_blocks() && tree.items[c].layer.is_none() && self.is_inline_group(c) {
                // An inline group hung in the list group is glued to the
                // line before it (see [`Node::ListText`]).
                if !std::mem::replace(&mut self.seen[c], true) {
                    let text = self.inline_text(c, 0);
                    self.anchor_line(c);
                    if !text.trim().is_empty() {
                        self.nodes.push(Node::ListText {
                            level,
                            text,
                            glue: true,
                            item_child: false,
                        });
                    }
                }
                continue;
            }
            if matches!(tree.items[c].kind, TreeKind::Group { .. }) {
                // A bare nested list still occupies a position in this one.
                self.walk(c, level.saturating_add(1));
                continue;
            }
            let checkbox = match text_label(c) {
                Some("checkbox_selected") => Some("[x]"),
                Some("checkbox_unselected") => Some("[ ]"),
                _ => None,
            };
            if let Some(mark) = checkbox {
                // A checkbox in a list group (a Box Note check list, #1033)
                // is a line of the list: `- [x] text`.
                if std::mem::replace(&mut self.seen[c], true) {
                    continue;
                }
                let body = self.run(c).map_or_else(String::new, |r| r.formatted());
                let anchors = self.line_anchors(c);
                self.nodes.push(Node::ListItem {
                    ordered: false,
                    number: pos as u64 + 1,
                    first_in_list: first,
                    text: format!("{mark} {body}"),
                    level,
                    marker: None,
                    location: None,
                    split: None,
                    anchors,
                    dclx: None,
                    href: None,
                    layer: None,
                });
                first = false;
                for s in self.children(c) {
                    self.walk(s, level.saturating_add(1));
                }
                continue;
            }
            if self.item_blocks()
                && tree.items[c].layer.is_none()
                && matches!(text_label(c), Some("text" | "paragraph"))
            {
                // A text hung in the list group — a paragraph still pending
                // when the list opened — is one more line of the list, as
                // docling-core's list serializer prints it.
                if !std::mem::replace(&mut self.seen[c], true) {
                    self.anchor_line(c);
                    if let Some(run) = self.run(c).filter(|r| !r.text.is_empty()) {
                        self.nodes.push(Node::ListText {
                            level,
                            text: run.formatted(),
                            glue: false,
                            item_child: false,
                        });
                    }
                    for s in self.children(c) {
                        self.walk(s, level);
                    }
                }
                continue;
            }
            if text_label(c) != Some("list_item") {
                // Not a list line: an ordinary item that sits in the group
                // (a Word-numbered heading after a list, #1090); a list
                // item after it opens a new list.
                self.push_anchors_of(c);
                self.walk(c, level);
                first = starts;
                continue;
            }
            let position = pos as u64 + 1;
            let anchors = self.line_anchors(c);
            // The item's own layer: a hidden item of a shown list stays out
            // of the body (the layer is the item's own, docling-core's
            // `iterate_items`). Furniture is a backend's layered node only.
            let item_layer = tree.items[c]
                .layer
                .filter(|l| self.layered() || *l != ContentLayer::Furniture);
            let sub: Vec<usize> = self.children(c).collect();
            // The inline groups opening the item's children continue its
            // own line.
            let mut lead = sub.iter().take_while(|&&s| self.is_inline_group(s)).count();
            if self.item_paragraphs() {
                // The first is the item's line only where it has no text of
                // its own; the others are paragraphs.
                let bare = self.run(c).is_none_or(|r| r.text.is_empty());
                lead = lead.min(usize::from(bare));
            }
            // A slide's list item that is a link names it as the item's own
            // too: its `<href>` heads the item in DocLang, ahead of the
            // location, as docling writes it.
            let item_href = self
                .run(c)
                .filter(|_| self.flavor == Flavor::Backend && lead == 0)
                .and_then(|r| r.href.map(str::to_string));
            let mut body = self.run(c).map_or_else(String::new, |r| r.formatted());
            for &s in &sub[..lead] {
                if std::mem::replace(&mut self.seen[s], true) {
                    continue;
                }
                let more = self.inline_text(s, 0);
                let more = more.trim();
                if !more.is_empty() {
                    if !body.is_empty() {
                        body.push(' ');
                    }
                    body.push_str(more);
                }
            }
            if self.flavor == Flavor::Html {
                // The item's pictures fold into its text, each a
                // `<!-- image -->` marker on a line of its own under its
                // caption: docling nests such a picture under the item, and
                // its Markdown renders it inside the list.
                let pictures: Vec<usize> = sub
                    .iter()
                    .flat_map(|&s| match &tree.items[s].kind {
                        TreeKind::Picture { .. } => vec![s],
                        TreeKind::Group { label, .. } if label == "inline" => self
                            .children(s)
                            .filter(|&p| matches!(tree.items[p].kind, TreeKind::Picture { .. }))
                            .collect(),
                        _ => Vec::new(),
                    })
                    .collect();
                for picture in pictures {
                    if std::mem::replace(&mut self.seen[picture], true) {
                        continue;
                    }
                    let TreeKind::Picture { captions, .. } = &tree.items[picture].kind else {
                        continue;
                    };
                    body.push('\n');
                    if let Some(caption) = self.caption_of(captions) {
                        body.push_str(&caption);
                        body.push('\n');
                    }
                    body.push_str("<!-- image -->");
                }
                // …and so does a code block the item holds: the fence, which
                // the Markdown serializer prints at the item's content
                // column (docling-core#830).
                // Where the item's paragraphs are blocks of it, the code
                // takes its place among them (`item_children`).
                let folded = if self.item_paragraphs() {
                    sub.len()
                } else {
                    lead
                };
                for &s in &sub[folded..] {
                    let TreeKind::Code { text, .. } = &tree.items[s].kind else {
                        continue;
                    };
                    if std::mem::replace(&mut self.seen[s], true) {
                        continue;
                    }
                    body.push('\n');
                    body.push_str(&docling_core::code_fence("", text));
                }
            }
            let raw_marker = list_meta(c).map_or("", |l| l.marker.as_str());
            if self.flavor == Flavor::Html {
                // DocLang is lowered in this flavor (#1647). The first item
                // of a list opens the page; a continuing list stays whole.
                let continues = !first || self.ends_on_list_item().is_some_and(|l| l < level);
                self.implicit_page(c, continues);
                // The HTML backend hands the item's marker to the
                // serializers as it is — an explicit `start`'s `5.`, a CSS
                // `list-style-type` string (docling#4669) — and they apply
                // docling-core's rule to it, Unicode digits and all.
                let number = raw_marker
                    .strip_suffix('.')
                    .and_then(|digits| digits.parse().ok())
                    .unwrap_or(position);
                self.nodes.push(Node::ListItem {
                    ordered: if raw_marker.is_empty() {
                        enumerated_group
                    } else {
                        list_meta(c).is_some_and(|l| l.enumerated)
                    },
                    number,
                    first_in_list: first,
                    text: body,
                    level,
                    marker: (!raw_marker.is_empty()).then(|| raw_marker.to_string()),
                    location: None,
                    split: None,
                    anchors,
                    dclx: None,
                    href: None,
                    layer: item_layer,
                });
                first = false;
                self.item_children(&sub[lead..], level);
                continue;
            }
            // The level written; the item's children keep counting from its own.
            let shown = self.level_after_cut(level);
            if self.flavor == Flavor::Office && !raw_marker.is_empty() {
                // The DOCX backend's numbered item, as its flat walk built
                // it: `number` is the marker's last numeric component; a
                // plain `N.` is an ordered item under its marker; any other
                // marker (`1.1.`, `a)`, `第九条`) is docling-core's bullet
                // with the marker kept ahead of the text when it holds a
                // letter or a digit — and, for the exports that number
                // lists themselves (LaTeX, Typst, DocLang), an ordered item
                // of the clean text in `dclx`.
                let number = raw_marker
                    .trim_end_matches(['.', ')'])
                    .rsplit(['.', ')'])
                    .next()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(1);
                let (digits, close) =
                    raw_marker.split_at(raw_marker.char_indices().last().map_or(0, |(i, _)| i));
                let plain = matches!(close, "." | ")")
                    && !digits.is_empty()
                    && digits.chars().all(|c| c.is_numeric() && !c.is_alphabetic());
                let node = if plain {
                    Node::ListItem {
                        ordered: true,
                        number,
                        first_in_list: first,
                        text: body,
                        level: shown,
                        marker: Some(raw_marker.to_string()),
                        location: None,
                        split: None,
                        anchors,
                        dclx: None,
                        href: None,
                        layer: item_layer,
                    }
                } else {
                    let informative = raw_marker.chars().any(char::is_alphanumeric);
                    Node::ListItem {
                        ordered: false,
                        number,
                        first_in_list: first,
                        text: if informative {
                            format!("{raw_marker} {body}")
                        } else {
                            body.clone()
                        },
                        level: shown,
                        marker: None,
                        location: None,
                        split: None,
                        anchors,
                        dclx: Some(docling_core::ListItemDclx {
                            ordered: true,
                            marker: Some(raw_marker.to_string()),
                            text: body,
                            runs: Vec::new(),
                        }),
                        href: None,
                        layer: item_layer,
                    }
                };
                self.nodes.push(node);
                first = false;
                for &s in &sub[lead..] {
                    self.walk(s, level.saturating_add(1));
                    self.list_cut |= self.cuts_list(s);
                }
                continue;
            }
            // A marker docling-core prints as it stands — a bullet, a
            // plain number — is the item's marker in DocLang too.
            // So is a marker without a letter or digit (`•`), which
            // Markdown replaces with its bullet.
            let numbered = matches!(
                marker_of(raw_marker),
                Marker::Verbatim(_) | Marker::Bullet(None)
            )
            .then(|| raw_marker.to_string());
            let (ordered, number, text) = match marker_of(raw_marker) {
                Marker::Verbatim(Some(n)) => (true, n, body),
                Marker::Verbatim(None) => (false, position, body),
                Marker::Bullet(kept) => {
                    let text = match kept {
                        Some(m) if !body.is_empty() => format!("{m} {body}"),
                        // A marker alone keeps the space docling-core's `{marker} {text}`
                        // leaves after it.
                        Some(m) => format!("{m} "),
                        None => body,
                    };
                    (false, position, text)
                }
                Marker::FromGroup => (enumerated_group, position, body),
            };
            // Only an item that *continues* a list holds back the page
            // marker: the first item of a list group opens its own list
            // either way, so its page and box are kept. The first item of
            // a nested list stays held back — a marker between it and its
            // parent item would cut the nesting.
            let continues = !first || self.ends_on_list_item().is_some_and(|l| l < level);
            let location = match self.prov_of(c) {
                Some(p) if self.enter_page(p.page_no, continues) => self.grid_location(&p),
                _ => {
                    // A list runs across pages as one list; its first item,
                    // like a located one, opens the page the list starts on.
                    self.implicit_page(c, continues);
                    None
                }
            };
            self.nodes.push(Node::ListItem {
                ordered,
                number,
                first_in_list: first,
                text,
                level: shown,
                marker: numbered,
                location,
                split: None,
                anchors,
                dclx: None,
                href: item_href,
                layer: item_layer,
            });
            first = false;
            self.item_children(&sub[lead..], level);
        }
    }

    /// An item's captions, joined as docling-core joins them.
    fn caption_of(&self, captions: &[usize]) -> Option<String> {
        let joined = captions
            .iter()
            .filter(|&&c| !self.tree.items[c].deleted)
            .map(|&c| match self.caption_group(c) {
                // A caption in runs (LaTeX's `\caption{Tab $t$ cap}`): an
                // empty caption item over an inline group, which
                // docling-core serializes as the caption's text.
                Some(group) => self.inline_text(group, 0).trim().to_string(),
                None => match self.flavor {
                    // An HTML caption is plain text: its formatting and
                    // its link are not part of it (docling's
                    // `_emit_caption`).
                    Flavor::Html => self.plain_text(c),
                    _ => self.inline_text(c, 0),
                },
            })
            .collect::<Vec<_>>()
            .join(" ");
        (!joined.trim().is_empty()).then_some(joined)
    }

    /// The inline group a caption item without text of its own holds —
    /// its text, in runs.
    fn caption_group(&self, caption: usize) -> Option<usize> {
        let own = self.run(caption).is_some_and(|run| !run.text.is_empty());
        if own || self.label(caption) != "caption" {
            return None;
        }
        self.children(caption).find(|&c| self.is_inline_group(c))
    }

    /// An item's text without markup: its own, or its inline group's runs.
    fn plain_text(&self, id: usize) -> String {
        match self.run(id) {
            Some(run) if !run.text.is_empty() => run.text.to_string(),
            _ => {
                let mut runs = Vec::new();
                for c in self.children(id).filter(|&c| self.is_inline_group(c)) {
                    self.inline_runs(c, 0, &mut runs);
                }
                runs.iter().map(|r| r.text).collect()
            }
        }
    }

    /// The link of an item's one caption — docling's caption hyperlink,
    /// which the flat nodes keep beside the caption's text.
    fn caption_href(&self, captions: &[usize]) -> Option<String> {
        match captions {
            [cap] if self.flavor == Flavor::Html => self.run(*cap)?.href.map(str::to_string),
            _ => None,
        }
    }

    /// Where an item's caption hangs: on the item, beside it in its
    /// container (ahead of or behind it), or on the body.
    fn caption_parent(&self, id: usize, captions: &[usize]) -> CaptionParent {
        let Some(&cap) = captions.first().filter(|&&c| !self.tree.items[c].deleted) else {
            return CaptionParent::Body;
        };
        let cap_parent = self.tree.items[cap].parent;
        if cap_parent == Some(id) {
            CaptionParent::Item
        } else if self.flavor == Flavor::Html
            && cap_parent.is_none()
            && self.tree.items[id].parent.is_none()
        {
            // A figure's caption beside its table on the body itself: after
            // the table, where docling adds it (#390).
            let pos = |of: usize| self.tree.body.iter().position(|&c| c == of);
            match (pos(cap), pos(id)) {
                (Some(c), Some(i)) if c > i => CaptionParent::ContainerAfter,
                _ => CaptionParent::Body,
            }
        } else if cap_parent.is_some() && cap_parent == self.tree.items[id].parent {
            let pos = |of: usize| cap_parent.and_then(|p| self.children(p).position(|c| c == of));
            match (pos(cap), pos(id)) {
                (Some(c), Some(i)) if c > i => CaptionParent::ContainerAfter,
                _ => CaptionParent::Container,
            }
        } else {
            CaptionParent::Body
        }
    }

    fn picture(&self, id: usize) -> Node {
        let TreeKind::Picture {
            captions,
            image,
            classification,
            extra_classes,
            description,
            confidence,
            chart,
            ..
        } = &self.tree.items[id].kind
        else {
            unreachable!("a picture item");
        };
        // The classifier's predictions as the JSON's `meta` holds them: the
        // class first, with its confidence, then the further ones.
        let classes = classification.as_ref().map(|class| {
            std::iter::once(docling_core::PictureClass {
                class_name: class.clone(),
                confidence: confidence.unwrap_or(0.0) as f32,
            })
            .chain(extra_classes.iter().map(|c| docling_core::PictureClass {
                class_name: c.clone(),
                confidence: 0.0,
            }))
            .collect::<Vec<_>>()
        });
        // …or the classifier's own, each with its confidence.
        let classified = &self.tree.items[id].classes;
        let classes = classes.or_else(|| (!classified.is_empty()).then(|| classified.clone()));
        let description = description.clone().filter(|d| !d.text.trim().is_empty());
        // A chart picture — its data reaches the chunks as a [`Node::Chart`].
        // One with an image or a description stays a picture: a chart node
        // holds neither.
        if let (Some(class), Some(data), None, None) = (
            classification,
            chart.as_ref().filter(|t| !t.rows.is_empty()),
            image,
            &description,
        ) {
            let grid = docling_core::chart_table_grid(data);
            if !grid.rows.is_empty() {
                let mut structure = TableStructure::default();
                let mut declares_headers = false;
                let mut rows = Vec::with_capacity(grid.rows.len());
                for (r, cells) in grid.rows.iter().enumerate() {
                    rows.push(cells.iter().map(|c| c.text.clone()).collect());
                    Self::push_structure(&mut structure, &mut declares_headers, r, cells);
                }
                return Node::Chart {
                    kind: class.clone(),
                    table: if self.structured() {
                        // The backend's own table, as its flat walk handed
                        // it over (the header band marked by row).
                        Table::clone(data)
                    } else {
                        Table {
                            rows,
                            structure: Self::stated(structure, declares_headers),
                            ..Table::default()
                        }
                    },
                    caption: self.caption_of(captions),
                    location: None,
                };
            }
        }
        Node::Picture {
            caption: self.caption_of(captions),
            caption_parent: self.caption_parent(id, captions),
            caption_location: None,
            caption_href: self.caption_href(captions),
            image: image.as_deref().cloned(),
            classification: classes,
            description,
        }
    }

    /// A walk of its own over the same tree: a rich cell's content is read
    /// apart from the body's.
    fn sub(&self) -> Lowering<'a, 'static> {
        Lowering {
            tree: self.tree,
            flavor: self.flavor,
            claimed: self.claimed,
            claimed_notes: self.claimed_notes,
            pages: self.pages.clone(),
            cur_page: self.cur_page,
            breaks: Default::default(),
            list_depth: 0,
            deferred: Vec::new(),
            seen_pages: std::collections::BTreeSet::new(),
            seen: vec![false; self.tree.items.len()],
            depth: 0,
            in_table_cell: true,
            escape: self.escape,
            nodes: Vec::new(),
            unreadable: false,
            sink: None,
            piece: usize::MAX,
            hold: 0,
            last_list_level: None,
            list_cut: false,
            list_base: 0,
            // A cell's destinations are on the table ([`Self::table_anchors`]).
            link_anchors: Rc::default(),
            anchors_done: HashSet::new(),
            owed_anchors: Vec::new(),
        }
    }

    /// A `RichTableCell`'s Markdown: the group its `ref` points at — the
    /// cell's blocks, blank-line separated — on the one line a table cell
    /// holds, each newline a space. `None` when the group renders nothing.
    fn rich_cell_markdown(&mut self, group: usize) -> Option<String> {
        if !matches!(self.tree.items[group].kind, TreeKind::Group { .. }) {
            return None;
        }
        let mut sub = self.sub();
        // An HTML cell's text is docling's raw text: nothing escaped.
        if self.flavor == Flavor::Html {
            sub.escape = Escape::Raw;
        }
        sub.walk(group, 0);
        self.unreadable |= sub.unreadable;
        let mut doc = DoclingDocument::new("cell");
        doc.set_nodes(sub.nodes);
        if self.structured() {
            // In-cell rendering: a heading inside the cell is plain text
            // (docling-core#540); the table serializer flattens the lines.
            let md = doc.export_to_table_cell_markdown();
            let md = md.trim();
            return (!md.is_empty()).then(|| md.to_string());
        }
        let md = doc.export_to_markdown();
        let md = md.trim();
        (!md.is_empty()).then(|| md.replace('\n', " "))
    }

    /// An HTML rich cell's block content: an ordinary walk of its group — a
    /// nested table stays a table, a list its items, a heading a heading.
    fn rich_cell_blocks(&mut self, group: usize) -> Vec<Node> {
        if !matches!(self.tree.items[group].kind, TreeKind::Group { .. }) {
            return Vec::new();
        }
        let mut sub = self.sub();
        sub.in_table_cell = false;
        sub.walk(group, 0);
        self.unreadable |= sub.unreadable;
        // Inside a cell an inline group is always `<text>`-wrapped.
        fn wrap(nodes: &mut [Node]) {
            for node in nodes {
                match node {
                    Node::InlineGroup { unwrapped, .. } => *unwrapped = false,
                    Node::Group { children, .. } => wrap(children),
                    _ => {}
                }
            }
        }
        wrap(&mut sub.nodes);
        sub.nodes
    }

    /// A table's rich cells by anchor — each on the cell of `table_cells`
    /// the JSON export hangs its `ref` on.
    fn rich_by_anchor(
        rich_cells: &[(usize, usize, usize)],
        anchors: &[(usize, usize)],
    ) -> HashMap<(usize, usize), usize> {
        let anchors: HashSet<(usize, usize)> = anchors.iter().copied().collect();
        rich_cells
            .iter()
            .filter(|(row, col, _)| anchors.contains(&(*row, *col)))
            .map(|&(row, col, group)| ((row, col), group))
            .collect()
    }

    /// docling-core's `_collect_subtree_text` (#1231): every text of an
    /// item's subtree joined with spaces (an inline group's runs as they
    /// are), a table contributing its grid cells — a rich cell's group once
    /// per anchor.
    fn subtree_text(&mut self, id: usize, depth: usize) -> String {
        let item = &self.tree.items[id];
        if depth >= MAX_DEPTH || item.layer == Some(ContentLayer::Furniture) {
            return String::new();
        }
        let mut parts: Vec<String> = Vec::new();
        if let TreeKind::Table {
            table, rich_cells, ..
        } = &item.kind
        {
            let grid = docling_core::tree_table_grid(table);
            let rich = Self::rich_by_anchor(rich_cells, &grid.anchors);
            let mut done = HashSet::new();
            for cell in grid.rows.iter().flatten() {
                let text = match cell.anchor.and_then(|a| Some((a, *rich.get(&a)?))) {
                    Some((anchor, group)) => {
                        if !done.insert(anchor) {
                            continue;
                        }
                        self.subtree_child(group, depth)
                    }
                    None => cell.text.clone(),
                };
                if !text.is_empty() {
                    parts.push(text);
                }
            }
            return parts.join(" ");
        }
        if let TreeKind::Text { text, .. } | TreeKind::Code { text, .. } = &item.kind {
            if !text.is_empty() {
                parts.push(text.clone());
            }
        }
        for c in self.children(id) {
            let text = self.subtree_child(c, depth);
            if !text.is_empty() {
                parts.push(text);
            }
        }
        parts.join(if self.is_inline_group(id) { "" } else { " " })
    }

    fn subtree_child(&mut self, id: usize, depth: usize) -> String {
        if self.tree.items[id].deleted || std::mem::replace(&mut self.seen[id], true) {
            return String::new();
        }
        self.subtree_text(id, depth + 1)
    }

    /// A table as the docling-JSON reader reads it: the grid docling's
    /// `TableData` holds, a rich cell as its Markdown on one line.
    fn table(
        &mut self,
        id: usize,
        table: &Table,
        rich_cells: &[(usize, usize, usize)],
        captions: &[usize],
    ) {
        let grid = docling_core::tree_table_grid(table);
        let rich = Self::rich_by_anchor(rich_cells, &grid.anchors);
        let mut rich_md: HashMap<(usize, usize), Option<String>> = HashMap::new();
        let mut rows = Vec::with_capacity(grid.rows.len());
        // An HTML rich cell's blocks, on its anchor position (#328): what
        // LaTeX, Typst and the chunker render a cell from.
        let mut blocks: Vec<Vec<Vec<Node>>> = Vec::new();
        let mut placed: HashSet<(usize, usize)> = HashSet::new();
        let mut structure = TableStructure::default();
        let mut declares_headers = false;
        for (r, cells) in grid.rows.iter().enumerate() {
            let mut row = Vec::with_capacity(cells.len());
            let mut row_blocks = vec![Vec::new(); cells.len()];
            for (c, cell) in cells.iter().enumerate() {
                let rich_cell = cell.anchor.and_then(|a| Some((a, *rich.get(&a)?)));
                let md = rich_cell.and_then(|(anchor, group)| {
                    rich_md
                        .entry(anchor)
                        .or_insert_with(|| self.rich_cell_markdown(group))
                        .clone()
                });
                // …and a slide or sheet backend's (a picture in a Numbers
                // cell): the reader has the cell's one line alone, whose
                // image placeholder LaTeX and Typst would print as text.
                if let Some((anchor, group)) = rich_cell.filter(|_| self.flavor != Flavor::Docling)
                {
                    if placed.insert(anchor) {
                        row_blocks[c] = self.rich_cell_blocks(group);
                    }
                }
                row.push(md.unwrap_or_else(|| cell.text.clone()));
            }
            rows.push(row);
            blocks.push(row_blocks);
            Self::push_structure(&mut structure, &mut declares_headers, r, cells);
        }
        let cell_blocks = blocks
            .iter()
            .flatten()
            .any(|b| !b.is_empty())
            .then_some(blocks);
        let caption = self.caption_of(captions);
        let footnotes = self.footnote_texts(id);
        // A table without cells is still kept for its caption or its notes.
        if rows.is_empty() && caption.is_none() && footnotes.is_empty() {
            return;
        }
        // A Word table states its header as the first row and nothing
        // else, which is what a table without a structure means: the DOCX
        // backend's flat walk left it out unless a cell spans.
        let spans = [&structure.col_continuation, &structure.row_continuation]
            .iter()
            .any(|flags| flags.iter().flatten().any(|&b| b));
        let structure = match self.flavor {
            Flavor::Office if !spans => None,
            _ => Self::stated(structure, declares_headers),
        };
        let cell_anchors = self.table_anchors(table, rich_cells);
        self.nodes.push(Node::Table(Table {
            exact_cell_boxes: None,
            cell_anchors,
            rows,
            location: None,
            structure,
            cell_blocks,
            cells: None,
            caption,
            caption_parent: self.caption_parent(id, captions),
            caption_location: None,
            footnotes,
            footnotes_as_runs: self.footnotes_are_runs(id),
            document_index: table.document_index,
        }));
    }

    /// One grid row's header and span flags.
    fn push_structure(
        structure: &mut TableStructure,
        declares_headers: &mut bool,
        r: usize,
        cells: &[docling_core::TreeGridCell],
    ) {
        *declares_headers |= cells.iter().any(|c| c.anchor.is_some());
        structure
            .col_header
            .push(cells.iter().map(|c| c.column_header).collect());
        structure
            .row_header
            .push(cells.iter().map(|c| c.row_header).collect());
        structure.col_continuation.push(
            cells
                .iter()
                .enumerate()
                .map(|(c, cell)| cell.anchor.is_some_and(|(_, col)| col < c))
                .collect(),
        );
        structure.row_continuation.push(
            cells
                .iter()
                .map(|cell| cell.anchor.is_some_and(|(row, _)| row < r))
                .collect(),
        );
    }

    /// The flags a table states are kept even when every one is `false`
    /// (#1042): `None` would promote row 0 to a header.
    fn stated(structure: TableStructure, declares_headers: bool) -> Option<TableStructure> {
        let has_structure = [
            &structure.col_header,
            &structure.row_header,
            &structure.col_continuation,
            &structure.row_continuation,
        ]
        .iter()
        .any(|flags| flags.iter().flatten().any(|&b| b));
        (has_structure || declares_headers).then_some(structure)
    }

    /// A Markdown rich cell's inline content; `None` when its group holds
    /// anything a Markdown cell cannot.
    fn markdown_cell(&self, group: usize) -> Option<Cell> {
        enum Seg<'a> {
            Runs(Vec<Run<'a>>),
            Picture(usize),
        }
        fn collect<'a>(
            w: &Lowering<'a, '_>,
            id: usize,
            depth: usize,
            segs: &mut Vec<Seg<'a>>,
        ) -> Option<()> {
            match &w.tree.items[id].kind {
                TreeKind::Text { .. } | TreeKind::Code { .. } => {
                    let run = w.run(id)?;
                    match segs.last_mut() {
                        Some(Seg::Runs(runs)) => runs.push(run),
                        _ => segs.push(Seg::Runs(vec![run])),
                    }
                }
                TreeKind::Picture { .. } => segs.push(Seg::Picture(id)),
                TreeKind::Group { label, .. } if label == "inline" && depth < MAX_DEPTH => {
                    for c in w.children(id) {
                        collect(w, c, depth + 1, segs)?;
                    }
                }
                _ => return None,
            }
            Some(())
        }
        let mut segs = Vec::new();
        for c in self.children(group) {
            collect(self, c, 0, &mut segs)?;
        }
        let mut cell = Cell {
            text: String::new(),
            rest: String::new(),
            pictures: Vec::new(),
            formula: false,
        };
        for seg in segs {
            match seg {
                Seg::Runs(runs) => {
                    cell.formula |= runs.iter().any(|r| r.formula);
                    let md = merged_runs(&runs);
                    cell.text.push_str(&md);
                    let md = md.trim();
                    if !md.is_empty() {
                        if !cell.rest.is_empty() {
                            cell.rest.push(' ');
                        }
                        cell.rest.push_str(md);
                    }
                }
                Seg::Picture(picture) => {
                    // docling's rich cell prints a picture with its title
                    // caption ahead of the placeholder (#760, docling#4777).
                    let TreeKind::Picture { captions, .. } = &self.tree.items[picture].kind else {
                        unreachable!("a picture item");
                    };
                    match self.caption_of(captions) {
                        Some(title) => cell.text.push_str(&format!("{title}  <!-- image -->")),
                        None => cell.text.push_str("<!-- image -->"),
                    }
                    cell.pictures.push(picture);
                }
            }
        }
        cell.text = cell.text.trim().to_string();
        Some(cell)
    }

    /// A Markdown document's table: the grid, a rich cell as its Markdown
    /// and — for LaTeX, Typst and DocLang, which render a cell's blocks —
    /// the blocks of a cell with a picture (#1346) or an inline formula
    /// (#1377).
    fn markdown_table(&mut self, table: &Table, rich_cells: &[(usize, usize, usize)]) {
        let grid = docling_core::tree_table_grid(table);
        // A rich cell by its anchor; the last entry for one is the one the
        // cell keeps.
        let rich: HashMap<(usize, usize), usize> = rich_cells
            .iter()
            .map(|&(row, col, group)| ((row, col), group))
            .collect();
        let mut rows = Vec::with_capacity(grid.rows.len());
        let mut blocks: Vec<Vec<Vec<Node>>> = Vec::with_capacity(grid.rows.len());
        let mut structure = TableStructure::default();
        let mut declares_headers = false;
        for (r, cells) in grid.rows.iter().enumerate() {
            let mut row = Vec::with_capacity(cells.len());
            let mut row_blocks = Vec::with_capacity(cells.len());
            for cell in cells {
                let Some(&group) = cell.anchor.and_then(|a| rich.get(&a)) else {
                    row_blocks.push(Vec::new());
                    row.push(cell.text.clone());
                    continue;
                };
                let Some(md) = self.markdown_cell(group) else {
                    self.unreadable = true;
                    return;
                };
                let mut children = Vec::new();
                if md.pictures.is_empty() {
                    if md.formula {
                        children.push(Node::Paragraph {
                            text: md.text.clone(),
                        });
                    }
                } else {
                    if !md.rest.is_empty() {
                        children.push(Node::Paragraph { text: md.rest });
                    }
                    children.extend(md.pictures.iter().map(|&p| self.picture(p)));
                }
                row_blocks.push(if children.is_empty() {
                    Vec::new()
                } else {
                    vec![docling_core::rich_cell_group(children)]
                });
                row.push(md.text);
            }
            rows.push(row);
            blocks.push(row_blocks);
            Self::push_structure(&mut structure, &mut declares_headers, r, cells);
        }
        if rows.is_empty() {
            return;
        }
        let cell_blocks = blocks
            .iter()
            .flatten()
            .any(|b| !b.is_empty())
            .then_some(blocks);
        let cell_anchors = self.table_anchors(table, rich_cells);
        self.nodes.push(Node::Table(Table {
            exact_cell_boxes: None,
            cell_anchors,
            rows,
            location: None,
            structure: Self::stated(structure, declares_headers),
            cell_blocks,
            cells: None,
            caption: None,
            caption_parent: CaptionParent::Body,
            caption_location: None,
            footnotes: Vec::new(),
            footnotes_as_runs: false,
            document_index: false,
        }));
    }
}
