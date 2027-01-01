//! DocBook XML, versions 4 and 5 (`.docbook`, `.dbk`, and a `.xml` its
//! namespace, DOCTYPE or root says is one). docling has no reader for it; a
//! DocBook `<article>` was taken for a JATS one and came out empty.
//!
//! The reader walks the document's own structure:
//!
//! * the title, subtitle, authors, dates and abstract of an `info` (version
//!   4: `bookinfo`, `articleinfo` …); the divisions — book, part, chapter,
//!   section, `sect1`…, reference entries — as headings by their nesting;
//! * paragraphs with their inline markup, the blocks DocBook allows inside
//!   them taken out and kept in order;
//! * every list: itemized, ordered with its numeration, variable, simple,
//!   procedures with their steps, callouts, questions and answers, glossaries,
//!   bibliographies;
//! * CALS and HTML tables with their spans; listings with their language;
//!   figures, equations (MathML or TeX), admonitions, examples, block quotes;
//! * footnotes, and cross references with the title of what they name.
//!
//! Revision histories, index terms and remarks are not part of the text a
//! DocBook stylesheet prints, and are left out. Nothing is read from outside
//! the document: an `xi:include` and an external entity leave a warning.

use std::borrow::Cow;
use std::collections::HashMap;

use docling_core::tree::Formatting;
use docling_core::{DoclingDocument, Script};
use roxmltree::{Document, Node, ParsingOptions};

use super::images::ImagePolicy;
use super::markup::{
    document, footnote_id, lead_in, letters, normalize, plain, roman, Block, Cell, Definition,
    Item, Run, RunKind, BOLD, ITALIC, MAX_DEPTH,
};
use super::mathml::formula_latex;
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

const NAMESPACE: &str = "http://docbook.org/ns/docbook";

/// Roots that are DocBook whatever else the file says. `article`, `book`,
/// `section` and the like are other vocabularies' words too and need a
/// DocBook child under them.
const OWN_ROOTS: &[&str] = &[
    "refentry", "bookinfo", "chapter", "appendix", "preface", "sect1", "refsect1", "qandaset",
];
const SHARED_ROOTS: &[&str] = &[
    "book",
    "article",
    "section",
    "part",
    "set",
    "reference",
    "glossary",
    "bibliography",
    "topic",
];

/// Whether an XML document's first bytes are DocBook's: the namespace of
/// version 5, the public identifier of version 4, or a root of that name
/// over an element only DocBook puts there. A JATS `<article>` opens with
/// `<front>`.
pub(crate) fn looks_like_docbook(head: &str) -> bool {
    let Some(tag) = super::feed::first_element_tag(head) else {
        return false;
    };
    let name = tag
        .trim_start_matches('<')
        .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .next()
        .unwrap_or("");
    let local = name.rsplit(':').next().unwrap_or(name);
    if tag.contains(NAMESPACE) {
        return true;
    }
    let root = OWN_ROOTS.contains(&local) || SHARED_ROOTS.contains(&local);
    if !root {
        return false;
    }
    if head.contains("//DTD DocBook") || head.contains("//DTD Simplified DocBook") {
        return true;
    }
    if tag.contains("xmlns=") {
        return false;
    }
    if OWN_ROOTS.contains(&local) {
        return true;
    }
    let after = head.split_once(tag).map_or("", |(_, rest)| rest);
    let Some(child) = super::feed::first_element_tag(after) else {
        return false;
    };
    let child = child
        .trim_start_matches('<')
        .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .next()
        .unwrap_or("");
    matches!(
        child,
        "title"
            | "info"
            | "bookinfo"
            | "articleinfo"
            | "sectioninfo"
            | "partinfo"
            | "setinfo"
            | "chapter"
            | "preface"
            | "para"
            | "simpara"
            | "sect1"
            | "refentry"
            | "glossentry"
            | "biblioentry"
    )
}

/// The DocBook reader: see the module docs.
#[derive(Default)]
pub struct DocbookBackend {
    /// Which `fileref` addresses resolve to the actual bytes.
    pub images: ImagePolicy,
}

impl DeclarativeBackend for DocbookBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let text = source.text()?;
        super::xml_depth::check(&text, "docbook")?;
        let text = resolve_entities(&text, &source.name);
        let opts = ParsingOptions {
            allow_dtd: true,
            ..ParsingOptions::default()
        };
        let dom = Document::parse_with_options(&text, opts)
            .map_err(|e| ConversionError::with_source("docbook", e))?;
        let mut reader = Reader {
            name: source.name.clone(),
            labels: labels(&dom),
            ..Reader::default()
        };
        let mut blocks = Vec::new();
        reader.block(dom.root_element(), 0, 0, &mut blocks);
        Ok(document(source, self.images.clone(), blocks))
    }
}

/// The entities a file uses and its own DTD subset does not define: DocBook's
/// DTD declares the ISO character names (`&mdash;`), which the parser does
/// not fetch, and a manual's parts are often external entities.
fn resolve_entities<'a>(xml: &'a str, name: &str) -> Cow<'a, str> {
    // `%entities;` pulls more of the DTD in; the parser has no word for it.
    let doctype = xml.find("<!DOCTYPE").and_then(|at| {
        let len = super::feed::declaration_len(xml.get(at..)?)?;
        let parameter = cached_regex!(r"%[A-Za-z_][\w.:-]*;");
        let subset = xml.get(at..at + len).filter(|d| parameter.is_match(d))?;
        let subset = parameter.replace_all(subset, "");
        Some(format!(
            "{}{subset}{}",
            xml.get(..at)?,
            xml.get(at + len..)?
        ))
    });
    let xml = doctype.map_or(Cow::Borrowed(xml), Cow::Owned);
    if !xml.contains('&') {
        return xml;
    }
    Cow::Owned(expand(&xml, name))
}

fn expand(xml: &str, name: &str) -> String {
    let mut declared: HashMap<&str, bool> = HashMap::new();
    let subset = cached_regex!(r#"<!ENTITY\s+([\w.:-]+)\s+(SYSTEM|PUBLIC|["'])"#);
    for c in subset.captures_iter(xml) {
        if let (Some(n), Some(kind)) = (c.get(1), c.get(2)) {
            declared
                .entry(n.as_str())
                .or_insert(matches!(kind.as_str(), "\"" | "'"));
        }
    }
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(at) = rest.find(['&', '<']) {
        out.push_str(rest.get(..at).unwrap_or_default());
        rest = rest.get(at..).unwrap_or_default();
        // Nothing is a reference in a CDATA section or a comment.
        let skip = [("<![CDATA[", "]]>"), ("<!--", "-->")]
            .iter()
            .find(|(open, _)| rest.starts_with(open))
            .map(|(_, close)| rest.find(close).map_or(rest.len(), |n| n + close.len()));
        if let Some(n) = skip {
            out.push_str(rest.get(..n).unwrap_or_default());
            rest = rest.get(n..).unwrap_or_default();
            continue;
        }
        let reference = cached_regex!(r"^&([A-Za-z_][\w.:-]*);").captures(rest);
        let Some(c) = reference else {
            let n = 1;
            out.push_str(rest.get(..n).unwrap_or_default());
            rest = rest.get(n..).unwrap_or_default();
            continue;
        };
        let entity = c.get(1).map_or("", |m| m.as_str());
        rest = rest.get(c[0].len()..).unwrap_or_default();
        if matches!(entity, "amp" | "lt" | "gt" | "quot" | "apos") {
            out.push_str(&c[0]);
            continue;
        }
        match declared.get(entity) {
            Some(true) => out.push_str(&c[0]),
            Some(false) => {
                eprintln!("warning: {name}: the external entity &{entity}; is not read");
            }
            None => {
                let table = super::uspto_entities::NAMED_ENTITIES;
                match table.binary_search_by(|(n, _)| (*n).cmp(entity)) {
                    Ok(i) => {
                        for ch in table[i].1.chars() {
                            match ch {
                                '&' => out.push_str("&amp;"),
                                '<' => out.push_str("&lt;"),
                                ch => out.push(ch),
                            }
                        }
                    }
                    // A name only the author's toolchain knows
                    // (`&version;`): it stays in the text.
                    Err(_) => {
                        out.push_str("&amp;");
                        out.push_str(entity);
                        out.push(';');
                    }
                }
            }
        }
    }
    out.push_str(rest);
    out
}

fn tag<'a>(node: Node<'a, '_>) -> &'a str {
    if node.is_element() {
        node.tag_name().name()
    } else {
        ""
    }
}

/// An attribute by its local name: `xlink:href`, `xml:id` and the plain ones
/// of version 4.
fn attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.name() == name)
        .map(|a| a.value())
}

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children().find(|c| tag(*c) == name)
}

fn elements<'a, 'i>(node: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children().filter(Node::is_element)
}

fn all_text(node: Node) -> String {
    let text: String = node
        .descendants()
        .filter(Node::is_text)
        .filter_map(|n| n.text())
        .collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_info(name: &str) -> bool {
    name == "info" || name.ends_with("info") && !matches!(name, "msginfo" | "releaseinfo")
}

/// What a cross reference to each identifier prints: the `xreflabel`, the
/// title, a term, an entry's abbreviation.
fn labels(dom: &Document) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for node in dom.descendants().filter(Node::is_element) {
        let Some(id) = attr(node, "id") else { continue };
        let label = attr(node, "xreflabel").map(str::to_string).or_else(|| {
            let info = elements(node).find(|c| is_info(tag(*c)));
            child(node, "title")
                .or_else(|| child(info?, "title"))
                .or_else(|| child(node, "term"))
                .or_else(|| child(node, "glossterm"))
                .or_else(|| child(node, "abbrev"))
                .or_else(|| child(child(node, "refnamediv")?, "refname"))
                .map(all_text)
        });
        out.insert(id.to_string(), label.unwrap_or_default());
    }
    out
}

/// Elements whose text is code.
fn is_code(name: &str) -> bool {
    matches!(
        name,
        "literal"
            | "code"
            | "command"
            | "filename"
            | "function"
            | "option"
            | "parameter"
            | "varname"
            | "envar"
            | "constant"
            | "classname"
            | "methodname"
            | "interfacename"
            | "exceptionname"
            | "structname"
            | "structfield"
            | "type"
            | "returnvalue"
            | "symbol"
            | "systemitem"
            | "userinput"
            | "computeroutput"
            | "prompt"
            | "markup"
            | "tag"
            | "sgmltag"
            | "property"
            | "token"
            | "errorcode"
            | "errorname"
            | "initializer"
            | "modifier"
            | "ooclass"
            | "package"
            | "keycap"
            | "keysym"
            | "keycode"
    )
}

/// Elements that stand on their own, also where DocBook lets a paragraph hold
/// them.
fn is_block(name: &str) -> bool {
    matches!(
        name,
        "para"
            | "simpara"
            | "formalpara"
            | "itemizedlist"
            | "orderedlist"
            | "variablelist"
            | "simplelist"
            | "segmentedlist"
            | "calloutlist"
            | "glosslist"
            | "bibliolist"
            | "qandaset"
            | "procedure"
            | "programlisting"
            | "screen"
            | "literallayout"
            | "synopsis"
            | "cmdsynopsis"
            | "funcsynopsis"
            | "classsynopsis"
            | "programlistingco"
            | "screenco"
            | "screenshot"
            | "address"
            | "table"
            | "informaltable"
            | "figure"
            | "informalfigure"
            | "mediaobject"
            | "mediaobjectco"
            | "graphic"
            | "example"
            | "informalexample"
            | "equation"
            | "informalequation"
            | "blockquote"
            | "epigraph"
            | "note"
            | "tip"
            | "warning"
            | "caution"
            | "important"
            | "danger"
            | "sidebar"
            | "abstract"
            | "task"
            | "msgset"
    )
}

fn is_division(name: &str) -> bool {
    matches!(
        name,
        "set"
            | "book"
            | "part"
            | "partintro"
            | "article"
            | "chapter"
            | "appendix"
            | "preface"
            | "section"
            | "simplesect"
            | "topic"
            | "reference"
            | "refentry"
            | "refsection"
            | "refsynopsisdiv"
            | "glossary"
            | "glossdiv"
            | "bibliography"
            | "bibliodiv"
            | "dedication"
            | "colophon"
            | "acknowledgements"
            | "ackno"
    ) || (name.starts_with("sect") || name.starts_with("refsect"))
        && name.ends_with(|c: char| c.is_ascii_digit())
}

#[derive(Default)]
struct Reader {
    name: String,
    labels: HashMap<String, String>,
    /// Footnotes met in the paragraph being read, to follow it.
    notes: Vec<Block>,
    /// The numbers of the footnotes that have an identifier.
    note_ids: HashMap<String, String>,
    noted: usize,
}

impl Reader {
    fn blocks(&mut self, node: Node, level: u8, depth: usize, out: &mut Vec<Block>) {
        // Text right under a container is not valid, and is not lost either.
        let mut loose: Vec<Node> = Vec::new();
        for c in node.children() {
            if c.is_text() || (c.is_element() && !self.stands_alone(c)) {
                loose.push(c);
                continue;
            }
            if c.is_element() {
                self.paragraph(&std::mem::take(&mut loose), depth, out);
                self.block(c, level, depth, out);
            }
        }
        self.paragraph(&loose, depth, out);
    }

    fn stands_alone(&self, node: Node) -> bool {
        let name = tag(node);
        !(is_inline(name) || is_code(name))
    }

    /// The inline content `nodes` as a paragraph, and its footnotes.
    fn paragraph(&mut self, nodes: &[Node], depth: usize, out: &mut Vec<Block>) {
        let mut runs = Vec::new();
        for node in nodes {
            self.inline(*node, Formatting::default(), None, depth, &mut runs);
        }
        if !normalize(&runs).is_empty() {
            out.push(Block::Para(runs));
        }
        out.append(&mut self.notes);
    }

    /// A paragraph's content, the blocks inside it in their places.
    fn mixed(&mut self, node: Node, depth: usize, out: &mut Vec<Block>) {
        let mut line: Vec<Node> = Vec::new();
        for c in node.children() {
            if is_block(tag(c)) {
                self.paragraph(&std::mem::take(&mut line), depth, out);
                self.block(c, 0, depth + 1, out);
            } else {
                line.push(c);
            }
        }
        self.paragraph(&line, depth, out);
    }

    fn title(&mut self, node: Node, depth: usize) -> Vec<Run> {
        let title = child(node, "title").or_else(|| {
            elements(node)
                .filter(|c| is_info(tag(*c)) || tag(*c) == "blockinfo")
                .find_map(|i| child(i, "title"))
        });
        title.map_or(Vec::new(), |t| self.runs(t, depth))
    }

    fn runs(&mut self, node: Node, depth: usize) -> Vec<Run> {
        let mut runs = Vec::new();
        for c in node.children() {
            self.inline(c, Formatting::default(), None, depth, &mut runs);
        }
        runs
    }

    /// One element as the blocks it makes, a division's heading at `level`.
    fn block(&mut self, node: Node, level: u8, depth: usize, out: &mut Vec<Block>) {
        let name = tag(node);
        if depth > MAX_DEPTH {
            let text = all_text(node);
            if !text.is_empty() {
                out.push(Block::Para(vec![Run::text(text)]));
            }
            return;
        }
        if let Some(id) = attr(node, "id").filter(|_| !is_inline(name)) {
            out.push(Block::Anchor(id.to_string()));
        }
        if is_division(name) {
            self.division(node, name, level, depth, out);
            return;
        }
        match name {
            // Read where their parent is.
            "title" | "titleabbrev" | "subtitle" | "info" | "blockinfo" => {}
            "indexterm" | "remark" | "revhistory" | "index" | "toc" | "lot" | "alt"
            | "textobject" | "colspec" | "spanspec" | "areaspec" | "areaset" | "refmeta"
            | "refentrytitle" | "manvolnum" => {}
            _ if is_info(name) => {}
            "include" => {
                eprintln!(
                    "warning: {}: xi:include of {} is not followed",
                    self.name,
                    attr(node, "href").unwrap_or("?")
                );
            }
            "para" | "simpara" | "bridgehead" if name != "bridgehead" => {
                self.mixed(node, depth, out);
            }
            "bridgehead" => {
                let runs = self.runs(node, depth);
                out.push(bold(runs));
            }
            "formalpara" => {
                let title = self.title(node, depth);
                let mut blocks = Vec::new();
                for p in elements(node).filter(|c| tag(*c) != "title") {
                    self.mixed(p, depth, &mut blocks);
                }
                run_in(title, &mut blocks);
                out.extend(blocks);
            }
            "itemizedlist" | "orderedlist" | "procedure" | "substeps" | "calloutlist"
            | "stepalternatives" => self.list(node, name, depth, out),
            "simplelist" => {
                let items = elements(node)
                    .filter(|c| tag(*c) == "member")
                    .map(|m| Item {
                        blocks: vec![Block::Para(self.runs(m, depth))],
                        ..Item::default()
                    })
                    .collect();
                out.push(Block::List {
                    ordered: false,
                    items,
                });
                out.append(&mut self.notes);
            }
            "segmentedlist" => self.segmented(node, depth, out),
            "variablelist" | "glosslist" => {
                self.captioned(node, depth, out);
                let mut defs = Vec::new();
                for entry in elements(node) {
                    match tag(entry) {
                        "varlistentry" | "glossentry" => defs.push(self.entry(entry, depth, out)),
                        _ if self.stands_alone(entry) => {
                            self.block(entry, level, depth + 1, out);
                        }
                        _ => {}
                    }
                }
                out.push(Block::Definitions(defs));
            }
            "glossentry" | "varlistentry" => {
                let def = self.entry(node, depth, out);
                match out.last_mut() {
                    Some(Block::Definitions(defs)) => defs.push(def),
                    _ => out.push(Block::Definitions(vec![def])),
                }
            }
            "biblioentry" | "bibliomixed" => {
                let mut blocks = Vec::new();
                let runs = self.reference(node, depth);
                blocks.push(Block::Para(runs));
                blocks.append(&mut self.notes);
                // The entry's own anchor moves onto its item.
                if let Some(Block::Anchor(_)) = out.last() {
                    blocks.insert(0, out.pop().unwrap_or(Block::Anchor(String::new())));
                }
                let item = Item {
                    blocks,
                    ..Item::default()
                };
                match out.last_mut() {
                    Some(Block::List {
                        ordered: false,
                        items,
                    }) => items.push(item),
                    _ => out.push(Block::List {
                        ordered: false,
                        items: vec![item],
                    }),
                }
            }
            "qandaset" | "qandadiv" => {
                self.captioned(node, depth, out);
                self.blocks(node, level, depth + 1, out);
            }
            "qandaentry" => {
                let mut def = Definition::default();
                for c in elements(node) {
                    let mut blocks = Vec::new();
                    self.blocks(c, level, depth + 1, &mut blocks);
                    if tag(c) == "question" && !blocks.is_empty() {
                        if let Block::Para(runs) = blocks.remove(0) {
                            def.term = runs;
                        }
                    }
                    def.blocks.extend(blocks);
                }
                match out.last_mut() {
                    Some(Block::Definitions(defs)) => defs.push(def),
                    _ => out.push(Block::Definitions(vec![def])),
                }
            }
            "programlisting" | "screen" | "synopsis" | "classsynopsisinfo" | "funcsynopsisinfo" => {
                self.listing(node, Vec::new(), out);
            }
            "literallayout" | "address" => {
                if attr(node, "class") == Some("monospaced") {
                    self.listing(node, Vec::new(), out);
                    return;
                }
                let mut runs = self.runs(node, depth);
                for run in &mut runs {
                    run.text = run.text.replace("\r\n", "\n");
                }
                // The line ends are the layout: markup.rs reads `\n` as one.
                let runs = self.layout(node, runs);
                out.push(Block::Para(runs));
                out.append(&mut self.notes);
            }
            "programlistingco" | "screenco" | "mediaobjectco" | "imageobjectco" => {
                self.blocks(node, level, depth + 1, out);
            }
            "cmdsynopsis"
            | "funcsynopsis"
            | "classsynopsis"
            | "fieldsynopsis"
            | "methodsynopsis"
            | "constructorsynopsis"
            | "destructorsynopsis" => {
                let text = synopsis(node);
                if !text.is_empty() {
                    out.push(Block::Code {
                        text,
                        language: None,
                        caption: Vec::new(),
                    });
                }
            }
            "table" | "informaltable" => self.table(node, depth, out),
            "figure" | "informalfigure" | "screenshot" | "mediaobject" | "inlinemediaobject"
            | "graphic" | "imageobject" | "videoobject" | "audioobject" => {
                let title = self.title(node, depth);
                self.figure(node, title, level, depth, out);
            }
            "example" | "informalexample" => {
                let title = self.title(node, depth);
                let mut blocks = Vec::new();
                self.blocks(node, level, depth + 1, &mut blocks);
                // A listing on its own takes the title; anything else
                // stands under it.
                match blocks.as_mut_slice() {
                    [Block::Code { caption, .. }] => *caption = title,
                    _ if !title.is_empty() => blocks.insert(0, bold(title)),
                    _ => {}
                }
                out.extend(blocks);
            }
            "equation" | "informalequation" => {
                self.captioned(node, depth, out);
                match formula(node) {
                    Some(tex) => out.push(Block::Math(tex)),
                    None => self.blocks(node, level, depth + 1, out),
                }
            }
            "note" | "tip" | "warning" | "caution" | "important" | "danger" => {
                let title = self.title(node, depth);
                if title.is_empty() {
                    let mut label = name.to_string();
                    if let Some(c) = label.get_mut(..1) {
                        c.make_ascii_uppercase();
                    }
                    out.push(lead_in(&label));
                } else {
                    out.push(bold(title));
                }
                self.blocks(node, level, depth + 1, out);
            }
            "blockquote" | "epigraph" => {
                self.captioned(node, depth, out);
                let mut by = None;
                for c in elements(node) {
                    if tag(c) == "attribution" {
                        by = Some(self.runs(c, depth));
                    } else if self.stands_alone(c) {
                        self.block(c, level, depth + 1, out);
                    }
                }
                if let Some(mut by) = by {
                    by.insert(0, Run::text("— "));
                    out.push(Block::Para(by));
                }
            }
            "refnamediv" => {
                let names: Vec<String> = elements(node)
                    .filter(|c| matches!(tag(*c), "refname" | "refdescriptor"))
                    .map(all_text)
                    .collect();
                let mut runs = vec![Run::code(names.join(", "))];
                if let Some(purpose) = child(node, "refpurpose") {
                    runs.push(Run::text(" — "));
                    runs.extend(self.runs(purpose, depth));
                }
                out.push(Block::Para(runs));
            }
            "abstract" | "sidebar" | "task" | "legalnotice" | "msgset" => {
                self.captioned(node, depth, out);
                self.blocks(node, level, depth + 1, out);
            }
            "footnote" => {
                // Outside a paragraph: a note nothing refers to.
                let mut runs = Vec::new();
                self.inline(node, Formatting::default(), None, depth, &mut runs);
                out.append(&mut self.notes);
            }
            "math" => out.extend(formula_latex(node).map(Block::Math)),
            _ if is_inline(name) || is_code(name) => self.paragraph(&[node], depth, out),
            // An element of an extension: what it holds.
            _ => self.blocks(node, level, depth + 1, out),
        }
    }

    /// The title of a block that has no caption of its own, above it.
    fn captioned(&mut self, node: Node, depth: usize, out: &mut Vec<Block>) {
        let title = self.title(node, depth);
        if !normalize(&title).is_empty() {
            out.push(bold(title));
        }
    }

    fn division(&mut self, node: Node, name: &str, level: u8, depth: usize, out: &mut Vec<Block>) {
        let mut runs = self.title(node, depth);
        if runs.is_empty() {
            let text = match name {
                "refentry" => child(node, "refmeta")
                    .and_then(|m| child(m, "refentrytitle"))
                    .or_else(|| child(child(node, "refnamediv")?, "refname"))
                    .map(all_text),
                // What a stylesheet heads them with.
                "glossary" => Some("Glossary".into()),
                "bibliography" => Some("Bibliography".into()),
                "preface" => Some("Preface".into()),
                "refsynopsisdiv" => Some("Synopsis".into()),
                "dedication" => Some("Dedication".into()),
                "colophon" => Some("Colophon".into()),
                "acknowledgements" | "ackno" => Some("Acknowledgements".into()),
                _ => None,
            };
            runs.extend(text.map(Run::text));
        }
        let titled = !normalize(&runs).is_empty();
        if titled {
            out.push(Block::Heading { level, runs });
            out.append(&mut self.notes);
        }
        let inner = if titled {
            level.saturating_add(1).min(99)
        } else {
            level.max(1)
        };
        if let Some(subtitle) = child(node, "subtitle") {
            self.paragraph(&subtitle.children().collect::<Vec<_>>(), depth, out);
        }
        for info in elements(node).filter(|c| is_info(tag(*c))) {
            self.info(info, inner, depth, out);
        }
        self.blocks(node, inner, depth + 1, out);
    }

    /// What a title page prints.
    fn info(&mut self, info: Node, level: u8, depth: usize, out: &mut Vec<Block>) {
        if let Some(subtitle) = child(info, "subtitle") {
            self.paragraph(&subtitle.children().collect::<Vec<_>>(), depth, out);
        }
        let people: Vec<String> = info
            .descendants()
            .filter(|n| matches!(tag(*n), "author" | "corpauthor" | "editor"))
            .map(person)
            .filter(|p| !p.is_empty())
            .collect();
        if !people.is_empty() {
            out.push(Block::Para(vec![Run::text(people.join(", "))]));
        }
        for c in elements(info) {
            match tag(c) {
                "date" | "pubdate" | "releaseinfo" | "edition" => {
                    self.paragraph(&c.children().collect::<Vec<_>>(), depth, out);
                }
                "copyright" => {
                    let parts = |name: &str| {
                        elements(c)
                            .filter(|e| tag(*e) == name)
                            .map(all_text)
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let text = format!("Copyright © {} {}", parts("year"), parts("holder"));
                    out.push(Block::Para(vec![Run::text(text)]));
                }
                "abstract" => {
                    if child(c, "title").is_none() {
                        out.push(lead_in("Abstract"));
                    }
                    self.block(c, level, depth + 1, out);
                }
                "legalnotice" | "mediaobject" => self.block(c, level, depth + 1, out),
                _ => {}
            }
        }
    }

    fn list(&mut self, node: Node, name: &str, depth: usize, out: &mut Vec<Block>) {
        self.captioned(node, depth, out);
        let ordered = matches!(
            name,
            "orderedlist" | "procedure" | "substeps" | "calloutlist"
        );
        let numeration = attr(node, "numeration").unwrap_or("arabic");
        let mut number: usize = attr(node, "startingnumber")
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(1);
        if attr(node, "continuation") == Some("continues") {
            // The list before this one, wherever it stands at this level.
            number = 1 + out
                .iter()
                .rev()
                .find_map(|b| match b {
                    Block::List {
                        ordered: true,
                        items,
                    } => items
                        .last()
                        .and_then(|i| i.marker.as_deref())
                        .and_then(|m| m.trim_end_matches('.').parse().ok())
                        .or(Some(items.len())),
                    _ => None,
                })
                .unwrap_or(0);
        }
        let mut items: Vec<Item> = Vec::new();
        for c in elements(node) {
            if !matches!(tag(c), "listitem" | "step" | "callout") {
                // What DocBook lets stand before the items.
                if self.stands_alone(c) && items.is_empty() {
                    self.block(c, 0, depth + 1, out);
                }
                continue;
            }
            if let Some(n) = attr(c, "override").and_then(|o| o.trim().parse().ok()) {
                number = n;
            }
            let mut blocks = Vec::new();
            if let Some(id) = attr(c, "id") {
                blocks.push(Block::Anchor(id.to_string()));
            }
            let title = self.title(c, depth);
            if !title.is_empty() {
                blocks.push(bold(title));
            }
            self.blocks(c, 0, depth + 1, &mut blocks);
            let marker = match numeration {
                _ if !ordered => None,
                "loweralpha" => Some(format!("{}.", letters(number))),
                "upperalpha" => Some(format!("{}.", letters(number).to_uppercase())),
                "lowerroman" => Some(format!("{}.", roman(number))),
                "upperroman" => Some(format!("{}.", roman(number).to_uppercase())),
                _ => (number != items.len() + 1).then(|| format!("{number}.")),
            };
            items.push(Item {
                marker,
                checked: None,
                blocks,
            });
            number = number.saturating_add(1);
        }
        out.push(Block::List { ordered, items });
    }

    fn entry(&mut self, entry: Node, depth: usize, out: &mut Vec<Block>) -> Definition {
        let mut def = Definition::default();
        if let Some(id) = attr(entry, "id").filter(|_| tag(entry) == "varlistentry") {
            out.push(Block::Anchor(id.to_string()));
        }
        for c in elements(entry) {
            match tag(c) {
                "term" | "glossterm" => {
                    if !def.term.is_empty() {
                        def.term.push(Run::text(", "));
                    }
                    let runs = self.runs(c, depth);
                    def.term.extend(runs);
                }
                "acronym" | "abbrev" => {
                    let text = all_text(c);
                    def.term.push(Run::text(format!(" ({text})")));
                }
                "glosssee" | "glossseealso" => {
                    let text = match attr(c, "otherterm").and_then(|t| self.labels.get(t)) {
                        Some(label) if !label.is_empty() => label.clone(),
                        _ => all_text(c),
                    };
                    let see = if tag(c) == "glosssee" {
                        "See"
                    } else {
                        "See also"
                    };
                    def.blocks
                        .push(Block::Para(vec![Run::text(format!("{see} {text}."))]));
                }
                "listitem" | "glossdef" => self.blocks(c, 0, depth + 1, &mut def.blocks),
                _ => {}
            }
        }
        def.blocks.append(&mut self.notes);
        def
    }

    /// A bibliography entry as one line.
    fn reference(&mut self, node: Node, depth: usize) -> Vec<Run> {
        if tag(node) == "bibliomixed" {
            return self.runs(node, depth);
        }
        let mut runs: Vec<Run> = Vec::new();
        let mut parts: Vec<Node> = elements(node).collect();
        // `<biblioset>`, `<info>` and the like only group the fields.
        while let Some(at) = parts
            .iter()
            .position(|p| matches!(tag(*p), "biblioset" | "info" | "authorgroup" | "publisher"))
        {
            let inner: Vec<Node> = elements(parts[at]).collect();
            parts.splice(at..=at, inner);
        }
        for part in parts {
            let text = match tag(part) {
                "author" | "editor" | "othercredit" | "corpauthor" => person(part),
                "copyright" | "abstract" | "indexterm" | "address" => continue,
                _ => all_text(part),
            };
            if text.is_empty() {
                continue;
            }
            if tag(part) == "abbrev" && runs.is_empty() {
                runs.push(Run::text(format!("[{text}] ")));
                continue;
            }
            runs.push(if tag(part) == "title" {
                Run {
                    fmt: ITALIC,
                    ..Run::text(text.trim_end_matches('.'))
                }
            } else {
                Run::text(text.trim_end_matches('.'))
            });
            runs.push(Run::text(". "));
        }
        runs
    }

    /// A segmented list is a table with its columns named.
    fn segmented(&mut self, node: Node, depth: usize, out: &mut Vec<Block>) {
        let caption = self.title(node, depth);
        let mut cells = Vec::new();
        let mut row = 0;
        let mut cell = |row: usize, col: usize, header: bool, runs: Vec<Run>| {
            cells.push(Cell {
                row,
                col,
                row_span: 1,
                col_span: 1,
                header,
                row_header: false,
                blocks: vec![Block::Para(runs)],
            });
        };
        for (col, title) in elements(node).filter(|c| tag(*c) == "segtitle").enumerate() {
            cell(0, col, true, self.runs(title, depth));
            row = 1;
        }
        for item in elements(node).filter(|c| tag(*c) == "seglistitem") {
            for (col, seg) in elements(item).filter(|c| tag(*c) == "seg").enumerate() {
                cell(row, col, false, self.runs(seg, depth));
            }
            row += 1;
        }
        out.push(Block::Table { cells, caption });
        out.append(&mut self.notes);
    }

    fn listing(&mut self, node: Node, caption: Vec<Run>, out: &mut Vec<Block>) {
        let mut text = String::new();
        for n in node.descendants() {
            match tag(n) {
                "co" => text.push_str(&format!("({})", self.callout(n))),
                "" if n.is_text() => {
                    // An index term or a note inside a listing is not its text.
                    let aside = n
                        .ancestors()
                        .take_while(|a| *a != node)
                        .any(|a| matches!(tag(a), "indexterm" | "remark" | "textobject"));
                    if !aside {
                        text.push_str(n.text().unwrap_or(""));
                    }
                }
                _ => {}
            }
        }
        let text = text.replace("\r\n", "\n");
        // The line break after the start tag is the markup's.
        let text = text.strip_prefix('\n').unwrap_or(&text).trim_end();
        if text.trim().is_empty() {
            return;
        }
        out.push(Block::Code {
            text: text.to_string(),
            language: attr(node, "language").map(str::to_string),
            caption,
        });
    }

    /// A callout mark's number: its place among its listing's.
    fn callout(&self, co: Node) -> usize {
        let listing = co
            .ancestors()
            .find(|a| matches!(tag(*a), "programlisting" | "screen"))
            .unwrap_or(co);
        1 + listing
            .descendants()
            .filter(|n| tag(*n) == "co")
            .take_while(|n| *n != co)
            .count()
    }

    /// The runs of a `literallayout` with the line ends its source has.
    fn layout(&mut self, node: Node, runs: Vec<Run>) -> Vec<Run> {
        let single = node.children().all(|c| c.is_text());
        if !single {
            return runs;
        }
        let text: String = node.children().filter_map(|c| c.text()).collect();
        let lines: Vec<&str> = text.trim().lines().map(str::trim).collect();
        vec![Run::text(lines.join("\n"))]
    }

    fn figure(
        &mut self,
        node: Node,
        title: Vec<Run>,
        level: u8,
        depth: usize,
        out: &mut Vec<Block>,
    ) {
        let objects: Vec<Node> = if matches!(
            tag(node),
            "mediaobject" | "inlinemediaobject" | "graphic" | "imageobject"
        ) {
            vec![node]
        } else {
            let mut found = Vec::new();
            for c in node.descendants().filter(|n| *n != node) {
                let inside = c
                    .ancestors()
                    .skip(1)
                    .take_while(|a| *a != node)
                    .any(|a| matches!(tag(a), "mediaobject" | "inlinemediaobject"));
                if matches!(tag(c), "mediaobject" | "inlinemediaobject" | "graphic") && !inside {
                    found.push(c);
                }
            }
            found
        };
        if objects.is_empty() {
            // A figure of a listing or a table.
            if !normalize(&title).is_empty() {
                out.push(bold(title));
            }
            self.blocks(node, level, depth + 1, out);
            return;
        }
        let mut title = title;
        for object in objects {
            let (src, alt) = media(object);
            let caption = match child(object, "caption") {
                Some(c) => {
                    let mut blocks = Vec::new();
                    self.blocks(c, level, depth + 1, &mut blocks);
                    blocks
                }
                None => Vec::new(),
            };
            let mut caption = caption.into_iter().peekable();
            let mut text = std::mem::take(&mut title);
            if text.is_empty() {
                if let Some(Block::Para(runs)) = caption.peek() {
                    text = runs.clone();
                    caption.next();
                }
            }
            match src {
                Some(src) => out.push(Block::Picture {
                    src: src.to_string(),
                    alt,
                    caption: text,
                }),
                // Only a description, or ASCII art.
                None => {
                    if !normalize(&text).is_empty() {
                        out.push(bold(text));
                    }
                    for t in elements(object).filter(|c| tag(*c) == "textobject") {
                        self.blocks(t, level, depth + 1, out);
                    }
                }
            }
            out.extend(caption);
            out.append(&mut self.notes);
        }
    }

    fn table(&mut self, node: Node, depth: usize, out: &mut Vec<Block>) {
        let mut caption = self.title(node, depth);
        if caption.is_empty() {
            if let Some(c) = child(node, "caption") {
                caption = self.runs(c, depth);
            }
        }
        let groups: Vec<Node> = elements(node).filter(|c| tag(*c) == "tgroup").collect();
        if groups.is_empty() && !node.descendants().any(|n| tag(n) == "tr") {
            self.figure(node, caption, 0, depth, out);
            return;
        }
        let mut cells = Vec::new();
        let mut first = 0;
        let parts = if groups.is_empty() {
            vec![node]
        } else {
            groups
        };
        for part in parts {
            first = self.rows(part, first, depth, &mut cells);
        }
        out.push(Block::Table { cells, caption });
        out.append(&mut self.notes);
    }

    /// The rows of a `tgroup` or an HTML table from `first` on; the row after
    /// them.
    fn rows(&mut self, part: Node, first: usize, depth: usize, cells: &mut Vec<Cell>) -> usize {
        // The columns' names: a span is written with them.
        let mut names: HashMap<&str, usize> = HashMap::new();
        let mut next = 0;
        for spec in elements(part).filter(|c| tag(*c) == "colspec") {
            if let Some(n) = attr(spec, "colnum").and_then(|n| n.trim().parse::<usize>().ok()) {
                next = n.saturating_sub(1);
            }
            if let Some(name) = attr(spec, "colname") {
                names.insert(name, next);
            }
            next += 1;
        }
        let mut spans: HashMap<&str, (usize, usize)> = HashMap::new();
        for spec in elements(part).filter(|c| tag(*c) == "spanspec") {
            let at = |a: &str| attr(spec, a).and_then(|n| names.get(n)).copied();
            if let (Some(name), Some(a), Some(b)) =
                (attr(spec, "spanname"), at("namest"), at("nameend"))
            {
                spans.insert(name, (a, b));
            }
        }
        // Head, body, foot — in that order, though the foot may be written
        // before the body.
        let order = ["thead", "tbody", "tfoot"];
        let mut sections: Vec<(usize, Node)> = elements(part)
            .filter_map(|c| Some((order.iter().position(|o| *o == tag(c))?, c)))
            .collect();
        sections.sort_by_key(|(o, _)| *o);
        if sections.is_empty() {
            sections.push((1, part));
        }
        let mut row = first;
        // Until which row each column is taken by a cell above.
        let mut taken: Vec<usize> = Vec::new();
        for (o, section) in sections {
            for tr in elements(section).filter(|c| matches!(tag(*c), "row" | "tr")) {
                let mut col = 0;
                let entries: Vec<Node> = elements(tr)
                    .filter(|c| matches!(tag(*c), "entry" | "entrytbl" | "td" | "th"))
                    .collect();
                let heads = o == 0
                    || (row == first
                        && !entries.is_empty()
                        && entries.iter().all(|e| tag(*e) == "th"));
                for entry in entries {
                    let named = |a: &str| attr(entry, a).and_then(|n| names.get(n)).copied();
                    let span = attr(entry, "spanname").and_then(|s| spans.get(s)).copied();
                    let start = span
                        .map(|s| s.0)
                        .or_else(|| named("namest"))
                        .or_else(|| named("colname"));
                    match start {
                        Some(c) => col = c,
                        None => {
                            while taken.get(col).is_some_and(|t| *t > row) {
                                col += 1;
                            }
                        }
                    }
                    let end = span.map(|s| s.1).or_else(|| named("nameend"));
                    let count =
                        |a: &str| attr(entry, a).and_then(|n| n.trim().parse::<usize>().ok());
                    let col_span = match end {
                        Some(e) if e >= col => e - col + 1,
                        _ => count("colspan").unwrap_or(1).clamp(1, 1000),
                    };
                    let row_span = count("morerows")
                        .map(|m| m.saturating_add(1))
                        .or_else(|| count("rowspan"))
                        .unwrap_or(1)
                        .clamp(1, 65_534);
                    let mut blocks = Vec::new();
                    self.mixed(entry, depth + 1, &mut blocks);
                    if let Some(id) = attr(entry, "id") {
                        blocks.insert(0, Block::Anchor(id.to_string()));
                    }
                    cells.push(Cell {
                        row,
                        col,
                        row_span,
                        col_span,
                        header: heads,
                        row_header: !heads && tag(entry) == "th",
                        blocks,
                    });
                    if taken.len() < col + col_span {
                        taken.resize(col + col_span, 0);
                    }
                    for t in taken.iter_mut().skip(col).take(col_span) {
                        *t = (*t).max(row.saturating_add(row_span));
                    }
                    col += col_span;
                }
                row += 1;
            }
        }
        // A `morerows` past the last row covers nothing.
        for cell in cells.iter_mut().filter(|c| c.row >= first) {
            cell.row_span = cell.row_span.min(row - cell.row);
        }
        row
    }

    fn inline(
        &mut self,
        node: Node,
        fmt: Formatting,
        href: Option<&str>,
        depth: usize,
        out: &mut Vec<Run>,
    ) {
        let run = |text: String| Run {
            fmt,
            href: href.map(str::to_string),
            ..Run::text(text)
        };
        if node.is_text() {
            // A line end in the source is a blank.
            out.push(run(node.text().unwrap_or("").replace(['\n', '\r'], " ")));
            return;
        }
        if !node.is_element() {
            return;
        }
        if depth > MAX_DEPTH * 2 {
            out.push(run(all_text(node)));
            return;
        }
        let name = tag(node);
        let link = attr(node, "linkend")
            .filter(|_| name != "co")
            .map(|id| format!("#{id}"))
            .or_else(|| {
                let at = if name == "ulink" { "url" } else { "href" };
                attr(node, at).map(str::to_string)
            });
        let href = link.as_deref().or(href);
        let mut inner = fmt;
        match name {
            "indexterm" | "remark" | "alt" | "titleabbrev" | "anchor" => return,
            "footnote" => {
                self.noted += 1;
                let label =
                    attr(node, "label").map_or_else(|| self.noted.to_string(), str::to_string);
                if let Some(id) = attr(node, "id") {
                    self.note_ids.insert(id.to_string(), label.clone());
                }
                let waiting = std::mem::take(&mut self.notes);
                let mut blocks = Vec::new();
                self.blocks(node, 0, depth + 1, &mut blocks);
                self.notes = waiting;
                out.push(note(&label));
                self.notes.push(Block::Footnote { label, blocks });
                return;
            }
            "footnoteref" => {
                let label = attr(node, "label").or_else(|| {
                    let id = attr(node, "linkend")?;
                    self.note_ids.get(id).map(String::as_str)
                });
                out.extend(label.map(note));
                return;
            }
            "xref" | "biblioref" => {
                let id = attr(node, "linkend")
                    .or_else(|| attr(node, "href")?.strip_prefix('#'))
                    .unwrap_or("");
                let label = self.labels.get(id).filter(|l| !l.is_empty());
                let mut r = run(label.map_or(id, String::as_str).to_string());
                r.href = href.map(str::to_string);
                out.push(r);
                return;
            }
            // A link with nothing in it shows its address.
            "ulink" | "link" if all_text(node).is_empty() && elements(node).next().is_none() => {
                let id = attr(node, "linkend");
                let shown = id
                    .and_then(|id| self.labels.get(id))
                    .filter(|l| !l.is_empty())
                    .map(String::as_str)
                    .or(id)
                    .or(href)
                    .unwrap_or("");
                out.push(Run {
                    fmt,
                    href: href.map(str::to_string),
                    ..Run::text(shown)
                });
                return;
            }
            "email" => {
                let address = all_text(node);
                out.push(Run {
                    fmt,
                    href: Some(format!("mailto:{address}")),
                    ..Run::text(address)
                });
                return;
            }
            "uri" if href.is_none() => {
                let address = all_text(node);
                out.push(Run {
                    fmt,
                    href: Some(address.clone()).filter(|a| a.contains("://")),
                    ..Run::text(address)
                });
                return;
            }
            "inlinemediaobject" | "inlinegraphic" | "graphic" | "mediaobject" => {
                let (src, alt) = media(node);
                match src {
                    Some(src) => out.push(Run::image(src, alt)),
                    None => out.push(run(alt)),
                }
                return;
            }
            "inlineequation" | "math" | "mathphrase" => {
                let tex = if name == "math" {
                    formula_latex(node)
                } else {
                    formula(node)
                };
                if let Some(tex) = tex {
                    out.push(Run {
                        href: href.map(str::to_string),
                        ..Run::math(tex)
                    });
                }
                return;
            }
            "co" => {
                out.push(run(format!("({})", self.callout(node))));
                return;
            }
            "emphasis" => match attr(node, "role").unwrap_or("") {
                "bold" | "strong" | "b" => inner.bold = true,
                "underline" | "u" => inner.underline = true,
                "strikethrough" | "strike" | "line-through" => inner.strikethrough = true,
                _ => inner.italic = true,
            },
            "citetitle" | "firstterm" | "foreignphrase" | "wordasword" | "replaceable"
            | "lineannotation" => inner.italic = true,
            "guibutton" | "guiicon" | "guilabel" | "guimenu" | "guimenuitem" | "guisubmenu" => {
                inner.bold = true;
            }
            "subscript" => inner.script = Script::Sub,
            "superscript" => inner.script = Script::Super,
            "quote" => {
                out.push(run("“".into()));
                for c in node.children() {
                    self.inline(c, fmt, href, depth + 1, out);
                }
                out.push(run("”".into()));
                return;
            }
            "citation" => {
                out.push(run("[".into()));
                for c in node.children() {
                    self.inline(c, fmt, href, depth + 1, out);
                }
                out.push(run("]".into()));
                return;
            }
            "trademark" => {
                let sign = match attr(node, "class") {
                    Some("registered") => "®",
                    Some("copyright") => "©",
                    Some("service") => "℠",
                    _ => "™",
                };
                out.push(run(format!("{}{sign}", all_text(node))));
                return;
            }
            "menuchoice" | "keycombo" | "simplelist" => {
                let between = match name {
                    "menuchoice" => " > ",
                    "keycombo" => "+",
                    _ => ", ",
                };
                let parts = elements(node).filter(|c| tag(*c) != "shortcut");
                for (i, c) in parts.enumerate() {
                    if i > 0 {
                        out.push(run(between.into()));
                    }
                    self.inline(c, fmt, href, depth + 1, out);
                }
                return;
            }
            "citerefentry" => {
                let volume = child(node, "manvolnum").map(all_text);
                let title = child(node, "refentrytitle")
                    .map(all_text)
                    .unwrap_or_default();
                out.push(Run {
                    fmt,
                    href: href.map(str::to_string),
                    ..Run::code(match volume {
                        Some(v) => format!("{title}({v})"),
                        None => title,
                    })
                });
                return;
            }
            "personname" | "author" => {
                out.push(run(person(node)));
                return;
            }
            "br" | "sbr" => {
                out.push(run("\n".into()));
                return;
            }
            // Text inside a picture's or a link's own title.
            "title" => {}
            _ if is_code(name) => {
                let text = match name {
                    "tag" | "sgmltag" => {
                        let text = all_text(node);
                        match attr(node, "class").unwrap_or("") {
                            "starttag" => format!("<{text}>"),
                            "endtag" => format!("</{text}>"),
                            "emptytag" => format!("<{text}/>"),
                            "attribute" | "element" | "" => text,
                            "genentity" => format!("&{text};"),
                            _ => text,
                        }
                    }
                    _ => all_text(node),
                };
                if !text.is_empty() {
                    out.push(Run {
                        fmt,
                        href: href.map(str::to_string),
                        ..Run::code(text)
                    });
                }
                return;
            }
            _ => {}
        }
        for c in node.children() {
            self.inline(c, inner, href, depth + 1, out);
        }
    }
}

/// Elements that are part of a line.
fn is_inline(name: &str) -> bool {
    matches!(
        name,
        "emphasis"
            | "phrase"
            | "link"
            | "ulink"
            | "olink"
            | "xref"
            | "biblioref"
            | "footnoteref"
            | "quote"
            | "citetitle"
            | "citation"
            | "citerefentry"
            | "firstterm"
            | "glossterm"
            | "foreignphrase"
            | "wordasword"
            | "replaceable"
            | "application"
            | "productname"
            | "productnumber"
            | "trademark"
            | "acronym"
            | "abbrev"
            | "email"
            | "uri"
            | "subscript"
            | "superscript"
            | "guibutton"
            | "guiicon"
            | "guilabel"
            | "guimenu"
            | "guimenuitem"
            | "guisubmenu"
            | "menuchoice"
            | "keycombo"
            | "mousebutton"
            | "inlineequation"
            | "inlinemediaobject"
            | "inlinegraphic"
            | "personname"
            | "orgname"
            | "database"
            | "hardware"
            | "interface"
            | "medialabel"
            | "optional"
            | "lineannotation"
            | "anchor"
            | "co"
            | "coref"
            | "date"
            | "nonterminal"
            | "person"
            | "author"
            | "editor"
            | "sbr"
            | "br"
    )
}

fn note(label: &str) -> Run {
    Run {
        href: Some(format!("#{}", footnote_id(label))),
        ..Run::text(format!("[{label}]"))
    }
}

/// A title set as a bold line.
fn bold(runs: Vec<Run>) -> Block {
    Block::Para(
        runs.into_iter()
            .map(|r| match r.kind {
                RunKind::Text => Run {
                    fmt: Formatting {
                        bold: true,
                        ..r.fmt
                    },
                    ..r
                },
                _ => r,
            })
            .collect(),
    )
}

/// `title` in bold at the head of the first paragraph.
fn run_in(title: Vec<Run>, blocks: &mut Vec<Block>) {
    let text = plain(&normalize(&title));
    if text.is_empty() {
        return;
    }
    let stop = if text.ends_with(['.', ':', '?', '!']) {
        ""
    } else {
        "."
    };
    let Block::Para(mut runs) = bold(title) else {
        return;
    };
    runs.push(Run {
        fmt: BOLD,
        ..Run::text(stop)
    });
    match blocks.first_mut() {
        Some(Block::Para(first)) => {
            runs.push(Run::text(" "));
            runs.append(first);
            *first = runs;
        }
        _ => blocks.insert(0, Block::Para(runs)),
    }
}

/// An author as a name.
fn person(node: Node) -> String {
    let name = child(node, "personname").unwrap_or(node);
    let parts: Vec<String> = [
        "honorific",
        "firstname",
        "givenname",
        "othername",
        "surname",
        "lineage",
    ]
    .iter()
    .flat_map(|p| elements(name).filter(move |c| tag(*c) == *p))
    .map(all_text)
    .collect();
    if !parts.is_empty() {
        return parts.join(" ");
    }
    if let Some(org) = child(node, "orgname") {
        return all_text(org);
    }
    if name != node
        || matches!(tag(node), "corpauthor" | "personname")
        || elements(node).next().is_none()
    {
        return all_text(name);
    }
    String::new()
}

/// The address and the description of a media object: of several formats the
/// one a page shows before the one a printer wants.
fn media<'a>(node: Node<'a, '_>) -> (Option<&'a str>, String) {
    let sources: Vec<&str> = node
        .descendants()
        .filter(|n| {
            matches!(
                tag(*n),
                "imagedata" | "graphic" | "inlinegraphic" | "videodata" | "audiodata"
            )
        })
        .filter_map(|n| attr(n, "fileref").or_else(|| attr(n, "entityref")))
        .collect();
    let web = |s: &&&str| {
        let s = s.to_ascii_lowercase();
        [".png", ".jpg", ".jpeg", ".gif", ".webp"]
            .iter()
            .any(|e| s.ends_with(e))
    };
    let src = sources.iter().find(web).or(sources.first()).copied();
    let alt = node
        .descendants()
        .find(|n| tag(*n) == "textobject")
        .or_else(|| node.descendants().find(|n| tag(*n) == "alt"))
        .map(all_text)
        .unwrap_or_default();
    (src, alt)
}

/// An equation's LaTeX: its TeX alternative, its MathML, or its text.
fn formula(node: Node) -> Option<String> {
    let tex = node
        .descendants()
        .find(|n| matches!(tag(*n), "alt" | "textobject"))
        .map(|n| {
            n.descendants()
                .filter_map(|t| t.text().filter(|_| t.is_text()))
                .collect::<String>()
        })
        .map(|t| t.trim().trim_matches('$').trim().to_string())
        .filter(|t| !t.is_empty());
    let math = || {
        node.descendants()
            .find(|n| tag(*n) == "math")
            .and_then(formula_latex)
    };
    let phrase = || {
        node.descendants()
            .find(|n| tag(*n) == "mathphrase")
            .map(all_text)
            .filter(|t| !t.is_empty())
    };
    math().or(tex).or_else(phrase)
}

/// A command's or a function's synopsis as the line a manual prints.
fn synopsis(node: Node) -> String {
    fn walk(node: Node, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            out.push_str(&all_text(node));
            return;
        }
        for c in node.children() {
            if c.is_text() {
                let text = c.text().unwrap_or("");
                let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if words.is_empty() {
                    continue;
                }
                if text.starts_with(char::is_whitespace) && !out.ends_with(['\n', ' ']) {
                    out.push(' ');
                }
                out.push_str(&words);
                if text.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
                continue;
            }
            match tag(c) {
                "arg" | "group" => {
                    let choice = attr(c, "choice").unwrap_or("opt");
                    let (open, close) = match choice {
                        "plain" => ("", ""),
                        "req" => ("{", "}"),
                        _ => ("[", "]"),
                    };
                    if !out.is_empty() && !out.ends_with([' ', '\n', '[', '{']) {
                        out.push(' ');
                    }
                    out.push_str(open);
                    if tag(c) == "group" {
                        for (i, a) in elements(c).enumerate() {
                            if i > 0 {
                                out.push_str(" | ");
                            }
                            walk(a, out, depth + 1);
                        }
                    } else {
                        walk(c, out, depth + 1);
                    }
                    out.push_str(close);
                    if attr(c, "rep") == Some("repeat") {
                        out.push_str("...");
                    }
                }
                "sbr" => out.push('\n'),
                "funcprototype"
                | "fieldsynopsis"
                | "methodsynopsis"
                | "constructorsynopsis"
                | "ooclass"
                | "funcsynopsisinfo" => {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    if tag(c) == "funcprototype" {
                        prototype(c, out);
                    } else {
                        walk(c, out, depth + 1);
                    }
                }
                _ => {
                    // Source indentation between two parts is one blank.
                    if c.prev_sibling().is_some_and(|p| {
                        p.is_text() && p.text().is_some_and(|t| t.trim().is_empty())
                    }) && !out.is_empty()
                        && !out.ends_with([' ', '\n'])
                    {
                        out.push(' ');
                    }
                    walk(c, out, depth + 1);
                }
            }
        }
    }
    fn prototype(node: Node, out: &mut String) {
        if let Some(def) = child(node, "funcdef") {
            out.push_str(&all_text(def));
        }
        let params: Vec<String> = elements(node)
            .filter_map(|c| match tag(c) {
                "paramdef" => Some(all_text(c)),
                "void" => Some("void".into()),
                "varargs" => Some("...".into()),
                _ => None,
            })
            .collect();
        out.push_str(&format!("({});", params.join(", ")));
    }
    let mut out = String::new();
    walk(node, &mut out, 0);
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    fn doc(text: &str) -> DoclingDocument {
        let source = SourceDocument::from_bytes(
            "t.docbook",
            InputFormat::XmlDocbook,
            text.as_bytes().to_vec(),
        );
        DocbookBackend::default().convert(&source).unwrap()
    }

    fn md(body: &str) -> String {
        let text = format!("<article xmlns='{NAMESPACE}'>{body}</article>");
        doc(&text).export_to_markdown().trim_end().to_string()
    }

    /// A DocBook `<article>` came out empty: the JATS reader took it.
    #[test]
    fn told_from_jats_by_what_is_under_the_root() {
        for head in [
            "<?xml version='1.0'?><article xmlns='http://docbook.org/ns/docbook' version='5.0'>",
            "<db:book xmlns:db='http://docbook.org/ns/docbook'>",
            "<!DOCTYPE book PUBLIC '-//OASIS//DTD DocBook XML V4.5//EN' 'x' [\n<!ENTITY a \"<b>c</b>\">\n]>\n<book id='b'>",
            "<article><title>x</title>",
            "<article lang='en'>\n<!-- c --><articleinfo>",
            "<refentry id='x'>",
        ] {
            assert!(looks_like_docbook(head), "{head}");
        }
        for head in [
            "<article><front><article-meta>",
            "<article xmlns:xlink='http://www.w3.org/1999/xlink' article-type='x'><front>",
            "<section xmlns='urn:hl7-org:v3'><title>",
            "<html><body><article><title>",
            "<title>x</title>",
            "",
        ] {
            assert!(!looks_like_docbook(head), "{head}");
        }
    }

    #[test]
    fn entities_the_dtd_would_have_declared() {
        let text = "<!DOCTYPE article PUBLIC '-//OASIS//DTD DocBook XML V4.5//EN' 'x' [\n\
                    <!ENTITY % more SYSTEM 'more.ent'> %more;\n<!ENTITY v '1 &mdash; 2'>\n\
                    <!ENTITY ch SYSTEM 'ch.xml'>\n]>\n\
                    <article><para>a&nbsp;b &v; &unknown; &lt;&ch;</para>\
                    <screen><![CDATA[&mdash;]]></screen></article>";
        assert_eq!(
            doc(text).export_to_markdown().trim_end(),
            "a\u{a0}b 1 — 2 &amp;unknown; &lt;\n\n```\n&mdash;\n```"
        );
    }

    #[test]
    fn blocks_inside_a_paragraph_keep_their_place() {
        assert_eq!(
            md(
                "<para>a <itemizedlist><listitem><para>b</para></listitem></itemizedlist> c\
                <programlisting language='python'>\nx = 1\n</programlisting></para>"
            ),
            "a\n\n- b\n\nc\n\n```python\nx = 1\n```"
        );
    }

    #[test]
    fn lists_are_numbered_as_the_source_says() {
        assert_eq!(
            md("<orderedlist><listitem><para>a</para></listitem></orderedlist><para>x</para>\
                <orderedlist continuation='continues'><listitem><para>b</para></listitem></orderedlist>\
                <orderedlist numeration='upperroman'><listitem override='4'><para>c</para></listitem></orderedlist>"),
            "1. a\n\nx\n\n2. b\n\n- IV. c"
        );
    }

    /// Spans by name and by count, one running past the table, the foot
    /// written before the body.
    #[test]
    fn cals_tables() {
        let d = doc(&format!(
            "<informaltable xmlns='{NAMESPACE}'><tgroup cols='3'>\
             <colspec colname='a'/><colspec colname='b'/><colspec colname='c'/>\
             <spanspec spanname='bc' namest='b' nameend='c'/>\
             <tfoot><row><entry>f</entry></row></tfoot>\
             <tbody><row><entry morerows='9'>x</entry><entry spanname='bc'>y</entry></row>\
             <row><entry colname='c'>z</entry></row></tbody></tgroup></informaltable>"
        ));
        let json: serde_json::Value = serde_json::from_str(&d.export_to_json()).unwrap();
        let cells: Vec<String> = json["tables"][0]["data"]["table_cells"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                format!(
                    "{} {},{} {}x{}",
                    c["text"].as_str().unwrap(),
                    c["start_row_offset_idx"],
                    c["start_col_offset_idx"],
                    c["row_span"],
                    c["col_span"]
                )
            })
            .collect();
        assert_eq!(cells[0], "x 0,0 3x1");
        assert_eq!(cells[1], "y 0,1 1x2");
        assert_eq!(cells[2], "z 1,2 1x1");
        // A grid no table has is not built.
        md("<informaltable><tbody><tr><td colspan='99999' rowspan='4000000000'>x</td></tr></tbody></informaltable>");
    }

    #[test]
    fn references_name_what_they_point_at() {
        assert_eq!(
            md("<para>see <xref linkend='s'/>, <xref linkend='none'/>, <link linkend='s'>it</link>\
                <footnote xml:id='f'><para>n</para></footnote><footnoteref linkend='f'/></para>\
                <section xml:id='s'><title>The <code>S</code></title><para>t</para></section>"),
            "see [The S](#s), [none](#none), [it](#s)[[1]](#footnote-1)[[1]](#footnote-1)\n\n[1] n\n\n## The S\n\nt"
        );
    }

    #[test]
    fn synopses_and_keys() {
        assert_eq!(
            md("<cmdsynopsis><command>c</command><arg choice='opt'>-a <replaceable>N</replaceable></arg>\
                <group choice='req'><arg choice='plain'>x</arg><arg choice='plain'>y</arg></group></cmdsynopsis>"),
            "```\nc [-a N] {x | y}\n```"
        );
        assert_eq!(
            md("<para><keycombo><keycap>A</keycap><keycap>B</keycap></keycombo> \
                <citerefentry><refentrytitle>ls</refentrytitle><manvolnum>1</manvolnum></citerefentry></para>"),
            "`A`+`B` `ls(1)`"
        );
    }

    #[test]
    fn numerals() {
        assert_eq!((letters(1), letters(27)), ("a".into(), "aa".into()));
        assert_eq!((roman(4), roman(1994)), ("iv".into(), "mcmxciv".into()));
    }
}
