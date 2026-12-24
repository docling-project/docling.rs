//! A Markdown document's flat nodes, lowered from its item tree (#1426).
//!
//! `md_tree.rs` builds docling's item tree for a Markdown document, and the
//! node-reading exports (Markdown, LaTeX, Typst, text, the chunkers) take
//! their nodes from that tree here — one walk of the source, not two that
//! have to agree.
//!
//! The walk is the docling-JSON reader's (`docling_json.rs`: what an item
//! becomes, how a list numbers its items, where a caption goes), read off
//! the tree itself rather than off the JSON the tree would be written as.
//! Going through that JSON is what [`super::lower`] does for any tree, and
//! what this did at first: on a 486 KB document the `serde_json::Value`
//! cost five times the whole conversion and three times its memory
//! (`docs/PERFORMANCE.md`). A Markdown tree is a small part of docling's
//! model — text runs, lists, code, formulas, pictures with captions, simple
//! tables — and [`nodes`] reads that part only: anything else in the tree
//! and it returns `None`, and the backend falls back to its flat walk.
//!
//! Two things differ from the reader by design, because docling's item model
//! is lossier than Markdown and a Markdown document converted to Markdown
//! should not come out rewritten:
//!
//! * the markers neighbouring runs share are written once ([`merged_runs`]:
//!   `A *b **c** d* e`, where docling-core's per-run serializer writes
//!   `A *b* ***c*** *d* e`);
//! * what the tree keeps beside the model reaches the nodes: a link's
//!   destination and a fence's language as written
//!   (`TreeItem::href_source`, `language_hint`), a code item's entities
//!   decoded as docling-core's Markdown serializer prints them, the blocks
//!   of a table cell that holds a formula or a picture.
//!
//! `markdown.rs`'s `the_tree_lowers_to_what_the_flat_walk_builds` holds the
//! result to the flat walk on a list of probes.

use docling_core::tree::{Formatting, ItemTree, TreeItem, TreeKind};
use docling_core::{CaptionParent, Node, Script, Table, TableStructure};

use super::markdown::{escape_text, unescape_entities};

/// Deepest item nesting walked — the docling-JSON reader's bound.
const MAX_DEPTH: usize = 256;

/// The nodes a Markdown document's own tree lowers to; `None` when the tree
/// is not one (`ItemTree::markdown_source`) or holds something this walk
/// does not read.
pub(super) fn nodes(tree: &ItemTree) -> Option<Vec<Node>> {
    if !tree.markdown_source
        || !tree.inline_whitespace
        || tree.body.iter().any(|&id| id >= tree.items.len())
        || !readable(tree)
    {
        return None;
    }
    let mut claimed = vec![false; tree.items.len()];
    for item in tree.items.iter().filter(|i| !i.deleted) {
        if let TreeKind::Picture { captions, .. } = &item.kind {
            for &c in captions {
                claimed[c] = true;
            }
        }
    }
    let mut walk = Lowering {
        tree,
        claimed,
        seen: vec![false; tree.items.len()],
        depth: 0,
        nodes: Vec::new(),
        unreadable: false,
    };
    for &id in &tree.body {
        if !tree.items[id].deleted {
            walk.walk(id, 0);
        }
    }
    (!walk.unreadable).then_some(walk.nodes)
}

/// Whether every live item is one `md_tree.rs` builds and this walk reads:
/// body-layer items without provenance, notes or comments, of the labels
/// Markdown has.
fn readable(tree: &ItemTree) -> bool {
    let live = |id: &usize| tree.items.get(*id).is_some_and(|i| !i.deleted);
    let is_text = |id: &usize| {
        tree.items
            .get(*id)
            .is_some_and(|i| !i.deleted && matches!(i.kind, TreeKind::Text { .. }))
    };
    tree.items.iter().filter(|i| !i.deleted).all(|item| {
        if item.layer.is_some()
            || item.prov.is_some()
            || !item.more_prov.is_empty()
            || !item.comments.is_empty()
            || item.source.is_some()
            || !item.footnotes.is_empty()
            || !item.children.iter().all(|c| *c < tree.items.len())
            || item.parent.is_some_and(|p| !live(&p))
        {
            return false;
        }
        match &item.kind {
            TreeKind::Text { label, .. } => match label.as_str() {
                "title" | "section_header" | "text" | "paragraph" | "caption" | "formula" => true,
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
                    && rich_cells.iter().all(|(_, _, group)| {
                        tree.items.get(*group).is_some_and(|g| {
                            !g.deleted && matches!(g.kind, TreeKind::Group { .. })
                        })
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
    /// The link's destination — as written where the tree kept that
    /// (`href_source`), docling's reading of it otherwise.
    href: Option<&'a str>,
}

impl<'a> Run<'a> {
    fn of(item: &'a TreeItem) -> Option<Self> {
        let (text, code, formula, formatting, hyperlink) = match &item.kind {
            TreeKind::Text {
                label,
                text,
                formatting,
                hyperlink,
                ..
            } => (text, false, label == "formula", formatting, hyperlink),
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
            href: hyperlink
                .as_deref()
                .map(|read| item.href_source.as_deref().unwrap_or(read)),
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

    /// The run alone, escaped, with docling-core's markers in its order —
    /// bold, italic, `<u>`, strikethrough, `<sub>`/`<sup>`, the link — and
    /// the edge whitespace outside them (`hoist_decoration_whitespace`).
    fn formatted(&self) -> String {
        docling_core::inline::hoist(self.text, |core| {
            let mut res = escape_text(core);
            if self.bold() {
                res = format!("**{res}**");
            }
            if self.italic() {
                res = format!("*{res}*");
            }
            res = docling_core::fallback::underline(
                res,
                self.formatting.is_some_and(|f| f.underline),
            );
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
        })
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
/// written once.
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
        // Code and formulas are written unescaped; a code span's entities
        // decoded, as docling-core's Markdown serializer prints a code item.
        let rendered = if run.code && !run.text.is_empty() {
            docling_core::code_span(&unescape_entities(run.text))
        } else if run.formula && !run.text.is_empty() {
            format!("${}$", run.text)
        } else {
            docling_core::inline::hoist(run.text, |core| run.fallbacks(escape_text(core)))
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
    Marker::Bullet(
        raw.chars()
            .any(|c| c.is_ascii_alphanumeric())
            .then(|| raw.to_string()),
    )
}

/// A table cell's inline content: its text runs and the pictures among
/// them, in order.
struct Cell {
    /// The cell's Markdown: the runs, a picture as its title and the image
    /// placeholder where it stands.
    text: String,
    /// The text without the pictures.
    rest: String,
    pictures: Vec<usize>,
    formula: bool,
}

struct Lowering<'a> {
    tree: &'a ItemTree,
    /// The captions a picture lists: rendered with it, not where they sit.
    claimed: Vec<bool>,
    /// Every item is walked once (a tree gives each one parent; this holds
    /// the walk to that whatever the links say).
    seen: Vec<bool>,
    depth: usize,
    nodes: Vec<Node>,
    /// Something [`readable`] could not rule out up front turned up.
    unreadable: bool,
}

impl<'a> Lowering<'a> {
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

    fn is_inline_group(&self, id: usize) -> bool {
        matches!(&self.tree.items[id].kind, TreeKind::Group { label, .. } if label == "inline")
    }

    fn walk(&mut self, id: usize, level: u8) {
        if self.depth >= MAX_DEPTH || std::mem::replace(&mut self.seen[id], true) {
            return;
        }
        self.depth += 1;
        self.walk_inner(id, level);
        self.depth -= 1;
    }

    fn walk_inner(&mut self, id: usize, level: u8) {
        match &self.tree.items[id].kind {
            TreeKind::Text { .. } | TreeKind::Code { .. } => {
                // A heading without text of its own over an inline group —
                // docling-core's shape for a heading whose runs carry links
                // or formatting — is a heading of those runs.
                if let Some(runs) = self.heading_runs(id) {
                    if let Some(first) = self.children(id).next() {
                        self.seen[first] = true;
                    }
                    self.nodes.push(Node::Heading {
                        level: self.heading_level(id),
                        text: runs,
                    });
                } else {
                    self.text_node(id);
                }
                // docling nests a list item's sub-list (and a heading's
                // picture) under the item: its children are body content.
                for c in self.children(id) {
                    self.walk(c, level);
                }
            }
            TreeKind::Group { label, .. } => match label.as_str() {
                "list" => self.list_group(id, level),
                "inline" => {
                    // An inline group is one line of runs that carry their
                    // own whitespace.
                    let line = self.inline_text(id);
                    let line = line.trim();
                    if !line.is_empty() {
                        self.nodes.push(Node::Paragraph {
                            text: line.to_string(),
                        });
                    }
                    // A picture among the runs (`Before ![x](y.png) after`)
                    // follows the line it sits in.
                    for c in self.children(id) {
                        if matches!(self.tree.items[c].kind, TreeKind::Picture { .. }) {
                            self.walk(c, level);
                        }
                    }
                }
                _ => {
                    for c in self.children(id) {
                        self.walk(c, level);
                    }
                }
            },
            TreeKind::Table {
                table, rich_cells, ..
            } => self.table(table, rich_cells),
            TreeKind::Picture { .. } => {
                let picture = self.picture(id);
                self.nodes.push(picture);
            }
            _ => self.unreadable = true,
        }
    }

    fn heading_level(&self, id: usize) -> u8 {
        match &self.tree.items[id].kind {
            TreeKind::Text { label, .. } if label == "title" => 1,
            TreeKind::Text { level, .. } => level.unwrap_or(1) + 1,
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
            .inline_text(first)
            .replace("  \n", "\n")
            .replace('\n', " ")
            .trim()
            .to_string();
        (!runs.is_empty()).then_some(runs)
    }

    /// An inline group's runs in order, nested inline groups flattened.
    fn inline_runs(&self, group: usize, depth: usize, out: &mut Vec<Run<'a>>) {
        for c in self.children(group) {
            let item = &self.tree.items[c];
            match &item.kind {
                TreeKind::Group { label, .. } => {
                    if label == "inline" && depth < MAX_DEPTH {
                        self.inline_runs(c, depth + 1, out);
                    }
                }
                _ => out.extend(Run::of(item)),
            }
        }
    }

    /// An item's inline Markdown: an inline group's runs, a text item's own.
    fn inline_text(&self, id: usize) -> String {
        let item = &self.tree.items[id];
        match &item.kind {
            TreeKind::Group { label, .. } => {
                if label != "inline" {
                    return String::new();
                }
                let mut runs = Vec::new();
                self.inline_runs(id, 0, &mut runs);
                merged_runs(&runs)
            }
            _ => Run::of(item).map_or_else(String::new, |run| merged_runs(&[run])),
        }
    }

    fn text_node(&mut self, id: usize) {
        let item = &self.tree.items[id];
        let Some(run) = Run::of(item) else {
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
                    location: None,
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
                        text: escape_text(run.text),
                        href: Some(url.to_string()),
                        level: Some(level),
                    }),
                    _ => self.nodes.push(Node::Heading {
                        level,
                        text: run.formatted(),
                    }),
                }
            }
            // A code span standing alone *with* formatting or a link
            // (``**`x`**``) stays the line it was written as; only a bare
            // one is a code block.
            "code" if run.marked() || run.href.is_some() => self.nodes.push(Node::Paragraph {
                text: merged_runs(&[run]),
            }),
            // Code prints unescaped, its entities decoded (the item, and so
            // the JSON, keeps them), under the language the fence named.
            "code" => self.nodes.push(Node::Code {
                language: item.language_hint.clone().filter(|l| !l.is_empty()),
                text: unescape_entities(run.text),
                orig: None,
                pretty: None,
            }),
            "formula" => self.nodes.push(Node::Formula {
                latex: run.text.to_string(),
                orig: self.orig(id).to_string(),
                location: None,
            }),
            // A caption its picture claims renders with the picture.
            "caption" => {
                if !self.claimed[id] {
                    self.nodes.push(Node::Caption {
                        text: run.formatted(),
                        href: None,
                    });
                }
            }
            // A linked paragraph keeps its link as the item's `hyperlink`
            // (#1014), not baked into its text.
            _ => match run.href {
                Some(url) if !run.marked() => self.nodes.push(Node::LabeledText {
                    label: label.to_string(),
                    text: escape_text(run.text),
                    href: Some(url.to_string()),
                    level: None,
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
        let children: Vec<usize> = self.children(group).collect();
        let list_meta = |id: usize| match &self.tree.items[id].kind {
            TreeKind::Text { label, list, .. } if label == "list_item" => Some(list.as_ref()),
            _ => None,
        };
        // docling-core's `first_item_is_enumerated`: computed markers are
        // numbers only when the group's first child is an enumerated item.
        let enumerated_group = children
            .first()
            .and_then(|&c| list_meta(c))
            .is_some_and(|list| list.is_some_and(|l| l.enumerated));
        let mut first = true;
        for (pos, &c) in children.iter().enumerate() {
            if matches!(self.tree.items[c].kind, TreeKind::Group { .. }) {
                // A bare nested list still occupies a position in this one.
                self.walk(c, level + 1);
                continue;
            }
            let Some(list) = list_meta(c) else {
                // Not a list line: an ordinary item that sits in the group;
                // a list item after it opens a new list.
                self.walk(c, level);
                first = true;
                continue;
            };
            let position = pos as u64 + 1;
            let sub: Vec<usize> = self.children(c).collect();
            // The inline groups opening the item's children continue its
            // own line.
            let lead = sub.iter().take_while(|&&s| self.is_inline_group(s)).count();
            let mut body = Run::of(&self.tree.items[c]).map_or_else(String::new, |r| r.formatted());
            for &s in &sub[..lead] {
                if std::mem::replace(&mut self.seen[s], true) {
                    continue;
                }
                let more = self.inline_text(s);
                let more = more.trim();
                if !more.is_empty() {
                    if !body.is_empty() {
                        body.push(' ');
                    }
                    body.push_str(more);
                }
            }
            let (ordered, number, text) = match marker_of(list.map_or("", |l| l.marker.as_str())) {
                Marker::Verbatim(Some(n)) => (true, n, body),
                Marker::Verbatim(None) => (false, position, body),
                Marker::Bullet(kept) => {
                    let text = match kept {
                        Some(m) if !body.is_empty() => format!("{m} {body}"),
                        Some(m) => m,
                        None => body,
                    };
                    (false, position, text)
                }
                Marker::FromGroup => (enumerated_group, position, body),
            };
            self.nodes.push(Node::ListItem {
                ordered,
                number,
                first_in_list: first,
                text,
                level,
                marker: None,
                location: None,
                split: None,
                dclx: None,
                href: None,
                layer: None,
            });
            first = false;
            for &s in &sub[lead..] {
                self.walk(s, level + 1);
            }
        }
    }

    /// A picture's captions, joined as docling-core joins them.
    fn caption_of(&self, captions: &[usize]) -> Option<String> {
        let joined = captions
            .iter()
            .map(|&c| self.inline_text(c))
            .collect::<Vec<_>>()
            .join(" ");
        (!joined.trim().is_empty()).then_some(joined)
    }

    fn picture(&self, id: usize) -> Node {
        let item = &self.tree.items[id];
        let TreeKind::Picture {
            captions, image, ..
        } = &item.kind
        else {
            unreachable!("a picture item");
        };
        // Where the caption hangs: on the picture, beside it in its
        // container (ahead of or behind it), or on the body.
        let caption_parent = match captions.first() {
            None => CaptionParent::Body,
            Some(&cap) => {
                let cap_parent = self.tree.items[cap].parent;
                if cap_parent == Some(id) {
                    CaptionParent::Item
                } else if cap_parent.is_some() && cap_parent == item.parent {
                    let pos =
                        |of: usize| cap_parent.and_then(|p| self.children(p).position(|c| c == of));
                    match (pos(cap), pos(id)) {
                        (Some(c), Some(i)) if c > i => CaptionParent::ContainerAfter,
                        _ => CaptionParent::Container,
                    }
                } else {
                    CaptionParent::Body
                }
            }
        };
        Node::Picture {
            caption: self.caption_of(captions),
            caption_parent,
            caption_location: None,
            caption_href: None,
            image: image.clone(),
            classification: None,
            description: None,
        }
    }

    /// A rich cell's inline content; `None` when its group holds anything
    /// a Markdown cell cannot.
    fn cell(&self, group: usize) -> Option<Cell> {
        enum Seg<'a> {
            Runs(Vec<Run<'a>>),
            Picture(usize),
        }
        fn collect<'a>(
            w: &Lowering<'a>,
            id: usize,
            depth: usize,
            segs: &mut Vec<Seg<'a>>,
        ) -> Option<()> {
            let item = &w.tree.items[id];
            match &item.kind {
                TreeKind::Text { .. } | TreeKind::Code { .. } => {
                    let run = Run::of(item)?;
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

    /// A table: the grid docling's `TableData` holds for it, a rich cell as
    /// its Markdown and — for LaTeX, Typst and DocLang, which render a
    /// cell's blocks — the blocks of a cell with a picture (#1346) or an
    /// inline formula (#1377).
    fn table(&mut self, table: &Table, rich_cells: &[(usize, usize, usize)]) {
        let Some(grid) = docling_core::tree_table_grid(table) else {
            self.unreadable = true;
            return;
        };
        // A rich cell by its anchor; the last entry for one is the one the
        // cell keeps.
        let rich: std::collections::HashMap<(usize, usize), usize> = rich_cells
            .iter()
            .map(|&(row, col, group)| ((row, col), group))
            .collect();
        let mut rows = Vec::with_capacity(grid.len());
        let mut blocks: Vec<Vec<Vec<Node>>> = Vec::with_capacity(grid.len());
        let mut structure = TableStructure::default();
        let mut declares_headers = false;
        for (r, cells) in grid.iter().enumerate() {
            let mut row = Vec::with_capacity(cells.len());
            let mut row_blocks = Vec::with_capacity(cells.len());
            for cell in cells {
                let Some(&group) = rich.get(&(cell.start_row, cell.start_col)) else {
                    row_blocks.push(Vec::new());
                    row.push(cell.text.clone());
                    continue;
                };
                let Some(md) = self.cell(group) else {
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
            declares_headers |= !cells.is_empty();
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
                    .map(|(c, cell)| cell.start_col < c)
                    .collect(),
            );
            structure
                .row_continuation
                .push(cells.iter().map(|cell| cell.start_row < r).collect());
        }
        if rows.is_empty() {
            return;
        }
        let has_structure = [
            &structure.col_header,
            &structure.row_header,
            &structure.col_continuation,
            &structure.row_continuation,
        ]
        .iter()
        .any(|flags| flags.iter().flatten().any(|&b| b));
        let cell_blocks = blocks
            .iter()
            .flatten()
            .any(|b| !b.is_empty())
            .then_some(blocks);
        self.nodes.push(Node::Table(Table {
            rows,
            location: None,
            structure: (has_structure || declares_headers).then_some(structure),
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
