//! docling's item tree for Markdown — the structure the JSON export serializes.
//!
//! `markdown.rs` renders pulldown-cmark's GFM events into the flat node stream
//! Markdown / DocLang / LaTeX read. Upstream's `MarkdownDocumentBackend` walks
//! marko's **CommonMark** AST (`_iterate_elements`) and hands docling-core a
//! very different shape: a heading or list item is created lazily when its
//! first text run arrives, a paragraph of several inline runs is an `inline`
//! group of one text item per run (each with `formatting` / `hyperlink`), a
//! code span is a `code` item, a nested list hangs off the previous item of
//! the outer list, a GFM table sits under the current parent with a
//! `RichTableCell` for every formatted cell, hard/soft line breaks merge the
//! following run into the previous text item, and every item is numbered in
//! creation order.
//!
//! This module reproduces that walk. It parses the text once more with
//! marko's GFM extension as docling configures it (docling#4488, 2.135):
//! tables, `~~strikethrough~~` and bare URLs, no task lists or footnotes;
//! rebuilds marko's element tree from the events, and ports
//! `_iterate_elements` call for call into a
//! [`docling_core::tree::ItemTree`].
//!
//! A raw HTML block is converted on its own — the HTML item tree
//! ([`super::html_tree`], no furniture inference, no `<title>` item) of the
//! block's source — and its items are inserted at its place (#1495,
//! docling#4848). Upstream instead takes the whole document on a detour as
//! soon as it holds one: the tree is exported to HTML with the raw blocks in
//! it and read back by the HTML backend, which costs every *Markdown* block
//! what that round trip does not keep. The detour is left for the one case
//! that needs it, and for that stretch of the document alone: a `<table>`
//! or list that one block opens and a later one closes with Markdown in
//! between ([`El::HtmlSpan`], [`reparse_as_html`]).

use std::collections::HashMap;

use docling_core::tree::{Formatting, ItemTree, ListMeta, TreeFlavor, TreeKind, TreeNote};
use docling_core::{Script, Table, TableCell};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Tag, TagEnd};

use super::html_tree::docling_href;
use super::markdown::unescape_entities;
use super::md_extensions::HeadingAnchors;

/// marko's element classes, as docling's walk tells them apart.
enum El {
    Document(Vec<El>),
    Heading {
        level: u8,
        /// The author's `{#id}` (#1525).
        id: Option<String>,
        children: Vec<El>,
    },
    Paragraph(Vec<El>),
    List {
        ordered: bool,
        start: u64,
        items: Vec<El>,
    },
    ListItem(Vec<El>),
    /// `Quote`, `ThematicBreak`, `LinkRefDef`, inline HTML, …: "some other
    /// element", children walked.
    Other(Vec<El>),
    /// marko's GFM `Table`: rows of cells, each cell its inline children.
    /// Row 0 is the header; the delimiter row is not one.
    Table(Vec<Vec<Vec<El>>>),
    CodeBlock {
        lang: Option<String>,
        text: String,
    },
    /// The block's source lines (marko's `HTMLBlock.body`), those of the
    /// blocks right after it included ([`join_html_blocks`]).
    HtmlBlock(String),
    /// Raw HTML blocks and the Markdown between them that are one HTML
    /// table or list ([`join_html_blocks`]).
    HtmlSpan(Vec<El>),
    /// A footnote's definition (#1523), its blocks opening with the marker.
    Footnote {
        label: String,
        children: Vec<El>,
    },
    /// `RawText` or `Literal` (an escaped character is a node of its own).
    Text(String),
    /// `InlineHTML`: walked as nothing, but for a `<br>`, a hard break.
    InlineHtml(String),
    Emphasis(Vec<El>),
    Strong(Vec<El>),
    /// docling's `_GfmStrikethrough` (`~~text~~`).
    Strike(Vec<El>),
    /// An inline HTML format tag closed in the same block (`<sub>2</sub>`,
    /// `<u>…</u>`, #1632): its content with the formatting the HTML
    /// backend gives the tag ([`group_inline_html`]).
    HtmlFormat(HtmlFmt, Vec<El>),
    Link {
        dest: String,
        children: Vec<El>,
    },
    Image {
        title: String,
        /// The destination (`![alt](dest)`), resolved to bytes under the
        /// image policy (#646).
        dest: String,
        children: Vec<El>,
    },
    CodeSpan(String),
    LineBreak {
        soft: bool,
    },
    /// A display formula that is a paragraph of its own (`$$…$$`): a
    /// `formula` item, as the LaTeX backend makes of a `displaymath`.
    Formula(String),
    /// An inline formula (`$x$`, Pandoc's `tex_math_dollars` rule, #1377):
    /// a `formula` item among the paragraph's runs — the inline group the
    /// HTML backend makes of docling#5536's `data-math-tex` span. A
    /// deliberate divergence: marko has no math, so docling keeps `$x$` as
    /// text (and its Markdown export escapes the `_` inside).
    InlineFormula(String),
}

impl El {
    fn children(&self) -> &[El] {
        match self {
            El::Document(c)
            | El::Paragraph(c)
            | El::ListItem(c)
            | El::Other(c)
            | El::HtmlSpan(c)
            | El::Emphasis(c)
            | El::Strong(c)
            | El::Strike(c)
            | El::HtmlFormat(_, c) => c,
            El::Heading { children, .. }
            | El::Footnote { children, .. }
            | El::Link { children, .. }
            | El::Image { children, .. } => children,
            El::List { items, .. } => items,
            _ => &[],
        }
    }

    /// A marko `BlockElement`: everything but inline content. An `Other`
    /// without children may be inline HTML, so it is not taken for one.
    fn is_block(&self) -> bool {
        !self.is_inline()
    }

    fn is_inline(&self) -> bool {
        matches!(
            self,
            El::Text(_)
                | El::Emphasis(_)
                | El::Strong(_)
                | El::Strike(_)
                | El::HtmlFormat(..)
                | El::Link { .. }
                | El::Image { .. }
                | El::CodeSpan(_)
                | El::LineBreak { .. }
                | El::Formula(_)
                | El::InlineFormula(_)
                | El::InlineHtml(_)
        ) || matches!(self, El::Other(c) if c.is_empty())
    }
}

/// Rebuild marko's tree from pulldown's CommonMark events.
fn parse(text: &str) -> El {
    // Neighbouring text events merge into one `RawText` — across an escape
    // too, whose offset gap is the backslash (docling#4991, see below).
    // Math on, then folded back into text except for a standalone display
    // formula and an inline one (`markdown.rs`): the text runs come out as
    // marko's.
    let options = Options::ENABLE_MATH | Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let raw = super::md_extensions::events(text, options);
    let raw = super::markdown::marko_strikethrough(raw, text);
    let raw = super::markdown::link_bare_urls(
        super::markdown::fold_math_into_text(raw, text, super::markdown::InlineMath::Keep),
        text,
    );
    let raw = super::md_extensions::footnote_markers(raw, text);
    let mut events: Vec<Event> = Vec::with_capacity(raw.len());
    let mut k = 0;
    while k < raw.len() {
        if matches!(raw[k].0, Event::Text(_)) {
            let mut merged = String::new();
            let mut end = raw[k].1.start;
            // An escape inside the run (or opening it, glued to the text
            // that follows by pulldown).
            let mut escaped = super::markdown::escaped_at(text, end);
            while let Some((Event::Text(t), range)) = raw.get(k) {
                let escape_gap =
                    range.start == end + 1 && super::markdown::escaped_at(text, range.start);
                if range.start != end && !escape_gap {
                    break;
                }
                escaped |= escape_gap;
                merged.push_str(t);
                end = range.end;
                k += 1;
            }
            // docling#4991 (#1022): marko's neighbouring `RawText` and
            // escaped `Literal` nodes are one run (`snake\_case here`). Each
            // piece is final — its `&` kept as an entity, as upstream's
            // `_text_run_piece` does — so the entity decoding every text gets
            // later leaves the run as written: `a \&amp; b` stays `a &amp; b`.
            if escaped {
                merged = merged.replace('&', "&amp;");
            }
            if !merged.is_empty() {
                events.push(Event::Text(merged.into()));
            }
        } else {
            events.push(raw[k].0.clone());
            k += 1;
        }
    }
    let mut i = 0;
    El::Document(join_html_blocks(parse_children(&events, &mut i, 0)))
}

/// How many tables and lists `html` leaves open: opening tags less closing
/// ones, comments apart.
fn open_containers(html: &str) -> i64 {
    let tag = cached_regex!(r"(?is)<!--.*?-->|<(/?)(?:table|ul|ol|dl)(?:\s[^>]*)?>");
    tag.captures_iter(html)
        .map(|c| match c.get(1).map(|slash| slash.is_empty()) {
            Some(true) => 1,
            Some(false) => -1,
            None => 0,
        })
        .sum()
}

/// The raw HTML blocks among sibling blocks that belong together. CommonMark
/// ends a block at a blank line, so one piece of markup is often several:
/// blocks with nothing between them are one, and a table or list still open
/// after that is an [`El::HtmlSpan`] up to the block that closes it, with
/// the Markdown in its cells or items. One that is never closed stays a
/// block of its own.
fn join_html_blocks(blocks: Vec<El>) -> Vec<El> {
    if !blocks.iter().any(|b| matches!(b, El::HtmlBlock(_))) {
        return blocks;
    }
    let mut joined: Vec<El> = Vec::with_capacity(blocks.len());
    for block in blocks {
        match (joined.last_mut(), block) {
            (Some(El::HtmlBlock(body)), El::HtmlBlock(next)) => {
                body.push('\n');
                body.push_str(&next);
            }
            (_, block) => joined.push(block),
        }
    }
    let opens: Vec<i64> = (joined.iter())
        .map(|b| match b {
            El::HtmlBlock(body) => open_containers(body),
            _ => 0,
        })
        .collect();
    // The blocks still open, as (index, containers open), matched like
    // parentheses — one that is never closed hides nothing after it. A span
    // is dropped for the one found around it.
    let mut open: Vec<(usize, i64)> = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (k, &n) in opens.iter().enumerate() {
        if n > 0 {
            open.push((k, n));
        }
        let mut closes = -n;
        while closes > 0 {
            let Some((from, count)) = open.last_mut() else {
                break;
            };
            let closed = closes.min(*count);
            closes -= closed;
            *count -= closed;
            if *count == 0 {
                let from = *from;
                open.pop();
                while spans.last().is_some_and(|&(inner, _)| inner >= from) {
                    spans.pop();
                }
                spans.push((from, k));
            }
        }
    }
    let mut out = Vec::with_capacity(joined.len());
    let mut spans = spans.into_iter().peekable();
    let mut blocks = joined.into_iter().enumerate();
    while let Some((k, block)) = blocks.next() {
        match spans.next_if(|&(from, _)| from == k) {
            Some((from, to)) => {
                let mut span = vec![block];
                span.extend(blocks.by_ref().take(to - from).map(|(_, b)| b));
                out.push(El::HtmlSpan(span));
            }
            None => out.push(block),
        }
    }
    out
}

/// Deepest container nesting rebuilt — `markdown.rs`'s `MAX_NESTING`
/// (markdown-it's, which docling's parser runs on): a 5 000-level list or
/// 50 000 `>` would otherwise overflow the stack here as it did there.
/// Every container counts — a list and its items both — so a list keeps 50
/// levels; that is the Markdown's depth too now that the nodes are lowered
/// from this tree (#1426; the flat walk, counting lists alone, kept 100 —
/// which this walk and the JSON writer behind it cannot follow without
/// overflowing the stack themselves).
const MAX_NESTING: u16 = 100;

fn parse_children(events: &[Event], i: &mut usize, depth: u16) -> Vec<El> {
    let mut out = Vec::new();
    while *i < events.len() {
        match &events[*i] {
            Event::End(_) => {
                *i += 1;
                break;
            }
            Event::Start(_) if depth >= MAX_NESTING => {
                super::markdown::skip_subtree(events, i);
                out.push(El::Other(Vec::new()));
            }
            Event::Start(tag) => {
                let tag = tag.clone();
                *i += 1;
                out.push(parse_container(tag, events, i, depth + 1));
            }
            Event::Text(t) => {
                out.push(El::Text(t.to_string()));
                *i += 1;
            }
            Event::Code(t) => {
                out.push(El::CodeSpan(t.to_string()));
                *i += 1;
            }
            Event::DisplayMath(t) => {
                out.push(El::Formula(t.trim().to_string()));
                *i += 1;
            }
            Event::InlineMath(t) => {
                out.push(El::InlineFormula(t.trim().to_string()));
                *i += 1;
            }
            Event::SoftBreak => {
                out.push(El::LineBreak { soft: true });
                *i += 1;
            }
            Event::HardBreak => {
                out.push(El::LineBreak { soft: false });
                *i += 1;
            }
            Event::InlineHtml(t) => {
                out.push(El::InlineHtml(t.to_string()));
                *i += 1;
            }
            // A thematic break, a footnote/task marker: marko's "other"
            // elements, with no children docling would walk.
            _ => {
                out.push(El::Other(Vec::new()));
                *i += 1;
            }
        }
    }
    group_inline_html(out)
}

/// The formatting of an inline HTML tag, as the HTML backend reads it
/// (`html_tree.rs`'s `formatting`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HtmlFmt {
    Bold,
    Italic,
    Underline,
    Strike,
    Sub,
    Super,
    /// `<code>`, `<kbd>`, `<samp>`: a code span when its content is text.
    Code,
}

/// An inline HTML tag's formatting and whether it closes: `<sub>` →
/// `(Sub, false)`, `</b>` → `(Bold, true)`; any other tag, a comment or a
/// self-closed one is `None`.
fn html_format_tag(html: &str) -> Option<(HtmlFmt, bool)> {
    let inner = html.strip_prefix('<')?.strip_suffix('>')?;
    if inner.ends_with('/') {
        return None;
    }
    let (closing, inner) = match inner.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, inner),
    };
    let end = inner
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(inner.len());
    // A closing tag carries nothing after its name but whitespace.
    let (name, rest) = (
        inner.get(..end).unwrap_or(""),
        inner.get(end..).unwrap_or(""),
    );
    if closing && !rest.trim().is_empty() {
        return None;
    }
    if !(closing || rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_whitespace())) {
        return None;
    }
    let fmt = match name.to_ascii_lowercase().as_str() {
        "b" | "strong" => HtmlFmt::Bold,
        "i" | "em" | "var" => HtmlFmt::Italic,
        "u" | "ins" => HtmlFmt::Underline,
        "s" | "del" | "strike" => HtmlFmt::Strike,
        "sub" => HtmlFmt::Sub,
        "sup" => HtmlFmt::Super,
        "code" | "kbd" | "samp" => HtmlFmt::Code,
        _ => return None,
    };
    Some((fmt, closing))
}

/// Inline HTML format tags among a block's runs, each opening tag paired
/// with the next closing one of the same name at the same level (#1632):
/// `H<sub>2</sub>O` is `H`, a subscript `2`, `O` — what the HTML backend
/// reads of the same line. CommonMark has no syntax for subscript,
/// superscript or underline, so authors write the tags. A deliberate
/// divergence: marko keeps `InlineHTML` as nothing, so docling drops the
/// formatting (docling#5204, an open PR, adds it). A tag left unpaired —
/// opened in one block and closed in another, or never closed — stays as
/// it was, walked as nothing. A code tag whose content is text alone is a
/// code span, as `` `code` `` is; one holding markup keeps its runs.
fn group_inline_html(mut out: Vec<El>) -> Vec<El> {
    if !out
        .iter()
        .any(|el| matches!(el, El::InlineHtml(t) if html_format_tag(t).is_some()))
    {
        return out;
    }
    let mut k = 0;
    while k < out.len() {
        let open = match &out[k] {
            El::InlineHtml(t) => html_format_tag(t).filter(|(_, closing)| !closing),
            _ => None,
        };
        let Some((fmt, _)) = open else {
            k += 1;
            continue;
        };
        let El::InlineHtml(open_tag) = &out[k] else {
            unreachable!()
        };
        let name = tag_name(open_tag);
        // The matching close: nesting of the same tag counted.
        let mut depth = 0usize;
        let mut close = None;
        for (j, el) in out.iter().enumerate().skip(k + 1) {
            let El::InlineHtml(t) = el else { continue };
            if tag_name(t) != name {
                continue;
            }
            match html_format_tag(t) {
                Some((_, false)) => depth += 1,
                Some((_, true)) if depth == 0 => {
                    close = Some(j);
                    break;
                }
                Some((_, true)) => depth -= 1,
                None => {}
            }
        }
        let Some(close) = close else {
            k += 1;
            continue;
        };
        let inner: Vec<El> = out.drain(k + 1..close).collect();
        // The open tag stays at `k`, the close is now at `k + 1`.
        out.remove(k + 1);
        let inner = group_inline_html(inner);
        out[k] = if fmt == HtmlFmt::Code && inner.iter().all(|el| matches!(el, El::Text(_))) {
            let text: String = (inner.iter())
                .map(|el| match el {
                    El::Text(t) => unescape_entities(t),
                    _ => String::new(),
                })
                .collect();
            El::CodeSpan(text)
        } else {
            El::HtmlFormat(fmt, inner)
        };
        k += 1;
    }
    out
}

/// An HTML tag's name, lowercased (`</SUB>` → `sub`).
fn tag_name(html: &str) -> String {
    let inner = html.trim_start_matches('<').trim_start_matches('/');
    let end = inner
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(inner.len());
    inner.get(..end).unwrap_or("").to_ascii_lowercase()
}

impl HtmlFmt {
    /// The tag's formatting laid over the runs' own.
    fn apply(self, formatting: &mut Option<Formatting>) {
        if self == HtmlFmt::Code {
            return;
        }
        let f = formatting.get_or_insert_with(Formatting::default);
        match self {
            HtmlFmt::Bold => f.bold = true,
            HtmlFmt::Italic => f.italic = true,
            HtmlFmt::Underline => f.underline = true,
            HtmlFmt::Strike => f.strikethrough = true,
            HtmlFmt::Sub => f.script = Script::Sub,
            HtmlFmt::Super => f.script = Script::Super,
            HtmlFmt::Code => {}
        }
    }
}

fn parse_container(tag: Tag, events: &[Event], i: &mut usize, depth: u16) -> El {
    match tag {
        Tag::Paragraph => El::Paragraph(parse_children(events, i, depth)),
        Tag::Heading { level, id, .. } => El::Heading {
            level: heading_level(level),
            id: id.map(|id| id.to_string()),
            children: parse_children(events, i, depth),
        },
        Tag::List(start) => El::List {
            ordered: start.is_some(),
            start: start.unwrap_or(1),
            items: parse_children(events, i, depth),
        },
        // marko always wraps an item's text in a `Paragraph`; pulldown puts a
        // tight item's inline content straight under the item.
        Tag::Item => {
            let children = parse_children(events, i, depth);
            let mut wrapped: Vec<El> = Vec::new();
            let mut para: Vec<El> = Vec::new();
            for child in children {
                if child.is_inline() {
                    para.push(child);
                } else {
                    if !para.is_empty() {
                        wrapped.push(El::Paragraph(std::mem::take(&mut para)));
                    }
                    wrapped.push(child);
                }
            }
            if !para.is_empty() {
                wrapped.push(El::Paragraph(para));
            }
            El::ListItem(join_html_blocks(wrapped))
        }
        Tag::BlockQuote(_) => El::Other(join_html_blocks(parse_children(events, i, depth))),
        Tag::FootnoteDefinition(label) => El::Footnote {
            label: label.to_string(),
            children: join_html_blocks(parse_children(events, i, depth)),
        },
        Tag::CodeBlock(kind) => {
            let lang = match kind {
                CodeBlockKind::Fenced(info) => {
                    let lang = info.split_whitespace().next().unwrap_or("");
                    (!lang.is_empty()).then(|| lang.to_string())
                }
                CodeBlockKind::Indented => None,
            };
            let mut code = String::new();
            while *i < events.len() && !matches!(events[*i], Event::End(TagEnd::CodeBlock)) {
                if let Event::Text(t) = &events[*i] {
                    code.push_str(t);
                }
                *i += 1;
            }
            *i += 1;
            El::CodeBlock { lang, text: code }
        }
        Tag::HtmlBlock => {
            let mut body = String::new();
            while *i < events.len() && !matches!(events[*i], Event::End(TagEnd::HtmlBlock)) {
                if let Event::Html(t) | Event::Text(t) = &events[*i] {
                    body.push_str(t);
                }
                *i += 1;
            }
            *i += 1;
            El::HtmlBlock(body)
        }
        Tag::Emphasis => El::Emphasis(parse_children(events, i, depth)),
        Tag::Strong => El::Strong(parse_children(events, i, depth)),
        Tag::Strikethrough => El::Strike(parse_children(events, i, depth)),
        // pulldown's GFM rows already hold the header's width of cells, a
        // short row padded and a long one cut, as marko's `TableRow.parse`.
        Tag::Table(_) => {
            let mut rows: Vec<Vec<Vec<El>>> = Vec::new();
            while *i < events.len() {
                match &events[*i] {
                    Event::Start(Tag::TableHead | Tag::TableRow) => {
                        rows.push(Vec::new());
                        *i += 1;
                    }
                    Event::Start(Tag::TableCell) => {
                        *i += 1;
                        let cell = parse_children(events, i, depth);
                        if let Some(row) = rows.last_mut() {
                            row.push(cell);
                        }
                    }
                    Event::End(TagEnd::Table) => {
                        *i += 1;
                        break;
                    }
                    _ => *i += 1,
                }
            }
            El::Table(rows)
        }
        // marko's `AutoLink` (`<https://…>`, `<me@x.y>`, a GFM bare URL) is a
        // link like any other since docling#4791 (#773).
        Tag::Link {
            link_type,
            dest_url,
            ..
        } => El::Link {
            dest: super::markdown::link_dest(link_type, &dest_url),
            children: parse_children(events, i, depth),
        },
        Tag::Image {
            title, dest_url, ..
        } => El::Image {
            title: title.to_string(),
            dest: dest_url.to_string(),
            children: parse_children(events, i, depth),
        },
        _ => El::Other(parse_children(events, i, depth)),
    }
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// `_only_plain_line_breaks`: text runs joined only by line breaks, with at
/// least one break — content the pending-line-break merge handles alone, so
/// no `inline` group is opened for it.
fn only_plain_line_breaks(children: &[El]) -> bool {
    // An inline `<br>` counts as a break (docling#5275).
    let is_break = |c: &El| match c {
        El::LineBreak { .. } => true,
        El::InlineHtml(t) => super::markdown::is_html_break(t),
        _ => false,
    };
    children.iter().any(is_break)
        && children
            .iter()
            .all(|c| matches!(c, El::Text(_)) || is_break(c))
}

/// Whether a block's inline content is several runs, which an `inline`
/// group holds. docling counts the direct children, so a line that is
/// wholly bold, italic or a link counts as one run however many it has
/// inside, and each of those became a block of its own (#1497,
/// docling#4399): look through a wrapper that is the only child. A code
/// span or formula that is all of the block is in a group as well (#1501,
/// docling#6042): it is inline content — no code block, no display formula —
/// and a heading or list item that took its text would lose its kind.
fn is_inline_group(mut children: &[El]) -> bool {
    while let [El::Emphasis(inner)
    | El::Strong(inner)
    | El::Strike(inner)
    | El::HtmlFormat(_, inner)
    | El::Link {
        children: inner, ..
    }] = children
    {
        children = inner;
    }
    match children {
        [El::CodeSpan(t) | El::InlineFormula(t)] => !t.trim().is_empty(),
        _ => children.len() > 1 && !only_plain_line_breaks(children),
    }
}

/// `_cell_plain_text`: a cell's text with its markers dropped — a code
/// span literal, other text unescaped, a link's or an image's text kept. A
/// `<br>` — the only way to break a line in a GFM cell — is a line break
/// there as in a paragraph and any other inline tag is dropped (#1500);
/// docling keeps both as text (docling#6118).
fn cell_plain_text(el: &El, out: &mut String) {
    match el {
        El::Text(t) => out.push_str(&unescape_entities(t)),
        El::InlineHtml(t) if super::markdown::is_html_break(t) => out.push('\n'),
        // No cell holds one; a heading or a footnote does.
        El::LineBreak { soft } => out.push(if *soft { ' ' } else { '\n' }),
        El::CodeSpan(t) => out.push_str(t),
        El::Formula(t) => {
            out.push_str("$$");
            out.push_str(t);
            out.push_str("$$");
        }
        El::InlineFormula(t) => {
            out.push('$');
            out.push_str(t);
            out.push('$');
        }
        other => other
            .children()
            .iter()
            .for_each(|c| cell_plain_text(c, out)),
    }
}

/// A footnote's plain text, what a Pandoc `Note` holds: a blank line between
/// its blocks, a link's address after its text where it has one of its own
/// (docling#5951).
fn note_text(blocks: &[El]) -> String {
    fn inline(el: &El, out: &mut String) {
        match el {
            El::Link { dest, children } => {
                let mut text = String::new();
                children.iter().for_each(|c| inline(c, &mut text));
                out.push_str(&text);
                if !text.is_empty() && !dest.trim_start_matches("mailto:").contains(&text) {
                    out.push_str(&format!(" ({dest})"));
                }
            }
            El::Emphasis(c) | El::Strong(c) | El::Strike(c) | El::HtmlFormat(_, c) => {
                c.iter().for_each(|c| inline(c, out))
            }
            other => cell_plain_text(other, out),
        }
    }
    let mut texts: Vec<String> = Vec::new();
    for block in blocks {
        let text = match block {
            El::Paragraph(c) | El::Heading { children: c, .. } => {
                let mut text = String::new();
                c.iter().for_each(|c| inline(c, &mut text));
                text
            }
            El::CodeBlock { text, .. } => code_block_text(text).to_string(),
            El::Table(rows) => (rows.iter())
                .map(|row| {
                    let cells = row.iter().map(|cell| {
                        let mut text = String::new();
                        cell.iter().for_each(|c| inline(c, &mut text));
                        text
                    });
                    cells.collect::<Vec<_>>().join(" | ")
                })
                .collect::<Vec<_>>()
                .join("\n"),
            El::HtmlBlock(_) => String::new(),
            other => note_text(other.children()),
        };
        if !text.trim().is_empty() {
            texts.push(text.trim().to_string());
        }
    }
    texts.join("\n\n")
}

/// A footnote defined: its label, its text, and the items made of it.
struct Note {
    label: String,
    text: String,
    items: std::ops::Range<usize>,
}

/// `_cell_has_rich_content`: the cell holds emphasis, a code span, a link,
/// an image or a strikethrough, at any depth.
fn is_rich(el: &El) -> bool {
    matches!(
        el,
        El::Strong(_)
            | El::Emphasis(_)
            | El::CodeSpan(_)
            | El::InlineFormula(_)
            | El::Link { .. }
            | El::Image { .. }
            | El::Strike(_)
            | El::HtmlFormat(..)
    ) || el.children().iter().any(is_rich)
}

/// A code block's text: its lines as written but for the blank ones around
/// them — docling's `re.sub(r"\A(?:[ \t]*\r?\n)+", "", code).rstrip()`
/// (docling#4487 / #4543, #1498). Trimming it whole took the indentation of
/// the first line alone, and the lines no longer lined up.
fn code_block_text(code: &str) -> &str {
    let mut rest = code;
    while let Some((line, after)) = rest.split_once('\n') {
        if !line.trim().is_empty() {
            break;
        }
        rest = after;
    }
    rest.trim_end()
}

/// A lazily created container, made when its first text run arrives.
enum Pending {
    Heading(u8, Option<String>),
    ListItem { enumerated: bool, marker: String },
}

struct Walker<'a> {
    /// Resolves an image's destination to its bytes (#646).
    images: &'a dyn super::images::ImageResolver,
    tree: ItemTree,
    pending_hard_breaks: usize,
    pending_soft_break: bool,
    /// Walking a stretch of the document that is read back as HTML
    /// ([`reparse_as_html`]): a raw HTML block is a marked `code` item.
    detour: bool,
    html_blocks: usize,
    creation_stack: Vec<Pending>,
    list_ordered: HashMap<usize, bool>,
    list_start: HashMap<usize, u64>,
    list_counter: HashMap<usize, u64>,
    list_last_item: HashMap<usize, usize>,
    anchors: HeadingAnchors,
    notes: Vec<Note>,
    /// The tables so far, for a rich cell's group name (#1620).
    tables: docling_core::tree::TableTally,
}

/// docling's `_START_MARKER` / `_STOP_MARKER` around a raw HTML block.
const HTML_START: &str = "#_#_DOCLING_DOC_MD_HTML_EXPORT_START_#_#";
const HTML_STOP: &str = "#_#_DOCLING_DOC_MD_HTML_EXPORT_STOP_#_#";

/// Build docling's item tree for a Markdown document.
pub(super) fn build_tree(text: &str, images: &dyn super::images::ImageResolver) -> ItemTree {
    let root = parse(text);
    let mut w = Walker::new(images, false);
    reserve_ids(&root, &mut w.anchors);
    w.iterate(&root, None, None, None);
    w.place_notes();
    w.tree.flavor = TreeFlavor::Markdown;
    keep_source_hrefs(&root, &mut w.tree);
    w.tree
}

/// The identifiers the author gave: none of them is made up for a heading
/// before it.
fn reserve_ids(el: &El, anchors: &mut HeadingAnchors) {
    if let El::Heading { id: Some(id), .. } = el {
        anchors.reserve(id);
    }
    el.children().iter().for_each(|c| reserve_ids(c, anchors));
}

/// Give every linked item the destination its link was written with, where
/// docling's reading of it ([`docling_href`]) changed it
/// ([`docling_core::tree::TreeItem::href_source`]). The items are matched
/// to the links by that reading, so an address the document writes in two
/// ways (`https://e.org` here, `https://e.org/` there) keeps docling's one
/// form for both rather than one author's form for the wrong link.
fn keep_source_hrefs(root: &El, tree: &mut ItemTree) {
    /// docling's reading → the one way the document wrote it (`None`: more
    /// than one).
    fn links(el: &El, out: &mut HashMap<String, Option<String>>) {
        if let El::Link { dest, .. } = el {
            if !super::odf::malformed_link(dest) {
                out.entry(docling_href(dest))
                    .and_modify(|written| {
                        if written.as_deref() != Some(dest.as_str()) {
                            *written = None;
                        }
                    })
                    .or_insert_with(|| Some(dest.clone()));
            }
        }
        if let El::Table(rows) = el {
            for cell in rows.iter().flatten() {
                for child in cell {
                    links(child, out);
                }
            }
        }
        for child in el.children() {
            links(child, out);
        }
    }
    let mut written = HashMap::new();
    links(root, &mut written);
    let written: HashMap<String, String> = written
        .into_iter()
        .filter_map(|(read, source)| Some((read, source?)))
        .filter(|(read, source)| read != source)
        .collect();
    if written.is_empty() {
        return;
    }
    for item in &mut tree.items {
        let hyperlink = match &item.kind {
            TreeKind::Text { hyperlink, .. } | TreeKind::Code { hyperlink, .. } => hyperlink,
            _ => continue,
        };
        if let Some(source) = hyperlink.as_ref().and_then(|h| written.get(h)) {
            item.href_source = Some(source.clone());
        }
    }
}

/// The key prefix of a picture's `<img src>` in the detour's HTML: upstream's
/// `data:application/x-docling-md-picture,{hash}/`. The hash only keeps the
/// source's own markup from colliding with a key; one constant does that.
const PICTURE_KEY: &str = "data:application/x-docling-md-picture,docling-rs/";

/// Upstream's `convert` past the walk when it met a raw HTML block, here for
/// one [`El::HtmlSpan`]: the tree exported to HTML (docling's
/// `serialize_markdown_for_html`, every picture an `<img>` keyed by its
/// `self_ref`), each block's markers cut together with the `<pre><code>` the
/// code item rendered as (a count other than the blocks' is upstream's
/// internal error: `None`), and the HTML backend's tree over the result, the
/// pictures resolved back through the keys.
fn reparse_as_html(
    tree: ItemTree,
    blocks: usize,
    images: &dyn super::images::ImageResolver,
) -> Option<ItemTree> {
    let pictures: HashMap<String, Option<docling_core::PictureImage>> = {
        let mut out = HashMap::new();
        let mut n = 0usize;
        for item in &tree.items {
            if let TreeKind::Picture { image, .. } = &item.kind {
                out.insert(
                    format!("{PICTURE_KEY}#/pictures/{n}"),
                    image.as_deref().cloned(),
                );
                n += 1;
            }
        }
        out
    };
    let mut doc = docling_core::DoclingDocument::new("");
    doc.tree = Some(tree);
    let html = docling_core::to_html_with_picture_refs(&doc, PICTURE_KEY, HTML_START);
    let start = regex::Regex::new(&format!(r"<pre>\s*<code>\s*{HTML_START}")).ok()?;
    let stop = regex::Regex::new(&format!(r"{HTML_STOP}\s*</code>\s*</pre>")).ok()?;
    if start.find_iter(&html).count() != blocks || stop.find_iter(&html).count() != blocks {
        return None;
    }
    // A formula is exported as MathML with its TeX in an `<annotation>`; the
    // HTML backend reads the text of both. Its own form of an inline formula
    // is docling#5536's `data-math-tex` span.
    let math = cached_regex!(
        r#"(?s)<math\b[^>]*>.*?<annotation encoding="application/x-tex">(.*?)</annotation></semantics></math>"#
    );
    let html = math.replace_all(&html, |c: &regex::Captures| {
        let tex = &c[1];
        format!(
            "<span data-math-tex=\"{}\">{tex}</span>",
            tex.replace('"', "&quot;")
        )
    });
    let html = start.replace_all(&html, "");
    let html = stop.replace_all(&html, "");
    struct Keys<'a> {
        pictures: HashMap<String, Option<docling_core::PictureImage>>,
        images: &'a dyn super::images::ImageResolver,
    }
    impl super::images::ImageResolver for Keys<'_> {
        fn resolve(&self, src: &str) -> Option<docling_core::PictureImage> {
            match self.pictures.get(src) {
                Some(image) => image.clone(),
                // The original HTML's own images keep the normal policy.
                None => self.images.resolve(src),
            }
        }
    }
    let keys = Keys { pictures, images };
    let parsed = super::html::parse_html_document(&html);
    Some(super::html_tree::build_tree(&parsed, &keys, false, false))
}

/// Make an HTML item tree ready to stand inside another document — a raw HTML
/// block in Markdown, a DOCX's HTML chunk (#1520) — its items marked as the
/// HTML backend's own. They stand as Markdown's do: a heading does not hold
/// what follows it, only the group of its own runs, and there is no `section`
/// group for a skipped heading level. A list group without an item is what a
/// `<ul>` that never closes leaves.
pub(super) fn flatten_html(html: &mut ItemTree) {
    // The block numbering (#903) is an HTML document's, not a block's.
    html.blocks.clear();
    html.containers.clear();
    for item in &mut html.items {
        item.block = None;
    }
    html.wrap_misplaced_list_items();
    let mut body = Vec::new();
    let mut stack: Vec<usize> = html.body.iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        let empty = html.items[id].children.is_empty();
        match &html.items[id].kind {
            TreeKind::Group { label, name }
                if label == "section" && name.starts_with("header-") =>
            {
                html.items[id].deleted = true;
                let below = std::mem::take(&mut html.items[id].children);
                stack.extend(below.into_iter().rev());
                continue;
            }
            TreeKind::Group { label, .. } if label == "list" && empty => {
                html.items[id].deleted = true;
                continue;
            }
            _ => body.push(id),
        }
        let own_runs = match &html.items[id].kind {
            TreeKind::Text { label, text, .. } if label == "title" || label == "section_header" => {
                let first = html.items[id].children.first().copied();
                usize::from(
                    text.is_empty()
                        && first.is_some_and(|c| {
                            matches!(&html.items[c].kind,
                                TreeKind::Group { label, .. } if label == "inline")
                        }),
                )
            }
            _ => continue,
        };
        let below = html.items[id].children.split_off(own_runs);
        stack.extend(below.into_iter().rev());
    }
    for &id in &body {
        html.items[id].parent = None;
        html.items[id].flavor = Some(TreeFlavor::Html);
    }
    html.body = body;
}

fn text_kind(
    label: &str,
    text: &str,
    formatting: Option<Formatting>,
    hyperlink: Option<&str>,
    list: Option<ListMeta>,
    level: Option<u8>,
) -> TreeKind {
    TreeKind::Text {
        label: label.into(),
        text: text.into(),
        orig: None,
        formatting,
        hyperlink: hyperlink.map(str::to_string),
        level,
        list,
    }
}

impl<'a> Walker<'a> {
    fn new(images: &'a dyn super::images::ImageResolver, detour: bool) -> Self {
        Walker {
            images,
            tree: ItemTree {
                // The runs keep their boundary whitespace (schema 1.11.0,
                // #997).
                inline_whitespace: true,
                ..ItemTree::default()
            },
            pending_hard_breaks: 0,
            pending_soft_break: false,
            detour,
            html_blocks: 0,
            creation_stack: Vec::new(),
            list_ordered: HashMap::new(),
            list_start: HashMap::new(),
            list_counter: HashMap::new(),
            list_last_item: HashMap::new(),
            anchors: HeadingAnchors::default(),
            notes: Vec::new(),
            tables: Default::default(),
        }
    }

    /// A footnote's blocks as items like any other, its paragraphs `footnote`
    /// items (docling#5951, which has one plain item per note).
    fn footnote(&mut self, label: &str, blocks: &[El], parent: Option<usize>) {
        let start = self.tree.items.len();
        for block in blocks {
            self.iterate(block, parent, None, None);
        }
        let end = self.tree.items.len();
        for id in start..end {
            let owner = self.tree.items[id].parent;
            let run = owner != parent
                && owner.is_some_and(|g| {
                    self.tree.items[g].parent == parent
                        && matches!(&self.tree.items[g].kind,
                            TreeKind::Group { label, .. } if label == "inline")
                });
            if owner != parent && !run {
                continue;
            }
            if let TreeKind::Text { label, .. } = &mut self.tree.items[id].kind {
                if label == "text" {
                    *label = "footnote".into();
                }
            }
        }
        let text = note_text(blocks);
        let marker = format!("[^{label}]:");
        self.notes.push(Note {
            label: label.to_lowercase(),
            text: (text.strip_prefix(&marker).unwrap_or(&text))
                .trim_start()
                .to_string(),
            items: start..end,
        });
    }

    /// Hang each footnote on the text items that refer to it, for the Pandoc
    /// AST's `Note` (as `docx_tree.rs` does, #538). One referred to only
    /// where no item holds the text — a plain table cell — stays a block.
    fn place_notes(&mut self) {
        let notes = std::mem::take(&mut self.notes);
        if notes.is_empty() {
            return;
        }
        let reference = cached_regex!(r"\[\^([^\]\s]+)\]");
        let mut called = vec![false; notes.len()];
        for id in 0..self.tree.items.len() {
            if notes.iter().any(|n| n.items.contains(&id)) {
                continue;
            }
            let item = &mut self.tree.items[id];
            let TreeKind::Text { label, text, .. } = &item.kind else {
                continue;
            };
            if item.deleted || matches!(label.as_str(), "formula" | "caption") {
                continue;
            }
            for found in reference.captures_iter(text) {
                let (Some(whole), Some(name)) = (found.get(0), found.get(1)) else {
                    continue;
                };
                let name = name.as_str().to_lowercase();
                let Some(n) = notes.iter().position(|n| n.label == name) else {
                    continue;
                };
                called[n] = true;
                let before = text.get(..whole.start()).unwrap_or_default();
                item.notes.push(TreeNote {
                    offset: before.chars().count(),
                    text: notes[n].text.clone(),
                    marker: whole.as_str().chars().count(),
                });
            }
        }
        for (note, _) in notes.iter().zip(&called).filter(|(_, called)| **called) {
            for id in note.items.clone() {
                self.tree.items[id].note_body = true;
            }
        }
    }

    /// Insert what the HTML backend made of raw HTML under `parent`, marked
    /// as its own.
    fn insert_html(&mut self, mut html: ItemTree, parent: Option<usize>) {
        flatten_html(&mut html);
        self.tree.append_under(html, parent);
    }

    /// `_parse_gfm_table`: the table under the current parent, then its
    /// cells row by row — row 0 the column header, each cell's text its
    /// stripped plain text. A formatted cell is a `RichTableCell`: its runs
    /// are walked into an `inline` group under a `rich_cell_group_*` group of
    /// the table, both dropped again when no item came of them.
    fn table(&mut self, rows: &[Vec<Vec<El>>], parent: Option<usize>) {
        let Some(width) = rows.first().map(Vec::len) else {
            return;
        };
        let table_id = self.tree.add(
            parent,
            None,
            TreeKind::Table {
                footnotes: Vec::new(),
                table: Box::new(Table::default()),
                rich_cells: Vec::new(),
                captions: Vec::new(),
            },
        );
        // A running count, not a walk over the tree per table (#1620).
        let index = self.tables.count(&self.tree) - 1;
        let mut grid: Vec<Vec<String>> = Vec::with_capacity(rows.len());
        let mut cells = Vec::new();
        let mut rich = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            let mut texts = Vec::with_capacity(width);
            for c in 0..width {
                let content = row.get(c).map(Vec::as_slice).unwrap_or_default();
                let mut text = String::new();
                content.iter().for_each(|el| cell_plain_text(el, &mut text));
                let text = text.trim().to_string();
                if content.iter().any(is_rich) {
                    let group = self.tree.add(
                        Some(table_id),
                        None,
                        TreeKind::Group {
                            label: "unspecified".into(),
                            name: format!("rich_cell_group_{index}_{c}_{r}"),
                        },
                    );
                    let inline = self.tree.add(
                        Some(group),
                        None,
                        TreeKind::Group {
                            label: "inline".into(),
                            name: "group".into(),
                        },
                    );
                    let mut items = 0;
                    self.pending_hard_breaks = 0;
                    for el in content {
                        self.cell_inline(el, inline, &mut items, None, None);
                    }
                    // A `<br>` at the cell's end breaks nothing.
                    self.pending_hard_breaks = 0;
                    if items > 0 {
                        rich.push((r, c, group));
                    } else {
                        self.tree.delete(inline);
                        self.tree.delete(group);
                    }
                }
                cells.push(TableCell {
                    text: text.clone(),
                    bbox: None,
                    start_row: r,
                    start_col: c,
                    row_span: 1,
                    col_span: 1,
                    column_header: r == 0,
                    row_header: false,
                    row_section: false,
                });
                texts.push(text);
            }
            grid.push(texts);
        }
        if let TreeKind::Table {
            table, rich_cells, ..
        } = &mut self.tree.items[table_id].kind
        {
            **table = Table {
                rows: grid,
                cells: Some(cells),
                ..Table::default()
            };
            *rich_cells = rich;
        }
    }

    /// The picture of an image, under `parent`: its pixels when the image
    /// policy reads `dest`, else the address, which used to be lost (#1524).
    fn picture(&mut self, parent: Option<usize>, dest: &str) -> usize {
        let image = self.images.resolve(dest);
        let unread = image.is_none();
        let pic = self.tree.add(
            parent,
            None,
            TreeKind::Picture {
                captions: Vec::new(),
                image: image.map(Box::new),
                extra_classes: Vec::new(),
                classification: None,
                description: None,
                confidence: None,
                chart: None,
                dpi: None,
            },
        );
        // A `data:` URI is no address but the image, and not a readable one.
        let inline = (dest.get(..5)).is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"));
        if unread && !dest.is_empty() && !inline {
            self.tree.items[pic].image_source = Some(dest.to_string());
        }
        pic
    }

    /// An image's `"title"` as a caption item under its picture, listed in
    /// the picture's `captions` (docling#5272); nothing for an empty title.
    fn caption_picture(
        &mut self,
        pic: usize,
        title: &str,
        formatting: Option<Formatting>,
        hyperlink: Option<&str>,
    ) {
        if title.is_empty() {
            return;
        }
        let kind = text_kind(
            "caption",
            &unescape_entities(title),
            formatting,
            hyperlink,
            None,
            None,
        );
        let cap = self.tree.add(Some(pic), None, kind);
        if let TreeKind::Picture { captions, .. } = &mut self.tree.items[pic].kind {
            captions.push(cap);
        }
    }

    /// `_iterate_cell_inline`: one inline node of a rich cell, as items of
    /// the cell's `inline` group — every run its own text (no line-break
    /// merging), a code span a `code` item, an image a picture with its
    /// title caption under it (its alt text is not walked). A `<br>` between
    /// runs is a hard break as in a paragraph (#1500): it opens the next text
    /// run, or is a plain run of its own ahead of a code span or a formula.
    /// `items` counts what was made.
    fn cell_inline(
        &mut self,
        el: &El,
        parent: usize,
        items: &mut usize,
        mut formatting: Option<Formatting>,
        mut hyperlink: Option<String>,
    ) {
        match el {
            El::Text(raw) | El::Formula(raw) => {
                // A text run keeps its raw fragment (docling#3891): marko
                // trimmed the cell's edges, whitespace-only runs between
                // formatted runs are significant.
                let text = match el {
                    El::Formula(_) => format!("$${}$$", raw.trim()),
                    _ => unescape_entities(raw),
                };
                if !text.is_empty() {
                    let text = format!("{}{text}", self.take_cell_break(*items));
                    let kind =
                        text_kind("text", &text, formatting, hyperlink.as_deref(), None, None);
                    self.tree.add(Some(parent), None, kind);
                    *items += 1;
                }
                return;
            }
            El::InlineFormula(latex) => {
                if !latex.is_empty() {
                    self.cell_break_run(parent, items);
                    let kind = text_kind(
                        "formula",
                        latex,
                        formatting,
                        hyperlink.as_deref(),
                        None,
                        None,
                    );
                    self.tree.add(Some(parent), None, kind);
                    *items += 1;
                }
                return;
            }
            El::CodeSpan(code) => {
                if !code.trim().is_empty() {
                    self.cell_break_run(parent, items);
                    self.tree.add(
                        Some(parent),
                        None,
                        TreeKind::Code {
                            text: code.clone(),
                            orig: None,
                            language: None,
                            formatting,
                            hyperlink,
                            captions: Vec::new(),
                        },
                    );
                    *items += 1;
                }
                return;
            }
            El::InlineHtml(t) => {
                if super::markdown::is_html_break(t) {
                    self.pending_hard_breaks += 1;
                }
                return;
            }
            El::Image { title, dest, .. } => {
                // A picture is a block of the cell: no break before it.
                self.pending_hard_breaks = 0;
                // The picture, then its title caption under it (docling#5272,
                // #1184), as in a paragraph.
                let pic = self.picture(Some(parent), dest);
                self.caption_picture(pic, title, None, None);
                *items += 1;
                return;
            }
            El::Strong(_) => formatting.get_or_insert_with(Formatting::default).bold = true,
            El::Emphasis(_) => formatting.get_or_insert_with(Formatting::default).italic = true,
            El::Strike(_) => {
                formatting
                    .get_or_insert_with(Formatting::default)
                    .strikethrough = true
            }
            El::HtmlFormat(fmt, _) => fmt.apply(&mut formatting),
            // A malformed or empty target is no link (docling#5462).
            El::Link { dest, .. } => {
                hyperlink = (!super::odf::malformed_link(dest)).then(|| docling_href(dest))
            }
            _ => {}
        }
        for child in el.children() {
            self.cell_inline(child, parent, items, formatting, hyperlink.clone());
        }
    }

    /// The pending breaks of a rich cell as the newlines before its next run;
    /// none before the first.
    fn take_cell_break(&mut self, items: usize) -> String {
        let breaks = std::mem::take(&mut self.pending_hard_breaks);
        "\n".repeat(if items > 0 { breaks } else { 0 })
    }

    /// [`Self::take_cell_break`] ahead of a code span or a formula, whose own
    /// text never holds the break: a plain run of its own.
    fn cell_break_run(&mut self, parent: usize, items: &mut usize) {
        let sep = self.take_cell_break(*items);
        if !sep.is_empty() {
            let kind = text_kind("text", &sep, None, None, None, None);
            self.tree.add(Some(parent), None, kind);
            *items += 1;
        }
    }

    fn create_list_item(
        &mut self,
        parent: Option<usize>,
        text: &str,
        enumerated: bool,
        marker: &str,
        formatting: Option<Formatting>,
        hyperlink: Option<&str>,
    ) -> usize {
        self.tree.add(
            parent,
            None,
            text_kind(
                "list_item",
                text,
                formatting,
                hyperlink,
                Some(ListMeta {
                    enumerated,
                    marker: marker.to_string(),
                }),
                None,
            ),
        )
    }

    /// `_create_heading_item`: level 1 is docling's `title`, deeper ones a
    /// `section_header` of level − 1.
    fn create_heading_item(
        &mut self,
        parent: Option<usize>,
        text: &str,
        level: u8,
        anchor: Option<String>,
        formatting: Option<Formatting>,
        hyperlink: Option<&str>,
    ) -> usize {
        let kind = if level == 1 {
            text_kind("title", text, formatting, hyperlink, None, None)
        } else {
            text_kind(
                "section_header",
                text,
                formatting,
                hyperlink,
                None,
                Some(level - 1),
            )
        };
        let id = self.tree.add(parent, None, kind);
        self.tree.items[id].anchors = anchor.into_iter().collect();
        id
    }

    /// `_flush_creation_stack`: create the pending items, innermost last, with
    /// the run's text; a list item becomes the parent for what follows.
    fn flush_creation_stack(
        &mut self,
        snippet: &str,
        mut parent: Option<usize>,
        formatting: Option<Formatting>,
        hyperlink: Option<&str>,
    ) -> Option<usize> {
        while let Some(pending) = self.creation_stack.pop() {
            match pending {
                Pending::ListItem { enumerated, marker } => {
                    let parent_ref = parent;
                    let item = self.create_list_item(
                        parent, snippet, enumerated, &marker, formatting, hyperlink,
                    );
                    parent = Some(item);
                    if let Some(p) = parent_ref {
                        self.list_last_item.insert(p, item);
                        *self.list_counter.entry(p).or_insert(0) += 1;
                    }
                }
                Pending::Heading(level, anchor) => {
                    // Not kept as the parent: marko does not nest a section's
                    // content under its heading.
                    self.create_heading_item(parent, snippet, level, anchor, formatting, hyperlink);
                }
            }
        }
        parent
    }

    /// `_iterate_elements`.
    fn iterate(
        &mut self,
        el: &El,
        mut parent: Option<usize>,
        mut formatting: Option<Formatting>,
        mut hyperlink: Option<String>,
    ) {
        // A line break only joins runs of the same paragraph (docling#4525):
        // no break pending at a block survives into it.
        if el.is_block() {
            self.pending_hard_breaks = 0;
            self.pending_soft_break = false;
        }
        // The payloads below this size were pushed by enclosing elements.
        let stack_size = self.creation_stack.len();
        match el {
            El::Footnote { label, children } => {
                self.footnote(label, children, parent);
                return;
            }
            El::Heading {
                level,
                id,
                children,
            } if !children.is_empty() => {
                // Where the document's internal links lead (#1525): shown on
                // the Pandoc path, docling's model has no slot for it.
                let anchor = id.clone().or_else(|| {
                    let mut text = String::new();
                    children.iter().for_each(|c| cell_plain_text(c, &mut text));
                    self.anchors.of(&text)
                });
                // Runs joined only by breaks merge into the heading's own
                // text (docling#5275's `_only_plain_line_breaks`).
                if is_inline_group(children) {
                    // The inline group is created further down, under it.
                    parent = Some(self.create_heading_item(
                        parent,
                        "",
                        *level,
                        anchor,
                        formatting,
                        hyperlink.as_deref(),
                    ));
                } else {
                    self.creation_stack.push(Pending::Heading(*level, anchor));
                }
            }
            El::List {
                ordered,
                start,
                items,
            } => {
                let has_non_empty = items
                    .iter()
                    .any(|i| matches!(i, El::ListItem(c) if !c.is_empty()));
                if has_non_empty {
                    let group = self.tree.add(
                        parent,
                        None,
                        TreeKind::Group {
                            label: "list".into(),
                            name: "list".into(),
                        },
                    );
                    self.list_ordered.insert(group, *ordered);
                    if *ordered {
                        self.list_start.insert(group, *start);
                    }
                    parent = Some(group);
                }
            }
            // Every item of a list that has a group is made, whatever it
            // opens with: docling makes one only for a first paragraph, so an
            // item starting with a code block, a table, a quote or a sub-list
            // — or holding nothing — vanished, its blocks read as the item's
            // before it, and the items after it were renumbered (#1499,
            // docling#6217 / #5255).
            El::ListItem(children) => {
                if let Some((p, enumerated)) =
                    parent.and_then(|p| Some((p, *self.list_ordered.get(&p)?)))
                {
                    let mut marker = String::new();
                    if enumerated {
                        let start = self.list_start.get(&p).copied().unwrap_or(1);
                        let count = self.list_counter.get(&p).copied().unwrap_or(0);
                        marker = format!("{}.", start + count);
                    }
                    let one_run = matches!(children.first(),
                        Some(El::Paragraph(c)) if !c.is_empty() && !is_inline_group(c));
                    if one_run {
                        // Its first run is the item's text.
                        self.creation_stack
                            .push(Pending::ListItem { enumerated, marker });
                    } else {
                        // The blocks — or the inline group, created further
                        // down — go under it.
                        let item = self.create_list_item(
                            parent,
                            "",
                            enumerated,
                            &marker,
                            formatting,
                            hyperlink.as_deref(),
                        );
                        self.list_last_item.insert(p, item);
                        *self.list_counter.entry(p).or_insert(0) += 1;
                        parent = Some(item);
                    }
                }
            }
            El::Image {
                title,
                dest,
                children,
            } => {
                // An image without alt text emits no text run (#864,
                // docling#4870): when it is the content of a list item or
                // heading, that item is created now, with empty text, and the
                // picture goes under the list item — else the next text run
                // of the document, in a later block, took the item's place.
                if !self.creation_stack.is_empty() && children.is_empty() {
                    parent =
                        self.flush_creation_stack("", parent, formatting, hyperlink.as_deref());
                }
                // The picture, then its `"title"` caption under it
                // (docling#5272, #1184 — it used to be a body-level item
                // created ahead of the picture); the alt text runs are walked
                // afterwards. The payload is what the image policy resolves
                // the destination to (#646) — nothing by default, as upstream
                // fetches none.
                let pic = self.picture(parent, dest);
                self.caption_picture(pic, title, formatting, hyperlink.as_deref());
            }
            El::Emphasis(_) => {
                let mut f = formatting.unwrap_or_default();
                f.italic = true;
                formatting = Some(f);
            }
            El::Strong(_) => {
                let mut f = formatting.unwrap_or_default();
                f.bold = true;
                formatting = Some(f);
            }
            El::Strike(_) => {
                let mut f = formatting.unwrap_or_default();
                f.strikethrough = true;
                formatting = Some(f);
            }
            El::HtmlFormat(fmt, _) => fmt.apply(&mut formatting),
            El::Link { dest, .. } => {
                // A malformed or empty target is no link (docling#5462).
                hyperlink = (!super::odf::malformed_link(dest)).then(|| docling_href(dest));
            }
            El::Text(original) => {
                // The raw fragment: its edge whitespace is the boundary
                // between runs (docling#3891, `Foo *emph* bar` -> `"Foo "`,
                // `"emph"`, `" bar"`); a heading's or list item's own text is
                // trimmed, and a whitespace-only run never becomes one.
                let snippet = unescape_entities(original);
                let stripped = unescape_entities(original.trim());
                if !snippet.is_empty() && (!stripped.is_empty() || self.creation_stack.is_empty()) {
                    if !self.creation_stack.is_empty() {
                        parent = self.flush_creation_stack(
                            &stripped,
                            parent,
                            formatting,
                            hyperlink.as_deref(),
                        );
                    } else {
                        // A code span is its own item, and so is an inline
                        // formula (#1494) — a text item by its kind, whose
                        // text is LaTeX: text after a break joins neither.
                        let last =
                            self.tree
                                .last_text()
                                .filter(|&id| match &self.tree.items[id].kind {
                                    TreeKind::Text {
                                        label,
                                        formatting: f,
                                        hyperlink: h,
                                        ..
                                    } => label != "formula" && *f == formatting && *h == hyperlink,
                                    _ => false,
                                });
                        let hard = "\n".repeat(self.pending_hard_breaks);
                        match (self.pending_hard_breaks > 0, self.pending_soft_break, last) {
                            (true, _, Some(id)) => self.append_text(id, &hard, &snippet),
                            (false, true, Some(id)) => self.append_text(id, " ", &snippet),
                            _ => {
                                // The break still separates runs that
                                // cannot merge.
                                let prefix = if self.pending_hard_breaks > 0 {
                                    hard.as_str()
                                } else if self.pending_soft_break {
                                    " "
                                } else {
                                    ""
                                };
                                self.tree.add(
                                    parent,
                                    None,
                                    text_kind(
                                        "text",
                                        &format!("{prefix}{snippet}"),
                                        formatting,
                                        hyperlink.as_deref(),
                                        None,
                                        None,
                                    ),
                                );
                            }
                        }
                    }
                    self.pending_hard_breaks = 0;
                    self.pending_soft_break = false;
                }
            }
            El::Formula(latex) if !latex.is_empty() => {
                self.tree.add(
                    parent,
                    None,
                    text_kind(
                        "formula",
                        latex,
                        formatting,
                        hyperlink.as_deref(),
                        None,
                        None,
                    ),
                );
            }
            El::InlineFormula(latex) if !latex.is_empty() => {
                if !self.creation_stack.is_empty() {
                    // A heading or list item opening with a formula: the
                    // container is made with the formula as its text, as a
                    // code span's is.
                    let text = format!("${latex}$");
                    self.flush_creation_stack(&text, parent, formatting, hyperlink.as_deref());
                    return;
                }
                if self.pending_hard_breaks > 0 || self.pending_soft_break {
                    // The break's separator is a plain run of its own, never
                    // part of the formula.
                    let sep = if self.pending_hard_breaks > 0 {
                        "\n".repeat(self.pending_hard_breaks)
                    } else {
                        " ".to_string()
                    };
                    self.tree.add(
                        parent,
                        None,
                        text_kind("text", &sep, None, None, None, None),
                    );
                }
                self.pending_hard_breaks = 0;
                self.pending_soft_break = false;
                self.tree.add(
                    parent,
                    None,
                    text_kind(
                        "formula",
                        latex,
                        formatting,
                        hyperlink.as_deref(),
                        None,
                        None,
                    ),
                );
            }
            El::CodeSpan(code) => {
                // The code as CommonMark reads it: pulldown has taken the
                // one space a span may be padded with on both sides, and
                // any other is the code's (`` `get `method ``, #1526) —
                // the words around it are glued without it. docling strips
                // both ends.
                let snippet = if code.trim().is_empty() {
                    String::new()
                } else {
                    code.clone()
                };
                if !self.creation_stack.is_empty() && !snippet.is_empty() {
                    // The span is the container's own text; no separate code item.
                    self.flush_creation_stack(&snippet, parent, formatting, hyperlink.as_deref());
                    return;
                }
                if self.pending_hard_breaks > 0 || self.pending_soft_break {
                    // The break's separator never goes inside the code run:
                    // a plain run of its own (docling#3891).
                    let sep = if self.pending_hard_breaks > 0 {
                        "\n".repeat(self.pending_hard_breaks)
                    } else {
                        " ".to_string()
                    };
                    self.tree.add(
                        parent,
                        None,
                        text_kind("text", &sep, None, None, None, None),
                    );
                }
                self.pending_hard_breaks = 0;
                self.pending_soft_break = false;
                self.tree.add(
                    parent,
                    None,
                    TreeKind::Code {
                        text: snippet,
                        orig: None,
                        language: None,
                        formatting,
                        hyperlink: hyperlink.clone(),
                        captions: Vec::new(),
                    },
                );
            }
            El::CodeBlock { lang, text } if !text.trim().is_empty() => {
                let snippet = code_block_text(text).to_string();
                // `detect_code_language(text, hint=lang)`: a known hint wins,
                // else the content's own markers.
                let language =
                    super::code_language::detect_code_language(&snippet, lang.as_deref());
                let id = self.tree.add(
                    parent,
                    None,
                    TreeKind::Code {
                        text: snippet,
                        orig: None,
                        language,
                        formatting,
                        hyperlink: hyperlink.clone(),
                        captions: Vec::new(),
                    },
                );
                // The fence's own word for the language, for the nodes.
                self.tree.items[id].language_hint = lang.clone();
            }
            El::LineBreak { soft } => {
                if *soft {
                    self.pending_soft_break = true;
                } else {
                    self.pending_hard_breaks += 1;
                }
            }
            // An inline `<br>` is a hard break (docling#5275).
            El::InlineHtml(t) if super::markdown::is_html_break(t) => {
                self.pending_hard_breaks += 1;
            }
            El::HtmlBlock(body) if !self.detour => {
                let html = super::html::fragment_tree(body, self.images);
                self.insert_html(html, parent);
            }
            El::HtmlSpan(blocks) if !self.detour => {
                let mut w = Walker::new(self.images, true);
                for block in blocks {
                    w.iterate(block, None, None, None);
                }
                if let Some(html) = reparse_as_html(w.tree, w.html_blocks, self.images) {
                    self.insert_html(html, parent);
                    return;
                }
                // The blocks one by one, below.
            }
            El::HtmlBlock(body) => {
                self.html_blocks += 1;
                // Wrapped in markers that `reparse_as_html` cuts again.
                if !body.is_empty() {
                    self.tree.add(
                        parent,
                        None,
                        TreeKind::Code {
                            text: format!("{HTML_START}{}{HTML_STOP}", body.trim()),
                            orig: None,
                            language: None,
                            formatting,
                            hyperlink: hyperlink.clone(),
                            captions: Vec::new(),
                        },
                    );
                }
            }
            El::Table(rows) => {
                // Its cells are walked by `table`, not below.
                self.table(rows, parent);
                return;
            }
            El::Heading { .. }
            | El::CodeBlock { .. }
            | El::Formula(_)
            | El::InlineFormula(_)
            | El::Document(_)
            | El::Paragraph(_)
            | El::Other(_)
            | El::HtmlSpan(_)
            | El::InlineHtml(_) => {}
        }

        let children = el.children();
        if matches!(el, El::Paragraph(_) | El::Heading { .. }) && is_inline_group(children) {
            parent = Some(self.tree.add(
                parent,
                None,
                TreeKind::Group {
                    label: "inline".into(),
                    name: "group".into(),
                },
            ));
        }

        if matches!(el, El::CodeBlock { .. } | El::Text(_)) {
            return;
        }
        for (k, child) in children.iter().enumerate() {
            if matches!(el, El::ListItem(_)) && k > 0 {
                if let Some(last) = parent.and_then(|p| self.list_last_item.get(&p).copied()) {
                    // Every block after the item's text is a child of the
                    // item (#1496, docling#4513). docling moves the parent
                    // from the list to the item only when it meets a nested
                    // list, so a paragraph before the sub-list comes out
                    // after it.
                    parent = Some(last);
                }
            }
            self.iterate(child, parent, formatting, hyperlink.clone());
            // The content of a list item or heading had no text run — only
            // inline HTML, say (#864, docling#4870): the item is created
            // with empty text now, or the next text run of the document, in
            // a later block, would take it. Not kept as the parent, as
            // upstream keeps it not.
            if self.creation_stack.len() > stack_size
                && matches!(el, El::ListItem(_) | El::Heading { .. })
            {
                let pending = self.creation_stack.split_off(stack_size);
                let outer = std::mem::replace(&mut self.creation_stack, pending);
                self.flush_creation_stack("", parent, formatting, hyperlink.as_deref());
                self.creation_stack = outer;
            }
        }
    }

    /// `doc.texts[-1].text += sep + snippet` (and `orig` alike).
    fn append_text(&mut self, id: usize, sep: &str, snippet: &str) {
        if let TreeKind::Text { text, .. } | TreeKind::Code { text, .. } =
            &mut self.tree.items[id].kind
        {
            text.push_str(sep);
            text.push_str(snippet);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use docling_core::tree::TreeItem;

    fn tree(md: &str) -> ItemTree {
        build_tree(md, &super::super::images::NoFetch)
    }

    /// docling#5272 (#1184, `test_image_caption_is_parented_under_its_picture`):
    /// an image's title caption is a child of its picture — in a list item
    /// and in a table cell — and listed in its `captions`.
    #[test]
    fn image_caption_is_parented_under_its_picture() {
        let t = tree(concat!(
            "- Item with image ![alt](http://x.y/a.png \"List caption\")\n",
            "\n",
            "| Cell |\n",
            "| --- |\n",
            "| ![alt](http://x.y/b.png \"Table caption\") |\n",
        ));
        let caps: Vec<usize> = (0..t.items.len())
            .filter(|&i| label(&t.items[i]) == "caption")
            .collect();
        assert_eq!(caps.len(), 2);
        for cap in caps {
            let pic = t.items[cap].parent.expect("the caption has a parent");
            let TreeKind::Picture { captions, .. } = &t.items[pic].kind else {
                panic!("{} is not under a picture", text(&t.items[cap]));
            };
            assert!(captions.contains(&cap));
            assert!(
                t.items[pic].parent.is_some(),
                "the picture is not on the body"
            );
        }
    }

    /// #1632: inline HTML format tags format their runs as the HTML
    /// backend reads them; a code tag around text is a code span, and a tag
    /// never closed formats nothing.
    #[test]
    fn inline_html_tags_format_their_runs() {
        let t = tree(concat!(
            "H<sub>2</sub>O and x<sup>2</sup>, <b>bold</b>, <em>italic</em>, ",
            "<u>underlined</u>, <del>gone</del>, <code>code</code>, <kbd>Ctrl</kbd>, ",
            "<b>bold <i>both</i></b>, <b>open.\n",
        ));
        let runs: Vec<(String, Option<Formatting>)> = (t.items.iter())
            .filter_map(|it| match &it.kind {
                TreeKind::Text {
                    text, formatting, ..
                } => Some((text.clone(), *formatting)),
                TreeKind::Code { text, .. } => Some((format!("`{text}`"), None)),
                _ => None,
            })
            .collect();
        let f = |text: &str| {
            runs.iter()
                .find(|(t, _)| t == text)
                .unwrap_or_else(|| panic!("no run {text:?} in {runs:?}"))
                .1
                .unwrap_or_default()
        };
        assert_eq!(f("2").script, Script::Sub);
        assert_eq!(runs.iter().filter(|(t, _)| t == "2").count(), 2);
        assert!(runs
            .iter()
            .any(|(t, f)| t == "2" && f.is_some_and(|f| f.script == Script::Super)));
        assert!(f("bold").bold);
        assert!(f("italic").italic);
        assert!(f("underlined").underline);
        assert!(f("gone").strikethrough);
        assert!(f("both").bold && f("both").italic);
        assert!(f("bold ").bold);
        f("`code`");
        f("`Ctrl`");
        // `<b>open.` is never closed: plain, as before.
        assert!(runs.iter().any(|(t, f)| t.contains("open.") && f.is_none()));
    }

    fn label(it: &TreeItem) -> String {
        match &it.kind {
            TreeKind::Text { label, .. } => label.clone(),
            TreeKind::Code { .. } => "code".into(),
            TreeKind::Group { label, name } => format!("{label}:{name}"),
            TreeKind::Table { .. } => "table".into(),
            TreeKind::Picture { .. } => "picture".into(),
            TreeKind::FieldRegion { .. } => "field_region".into(),
            TreeKind::KeyValueGraph { .. } => "key_value_region".into(),
            TreeKind::Track { .. } => "track".into(),
        }
    }

    fn text(it: &TreeItem) -> &str {
        match &it.kind {
            TreeKind::Text { text, .. } | TreeKind::Code { text, .. } => text,
            _ => "",
        }
    }

    /// #864 (docling#4870's tests): a heading or list item whose content
    /// has no text run — an alt-less image, inline HTML — is created with
    /// empty text, so the next block keeps its own text; an image-only list
    /// item holds its picture and its sub-list, and the next item keeps its
    /// number.
    #[test]
    fn a_container_without_text_does_not_take_the_next_block() {
        for heading in [
            "# ![](logo.png)",
            "# <img src=\"logo.png\" width=\"80\">",
            "![](logo.png)\n===",
        ] {
            let t = tree(&format!("{heading}\n\nIntro paragraph.\n"));
            let texts: Vec<(String, &str)> = t
                .items
                .iter()
                .filter(|it| matches!(it.kind, TreeKind::Text { .. }))
                .map(|it| (label(it), text(it)))
                .collect();
            assert_eq!(
                texts,
                [("title".into(), ""), ("text".into(), "Intro paragraph.")],
                "{heading}"
            );
        }
        let t = tree("1. ![](a.png)\n2. Second step\n3. Third step\n");
        let items: Vec<(&str, &str)> = t
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                TreeKind::Text {
                    text,
                    list: Some(l),
                    ..
                } => Some((l.marker.as_str(), text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            items,
            [("1.", ""), ("2.", "Second step"), ("3.", "Third step")]
        );
        let first = t
            .items
            .iter()
            .position(|it| text(it).is_empty() && label(it) == "list_item")
            .unwrap();
        let picture = t
            .items
            .iter()
            .position(|it| label(it) == "picture")
            .unwrap();
        assert_eq!(t.items[picture].parent, Some(first));

        let t = tree("- ![](a.png)\n  - nested\n- next\n");
        let texts: Vec<&str> = t
            .items
            .iter()
            .filter(|it| matches!(it.kind, TreeKind::Text { .. }))
            .map(text)
            .collect();
        assert_eq!(texts, ["", "nested", "next"]);
        let empty = t
            .items
            .iter()
            .position(|it| label(it) == "list_item" && text(it).is_empty())
            .unwrap();
        let nested = t.items.iter().position(|it| text(it) == "nested").unwrap();
        let sub_list = t.items[nested].parent.unwrap();
        assert_eq!(t.items[sub_list].parent, Some(empty));
    }

    /// docling's `_iterate_elements`: a paragraph of several runs is an
    /// `inline` group of one text per run with its formatting, a code span a
    /// `code` item; a plain paragraph is one text; a title comes lazily from
    /// its first run.
    #[test]
    fn paragraph_runs_become_an_inline_group() {
        let t = tree("# Title\n\nPlain.\n\nFoo *em* **strong** ***both*** and `code`.\n");
        let labels: Vec<String> = t.items.iter().map(label).collect();
        assert_eq!(
            labels,
            [
                "title",
                "text",
                "inline:group",
                "text",
                "text",
                "text",
                "text",
                "text",
                "text",
                "text",
                "code",
                "text"
            ]
        );
        assert_eq!(t.body, vec![0, 1, 2]);
        // The runs keep their boundary whitespace; the spaces between the
        // formatted runs are runs of their own (docling 2.148, #997).
        assert_eq!(t.items[2].children, vec![3, 4, 5, 6, 7, 8, 9, 10, 11]);
        let fmt = |i: usize| match &t.items[i].kind {
            TreeKind::Text { formatting, .. } => formatting.map(|f| (f.bold, f.italic)),
            _ => None,
        };
        assert_eq!(text(&t.items[3]), "Foo ");
        assert_eq!((text(&t.items[4]), fmt(4)), ("em", Some((false, true))));
        assert_eq!(text(&t.items[5]), " ");
        assert_eq!((text(&t.items[6]), fmt(6)), ("strong", Some((true, false))));
        assert_eq!((text(&t.items[8]), fmt(8)), ("both", Some((true, true))));
        assert_eq!(text(&t.items[9]), " and ");
        assert_eq!(text(&t.items[11]), ".");
        assert_eq!(fmt(3), None, "an unformatted run carries no `formatting`");
    }

    /// Lists: a `list` group with `1.`-style markers counted from the list's
    /// start; a mixed-run item is an empty item over an inline group whose
    /// link run carries the normalized hyperlink; a nested list hangs off the
    /// outer list's last item.
    #[test]
    fn lists_follow_docling() {
        let t = tree("3. Pull the [**repo**](https://x.y)\n4. two\n   - nested\n5. three\n");
        let labels: Vec<String> = t.items.iter().map(label).collect();
        assert_eq!(
            labels,
            [
                "list:list",
                "list_item",
                "inline:group",
                "text",
                "text",
                "list_item",
                "list:list",
                "list_item",
                "list_item"
            ]
        );
        let marker = |i: usize| match &t.items[i].kind {
            TreeKind::Text { list: Some(l), .. } => (l.enumerated, l.marker.clone()),
            _ => panic!("not a list item"),
        };
        assert_eq!(marker(1), (true, "3.".into()));
        assert_eq!(text(&t.items[1]), "");
        assert_eq!(t.items[2].parent, Some(1));
        assert!(
            matches!(&t.items[4].kind, TreeKind::Text { hyperlink: Some(h), formatting: Some(f), .. } if h == "https://x.y/" && f.bold)
        );
        assert_eq!(marker(5), (true, "4.".into()));
        assert_eq!(
            t.items[6].parent,
            Some(5),
            "the nested list hangs off `two`"
        );
        assert_eq!(marker(7), (false, String::new()));
        assert_eq!(marker(8), (true, "5.".into()));
    }

    /// A heading of several runs is created empty with an inline group of its
    /// runs under it, one whose only run is a code span too (#1501).
    #[test]
    fn headings_with_runs_wrap_an_inline_group() {
        let t = tree("## See [docs](https://e.com/) now\n\n### `code head`\n");
        assert_eq!(label(&t.items[0]), "section_header");
        assert_eq!(text(&t.items[0]), "");
        assert_eq!(label(&t.items[1]), "inline:group");
        assert_eq!(t.items[1].parent, Some(0));
        assert_eq!(text(&t.items[3]), "docs");
        assert_eq!(text(&t.items[5]), "");
        assert!(matches!(
            &t.items[5].kind,
            TreeKind::Text { level: Some(2), .. }
        ));
        assert_eq!(t.items[6].parent, Some(5));
        assert_eq!(
            (label(&t.items[7]), text(&t.items[7])),
            ("code".into(), "code head")
        );
    }

    /// #1501: a code span or formula alone in its paragraph, list item or
    /// heading keeps its kind, in an `inline` group; `$$…$$` in running text
    /// or a cell is a formula too, but not in a link's label.
    #[test]
    fn a_lone_code_span_or_formula_is_inline_content() {
        for block in ["", "- ", "## "] {
            for (span, kind, inner) in [
                ("`make`", "code", "make"),
                ("$x^2$", "formula", "x^2"),
                ("**`make`**", "code", "make"),
            ] {
                let t = tree(&format!("{block}{span}\n"));
                let last = t.items.last().unwrap();
                assert_eq!((label(last).as_str(), text(last)), (kind, inner));
                let group = last.parent.expect("in a group");
                assert_eq!(label(&t.items[group]), "inline:group", "{block}{span}");
            }
        }
        for md in [
            "The sum $$a + b$$ is known.\n",
            "- $$a + b$$\n",
            "| f |\n|---|\n| $$a + b$$ |\n",
        ] {
            let t = tree(md);
            assert!(
                (t.items.iter()).any(|it| label(it) == "formula" && text(it) == "a + b"),
                "{md}"
            );
        }
        let t = tree("[$$E=mc^2$$](https://e.org)\n");
        assert_eq!(text(&t.items[0]), "$$E=mc^2$$");
    }

    /// A GFM table sits under the current parent (docling#4488): a
    /// formatted cell is a rich cell whose runs are items of an `inline`
    /// group under a `rich_cell_group_*` group of the table, a plain one only
    /// its text; a table can interrupt a paragraph, and a hard break merges
    /// the next run into the previous text.
    #[test]
    fn gfm_tables_carry_rich_cells() {
        let t = tree(
            "- item\n\n  | **A** | B |\n  |---|---|\n  | `1` |\nintro\n| c |\n|---|\n\nline one  \nline two\n",
        );
        let labels: Vec<String> = t.items.iter().map(label).collect();
        assert_eq!(
            labels,
            [
                "list:list",
                "list_item",
                "table",
                "unspecified:rich_cell_group_0_0_0",
                "inline:group",
                "text",
                "unspecified:rich_cell_group_0_0_1",
                "inline:group",
                "code",
                "text",
                "table",
                "text",
            ]
        );
        // The table is a block of its item (#1496), not of the list.
        assert_eq!(t.items[2].parent, Some(1));
        let TreeKind::Table {
            table, rich_cells, ..
        } = &t.items[2].kind
        else {
            panic!()
        };
        let cells = table.cells.as_ref().unwrap();
        assert_eq!(
            cells
                .iter()
                .map(|c| (c.text.as_str(), c.column_header))
                .collect::<Vec<_>>(),
            // The short row is padded to the header's width.
            [("A", true), ("B", true), ("1", false), ("", false)]
        );
        assert_eq!(rich_cells, &[(0, 0, 3), (1, 0, 6)]);
        let TreeKind::Text { formatting, .. } = &t.items[5].kind else {
            panic!()
        };
        assert!(formatting.is_some_and(|f| f.bold));
        assert_eq!(text(&t.items[9]), "intro");
        assert_eq!(t.items[10].parent, None);
        assert_eq!(text(&t.items[11]), "line one\nline two");
    }

    /// docling's `_GfmStrikethrough`: `~~x~~` with no tilde inside or around,
    /// flanking or not; a single tilde is text.
    #[test]
    fn strikethrough_follows_marko() {
        let t = tree("a ~~b~~ c ~d~ e ~~ f ~~ g\n");
        let runs: Vec<(String, bool)> = t
            .items
            .iter()
            .filter_map(|it| match &it.kind {
                TreeKind::Text {
                    text, formatting, ..
                } => Some((text.clone(), formatting.is_some_and(|f| f.strikethrough))),
                _ => None,
            })
            .collect();
        assert_eq!(
            runs,
            [
                ("a ".into(), false),
                ("b".into(), true),
                (" c ~d~ e ".into(), false),
                (" f ".into(), true),
                (" g".into(), false),
            ]
        );
    }

    /// A standalone display formula is a `formula` item; prices in prose
    /// leave the runs as they were (one text run, not three around `$`),
    /// while an inline formula is a `formula` item of the paragraph's
    /// inline group (#1377).
    #[test]
    fn display_math_is_a_formula_item() {
        let t = tree("Costs $5 and $6 with $x_1$.\n\n$$\nE = mc^2\n$$\n\nAfter.\n");
        let items: Vec<(String, String)> = t
            .items
            .iter()
            .map(|it| (label(it), text(it).to_string()))
            .collect();
        assert_eq!(
            items,
            [
                ("inline:group".to_string(), String::new()),
                ("text".to_string(), "Costs $5 and $6 with ".to_string()),
                ("formula".to_string(), "x_1".to_string()),
                ("text".to_string(), ".".to_string()),
                ("formula".to_string(), "E = mc^2".to_string()),
                ("text".to_string(), "After.".to_string()),
            ]
        );
    }

    /// #1344: a display formula opened on the line right after a prose line
    /// ends the paragraph in the tree too; prose after its closer is a new
    /// text item.
    #[test]
    fn display_math_after_a_paragraph_line_is_a_formula_item() {
        let t = tree("Text before\n$$\nx = 1\n$$\nwhich continues.\n");
        let items: Vec<(String, String)> = t
            .items
            .iter()
            .map(|it| (label(it), text(it).to_string()))
            .collect();
        assert_eq!(
            items,
            [
                ("text".to_string(), "Text before".to_string()),
                ("formula".to_string(), "x = 1".to_string()),
                ("text".to_string(), "which continues.".to_string()),
            ]
        );
    }

    /// #1494: text after a line break never joins the inline formula before
    /// it — the break opens the text's own run, as after a code span.
    #[test]
    fn text_after_a_break_does_not_join_a_formula() {
        let t = tree(concat!(
            "Let $a$\nbe the first and $b$ the second.\n\n",
            "Total: $47 = 470$  \nNext: $63 = 6$\n\n",
            "- point $c$\n  continued\n",
        ));
        let items: Vec<(String, &str)> = t
            .items
            .iter()
            .filter(|it| !matches!(it.kind, TreeKind::Group { .. }))
            .map(|it| (label(it), text(it)))
            .collect();
        let items: Vec<(&str, &str)> = items.iter().map(|(l, t)| (l.as_str(), *t)).collect();
        assert_eq!(
            items,
            [
                ("text", "Let "),
                ("formula", "a"),
                ("text", " be the first and "),
                ("formula", "b"),
                ("text", " the second."),
                ("text", "Total: "),
                ("formula", "47 = 470"),
                ("text", "\nNext: "),
                ("formula", "63 = 6"),
                ("list_item", ""),
                ("text", "point "),
                ("formula", "c"),
                ("text", " continued"),
            ]
        );
    }

    /// #1498 (docling#4487): a code block, fenced or indented, keeps the
    /// indentation of its first line; blank lines around the code go.
    #[test]
    fn a_code_block_keeps_its_first_lines_indentation() {
        for (md, code) in [
            (
                "```python\n    def f():\n        return 1\n```\n",
                "    def f():\n        return 1",
            ),
            ("```\n\n  \n  a\n b\n\n```\n", "  a\n b"),
            ("para\n\n      a\n    b\n", "  a\nb"),
        ] {
            let t = tree(md);
            let codes: Vec<&str> = (t.items.iter())
                .filter(|it| label(it) == "code")
                .map(text)
                .collect();
            assert_eq!(codes, [code], "{md}");
        }
    }

    /// #1500: a `<br>` in a table cell is a line break — in a plain cell's
    /// text and between a rich cell's runs — and any other tag is dropped
    /// from the cell's text.
    #[test]
    fn a_br_in_a_table_cell_is_a_line_break() {
        let t = tree(concat!(
            "| a | b |\n|---|---|\n",
            "| one<br>two | **one**<br>two<br/>`three`<br> |\n",
            "| H<sub>2</sub>O | <br>*x* |\n",
        ));
        let TreeKind::Table { table, .. } = &t.items[0].kind else {
            panic!("a table")
        };
        assert_eq!(
            table.rows[1..],
            [["one\ntwo", "one\ntwo\nthree"], ["H2O", "x"]]
        );
        let runs: Vec<&str> = (t.items.iter())
            .filter(|it| matches!(it.kind, TreeKind::Text { .. } | TreeKind::Code { .. }))
            .map(text)
            .collect();
        // `<sub>` formats its run (#1632): the cell is rich, as one with
        // `*x*` is.
        assert_eq!(runs, ["one", "\ntwo", "\n", "three", "H", "2", "O", "x"]);
    }

    /// #1496: the blocks of a list item are the item's children in source
    /// order, those before a nested list too — whether the item's text is one
    /// run or several.
    #[test]
    fn list_item_blocks_stay_in_the_item_in_order() {
        for first in ["Step one:", "**Step** one:"] {
            let t = tree(&format!(
                "1. {first}\n\n   First.\n\n   - choice\n\n   Second.\n\n2. Two.\n"
            ));
            let item = (t.items.iter())
                .position(|it| label(it) == "list_item")
                .unwrap();
            let children: Vec<(String, &str)> = (t.items[item].children.iter())
                .map(|&c| (label(&t.items[c]), text(&t.items[c])))
                .filter(|(l, _)| l != "inline:group")
                .collect();
            assert_eq!(
                children,
                [
                    ("text".into(), "First."),
                    ("list:list".into(), ""),
                    ("text".into(), "Second.")
                ],
                "{first}"
            );
        }
    }

    /// #1497: a paragraph, list item or heading that is wholly bold, italic
    /// or a link is one block however many runs it has inside; one run, or
    /// runs only line breaks join, stay a plain item.
    #[test]
    fn a_wholly_formatted_line_is_one_block() {
        let t = tree(concat!(
            "**Run `make` now**\n\n",
            "- **Use `make`**\n  - nested\n\n",
            "## *[Build **all**](https://e.org)*\n\n",
            "**one**\n\n**a\nb**\n",
        ));
        let items: Vec<(Option<usize>, String, &str)> = (t.items.iter())
            .map(|it| (it.parent, label(it), text(it)))
            .collect();
        let items: Vec<(Option<usize>, &str, &str)> =
            items.iter().map(|(p, l, t)| (*p, l.as_str(), *t)).collect();
        assert_eq!(
            items,
            [
                (None, "inline:group", ""),
                (Some(0), "text", "Run "),
                (Some(0), "code", "make"),
                (Some(0), "text", " now"),
                (None, "list:list", ""),
                (Some(4), "list_item", ""),
                (Some(5), "inline:group", ""),
                (Some(6), "text", "Use "),
                (Some(6), "code", "make"),
                (Some(5), "list:list", ""),
                (Some(9), "list_item", "nested"),
                (None, "section_header", ""),
                (Some(11), "inline:group", ""),
                (Some(12), "text", "Build "),
                (Some(12), "text", "all"),
                (None, "text", "one"),
                (None, "text", "a b"),
            ]
        );
    }

    /// #1499: an item that opens with a block, holds only a sub-list or is
    /// empty is an item all the same — without text, its blocks under it —
    /// and the ones after it keep their numbers.
    #[test]
    fn a_list_item_without_a_paragraph_is_an_item() {
        let t = tree(concat!(
            "1. first\n2. ```sh\n   make\n   ```\n3. third\n4.\n5. > quote\n6. - sub\n",
            "7. | a |\n   |---|\n   | b |\n8. last\n",
        ));
        let list = t.body[0];
        let items: Vec<(&str, &str, Vec<String>)> = (t.items[list].children.iter())
            .map(|&c| {
                let TreeKind::Text { list: Some(l), .. } = &t.items[c].kind else {
                    panic!("{} is not a list item", label(&t.items[c]));
                };
                let children = &t.items[c].children;
                (
                    l.marker.as_str(),
                    text(&t.items[c]),
                    children.iter().map(|&c| label(&t.items[c])).collect(),
                )
            })
            .collect();
        assert_eq!(
            items,
            [
                ("1.", "first", vec![]),
                ("2.", "", vec!["code".into()]),
                ("3.", "third", vec![]),
                ("4.", "", vec![]),
                ("5.", "", vec!["text".into()]),
                ("6.", "", vec!["list:list".into()]),
                ("7.", "", vec!["table".into()]),
                ("8.", "last", vec![]),
            ]
        );
    }

    /// What a tree shows of itself, one line per item, indented.
    fn outline(t: &ItemTree) -> String {
        fn show(t: &ItemTree, ids: &[usize], depth: usize, out: &mut String) {
            for &id in ids {
                let it = &t.items[id];
                let line = format!("{}{} {}", "  ".repeat(depth), label(it), text(it));
                out.push_str(line.trim_end());
                out.push('\n');
                show(t, &it.children, depth + 1, out);
            }
        }
        let mut out = String::new();
        show(t, &t.body, 0, &mut out);
        out
    }

    /// #1495: a raw HTML block is parsed (a table, not text) into items of
    /// its own at its place; the Markdown around it is what it is without
    /// the block — formulas, code in a list step, a heading's runs, the
    /// characters as written.
    #[test]
    fn an_html_block_leaves_the_markdown_alone() {
        let markdown = concat!(
            "## A *formatted* `heading`\n\n",
            "“Quoted” — text… می\u{200c}خواهم $E = mc^2$.\n\n",
            "1. Open **Settings**:\n\n   ```sh\n   first\n   second\n   ```\n\n   Then wait.\n\n",
            "2. Close it.\n\n",
        );
        let alone = outline(&tree(markdown));
        for html in ["<!-- comment -->", "<br>", "<div>\n</div>"] {
            assert_eq!(outline(&tree(&format!("{markdown}{html}\n"))), alone);
            assert_eq!(outline(&tree(&format!("{html}\n\n{markdown}"))), alone);
        }
        assert_eq!(
            outline(&tree(&format!(
                "{markdown}<table><tr><th>a</th></tr></table>\n\n<h2>H</h2><p>x</p>\n\nend\n"
            ))),
            format!("{alone}table\nsection_header H\ntext x\ntext end\n")
        );
        // Inside a list item or a quote the block's items go there.
        assert_eq!(
            outline(&tree("- item\n\n  <p>inner</p>\n\n  after\n")),
            "list:list\n  list_item item\n    text inner\n    text after\n"
        );
    }

    /// #1495: markup that blank lines cut into several blocks is one piece —
    /// a table row by row, and a table or list with Markdown inside, which
    /// is read back as HTML with its formulas.
    #[test]
    fn html_split_over_blocks_is_one_piece() {
        let t = tree("<table>\n\n<tr><td>a</td></tr>\n\n<tr><td>b</td></tr>\n\n</table>\n\npara\n");
        assert_eq!(outline(&t), "table\ntext para\n");
        let TreeKind::Table { table, .. } = &t.items[0].kind else {
            panic!("a table")
        };
        assert_eq!(table.rows, [["a"], ["b"]]);

        // A `<details>` is a group, and so more than a skipped heading level.
        let t = tree("<details><summary>More</summary><p>x</p></details>\n\nend\n");
        assert_eq!(
            outline(&t),
            "section:details\n  text More\n  text x\ntext end\n"
        );

        let t = tree(concat!(
            "<ul>\n\nopen\n\n",
            "<ol>\n<li>\n\nsee *this* $x_1$\n\n</li>\n</ol>\n\nbetween\n\n",
        ));
        assert_eq!(
            outline(&t),
            concat!(
                "text open\nlist:ordered list\n  list_item\n    inline:group\n      text see\n",
                "      text this\n      formula x_1\ntext between\n"
            ),
            "the unclosed list before it takes nothing along"
        );
    }

    /// Deep nesting is cut off instead of overflowing the stack.
    #[test]
    fn deep_nesting_is_bounded() {
        let deep = ">".repeat(50_000) + " x\n";
        build_tree(&deep, &super::super::images::NoFetch);
        let deep = "<div>".repeat(50_000) + "x\n";
        assert_eq!(outline(&tree(&deep)), "text x\n");
    }
}
