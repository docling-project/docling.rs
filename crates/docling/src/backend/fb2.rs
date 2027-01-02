//! FictionBook 2 (`.fb2`, #1693) — the XML e-book format of Russian-language
//! libraries (namespace `http://www.gribuser.ru/xml/fictionbook/2.0`).
//! docling has no FB2 reader, so this is a docling.rs extension; a `.fb2`,
//! or a bare `.xml` whose root is `<FictionBook>` ([`looks_like_fb2`], read
//! by the `xml` route's dialect sniff), comes here, where it used to be kept
//! as one `xml` code block with a warning.
//!
//! The book is read in source order:
//!
//! * `description/title-info`: `book-title` is the document's title, the
//!   `author`s one paragraph (`First Middle Last`, or the `nickname`, joined
//!   with `, `), the `annotation` its paragraphs; the rest of the metadata
//!   (genres, dates, `document-info`, `publish-info`) carries no text a
//!   reader wants and is skipped;
//! * the main `body` (the first one without `name="notes"` /
//!   `name="comments"`): its `title` is a level-1 heading unless it only
//!   repeats the authors and the book title, then each `section` — nested
//!   sections one heading level deeper, their `title`'s paragraphs joined
//!   with ` — ` into one heading; `subtitle` a heading one level below its
//!   section's (a scene break without letters, `* * *`, a paragraph);
//! * `p` is a paragraph whose `strong` / `emphasis` / `strikethrough` /
//!   `sub` / `sup` runs keep their formatting (an inline group in the item
//!   tree) and whose external `a l:href` links keep their target; a note
//!   reference (`<a type="note" l:href="#n1">`) keeps its text (`[1]`);
//!   `empty-line` is skipped;
//! * `poem`: its title a heading, each `stanza` one paragraph with a line
//!   per `v`, `text-author` and `date` paragraphs; `epigraph` and `cite`
//!   are their paragraphs, a `text-author` as `— name`;
//! * `table` (`tr` / `th` / `td`, `colspan` / `rowspan` honoured) is a table;
//! * `image l:href="#id"` is a picture whose bytes are the `binary` with
//!   that id (base64, its `content-type`) — part of the file, so it is read
//!   whatever `image_sources` says, as an office document's pictures are;
//!   the cover (`coverpage`) is the first picture, after the annotation;
//! * a notes body (`name="notes"` / `"comments"`) is a section at the end:
//!   its title (else `Notes`) a level-1 heading, each note `section` one
//!   `footnote` item, `title` and text joined (`1 Text of the note.`).
//!
//! The XML declaration's `encoding` is honoured (FB2 files are often
//! `windows-1251`) unless the conversion names one. The backend builds its
//! item tree alone; the nodes the Markdown-family exports read are lowered
//! from it (#1426).

use std::collections::HashMap;

use base64::Engine as _;
use docling_core::tree::{Formatting, ItemTree, ListMeta, TreeFlavor, TreeKind};
use docling_core::{DoclingDocument, PictureImage, Script, Table, TableCell};
use roxmltree::{Document, Node as XmlNode};

use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

/// The FictionBook 2 namespace (the reader matches elements by local name:
/// hand-made books carry other namespaces or none).
#[cfg(test)]
const FB2_NS: &str = "http://www.gribuser.ru/xml/fictionbook/2.0";

/// Whether the head of an XML file is a FictionBook's: its first element is
/// `<FictionBook>` (any prefix, any namespace — hand-made files vary).
pub(crate) fn looks_like_fb2(head: &str) -> bool {
    let Some(tag) = crate::backend::feed::first_element_tag(head) else {
        return false;
    };
    let name = tag
        .trim_start_matches('<')
        .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .next()
        .unwrap_or("");
    name.rsplit(':').next() == Some("FictionBook")
}

/// The text of an XML file: the conversion's encoding when it names one,
/// else the XML declaration's (`<?xml … encoding="windows-1251"?>`), else
/// the source's own detection. Shared with the OPML reader.
pub(crate) fn xml_text(source: &SourceDocument) -> Result<String, ConversionError> {
    if source.encoding.is_none() && encoding_rs::Encoding::for_bom(&source.bytes).is_none() {
        if let Some(enc) = declared_encoding(&source.bytes) {
            if enc != encoding_rs::UTF_8 {
                let (text, _, _) = enc.decode(&source.bytes);
                return Ok(text.into_owned());
            }
        }
    }
    Ok(source.text()?.into_owned())
}

/// The encoding an XML declaration names, when it is a known one.
fn declared_encoding(bytes: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    let head = bytes.get(..bytes.len().min(256))?;
    let head = String::from_utf8_lossy(head);
    let decl = head.trim_start().strip_prefix("<?xml")?;
    let decl = decl.get(..decl.find("?>")?)?;
    let at = decl.find("encoding")?;
    let rest = decl.get(at + "encoding".len()..)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let rest = rest.get(1..)?;
    let label = rest.get(..rest.find(quote)?)?;
    encoding_rs::Encoding::for_label(label.trim().as_bytes())
}

/// Parse an XML document leniently enough for files in the wild (a DTD).
pub(crate) fn parse_xml<'a>(text: &'a str, what: &str) -> Result<Document<'a>, ConversionError> {
    super::xml_depth::check(text, what)?;
    Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .map_err(|e| ConversionError::Parse(format!("{what}: not well-formed XML ({e})")))
}

/// The FictionBook reader (#1693): see the module docs.
#[derive(Debug, Default, Clone, Copy)]
pub struct Fb2Backend;

impl DeclarativeBackend for Fb2Backend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let text = xml_text(source)?;
        let dom = parse_xml(&text, "fb2")?;
        let root = dom.root_element();
        if root.tag_name().name() != "FictionBook" {
            // Not FictionBook after all: the generic XML reading.
            return crate::backend::text::convert_xml_text(source);
        }
        let mut b = Builder {
            tree: ItemTree::default(),
            binaries: binaries(root),
        };
        let info = child(root, "description").and_then(|d| child(d, "title-info"));
        let mut book_title = String::new();
        let mut authors = Vec::new();
        if let Some(info) = info {
            book_title = child(info, "book-title")
                .map(|t| squash(&all_text(t)))
                .unwrap_or_default();
            if !book_title.is_empty() {
                b.tree.add_title(None, book_title.clone());
            }
            authors = children(info, "author").filter_map(author_name).collect();
            if !authors.is_empty() {
                b.tree.add_paragraph(None, authors.join(", "));
            }
            if let Some(annotation) = child(info, "annotation") {
                b.blocks(annotation, 1);
            }
            if let Some(cover) = child(info, "coverpage") {
                for img in children(cover, "image") {
                    b.image(img);
                }
            }
        }
        let bodies: Vec<XmlNode> = children(root, "body").collect();
        let is_notes =
            |body: &XmlNode| matches!(body.attribute("name"), Some("notes") | Some("comments"));
        for body in bodies.iter().filter(|b| !is_notes(b)) {
            b.body(*body, &book_title, &authors);
        }
        for body in bodies.iter().filter(|b| is_notes(b)) {
            b.notes(*body);
        }
        let mut doc = DoclingDocument::new(&source.name);
        let mut tree = b.tree;
        tree.inline_whitespace = true;
        doc.tree = Some(tree);
        super::lower::lower_tree(&mut doc, TreeFlavor::Backend);
        Ok(doc)
    }
}

/// The `binary` elements: id → (content type, bytes). A binary that does
/// not decode is left out (its picture stays a placeholder).
fn binaries(root: XmlNode) -> HashMap<String, (String, Vec<u8>)> {
    let mut out = HashMap::new();
    for bin in children(root, "binary") {
        let Some(id) = bin.attribute("id") else {
            continue;
        };
        let data: String = bin
            .text()
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data.as_bytes()) {
            let mime = bin
                .attribute("content-type")
                .unwrap_or("application/octet-stream");
            out.insert(id.to_string(), (mime.to_string(), bytes));
        }
    }
    out
}

fn child<'a, 'i>(el: XmlNode<'a, 'i>, name: &str) -> Option<XmlNode<'a, 'i>> {
    el.children()
        .find(|n| n.is_element() && n.tag_name().name() == name)
}

fn children<'a, 'i: 'a>(
    el: XmlNode<'a, 'i>,
    name: &'a str,
) -> impl Iterator<Item = XmlNode<'a, 'i>> + 'a {
    el.children()
        .filter(move |n| n.is_element() && n.tag_name().name() == name)
}

/// Every text node under `el`, concatenated.
fn all_text(el: XmlNode) -> String {
    el.descendants()
        .filter(XmlNode::is_text)
        .filter_map(|n| n.text())
        .collect()
}

/// Whitespace runs collapsed to one space, the ends trimmed.
fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// An `author`'s name: `first-name middle-name last-name`, else its
/// `nickname`.
fn author_name(author: XmlNode) -> Option<String> {
    let part = |name: &str| child(author, name).map(|n| squash(&all_text(n)));
    let full: Vec<String> = ["first-name", "middle-name", "last-name"]
        .iter()
        .filter_map(|n| part(n))
        .filter(|s| !s.is_empty())
        .collect();
    if full.is_empty() {
        part("nickname").filter(|s| !s.is_empty())
    } else {
        Some(full.join(" "))
    }
}

/// A run's formatting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Fmt {
    bold: bool,
    italic: bool,
    strike: bool,
    script: Script,
}

impl Fmt {
    fn with(self, tag: &str) -> Self {
        match tag {
            "strong" => Fmt { bold: true, ..self },
            "emphasis" => Fmt {
                italic: true,
                ..self
            },
            "strikethrough" => Fmt {
                strike: true,
                ..self
            },
            "sup" => Fmt {
                script: Script::Super,
                ..self
            },
            "sub" => Fmt {
                script: Script::Sub,
                ..self
            },
            _ => self,
        }
    }

    fn formatting(self) -> Option<Formatting> {
        (self != Fmt::default()).then_some(Formatting {
            bold: self.bold,
            italic: self.italic,
            underline: false,
            strikethrough: self.strike,
            script: self.script,
        })
    }
}

/// A run of a paragraph: text, formatting, link target.
type Run = (String, Fmt, Option<String>);

/// An `a`'s target: its `l:href` / `xlink:href` / `href`, whatever the
/// prefix.
fn href<'a>(el: XmlNode<'a, '_>) -> Option<&'a str> {
    el.attributes()
        .find(|a| a.name() == "href")
        .map(|a| a.value())
}

/// `el`'s inline content as runs. An external link keeps its target; an
/// internal one (a note reference, `#id`) is its text.
fn collect(el: XmlNode, fmt: Fmt, link: Option<&str>, out: &mut Vec<Run>) {
    for n in el.children() {
        if n.is_text() {
            if let Some(t) = n.text() {
                out.push((t.to_string(), fmt, link.map(str::to_string)));
            }
        } else if n.is_element() {
            match n.tag_name().name() {
                "a" => {
                    let target = href(n).filter(|h| !h.starts_with('#'));
                    collect(n, fmt, target.or(link), out);
                }
                // A picture inside a paragraph has no text.
                "image" => {}
                tag => collect(n, fmt.with(tag), link, out),
            }
        }
    }
}

/// The runs, whitespace collapsed across run boundaries, the whole trimmed,
/// neighbouring runs of one style merged and empty ones dropped.
fn normalize(raw: Vec<Run>) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    let mut prev_space = true;
    for (text, fmt, link) in raw {
        let mut s = String::new();
        for c in text.chars() {
            if c.is_whitespace() {
                if !prev_space {
                    s.push(' ');
                }
                prev_space = true;
            } else {
                s.push(c);
                prev_space = false;
            }
        }
        if s.is_empty() {
            continue;
        }
        match runs.last_mut() {
            Some((t, f, l)) if (*f == fmt && *l == link) || (s == " " && link.is_none()) => {
                t.push_str(&s)
            }
            _ => runs.push((s, fmt, link)),
        }
    }
    if let Some((t, _, _)) = runs.last_mut() {
        let trimmed = t.trim_end().len();
        t.truncate(trimmed);
    }
    runs.retain(|(t, _, _)| !t.is_empty());
    runs
}

fn text_kind(label: &str, text: &str, fmt: Option<Formatting>, link: Option<String>) -> TreeKind {
    TreeKind::Text {
        label: label.into(),
        text: text.into(),
        orig: None,
        formatting: fmt,
        hyperlink: link,
        level: None,
        list: (label == "list_item").then(ListMeta::default),
    }
}

/// The text of a `title` (or any element of paragraphs): its `p`s' text
/// joined with ` — `, or its own text when it has no `p`.
fn title_text(el: XmlNode) -> String {
    let parts: Vec<String> = el
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "p")
        .map(|p| squash(&all_text(p)))
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        squash(&all_text(el))
    } else {
        parts.join(" — ")
    }
}

struct Builder {
    tree: ItemTree,
    binaries: HashMap<String, (String, Vec<u8>)>,
}

impl Builder {
    fn body(&mut self, body: XmlNode, book_title: &str, authors: &[String]) {
        for el in body.children().filter(XmlNode::is_element) {
            match el.tag_name().name() {
                "title" => {
                    let text = title_text(el);
                    // A body title that only repeats who wrote what: the
                    // title and the author paragraph already say it.
                    let parts: Vec<String> = children(el, "p")
                        .map(|p| squash(&all_text(p)))
                        .filter(|s| !s.is_empty())
                        .collect();
                    let repeats = !parts.is_empty()
                        && parts
                            .iter()
                            .all(|p| p == book_title || authors.iter().any(|a| a == p));
                    if !text.is_empty() && !repeats {
                        self.heading(&text, 1);
                    }
                }
                _ => self.block(el, 1),
            }
        }
    }

    /// The blocks of a section-like element whose heading is at level
    /// `depth`: a subtitle or a poem's title one level below it.
    fn blocks(&mut self, el: XmlNode, depth: u8) {
        for child in el.children().filter(XmlNode::is_element) {
            self.block(child, depth);
        }
    }

    fn block(&mut self, el: XmlNode, depth: u8) {
        match el.tag_name().name() {
            "section" => self.section(el, depth),
            "title" => {
                let text = title_text(el);
                if !text.is_empty() {
                    self.heading(&text, depth);
                }
            }
            "subtitle" => {
                let text = squash(&all_text(el));
                if text.chars().any(char::is_alphanumeric) {
                    self.heading(&text, depth.saturating_add(1));
                } else if !text.is_empty() {
                    // A scene break (`* * *`) is no heading.
                    self.tree.add_paragraph(None, text);
                }
            }
            "p" => self.paragraph(el, "text"),
            "empty-line" => {}
            "image" => self.image(el),
            "poem" => self.poem(el, depth),
            "epigraph" | "cite" | "annotation" => self.quote(el, depth),
            "text-author" => self.attribution(el),
            "table" => self.table(el),
            // Anything else (a misplaced inline element, an extension) is
            // read through: its blocks, or one paragraph of its text.
            _ => {
                if el.children().any(|c| {
                    c.is_element()
                        && matches!(c.tag_name().name(), "p" | "section" | "poem" | "table")
                }) {
                    self.blocks(el, depth);
                } else {
                    self.paragraph(el, "text");
                }
            }
        }
    }

    fn section(&mut self, el: XmlNode, depth: u8) {
        for child in el.children().filter(XmlNode::is_element) {
            match child.tag_name().name() {
                // A section's own title is its heading; nested sections go
                // one level deeper.
                "title" => {
                    let text = title_text(child);
                    if !text.is_empty() {
                        self.heading(&text, depth);
                    }
                }
                "section" => self.section(child, depth.saturating_add(1).min(6)),
                _ => self.block(child, depth),
            }
        }
    }

    fn heading(&mut self, text: &str, level: u8) {
        self.tree.add_heading(None, level.clamp(1, 6), text);
    }

    /// A paragraph: a text item, or an inline group of its runs.
    fn paragraph(&mut self, el: XmlNode, label: &str) {
        let mut raw = Vec::new();
        collect(el, Fmt::default(), None, &mut raw);
        self.runs(normalize(raw), label);
        // Pictures inside the paragraph follow its text.
        for img in el.descendants().filter(|n| n.tag_name().name() == "image") {
            self.image(img);
        }
    }

    fn runs(&mut self, runs: Vec<Run>, label: &str) {
        match runs.as_slice() {
            [] => {}
            [(text, fmt, link)] => {
                self.tree.add(
                    None,
                    None,
                    text_kind(label, text, fmt.formatting(), link.clone()),
                );
            }
            _ => {
                let g = self.tree.add(
                    None,
                    None,
                    TreeKind::Group {
                        label: "inline".into(),
                        name: "group".into(),
                    },
                );
                for (text, fmt, link) in runs {
                    self.tree.add(
                        Some(g),
                        None,
                        text_kind("text", &text, fmt.formatting(), link),
                    );
                }
            }
        }
    }

    /// A `text-author`: `— name`.
    fn attribution(&mut self, el: XmlNode) {
        let text = squash(&all_text(el));
        if !text.is_empty() {
            self.tree.add_paragraph(None, format!("— {text}"));
        }
    }

    /// An `epigraph` / `cite` / `annotation`: its blocks in order.
    fn quote(&mut self, el: XmlNode, depth: u8) {
        self.blocks(el, depth);
    }

    /// A `poem`: title, stanzas (one paragraph each, a line per `v`),
    /// author and date.
    fn poem(&mut self, el: XmlNode, depth: u8) {
        for child in el.children().filter(XmlNode::is_element) {
            match child.tag_name().name() {
                "title" => {
                    let text = title_text(child);
                    if !text.is_empty() {
                        self.heading(&text, depth.saturating_add(1));
                    }
                }
                "stanza" => {
                    let mut lines = Vec::new();
                    for v in child.children().filter(XmlNode::is_element) {
                        match v.tag_name().name() {
                            "title" | "subtitle" => {
                                let text = title_text(v);
                                if !text.is_empty() {
                                    self.heading(&text, depth.saturating_add(2));
                                }
                            }
                            "v" => {
                                let line = squash(&all_text(v));
                                if !line.is_empty() {
                                    lines.push(line);
                                }
                            }
                            _ => {}
                        }
                    }
                    if !lines.is_empty() {
                        self.tree.add_paragraph(None, lines.join("\n"));
                    }
                }
                "text-author" => self.attribution(child),
                "date" => {
                    let text = squash(&all_text(child));
                    if !text.is_empty() {
                        self.tree.add_paragraph(None, text);
                    }
                }
                _ => self.block(child, depth),
            }
        }
    }

    /// An `image l:href="#id"`: a picture of the binary with that id.
    fn image(&mut self, el: XmlNode) {
        let image = href(el)
            .and_then(|h| h.strip_prefix('#'))
            .and_then(|id| self.binaries.get(id))
            .and_then(|(mime, bytes)| picture(mime, bytes.clone()));
        let pic = self.tree.add(
            None,
            None,
            TreeKind::Picture {
                captions: Vec::new(),
                image: image.map(Box::new),
                extra_classes: Vec::new(),
                classification: None,
                description: el
                    .attributes()
                    .find(|a| a.name() == "alt")
                    .map(|a| squash(a.value()))
                    .filter(|a| !a.is_empty())
                    .map(docling_core::PictureDescription::alt_text),
                confidence: None,
                chart: None,
                dpi: None,
            },
        );
        // The `title` is the picture's caption, a child of the picture as
        // the HTML backend has it (docling#5037).
        if let Some(title) = el.attribute("title").map(squash).filter(|t| !t.is_empty()) {
            let cap = self.tree.add_text(Some(pic), "caption", title);
            if let TreeKind::Picture { captions, .. } = &mut self.tree.items[pic].kind {
                captions.push(cap);
            }
        }
    }

    fn table(&mut self, el: XmlNode) {
        let mut cells: Vec<TableCell> = Vec::new();
        let mut taken: std::collections::HashSet<(usize, usize)> = Default::default();
        let mut r = 0usize;
        for tr in children(el, "tr") {
            let mut c = 0usize;
            let mut any = false;
            for td in tr
                .children()
                .filter(|n| n.is_element() && matches!(n.tag_name().name(), "td" | "th"))
            {
                while taken.contains(&(r, c)) {
                    c += 1;
                }
                let span = |a: &str| {
                    td.attribute(a)
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .filter(|&n| n > 0)
                        .unwrap_or(1)
                        .min(1000)
                };
                let (rs, cs) = (span("rowspan"), span("colspan"));
                for dr in 0..rs {
                    for dc in 0..cs {
                        taken.insert((r + dr, c + dc));
                    }
                }
                cells.push(TableCell {
                    text: squash(&all_text(td)),
                    bbox: None,
                    start_row: r,
                    start_col: c,
                    row_span: rs,
                    col_span: cs,
                    column_header: td.tag_name().name() == "th",
                    row_header: false,
                    row_section: false,
                });
                c += cs;
                any = true;
            }
            if any {
                r += 1;
            }
        }
        if cells.is_empty() {
            return;
        }
        let num_rows = cells
            .iter()
            .map(|c| c.start_row + c.row_span)
            .max()
            .unwrap_or(0);
        let num_cols = cells
            .iter()
            .map(|c| c.start_col + c.col_span)
            .max()
            .unwrap_or(0);
        let mut rows = vec![vec![String::new(); num_cols]; num_rows];
        for cell in &cells {
            for row in rows.iter_mut().skip(cell.start_row).take(cell.row_span) {
                for slot in row.iter_mut().skip(cell.start_col).take(cell.col_span) {
                    slot.clone_from(&cell.text);
                }
            }
        }
        self.tree.add_table(
            None,
            Table {
                rows,
                cells: Some(cells),
                ..Table::default()
            },
        );
    }

    /// A notes body: a level-1 heading, then each note one `footnote` item.
    fn notes(&mut self, body: XmlNode) {
        let title = child(body, "title")
            .map(title_text)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "Notes".to_string());
        self.heading(&title, 1);
        for note in body
            .descendants()
            .filter(|n| n.tag_name().name() == "section")
        {
            // A note of nested sections is read at its leaves.
            if children(note, "section").next().is_some() {
                continue;
            }
            let mut raw: Vec<Run> = Vec::new();
            if let Some(t) = child(note, "title") {
                let label = title_text(t);
                if !label.is_empty() {
                    raw.push((format!("{label} "), Fmt::default(), None));
                }
            }
            for part in note.children().filter(XmlNode::is_element) {
                if part.tag_name().name() == "title" {
                    continue;
                }
                let before = raw.len();
                if part.tag_name().name() == "poem" {
                    raw.push((squash(&all_text(part)), Fmt::default(), None));
                } else {
                    collect(part, Fmt::default(), None, &mut raw);
                }
                if raw.len() > before {
                    raw.push((" ".into(), Fmt::default(), None));
                }
            }
            self.runs(normalize(raw), "footnote");
        }
    }
}

/// A picture of an embedded binary; `None` when its bytes do not decode.
fn picture(mime: &str, data: Vec<u8>) -> Option<PictureImage> {
    super::images::build_picture(mime.to_string(), data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    fn convert(xml: &str) -> DoclingDocument {
        let source =
            SourceDocument::from_bytes("book.fb2", InputFormat::Fb2, xml.as_bytes().to_vec());
        Fb2Backend.convert(&source).expect("converts")
    }

    const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    fn book(body: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <FictionBook xmlns=\"{FB2_NS}\" xmlns:l=\"http://www.w3.org/1999/xlink\">\
             <description><title-info><genre>prose</genre>\
             <author><first-name>Anna</first-name><last-name>Smith</last-name></author>\
             <author><nickname>bob</nickname></author>\
             <book-title>The Book</book-title>\
             <annotation><p>A short <emphasis>annotation</emphasis>.</p></annotation>\
             <lang>en</lang></title-info></description>\
             {body}\
             <binary id=\"pic.png\" content-type=\"image/png\">{PNG_1X1}</binary>\
             </FictionBook>"
        )
    }

    #[test]
    fn reads_metadata_sections_and_formatting() {
        let doc = convert(&book(
            "<body><title><p>Anna Smith</p><p>The Book</p></title>\
             <section><title><p>Chapter 1</p></title>\
             <p>Plain and <strong>bold</strong> text<a l:href=\"#n1\" type=\"note\">[1]</a>.</p>\
             <empty-line/>\
             <section><title><p>Part A</p></title><p>Deeper.</p></section>\
             </section></body>\
             <body name=\"notes\"><section id=\"n1\"><title><p>1</p></title>\
             <p>The note.</p></section></body>",
        ));
        let md = doc.export_to_markdown();
        assert_eq!(
            md,
            "# The Book\n\nAnna Smith, bob\n\nA short *annotation*.\n\n## Chapter 1\n\n\
             Plain and **bold** text[1].\n\n### Part A\n\nDeeper.\n\n## Notes\n\n1 The note.\n",
            "{md}"
        );
    }

    #[test]
    fn reads_poems_epigraphs_links_and_tables() {
        let doc = convert(&book(
            "<body><section><title><p>Verse</p></title>\
             <epigraph><p>To be.</p><text-author>W. S.</text-author></epigraph>\
             <poem><stanza><v>Line one</v><v>Line two</v></stanza></poem>\
             <p>See <a l:href=\"https://example.org/\">the site</a>.</p>\
             <table><tr><th>A</th><th>B</th></tr><tr><td colspan=\"2\">both</td></tr></table>\
             </section></body>",
        ));
        let md = doc.export_to_markdown();
        assert!(md.contains("— W. S."), "{md}");
        assert!(md.contains("Line one"), "{md}");
        assert!(md.contains("[the site](https://example.org/)"), "{md}");
        assert!(md.contains("| both"), "{md}");
    }

    #[test]
    fn embeds_binary_images() {
        let doc = convert(&book(
            "<body><section><p>Before</p><image l:href=\"#pic.png\"/></section></body>",
        ));
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        assert_eq!(json["pictures"][0]["image"]["mimetype"], "image/png");
        assert_eq!(json["pictures"][0]["image"]["size"]["width"], 1.0);
    }

    #[test]
    fn honours_the_declared_encoding() {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"windows-1251\"?>\
             <FictionBook xmlns=\"{FB2_NS}\"><description><title-info>\
             <book-title>Война и мир</book-title></title-info></description>\
             <body><section><p>Текст</p></section></body></FictionBook>"
        );
        let (bytes, _, _) = encoding_rs::WINDOWS_1251.encode(&xml);
        let source = SourceDocument::from_bytes("war.fb2", InputFormat::Fb2, bytes.into_owned());
        let md = Fb2Backend.convert(&source).unwrap().export_to_markdown();
        assert_eq!(md, "# Война и мир\n\nТекст\n");
    }

    #[test]
    fn sniffs_the_root() {
        assert!(looks_like_fb2(
            "<?xml version=\"1.0\"?>\n<FictionBook xmlns=\"x\">"
        ));
        assert!(looks_like_fb2("<fb:FictionBook xmlns:fb=\"x\">"));
        assert!(!looks_like_fb2("<opml version=\"2.0\">"));
    }
}
