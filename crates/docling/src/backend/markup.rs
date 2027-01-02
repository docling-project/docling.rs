//! What the lightweight-markup readers share — reStructuredText (`rst.rs`),
//! Org (`org.rs`) and DocBook (`docbook.rs`): a small block model each of
//! them parses its source into, and the one walk that turns it into the item
//! tree.
//!
//! Three grammars, one set of decisions about what docling's model does with
//! a definition list, an admonition or a table cell holding a list: those
//! live here, so the three formats cannot drift apart in them.

use docling_core::tree::{Formatting, ItemTree, ListMeta, TableTally, TreeFlavor, TreeKind};
use docling_core::{ContentLayer, DoclingDocument, Script, Table, TableCell};

use super::images::{FsImageResolver, ImagePolicy, ImageResolver, NoFetch};
use crate::source::SourceDocument;

/// Deepest nesting a parser follows; what lies below is read as plain text.
/// Well under what the lowering and the exports walk (256), and far past any
/// document written by hand.
pub(super) const MAX_DEPTH: usize = 48;

/// Grid positions one table may cover. A span is a number in the source, so
/// without a bound a one-line table could ask for a grid of any size.
const MAX_GRID: usize = 1_000_000;

/// What a run of inline content is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum RunKind {
    #[default]
    Text,
    Code,
    /// A formula; the text is its LaTeX.
    Math,
    /// A picture inside a line: the text is its address, `alt` its
    /// alternative text. It becomes an item after the paragraph — docling's
    /// inline groups hold text.
    Image,
}

/// A run of inline content in one style. `\n` in the text is a line break the
/// source asks for; a source line's own end is a space by now.
#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct Run {
    pub text: String,
    pub kind: RunKind,
    pub fmt: Formatting,
    pub href: Option<String>,
    pub alt: String,
}

impl Run {
    pub fn text(text: impl Into<String>) -> Self {
        Run {
            text: text.into(),
            ..Run::default()
        }
    }

    pub fn code(text: impl Into<String>) -> Self {
        Run {
            kind: RunKind::Code,
            ..Run::text(text)
        }
    }

    pub fn math(text: impl Into<String>) -> Self {
        Run {
            kind: RunKind::Math,
            ..Run::text(text)
        }
    }

    pub fn bold(text: impl Into<String>) -> Self {
        Run {
            fmt: BOLD,
            ..Run::text(text)
        }
    }

    pub fn image(src: impl Into<String>, alt: impl Into<String>) -> Self {
        Run {
            kind: RunKind::Image,
            alt: alt.into(),
            ..Run::text(src)
        }
    }

    fn same_style(&self, other: &Run) -> bool {
        // Two footnote marks side by side are two marks.
        let mark = |r: &Run| {
            r.href
                .as_deref()
                .is_some_and(|h| h.starts_with("#footnote-"))
        };
        self.kind == other.kind
            && self.fmt == other.fmt
            && self.href == other.href
            && !(mark(self) && mark(other))
    }
}

pub(super) const BOLD: Formatting = Formatting {
    bold: true,
    italic: false,
    underline: false,
    strikethrough: false,
    script: Script::Baseline,
};

pub(super) const ITALIC: Formatting = Formatting {
    bold: false,
    italic: true,
    underline: false,
    strikethrough: false,
    script: Script::Baseline,
};

/// The runs' text, styles dropped.
pub(super) fn plain(runs: &[Run]) -> String {
    runs.iter()
        .map(|r| match r.kind {
            RunKind::Image => r.alt.as_str(),
            _ => r.text.as_str(),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Block {
    /// `level` 0 is the document's title, 1 the first section level under it.
    Heading {
        level: u8,
        runs: Vec<Run>,
    },
    Para(Vec<Run>),
    Code {
        text: String,
        language: Option<String>,
        caption: Vec<Run>,
    },
    /// A display formula's LaTeX.
    Math(String),
    List {
        ordered: bool,
        items: Vec<Item>,
    },
    /// Terms with their definitions.
    Definitions(Vec<Definition>),
    Table {
        cells: Vec<Cell>,
        caption: Vec<Run>,
    },
    Picture {
        src: String,
        alt: String,
        caption: Vec<Run>,
    },
    /// A footnote's text, with the label its references show.
    Footnote {
        label: String,
        blocks: Vec<Block>,
    },
    /// The identifiers links name the next block by.
    Anchor(String),
    /// A comment of the source: kept on the notes layer, which no export
    /// writes unless asked (what docling does with AsciiDoc's).
    Comment(String),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct Item {
    /// The marker as it is to be printed (`3.`, `a)`), where the item's place
    /// in the list does not say it.
    pub marker: Option<String>,
    pub checked: Option<bool>,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct Definition {
    pub term: Vec<Run>,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct Cell {
    pub row: usize,
    pub col: usize,
    pub row_span: usize,
    pub col_span: usize,
    pub header: bool,
    pub row_header: bool,
    pub blocks: Vec<Block>,
}

/// A bold lead-in paragraph: an admonition's name, a rubric, a sidebar title.
pub(super) fn lead_in(text: &str) -> Block {
    Block::Para(vec![Run::bold(text)])
}

/// Visit every run of `blocks`, in document order.
pub(super) fn visit_runs(blocks: &mut [Block], f: &mut dyn FnMut(&mut Run)) {
    for block in blocks {
        match block {
            Block::Heading { runs, .. } | Block::Para(runs) => runs.iter_mut().for_each(&mut *f),
            Block::Code { caption, .. } | Block::Picture { caption, .. } => {
                caption.iter_mut().for_each(&mut *f);
            }
            Block::List { items, .. } => {
                for item in items {
                    visit_runs(&mut item.blocks, f);
                }
            }
            Block::Definitions(defs) => {
                for def in defs {
                    def.term.iter_mut().for_each(&mut *f);
                    visit_runs(&mut def.blocks, f);
                }
            }
            Block::Table { cells, caption } => {
                caption.iter_mut().for_each(&mut *f);
                for cell in cells {
                    visit_runs(&mut cell.blocks, f);
                }
            }
            Block::Footnote { blocks, .. } => visit_runs(blocks, f),
            Block::Math(_) | Block::Anchor(_) | Block::Comment(_) => {}
        }
    }
}

/// An identifier made of a name — docutils' `make_id`, close enough for both
/// ends of a link to agree: lower case, every run of anything but letters and
/// digits one `-`.
pub(super) fn make_id(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let end = out.trim_end_matches('-').len();
    out.truncate(end);
    out
}

/// Whitespace collapsed across the runs (a `\n` is a line break and stays),
/// the whole trimmed, neighbours of one style joined, empty runs dropped.
pub(super) fn normalize(runs: &[Run]) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::new();
    let mut space = true;
    for run in runs {
        let mut text = String::new();
        if run.kind == RunKind::Text {
            for c in run.text.chars() {
                // A no-break space is the author's; only breaking ones fold.
                match c {
                    '\n' => {
                        let end = text.trim_end_matches(' ').len();
                        text.truncate(end);
                        text.push('\n');
                        space = true;
                    }
                    ' ' | '\t' | '\r' | '\u{c}' => {
                        if !space {
                            text.push(' ');
                        }
                        space = true;
                    }
                    _ => {
                        text.push(c);
                        space = false;
                    }
                }
            }
        } else {
            text = run.text.trim().to_string();
            space = false;
        }
        if text.is_empty() {
            continue;
        }
        match out.last_mut() {
            // Two formulas or pictures side by side stay two.
            Some(last)
                if last.same_style(run) && matches!(run.kind, RunKind::Text | RunKind::Code) =>
            {
                last.text.push_str(&text);
            }
            // A blank between two styled runs belongs to neither.
            _ => out.push(Run {
                text,
                ..run.clone()
            }),
        }
    }
    while let Some(last) = out.last_mut().filter(|r| r.kind == RunKind::Text) {
        let end = last.text.trim_end_matches([' ', '\n']).len();
        last.text.truncate(end);
        if !last.text.is_empty() {
            break;
        }
        out.pop();
    }
    out
}

/// Visit every block of `blocks`, outer ones first.
pub(super) fn visit_blocks(blocks: &mut [Block], f: &mut dyn FnMut(&mut Block)) {
    for block in blocks {
        f(block);
        match block {
            Block::List { items, .. } => {
                for item in items {
                    visit_blocks(&mut item.blocks, f);
                }
            }
            Block::Definitions(defs) => {
                for def in defs {
                    visit_blocks(&mut def.blocks, f);
                }
            }
            Block::Table { cells, .. } => {
                for cell in cells {
                    visit_blocks(&mut cell.blocks, f);
                }
            }
            Block::Footnote { blocks, .. } => visit_blocks(blocks, f),
            _ => {}
        }
    }
}

/// The identifier a footnote's references link to.
pub(super) fn footnote_id(label: &str) -> String {
    let id = make_id(label);
    if id.is_empty() {
        // A symbol (`*`, `†`): its code points.
        let codes: Vec<String> = label.chars().map(|c| format!("{:x}", c as u32)).collect();
        return format!("footnote-{}", codes.join("-"));
    }
    format!("footnote-{id}")
}

/// `text` with its tabs expanded to the next multiple of eight columns and
/// its line ends dropped: indentation is grammar in reStructuredText and Org.
pub(super) fn lines_of(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| {
            let line = line.trim_end();
            if !line.contains('\t') {
                return line.to_string();
            }
            let mut out = String::with_capacity(line.len() + 8);
            let mut col = 0;
            for c in line.chars() {
                if c == '\t' {
                    let n = 8 - col % 8;
                    out.extend(std::iter::repeat_n(' ', n));
                    col += n;
                } else {
                    out.push(c);
                    col += 1;
                }
            }
            out
        })
        .collect()
}

/// The spaces `line` opens with.
pub(super) fn indent_of(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

/// `line` without its first `n` bytes of indentation (all of it, when it has
/// less).
pub(super) fn dedent(line: &str, n: usize) -> &str {
    line.get(indent_of(line).min(n)..).unwrap_or_default()
}

/// A document's blocks as the item tree and the nodes lowered from it.
pub(super) fn document(
    source: &SourceDocument,
    images: ImagePolicy,
    blocks: Vec<Block>,
) -> DoclingDocument {
    let resolver = FsImageResolver::for_source(source, images);
    let images: &dyn ImageResolver = match &resolver {
        Some(r) => r,
        None => &NoFetch,
    };
    let mut doc = DoclingDocument::new(&source.name);
    doc.tree = Some(build(blocks, images));
    // The nodes every other export reads are the tree's (#1426), in the HTML
    // backend's flavor: a list item's blocks stay in the item.
    super::lower::lower_tree(&mut doc, TreeFlavor::Html);
    doc
}

fn build(blocks: Vec<Block>, images: &dyn ImageResolver) -> ItemTree {
    let mut b = Builder {
        tree: ItemTree {
            // The runs keep their own whitespace (schema 1.11.0, #997).
            inline_whitespace: true,
            item_paragraphs: true,
            ..ItemTree::default()
        },
        images,
        sections: Vec::new(),
        anchors: Vec::new(),
        tables: TableTally::default(),
    };
    for block in blocks {
        b.top(block);
    }
    b.tree
}

struct Builder<'r> {
    tree: ItemTree,
    images: &'r dyn ImageResolver,
    /// The open headings, outermost first: `(level, item)`.
    sections: Vec<(u8, usize)>,
    /// Identifiers waiting for the block they name.
    anchors: Vec<String>,
    tables: TableTally,
}

impl Builder<'_> {
    /// A block of the document's own flow: a heading opens a section, and
    /// what follows hangs off the innermost one, as the HTML and AsciiDoc
    /// trees have it.
    fn top(&mut self, block: Block) {
        if let Block::Heading { level, runs } = block {
            let text = plain(&normalize(&runs)).replace('\n', " ");
            if text.is_empty() {
                return;
            }
            while self.sections.last().is_some_and(|(l, _)| *l >= level) {
                self.sections.pop();
            }
            let parent = self.sections.last().map(|(_, id)| *id);
            let id = if level == 0 {
                self.tree.add_title(parent, text)
            } else {
                self.tree.add_heading(parent, level, text)
            };
            self.claim_anchors(id);
            self.sections.push((level, id));
            return;
        }
        let parent = self.sections.last().map(|(_, id)| *id);
        self.block(block, parent);
    }

    fn claim_anchors(&mut self, id: usize) {
        self.tree.items[id].anchors.append(&mut self.anchors);
    }

    fn block(&mut self, block: Block, parent: Option<usize>) {
        match block {
            // A heading inside a list item or a cell: no section to open.
            Block::Heading { runs, .. } => {
                let runs = runs
                    .into_iter()
                    .map(|r| Run {
                        fmt: Formatting {
                            bold: true,
                            ..r.fmt
                        },
                        ..r
                    })
                    .collect::<Vec<_>>();
                self.paragraph(&runs, parent, "text");
            }
            Block::Para(runs) => self.paragraph(&runs, parent, "text"),
            Block::Code {
                text,
                language,
                caption,
            } => {
                let language = language.and_then(|hint| {
                    super::code_language::detect_code_language(&text, Some(&hint))
                });
                let id = self.tree.add_code(parent, text, language.as_deref());
                self.claim_anchors(id);
                if let Some(c) = self.caption(&caption, id) {
                    if let TreeKind::Code { captions, .. } = &mut self.tree.items[id].kind {
                        captions.push(c);
                    }
                }
            }
            Block::Math(tex) => {
                // `$$ … $$` is an equation already.
                let bare = ["equation", "equation*", "displaymath"]
                    .iter()
                    .find_map(|env| {
                        tex.strip_prefix(&format!("\\begin{{{env}}}"))?
                            .strip_suffix(&format!("\\end{{{env}}}"))
                    });
                let tex = bare.map(|t| t.trim().to_string()).unwrap_or(tex);
                let id = self.tree.add_text(parent, "formula", tex);
                self.claim_anchors(id);
            }
            Block::List { ordered, items } => self.list(ordered, items, parent),
            Block::Definitions(defs) => self.definitions(defs, parent),
            Block::Table { cells, caption } => self.table(cells, &caption, parent),
            Block::Picture { src, alt, caption } => {
                let caption = if normalize(&caption).is_empty() {
                    vec![Run::text(alt)]
                } else {
                    caption
                };
                self.picture(&src, &caption, parent);
            }
            Block::Footnote { label, blocks } => self.footnote(&label, blocks, parent),
            Block::Anchor(id) => {
                if !id.is_empty() && !self.anchors.contains(&id) {
                    self.anchors.push(id);
                }
            }
            Block::Comment(text) => {
                let id = self.tree.add_text(parent, "text", text);
                self.tree.items[id].layer = Some(ContentLayer::Notes);
            }
        }
    }

    fn group(&mut self, parent: Option<usize>, label: &str, name: &str) -> usize {
        self.tree.add(
            parent,
            None,
            TreeKind::Group {
                label: label.into(),
                name: name.into(),
            },
        )
    }

    fn style(&mut self, id: usize, run: &Run) {
        let fmt = (run.fmt != Formatting::default()).then_some(run.fmt);
        match &mut self.tree.items[id].kind {
            TreeKind::Text {
                formatting,
                hyperlink,
                ..
            }
            | TreeKind::Code {
                formatting,
                hyperlink,
                ..
            } => {
                *formatting = fmt;
                hyperlink.clone_from(&run.href);
            }
            _ => {}
        }
    }

    /// The runs as items of a new `inline` group under `parent`.
    fn inline(&mut self, runs: &[Run], parent: Option<usize>) -> usize {
        let group = self.group(parent, "inline", "group");
        for run in runs {
            let id = match run.kind {
                RunKind::Code => self.tree.add_code(Some(group), run.text.as_str(), None),
                RunKind::Math => self
                    .tree
                    .add_text(Some(group), "formula", run.text.as_str()),
                _ => self.tree.add_text(Some(group), "text", run.text.as_str()),
            };
            self.style(id, run);
        }
        group
    }

    /// A paragraph: one text item, an inline group where its runs differ,
    /// and the pictures that stood in the line after it.
    fn paragraph(&mut self, runs: &[Run], parent: Option<usize>, label: &str) {
        let (pictures, text): (Vec<Run>, Vec<Run>) =
            runs.iter().cloned().partition(|r| r.kind == RunKind::Image);
        let text = normalize(&text);
        match text.as_slice() {
            [] => {}
            [run] if run.kind == RunKind::Text => {
                let id = self.tree.add_text(parent, label, run.text.as_str());
                self.style(id, run);
                self.claim_anchors(id);
            }
            _ => {
                let group = self.inline(&text, parent);
                self.claim_anchors(group);
            }
        }
        for p in pictures {
            self.picture(&p.text, &[Run::text(p.alt)], parent);
        }
    }

    fn caption(&mut self, runs: &[Run], parent: usize) -> Option<usize> {
        let runs = normalize(runs);
        let text = plain(&runs);
        if text.trim().is_empty() {
            return None;
        }
        // One item holds a caption, so its runs' styles go; a link stays
        // when it is the whole caption's.
        let href = match runs.as_slice() {
            [one] => one.href.clone(),
            _ => None,
        };
        let id = self.tree.add_text(Some(parent), "caption", text);
        if let TreeKind::Text { hyperlink, .. } = &mut self.tree.items[id].kind {
            *hyperlink = href;
        }
        Some(id)
    }

    fn picture(&mut self, src: &str, caption: &[Run], parent: Option<usize>) {
        let image = self.images.resolve(src);
        let missing = image.is_none() && !src.is_empty();
        let id = self.tree.add(
            parent,
            None,
            TreeKind::Picture {
                captions: Vec::new(),
                image: image.map(Box::new),
                classification: None,
                extra_classes: Vec::new(),
                description: None,
                confidence: None,
                chart: None,
                dpi: None,
            },
        );
        if missing {
            self.tree.items[id].image_source = Some(src.to_string());
        }
        self.claim_anchors(id);
        if let Some(c) = self.caption(caption, id) {
            if let TreeKind::Picture { captions, .. } = &mut self.tree.items[id].kind {
                captions.push(c);
            }
        }
    }

    /// A list item's own line, then its other blocks under it.
    fn item(&mut self, list: usize, meta: ListMeta, blocks: Vec<Block>) {
        let id = self.tree.add_list_item(list, "", None);
        if let TreeKind::Text { list: l, .. } = &mut self.tree.items[id].kind {
            *l = Some(meta);
        }
        self.claim_anchors(id);
        let mut blocks = blocks.into_iter().peekable();
        while let Some(Block::Anchor(a)) = blocks.peek() {
            self.tree.items[id].anchors.push(a.clone());
            blocks.next();
        }
        if let Some(Block::Para(runs)) = blocks.peek() {
            if runs.iter().all(|r| r.kind != RunKind::Image) {
                let runs = normalize(runs);
                blocks.next();
                match runs.as_slice() {
                    [run] if run.kind == RunKind::Text => {
                        if let TreeKind::Text { text, .. } = &mut self.tree.items[id].kind {
                            text.clone_from(&run.text);
                        }
                        self.style(id, run);
                    }
                    [] => {}
                    runs => {
                        self.inline(runs, Some(id));
                    }
                }
            }
        }
        for block in blocks {
            self.block(block, Some(id));
        }
    }

    fn list(&mut self, ordered: bool, items: Vec<Item>, parent: Option<usize>) {
        if items.is_empty() {
            return;
        }
        let name = if ordered { "ordered list" } else { "list" };
        let list = self.group(parent, "list", name);
        for item in items {
            if let Some(checked) = item.checked {
                self.checkbox(list, checked, item.blocks);
                continue;
            }
            let meta = ListMeta {
                enumerated: ordered,
                marker: item.marker.unwrap_or_default(),
            };
            self.item(list, meta, item.blocks);
        }
    }

    /// A `[ ]` / `[X]` item, docling's checkbox item in the list — one text,
    /// so its styles go — with what it holds besides its line under it.
    fn checkbox(&mut self, list: usize, checked: bool, blocks: Vec<Block>) {
        let label = if checked {
            "checkbox_selected"
        } else {
            "checkbox_unselected"
        };
        let mut blocks = blocks.into_iter().peekable();
        let text = match blocks.peek() {
            Some(Block::Para(runs)) => {
                let text = plain(&normalize(runs));
                blocks.next();
                text
            }
            _ => String::new(),
        };
        let id = self.tree.add_text(Some(list), label, text);
        self.claim_anchors(id);
        for block in blocks {
            self.block(block, Some(id));
        }
    }

    /// Terms in bold, each definition a nested list's item under its term —
    /// what the HTML backend makes of a `<dl>`.
    fn definitions(&mut self, defs: Vec<Definition>, parent: Option<usize>) {
        if defs.is_empty() {
            return;
        }
        let list = self.group(parent, "list", "description list");
        for def in defs {
            let term = def
                .term
                .into_iter()
                .map(|r| match r.kind {
                    // The comma between two terms is not one.
                    RunKind::Text if r.text.contains(char::is_alphanumeric) => Run {
                        fmt: Formatting {
                            bold: true,
                            ..r.fmt
                        },
                        ..r
                    },
                    _ => r,
                })
                .collect();
            let id = self.tree.items.len();
            self.item(list, ListMeta::default(), vec![Block::Para(term)]);
            if !def.blocks.is_empty() {
                let inner = self.group(Some(id), "list", "descriptions");
                self.item(inner, ListMeta::default(), def.blocks);
            }
        }
    }

    /// A footnote: its label in front of the first line, the rest after it.
    fn footnote(&mut self, label: &str, blocks: Vec<Block>, parent: Option<usize>) {
        self.anchors.push(footnote_id(label));
        let mut blocks = blocks.into_iter().peekable();
        let mut runs = vec![Run::text(format!("[{label}] "))];
        if let Some(Block::Para(first)) = blocks.peek() {
            runs.extend(first.iter().cloned());
            blocks.next();
        }
        self.paragraph(&runs, parent, "footnote");
        for block in blocks {
            self.block(block, parent);
        }
    }

    fn table(&mut self, cells: Vec<Cell>, caption: &[Run], parent: Option<usize>) {
        let extent = |f: fn(&Cell) -> usize| cells.iter().map(f).max().unwrap_or(0);
        let rows = extent(|c| c.row.saturating_add(c.row_span.max(1)));
        let cols = extent(|c| c.col.saturating_add(c.col_span.max(1)));
        if rows == 0 || cols == 0 || rows.saturating_mul(cols) > MAX_GRID {
            // No cells, or spans no table has: the cells' blocks in order.
            for cell in cells {
                for block in cell.blocks {
                    self.block(block, parent);
                }
            }
            return;
        }
        let id = self.tree.add_table(parent, Table::default());
        self.claim_anchors(id);
        let index = self.tables.count(&self.tree) - 1;
        let caption = self.caption(caption, id);
        let mut grid = vec![vec![String::new(); cols]; rows];
        let mut table_cells = Vec::with_capacity(cells.len());
        let mut rich = Vec::new();
        for cell in cells {
            let text = cell_text(&cell.blocks);
            let (rs, cs) = (cell.row_span.max(1), cell.col_span.max(1));
            for row in grid.iter_mut().skip(cell.row).take(rs) {
                for slot in row.iter_mut().skip(cell.col).take(cs) {
                    slot.clone_from(&text);
                }
            }
            if !is_plain(&cell.blocks) {
                let name = format!("rich_cell_group_{index}_{}_{}", cell.col, cell.row);
                let group = self.group(Some(id), "unspecified", &name);
                let first = self.tree.items.len();
                for block in cell.blocks {
                    self.block(block, Some(group));
                }
                if self.tree.items.len() > first {
                    rich.push((cell.row, cell.col, group));
                } else {
                    self.tree.delete(group);
                }
            }
            table_cells.push(TableCell {
                text,
                bbox: None,
                start_row: cell.row,
                start_col: cell.col,
                row_span: rs,
                col_span: cs,
                column_header: cell.header,
                row_header: cell.row_header,
                row_section: false,
            });
        }
        if let TreeKind::Table {
            table,
            rich_cells,
            captions,
            ..
        } = &mut self.tree.items[id].kind
        {
            table.rows = grid;
            table.cells = Some(table_cells);
            *rich_cells = rich;
            captions.extend(caption);
        }
    }
}

/// Whether a cell is its text and nothing more.
fn is_plain(blocks: &[Block]) -> bool {
    match blocks {
        [] => true,
        [Block::Para(runs)] => match normalize(runs).as_slice() {
            [] => true,
            [run] => {
                run.kind == RunKind::Text && run.fmt == Formatting::default() && run.href.is_none()
            }
            _ => false,
        },
        _ => false,
    }
}

/// A cell's text: its blocks' texts, one line each.
fn cell_text(blocks: &[Block]) -> String {
    fn collect(blocks: &[Block], out: &mut Vec<String>) {
        for block in blocks {
            match block {
                Block::Heading { runs, .. } | Block::Para(runs) => {
                    out.push(plain(&normalize(runs)));
                }
                Block::Code { text, .. } | Block::Math(text) => out.push(text.clone()),
                Block::List { items, .. } => items.iter().for_each(|i| collect(&i.blocks, out)),
                Block::Definitions(defs) => {
                    for def in defs {
                        out.push(plain(&normalize(&def.term)));
                        collect(&def.blocks, out);
                    }
                }
                Block::Table { cells, .. } => cells.iter().for_each(|c| collect(&c.blocks, out)),
                Block::Picture { caption, .. } => out.push(plain(&normalize(caption))),
                Block::Footnote { blocks, .. } => collect(blocks, out),
                Block::Anchor(_) | Block::Comment(_) => {}
            }
        }
    }
    let mut out = Vec::new();
    collect(blocks, &mut out);
    out.retain(|t| !t.is_empty());
    out.join("\n")
}

/// `n` as a list's letter: `a`, `b` … `z`, `aa`.
pub(super) fn letters(n: usize) -> String {
    let mut n = n;
    let mut out = Vec::new();
    while n > 0 {
        n -= 1;
        out.push(char::from(b'a' + (n % 26) as u8));
        n /= 26;
    }
    out.iter().rev().collect()
}

/// `n` as a roman numeral, in lower case.
pub(super) fn roman(n: usize) -> String {
    if n == 0 || n > 3999 {
        return n.to_string();
    }
    let mut n = n;
    let mut out = String::new();
    for (value, text) in [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ] {
        while n >= value {
            out.push_str(text);
            n -= value;
        }
    }
    out
}
