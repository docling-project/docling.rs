//! DocLang XML serialization of the flat nodes (`export_to_doclang`) — the
//! markup inside a `.dclx` archive, mirroring docling-core's
//! `DocLangDocSerializer` with `DocLangParams()` defaults (version 0.10,
//! 2-space pretty indent, AUTO CDATA/content wrapping, placeholder image
//! mode → no `<src>` data). A document with an item tree the tree port
//! covers is serialized from the tree instead (`doclang_tree.rs`); this is
//! the path of the located documents (PDF, the spreadsheet and slide
//! backends) and the ones without a tree.
//!
//! The elements are laid out as fragments, every text block body one
//! fragment — its runs concatenated as they are, as docling-core's inline
//! serializer does; DocLang 0.9 reads a line break inside a body as a space
//! — and docling-core's post-processing (`doclang_xml.rs`) then unwraps the
//! redundant `<content>` and pretty-prints the tree as upstream does.
//!
//! Inline formatting: our model bakes bold/italic/code/links into the text as
//! docling-legacy Markdown markers; [`inline_runs`] re-parses those into the
//! structural `<bold>`/`<italic>`/`<code>` elements DocLang expects.

use crate::document::{ContentLayer, FieldItem, InlineRun, Node, Script, Table};
use std::borrow::Cow;

const INDENT: &str = "  ";

/// Rendered fragments, one per line: (indent depth, content). A text block
/// body is always one fragment; the layout is redone by the post-processing.
struct Out {
    lines: Vec<(i32, String)>,
    /// Running index for exported image assets (`assets/image_{NNNNNN}_…`),
    /// incremented per body picture in document order.
    pic_index: usize,
    /// The `(path, encoded bytes)` of each referenced asset, in `<src>` order,
    /// when the caller packages them (`export_to_doclang_with_assets`).
    assets: Option<Vec<(String, Vec<u8>)>>,
    /// How a picture's image is written.
    pictures: Pictures,
    /// The referenced assets' digests and PNG bytes, decoded up front in
    /// parallel (#898); empty for the other modes, which decode as they go.
    digests: crate::pixel_digest::Assets,
    /// The last `thread_id` handed out (#1207): document-scoped, in reading
    /// order, from 1.
    threads: usize,
    /// The pages a threaded item's fragments already broke onto: the
    /// document's own page break to each is not written again
    /// (`_suppress_document_page_break`).
    broken_onto: Vec<usize>,
    /// Page breaks from the page markers ([`PageBreaks`]); `None` for a
    /// stream that carries its own `Node::PageBreak`s.
    pages: Option<PageBreaks>,
    /// How many `<page_break/>`s a transition writes, and the document's
    /// leading and trailing ones ([`Paging`]).
    paging: Paging,
    /// The `<track>`s written so far: a track's position, which names its
    /// recordings in the archive.
    tracks: usize,
}

/// docling-core's document-level page breaks (`_iterate_items(…,
/// add_page_breaks=True)`) for a node stream that marks its pages with
/// [`Node::PageInfo`] alone — the PDF and image pipelines' (#1155
/// follow-up): `<page_break/>`s before the first element of a page greater
/// than the page of the element before it — one per page from the one after
/// it up to this one, so an empty page in between keeps its place
/// ([`Paging`], docling-core#993) — and none before the first element but
/// the document's leading ones. A
/// stream with explicit [`Node::PageBreak`]s (the docling-JSON reader, the
/// slides, sheets and DjVu pages) keeps writing exactly those. Pages count
/// in markers, as [`Node::ProvContinuation`]'s `page_skip` does.
#[derive(Default)]
struct PageBreaks {
    /// The page marker the walk is on (1 = the first).
    page: usize,
    /// The page of the last element written, `None` before the first.
    written: Option<usize>,
}

/// docling-core#993's page arithmetic (`_align_page_breaks`): a transition
/// from page `prev` to page `next` writes one `<page_break/>` per *declared*
/// page in `(prev, next]` — at least one — so an empty page in between keeps
/// its place; and the whole document also gets one leading break per
/// declared page before the first content page and one trailing break per
/// declared page after the last. The declared pages are the stream's page
/// markers: a PDF/image stream's, one per page (numbered by their
/// `page_no`, by their position while unnumbered), or a page-tied stream's
/// with explicit breaks — every [`Node::PageBreak`] followed by the
/// [`Node::PageInfo`] of the page it opens (the docling-JSON reader's, which
/// also marks the pages no body item sits on). A stream whose breaks are not
/// tied to page markers (slides, sheets, DOCX page breaks) keeps writing one
/// per break, and no leading or trailing ones.
#[derive(Default)]
struct Paging {
    /// The declared page numbers, ascending; empty = not page-tied.
    declared: Vec<usize>,
    /// The page number of each page marker of a [`PageBreaks`] stream, in
    /// stream order; empty = the markers are numbered by position.
    numbers: Vec<usize>,
    /// The page of the last [`Node::PageInfo`] walked (explicit breaks).
    current: Option<usize>,
    /// The first content page: the page before the first break, or the first
    /// page content was written on.
    first: Option<usize>,
    /// The last page a break led to (or content was written on).
    last: Option<usize>,
}

/// A page break written by a node stream, including one a group defers for
/// DocLang alone (Markdown takes that break from the page's marker).
fn is_page_break(n: &Node) -> bool {
    match n {
        Node::PageBreak => true,
        Node::DoclangOnly(inner) => matches!(**inner, Node::PageBreak),
        _ => false,
    }
}

impl Paging {
    /// The pages of `nodes`' top-level markers when the stream is page-tied,
    /// numbered as described on [`Paging`].
    fn new(nodes: &[Node], markers_only: bool) -> Self {
        let pages: Vec<usize> = nodes
            .iter()
            .filter_map(|n| match n {
                Node::PageInfo { page_no, .. } => Some(*page_no),
                _ => None,
            })
            .collect();
        let mut sorted = pages.clone();
        sorted.sort_unstable();
        sorted.dedup();
        let numbered = !pages.is_empty() && !pages.contains(&0) && sorted.len() == pages.len();
        if markers_only {
            if numbered {
                return Self {
                    declared: sorted,
                    numbers: pages,
                    ..Self::default()
                };
            }
            return Self {
                declared: (1..=pages.len()).collect(),
                ..Self::default()
            };
        }
        let tied = numbered
            && nodes.iter().enumerate().all(|(k, n)| {
                !is_page_break(n) || matches!(nodes.get(k + 1), Some(Node::PageInfo { .. }))
            });
        Self {
            declared: if tied { sorted } else { Vec::new() },
            ..Self::default()
        }
    }

    /// The page number of the `marker`-th page marker (1 = the first).
    fn number(&self, marker: usize) -> usize {
        self.numbers
            .get(marker.wrapping_sub(1))
            .copied()
            .unwrap_or(marker)
    }

    /// Content written on `page`.
    fn content_on(&mut self, page: usize) {
        self.first.get_or_insert(page);
        self.last = Some(self.last.map_or(page, |l| l.max(page)));
    }

    /// How many `<page_break/>`s the transition from `prev` to `next`
    /// writes: the declared pages in `(prev, next]`, at least one.
    fn breaks(&mut self, prev: Option<usize>, next: Option<usize>) -> usize {
        let (Some(prev), Some(next)) = (prev, next) else {
            return 1;
        };
        if self.declared.is_empty() {
            return 1;
        }
        self.first.get_or_insert(prev);
        self.last = Some(self.last.map_or(next, |l| l.max(next)));
        let skipped = self
            .declared
            .iter()
            .filter(|&&d| d > prev && d <= next)
            .count();
        skipped.max(1)
    }

    /// The document's leading and trailing breaks: one per declared page
    /// before the first content page, one per declared page after the last.
    fn edges(&self) -> (usize, usize) {
        let Some(&lowest) = self.declared.first() else {
            return (0, 0);
        };
        let first = self.first.unwrap_or(lowest);
        let last = self.last.unwrap_or(first).max(first);
        let leading = self.declared.iter().filter(|&&d| d < first).count();
        let trailing = self.declared.iter().filter(|&&d| d > last).count();
        (leading, trailing)
    }
}

/// docling's `image_mode` for DocLang: where a picture's `<src>` points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pictures {
    /// No `<src>` — docling-core's `export_to_doclang()` default.
    Placeholder,
    /// `assets/image_{index:06}_{sha256}.png` — the archive's `document.xml`
    /// (`save_as_doclang_archive`); `collect` gathers the asset bytes.
    Referenced { collect: bool },
    /// A `data:` URI of the PNG docling re-encodes.
    Embedded,
}

impl Out {
    fn push(&mut self, depth: i32, s: impl Into<String>) {
        self.lines.push((depth, s.into()));
    }

    fn finish(self) -> String {
        let mut s = String::new();
        for (d, line) in self.lines {
            for _ in 0..d {
                s.push_str(INDENT);
            }
            s.push_str(&line);
            s.push('\n');
        }
        // The fragments are laid out by element; every text block body is one
        // fragment, so the whitespace between them is only ever whitespace
        // between blocks (or at a block's edge), which DocLang 0.9 ignores.
        // docling-core's own post-processing then lays the tree out.
        crate::doclang_xml::finish(&s)
    }
}

/// A transcript turn of a `<track>` (docling-core#940's `_TrackTurn`): its
/// text and its voice.
pub(crate) struct TrackTurn {
    pub text: String,
    pub voice: Option<String>,
}

/// One cue of a `<track>`: a turn, or a frame (`F`: whatever the writer
/// needs to write it) — each with its start and end in milliseconds.
pub(crate) enum TrackCue<F> {
    Turn(TrackTurn),
    Frame(F),
}

/// Python's `round(seconds * 1000)` — half to even, as upstream rounds a
/// `TrackSource` time to the milliseconds a timestamp run writes.
pub(crate) fn track_msecs(seconds: f64) -> u64 {
    (seconds * 1000.0).round_ties_even().max(0.0) as u64
}

/// `_create_timestamp_tokens`: `<seconds>` plus the other non-zero units
/// (DocLang 0.10's `hours`, `minutes`, `seconds`, `msecs`).
fn timestamp_tokens(msecs: u64) -> String {
    let (hours, rest) = (msecs / 3_600_000, msecs % 3_600_000);
    let (minutes, rest) = (rest / 60_000, rest % 60_000);
    let (seconds, millis) = (rest / 1000, rest % 1000);
    let mut s = String::new();
    for (token, value) in [
        ("hours", hours),
        ("minutes", minutes),
        ("seconds", seconds),
        ("msecs", millis),
    ] {
        if value != 0 || token == "seconds" {
            s.push_str(&format!("<{token} value=\"{value}\"/>"));
        }
    }
    s
}

/// The cue blocks of a `<track>` (docling-core#940's `_track_cue_blocks`
/// and the body `_serialize_track_cues` writes), minified: consecutive turns
/// with the same start and end share a block; a frame is the still at its
/// start, so it joins the first block that starts then and has no frame
/// yet, else gets a block of its own; the blocks in start order. Each block
/// is `<bdiv/>`, its start, its end when later than the start (an instant
/// has none), its `<frame>` (`frame` writes the element's inside), then
/// each turn — after its `<voice>`, or an empty one ending the previous
/// turn's when it has none.
pub(crate) fn track_cues_markup<F>(
    mut cues: Vec<(u64, u64, TrackCue<F>)>,
    mut frame: impl FnMut(F) -> String,
) -> String {
    struct Block<F> {
        start: u64,
        end: u64,
        frame: Option<F>,
        turns: Vec<TrackTurn>,
    }
    // `sorted(cues, key=start)`: stable, as Rust's sort is.
    cues.sort_by_key(|c| c.0);
    let mut blocks: Vec<Block<F>> = Vec::new();
    let mut frames = Vec::new();
    for (start, end, cue) in cues {
        match cue {
            TrackCue::Turn(turn) => {
                if blocks
                    .last()
                    .is_none_or(|b| (b.start, b.end) != (start, end))
                {
                    blocks.push(Block {
                        start,
                        end,
                        frame: None,
                        turns: Vec::new(),
                    });
                }
                if let Some(b) = blocks.last_mut() {
                    b.turns.push(turn);
                }
            }
            TrackCue::Frame(f) => frames.push((start, f)),
        }
    }
    for (start, f) in frames {
        match blocks
            .iter_mut()
            .find(|b| b.start == start && b.frame.is_none())
        {
            Some(b) => b.frame = Some(f),
            None => blocks.push(Block {
                start,
                end: start,
                frame: Some(f),
                turns: Vec::new(),
            }),
        }
    }
    blocks.sort_by_key(|b| b.start);
    let mut body = String::new();
    for block in blocks {
        body.push_str("<bdiv/>");
        body.push_str(&timestamp_tokens(block.start));
        if block.end > block.start {
            body.push_str(&timestamp_tokens(block.end));
        }
        if let Some(f) = block.frame {
            body.push_str(&format!("<frame>{}</frame>", frame(f)));
        }
        for (i, turn) in block.turns.into_iter().enumerate() {
            match &turn.voice {
                Some(v) => body.push_str(&format!(
                    "<voice>{}</voice>",
                    crate::doclang_xml::escape_text(v, true)
                )),
                // An empty voice ends the previous turn's.
                None if i > 0 => body.push_str("<voice></voice>"),
                None => {}
            }
            body.push_str(&crate::doclang_xml::escape_text(&turn.text, true));
        }
    }
    body
}

/// Reverse the Markdown-oriented escaping backends bake into node text
/// (`&amp;`/`&lt;`/`&gt;` and `\_`), recovering the raw text DocLang serializes:
/// XML-1.0-illegal characters (C0 controls minus tab/LF/CR, U+FFFE/U+FFFF)
/// replaced with a visible `[U+XXXX]` marker, docling-core#687's rendering.
/// Surrogates cannot occur in a Rust `str`, so the Python pattern's surrogate
/// range has no counterpart here. Borrows when nothing needs replacing (the
/// overwhelmingly common case).
pub(crate) fn sanitize_xml_illegal(text: &str) -> std::borrow::Cow<'_, str> {
    let illegal = |c: char| matches!(c, '\u{00}'..='\u{08}' | '\u{0B}' | '\u{0C}' | '\u{0E}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}');
    if !text.contains(illegal) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if illegal(c) {
            out.push_str(&format!("[U+{:04X}]", c as u32));
        } else {
            out.push(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// `<`/`>`/`&` go into a CDATA section verbatim, `_` stays literal.
fn unescape_stored(text: &str) -> Cow<'_, str> {
    if !text.contains('&') && !text.contains('\\') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
            .replace("\\_", "_"),
    )
}

/// AUTO escape: any of `"' &<>` in the text → CDATA; leading/trailing
/// whitespace or a newline → additionally wrapped in `<content>`.
/// Robustness (docling-core 2.88/2.89 parity, #253): XML-1.0-illegal
/// characters are replaced with a visible `[U+XXXX]` marker before anything
/// else (docling-core#687 — a stray control byte must not make the archive
/// unparseable), and a literal `]]>` inside the text splits across adjacent
/// CDATA sections (docling-core#689 — a CDATA section cannot contain its own
/// closing delimiter).
fn escape_text(text: &str) -> String {
    let raw = unescape_stored(text);
    crate::doclang_xml::escape_text(raw.as_ref(), true)
}

/// An inline run of a text node after re-parsing our Markdown markers.
enum Run {
    Plain(String),
    Bold(String),
    Italic(String),
    BoldItalic(String),
    Code(String),
    /// `[anchor](uri)`: when the run is the only content, the uri becomes a
    /// `<href uri=…/>` in the element head; inside other content, the run is
    /// a `<text>` with that head.
    Link {
        anchor: String,
        uri: String,
    },
}

/// Split docling-legacy inline markers (`***x***`, `**x**`, `*x*`, `` `x` ``,
/// `[t](u)`) into runs. Unmatched markers stay literal.
fn inline_runs(text: &str) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut plain = String::new();
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0;
    // All scanning stays on the char slice: materializing the tail as a
    // String per position (the previous shape) made this scanner O(n²) and
    // dominated whole-document DocLang serialization.
    let find = |open: usize, pat: &[char]| -> Option<usize> {
        chars
            .get(open..)?
            .windows(pat.len())
            .position(|w| w == pat)
            .map(|p| open + p)
    };
    let starts = |at: usize, pat: &[char]| chars[at..].starts_with(pat);
    while i < n {
        let take = |runs: &mut Vec<Run>, plain: &mut String, r: Run| {
            if !plain.is_empty() {
                runs.push(Run::Plain(std::mem::take(plain)));
            }
            runs.push(r);
        };
        if starts(i, &['*', '*', '*']) {
            if let Some(end) = find(i + 3, &['*', '*', '*']) {
                let inner: String = chars[i + 3..end].iter().collect();
                take(&mut runs, &mut plain, Run::BoldItalic(inner));
                i = end + 3;
                continue;
            }
        }
        if starts(i, &['*', '*']) {
            if let Some(end) = find(i + 2, &['*', '*']) {
                let inner: String = chars[i + 2..end].iter().collect();
                take(&mut runs, &mut plain, Run::Bold(inner));
                i = end + 2;
                continue;
            }
        }
        if chars[i] == '*' && !starts(i, &['*', '*']) {
            if let Some(end) = find(i + 1, &['*']) {
                let inner: String = chars[i + 1..end].iter().collect();
                if !inner.is_empty() {
                    take(&mut runs, &mut plain, Run::Italic(inner));
                    i = end + 1;
                    continue;
                }
            }
        }
        if chars[i] == '`' {
            if let Some((s, e, after)) = crate::markdown::code_span_bounds(&chars, i) {
                let inner: String = chars[s..e].iter().collect();
                take(&mut runs, &mut plain, Run::Code(inner));
                i = after;
                continue;
            }
        }
        if chars[i] == '[' {
            if let Some(close) = find(i + 1, &[']', '(']) {
                if let Some(endp) = link_dest_end(&chars, close + 2) {
                    let anchor: String = chars[i + 1..close].iter().collect();
                    let uri: String = chars[close + 2..endp].iter().collect();
                    take(&mut runs, &mut plain, Run::Link { anchor, uri });
                    i = endp + 1;
                    continue;
                }
            }
        }
        plain.push(chars[i]);
        i += 1;
    }
    if !plain.is_empty() {
        runs.push(Run::Plain(plain));
    }
    runs
}

/// A flat node's text — its inline formatting written as Markdown markers —
/// as the runs this writer reads it into ([`inline_runs`]), each with its
/// formatting and link, the text between markers as it stands (spaces
/// included, still in the stored escaping). What a tree derived from the
/// nodes (#1448) writes as docling's text items, so that it says what this
/// writer prints: `<bold>`, `<italic>`, `<code>`, `<href>`.
pub(crate) fn markdown_text_runs(text: &str) -> Vec<InlineRun> {
    fn push(out: &mut Vec<InlineRun>, run: Run, link: Option<&str>) {
        let hyperlink = link.map(str::to_string);
        let styled = |text: String, bold: bool, italic: bool, code: bool| InlineRun {
            text,
            bold,
            italic,
            code,
            hyperlink: hyperlink.clone(),
            ..InlineRun::default()
        };
        // A span's own text is read again: a code span or a link inside
        // bold is a run of its own, with the span's formatting.
        let mut nested = |text: String, bold: bool, italic: bool| {
            let inner = inline_runs(&text);
            if let [Run::Plain(_)] | [] = inner.as_slice() {
                out.push(styled(text, bold, italic, false));
                return;
            }
            let from = out.len();
            for run in inner {
                push(out, run, link);
            }
            for run in &mut out[from..] {
                run.bold |= bold;
                run.italic |= italic;
            }
        };
        match run {
            Run::Plain(t) => out.push(styled(t, false, false, false)),
            Run::Bold(t) => nested(t, true, false),
            Run::Italic(t) => nested(t, false, true),
            Run::BoldItalic(t) => nested(t, true, true),
            Run::Code(t) => out.push(styled(t, false, false, true)),
            // A link inside a link is text.
            Run::Link { anchor, uri } if link.is_some() => {
                out.push(styled(format!("[{anchor}]({uri})"), false, false, false));
            }
            Run::Link { anchor, uri } => {
                for inner in inline_runs(&anchor) {
                    push(out, inner, Some(&uri));
                }
            }
        }
    }
    let mut out = Vec::new();
    for run in inline_runs(text) {
        push(&mut out, run, None);
    }
    out
}

/// Parse a docling-legacy Markdown string into structured [`InlineRun`]s for a
/// [`Node::InlineGroup`]. Handles the marker set docling emits — `***`, `**`,
/// `*`, `~~`, `` ` ``, `[t](u)` — recursively so nested markers combine
/// formatting, and splits plain text on newlines (docling's `<br>` / text-node
/// boundaries become separate runs). Underline and sub/superscript have no
/// Markdown representation and therefore never appear via this path.
#[doc(hidden)]
pub fn inline_runs_from_markdown(text: &str) -> Vec<InlineRun> {
    let mut out = Vec::new();
    parse_md_runs(
        &text.chars().collect::<Vec<_>>(),
        InlineRun::default(),
        &mut out,
    );
    out
}

/// Flush `acc`'s buffered text into `out` as one run, trimmed; a blank segment
/// yields nothing (docling has no empty text items). Internal newlines (soft
/// breaks) are kept — docling holds them in a single text item.
fn flush_md_plain(buf: &mut String, style: &InlineRun, out: &mut Vec<InlineRun>) {
    let text = std::mem::take(buf);
    let text = text.trim();
    if !text.is_empty() {
        out.push(InlineRun {
            text: text.to_string(),
            ..style.clone()
        });
    }
}

/// Recursive marker scanner: `style` carries the formatting active from enclosing
/// spans; plain text inherits it, and each marker recurses with the extra flag.
fn parse_md_runs(chars: &[char], style: InlineRun, out: &mut Vec<InlineRun>) {
    let n = chars.len();
    let mut i = 0;
    let mut plain = String::new();
    // Char-slice scanning throughout — the tail-String-per-position shape
    // this replaces was O(n²) over every serialized text node.
    let find = |open: usize, pat: &[char]| -> Option<usize> {
        chars
            .get(open..)?
            .windows(pat.len())
            .position(|w| w == pat)
            .map(|p| open + p)
    };
    let starts = |at: usize, pat: &[char]| chars[at..].starts_with(pat);
    let sub = |a: usize, b: usize| -> Vec<char> { chars[a..b].to_vec() };
    while i < n {
        // Longest markers first so `**`/`***` aren't mis-split.
        if starts(i, &['*', '*', '*']) {
            if let Some(end) = find(i + 3, &['*', '*', '*']) {
                flush_md_plain(&mut plain, &style, out);
                parse_md_runs(
                    &sub(i + 3, end),
                    InlineRun {
                        bold: true,
                        italic: true,
                        ..style.clone()
                    },
                    out,
                );
                i = end + 3;
                continue;
            }
        }
        if starts(i, &['*', '*']) {
            if let Some(end) = find(i + 2, &['*', '*']) {
                flush_md_plain(&mut plain, &style, out);
                parse_md_runs(
                    &sub(i + 2, end),
                    InlineRun {
                        bold: true,
                        ..style.clone()
                    },
                    out,
                );
                i = end + 2;
                continue;
            }
        }
        if chars[i] == '*' {
            if let Some(end) = find(i + 1, &['*']) {
                if end > i + 1 {
                    flush_md_plain(&mut plain, &style, out);
                    parse_md_runs(
                        &sub(i + 1, end),
                        InlineRun {
                            italic: true,
                            ..style.clone()
                        },
                        out,
                    );
                    i = end + 1;
                    continue;
                }
            }
        }
        if starts(i, &['~', '~']) {
            if let Some(end) = find(i + 2, &['~', '~']) {
                flush_md_plain(&mut plain, &style, out);
                parse_md_runs(
                    &sub(i + 2, end),
                    InlineRun {
                        strike: true,
                        ..style.clone()
                    },
                    out,
                );
                i = end + 2;
                continue;
            }
        }
        if chars[i] == '`' {
            if let Some((s, e, after)) = crate::markdown::code_span_bounds(chars, i) {
                flush_md_plain(&mut plain, &style, out);
                let inner: String = sub(s, e).iter().collect();
                let inner = inner.trim();
                if !inner.is_empty() {
                    out.push(InlineRun {
                        text: inner.to_string(),
                        code: true,
                        ..style.clone()
                    });
                }
                i = after;
                continue;
            }
        }
        if chars[i] == '[' {
            if let Some(close) = find(i + 1, &[']', '(']) {
                if let Some(endp) = link_dest_end(chars, close + 2) {
                    flush_md_plain(&mut plain, &style, out);
                    // Inline scope drops the href; the anchor keeps its styling.
                    parse_md_runs(&sub(i + 1, close), style.clone(), out);
                    i = endp + 1;
                    continue;
                }
            }
        }
        plain.push(chars[i]);
        i += 1;
    }
    flush_md_plain(&mut plain, &style, out);
}

/// The index of the `)` closing a `[anchor](destination)` link whose scan
/// starts at `start` (the first destination char), or `None` when it is never
/// closed. Parentheses inside the destination nest, per CommonMark: Wikipedia's
/// interwiki links (`/wiki/Houad_(evn)`) are exactly this case, and stopping at
/// the first `)` used to cut the URI in half and leak the tail into the text.
pub(crate) fn link_dest_end(chars: &[char], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, c) in chars.get(start..)?.iter().enumerate() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => return Some(start + offset),
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Attribute-value escaping for generated URIs/labels.
fn attr_escape(v: &str) -> String {
    v.replace('&', "&amp;").replace('"', "&quot;")
}

/// Render a text body (with inline markers) into `out`.
///
/// A single plain run renders inline within its wrapper; mixed runs become
/// the reference's block form: plain fragments as bare indented lines,
/// formatted fragments as their own inline elements — matching minidom's
/// output for a `<text>` with element children.
fn emit_text_element(
    out: &mut Out,
    depth: i32,
    tag_open: &str,
    tag: &str,
    text: &str,
    location: Option<&[u16; 4]>,
) {
    // With layout provenance the element renders in block form: the `<location>`
    // tokens are element children, then the text runs.
    if let Some(loc) = location {
        out.push(depth, format!("<{tag_open}>"));
        let mut runs = if text.is_empty() {
            Vec::new()
        } else {
            inline_runs(text)
        };
        // A lone `[anchor](uri)` puts its `<href uri=…/>` in the head ahead of
        // the location, as docling-core does for an item's `hyperlink` (a
        // PPTX shape's link, #767).
        if let [Run::Link { anchor, uri }] = runs.as_slice() {
            out.push(depth + 1, format!("<href uri=\"{}\"/>", attr_escape(uri)));
            runs = if anchor.trim().is_empty() {
                Vec::new()
            } else {
                inline_runs(anchor)
            };
        }
        push_location(out, depth + 1, loc);
        if !runs.is_empty() {
            emit_runs(out, depth + 1, runs);
        }
        out.push(depth, format!("</{tag}>"));
        return;
    }
    // An empty text item renders as an empty element on one line (docling emits
    // one per blank body paragraph).
    if text.is_empty() {
        out.push(depth, format!("<{tag_open}></{tag}>"));
        return;
    }
    let runs = inline_runs(text);
    let only_plain = runs.len() == 1 && matches!(runs[0], Run::Plain(_));
    // A lone `[anchor](uri)` becomes `<href uri=…/>` in the head; the anchor's
    // own markers still render (`[***x***](u)` → href + `<italic><bold>…`).
    // So does a link every run shares (`[plain](u) [**bold**](u)`, the runs
    // apart only by whitespace): docling-core's `_shared_href` moves it to
    // the element (docling-core#1019) — never to a heading, which reads
    // formatted-only content as flat text, so its runs keep their links.
    if let Some(uri) = shared_link(&runs).filter(|_| runs.len() == 1 || tag != "heading") {
        out.push(depth, format!("<{tag_open}>"));
        out.push(depth + 1, format!("<href uri=\"{}\"/>", attr_escape(uri)));
        let mut body = Vec::new();
        for run in &runs {
            match run {
                Run::Link { anchor, .. } => body.extend(inline_runs(anchor)),
                Run::Plain(t) => body.push(Run::Plain(t.clone())),
                _ => {}
            }
        }
        if !body.is_empty() {
            emit_runs(out, depth + 1, body);
        }
        out.push(depth, format!("</{tag}>"));
        return;
    }
    if only_plain {
        let mut body = escape_text(text);
        // A right-to-left text carries docling-core's `<rtl>` marker.
        if is_rtl(text) {
            body = format!("<rtl>{body}</rtl>");
        }
        // A `<content>`/`<rtl>` wrapper is an *element* child, so minidom
        // renders the wrapper in block form; bare text / CDATA is a single text
        // child and stays inline.
        if body.starts_with("<content>") || body.starts_with("<rtl>") {
            out.push(depth, format!("<{tag_open}>"));
            out.push(depth + 1, body);
            out.push(depth, format!("</{tag}>"));
        } else {
            out.push(depth, format!("<{tag_open}>{body}</{tag}>"));
        }
        return;
    }
    out.push(depth, format!("<{tag_open}>"));
    emit_runs(out, depth + 1, runs);
    out.push(depth, format!("</{tag}>"));
}

/// The link of runs that are all `[anchor](uri)` with one target, apart from
/// whitespace between them.
fn shared_link(runs: &[Run]) -> Option<&str> {
    let mut uri = None;
    for run in runs {
        match run {
            Run::Link { uri: u, .. } if uri.is_none_or(|x: &str| x == u) => uri = Some(u.as_str()),
            Run::Plain(t) if t.trim().is_empty() => {}
            _ => return None,
        }
    }
    uri
}

/// Whether `text` (Markdown) holds a bold, italic or code run — a mixed
/// caption or furniture text, written with its runs; plain text keeps its
/// established form.
fn has_styled_runs(text: &str) -> bool {
    inline_runs(text).iter().any(|r| {
        matches!(
            r,
            Run::Bold(_) | Run::Italic(_) | Run::BoldItalic(_) | Run::Code(_)
        )
    })
}

fn emit_runs(out: &mut Out, depth: i32, runs: Vec<Run>) {
    let body = runs_markup(runs);
    if !body.is_empty() {
        out.push(depth, body);
    }
}

/// The markup of a text block body from its runs, concatenated as they are:
/// each run carries its own boundary whitespace (DocLang 0.9 — a line break
/// between runs would read as a space), escaped per run as docling-core
/// escapes each run's text item; the redundant `<content>` wrappers go in
/// the post-processing.
fn runs_markup(runs: Vec<Run>) -> String {
    let mut s = String::new();
    for run in runs {
        match run {
            Run::Plain(t) => {
                let t = t.trim_matches('\n');
                if !t.is_empty() {
                    s.push_str(&plain_markup(t));
                }
            }
            Run::Bold(t) => s.push_str(&format!("<bold>{}</bold>", escape_text(&t))),
            Run::Italic(t) => s.push_str(&format!("<italic>{}</italic>", escape_text(&t))),
            Run::BoldItalic(t) => s.push_str(&format!(
                "<italic><bold>{}</bold></italic>",
                escape_text(&t)
            )),
            Run::Code(t) => s.push_str(&format!("<code>{}</code>", escape_text(&t))),
            Run::Link { anchor, uri } => {
                // An href applies to all content of its element, so a linked
                // run gets an element of its own (docling-core#1019); a run
                // left with no content has nothing to link.
                let body = runs_markup(inline_runs(&anchor));
                if !body.is_empty() {
                    s.push_str(&format!(
                        "<text><href uri=\"{}\"/>{body}</text>",
                        attr_escape(&uri)
                    ));
                }
            }
        }
    }
    s
}

/// A text node in block (element-children) context: plain data indents like
/// any child; a `<content>` wrapper is a normal element; bare CDATA glues to
/// the next fragment with no indent/newline (minidom's CDATA rule).
fn emit_text_node(out: &mut Out, depth: i32, text: &str) {
    out.push(depth, plain_markup(text));
}

/// A plain run's markup: escaped, and — docling's DocLang post-processing,
/// docling-core's `serialize_rtl` — wrapped in `<rtl>` when right-to-left, so
/// a reader knows the run's direction without re-running the bidi algorithm.
fn plain_markup(text: &str) -> String {
    rtl_markup(escape_text(text), text)
}

/// `markup` — `text` escaped — in `<rtl>` when `text` reads right to left:
/// docling-core's `serialize_rtl`, which since docling-core#1087 also runs on
/// captions, footnotes and plain table cells.
fn rtl_markup(markup: String, text: &str) -> String {
    if is_rtl(text) {
        format!("<rtl>{markup}</rtl>")
    } else {
        markup
    }
}

/// docling-core's `get_text_direction` == "rtl": the first character is a
/// strong right-to-left one, or more than half of the characters are.
///
/// `is_strong_rtl` approximates Unicode's `R`/`AL` bidi classes by block rather
/// than by a full character-database table — docling-core reaches them through
/// Python's `unicodedata`, which has no equivalent in core (and pulling a
/// Unicode-table crate into a wasm-compiled, MSRV-1.85 crate for one predicate
/// is not worth it). Every assigned RTL script block is covered; the
/// approximation only shows up on unassigned code points inside them.
pub(crate) fn is_rtl(text: &str) -> bool {
    // The marks node text may hold (`fallback`) sit in the Arabic
    // presentation block: the direction is the text's, read without them.
    let text = &*crate::fallback::strip(text);
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if is_strong_rtl(first) {
        return true;
    }
    let total = 1 + chars.count();
    let rtl = text.chars().filter(|c| is_strong_rtl(*c)).count();
    rtl * 2 > total
}

/// True for the `R` and `AL` bidi classes (see [`is_rtl`]).
fn is_strong_rtl(c: char) -> bool {
    let c = c as u32;
    // Arabic digits and the Arabic number signs are `AN`/`EN`, not `AL`, and
    // sit inside the Arabic block — carve them out before the range test.
    if matches!(c, 0x0600..=0x0605 | 0x0660..=0x0669 | 0x066B..=0x066C | 0x06DD | 0x06F0..=0x06F9) {
        return false;
    }
    // The noncharacters U+FDD0–U+FDEF are `BN`, inside the Arabic
    // presentation block below.
    if (0xFDD0..=0xFDEF).contains(&c) {
        return false;
    }
    matches!(c,
        0x0590..=0x05FF        // Hebrew (R)
        | 0x0600..=0x07BF      // Arabic, Syriac, Arabic Supplement, Thaana (AL)
        | 0x07C0..=0x085F      // NKo, Samaritan, Mandaic (R)
        | 0x0860..=0x08FF      // Syriac Supplement, Arabic Extended-A/B (AL)
        | 0x200F               // RIGHT-TO-LEFT MARK
        | 0xFB1D..=0xFB4F      // Hebrew presentation forms (R)
        | 0xFB50..=0xFDFF      // Arabic presentation forms-A (AL)
        | 0xFE70..=0xFEFF      // Arabic presentation forms-B (AL)
        | 0x10800..=0x10FFF    // historic RTL scripts (R)
        | 0x1E800..=0x1EC6F    // Mende Kikakui, Adlam (R)
        | 0x1EE00..=0x1EEFF    // Arabic mathematical alphabetic symbols (AL)
    )
}

/// Map a docling `CodeLanguageLabel` value (as stored in [`Node::Code::language`]
/// and the JSON export) to the DocLang recommended (Linguist) label. Returns
/// `None` for unknown/absent languages — matching docling's AUTO `label_mode`,
/// which omits the `<label>` when the resolved label would be `undefined`.
pub(crate) fn code_lang_label(lang: &str) -> Option<&'static str> {
    // Fold the raw fence string (e.g. "python") onto the canonical docling
    // `CodeLanguageLabel` value ("Python") first — the same normalization the
    // JSON export uses — then map that to the DocLang (Linguist) label.
    let lang = crate::json::code_language(Some(lang));
    Some(match lang {
        // Docling values whose Linguist key differs.
        "Bash" => "Shell",
        "FORTRAN" => "Fortran",
        "Latex" => "TeX",
        "Lisp" => "Common Lisp",
        "Matlab" | "Octave" => "MATLAB",
        "ObjectiveC" => "Objective-C",
        "SML" => "Standard ML",
        "VisualBasic" => "Visual Basic .NET",
        "DocLang" => "XML",
        // Docling labels without a distinct Linguist key collapse to `other`.
        "bc" | "dc" | "Tikz" => "other",
        // Values whose Linguist key equals the docling value.
        "Ada" | "Awk" | "C" | "C#" | "C++" | "CMake" | "COBOL" | "CSS" | "Ceylon" | "Clojure"
        | "Crystal" | "Cuda" | "Cython" | "D" | "Dart" | "Dockerfile" | "Elixir" | "Erlang"
        | "Forth" | "Go" | "HTML" | "Haskell" | "Haxe" | "Java" | "JavaScript" | "JSON"
        | "Julia" | "Kotlin" | "Lua" | "MoonScript" | "Nim" | "OCaml" | "PHP" | "Pascal"
        | "Perl" | "Prolog" | "Python" | "Racket" | "Ruby" | "Rust" | "SQL" | "Scala"
        | "Scheme" | "Swift" | "TypeScript" | "XML" | "YAML" => {
            return Some(IDENTITY_LABELS[IDENTITY_LABELS.iter().position(|&x| x == lang).unwrap()])
        }
        _ => return None, // "unknown" and anything unrecognized → no <label>
    })
}

/// Language labels whose DocLang (Linguist) form is identical to the docling
/// `CodeLanguageLabel` value — used to hand back a `'static` reference.
static IDENTITY_LABELS: &[&str] = &[
    "Ada",
    "Awk",
    "C",
    "C#",
    "C++",
    "CMake",
    "COBOL",
    "CSS",
    "Ceylon",
    "Clojure",
    "Crystal",
    "Cuda",
    "Cython",
    "D",
    "Dart",
    "Dockerfile",
    "Elixir",
    "Erlang",
    "Forth",
    "Go",
    "HTML",
    "Haskell",
    "Haxe",
    "Java",
    "JavaScript",
    "JSON",
    "Julia",
    "Kotlin",
    "Lua",
    "MoonScript",
    "Nim",
    "OCaml",
    "PHP",
    "Pascal",
    "Perl",
    "Prolog",
    "Python",
    "Racket",
    "Ruby",
    "Rust",
    "SQL",
    "Scala",
    "Scheme",
    "Swift",
    "TypeScript",
    "XML",
    "YAML",
];

/// A `<code>`: the head (`_element_head_prefix`'s order: the Linguist label
/// of a known language, then the location), then the escaped body.
fn emit_code(
    out: &mut Out,
    depth: i32,
    language: Option<&str>,
    text: &str,
    location: Option<&[u16; 4]>,
) {
    let label = language.and_then(code_lang_label);
    let escaped = escape_text(text);
    if location.is_none() && label.is_none() {
        out.push(depth, format!("<code>{escaped}</code>"));
        return;
    }
    out.push(depth, "<code>".to_string());
    if let Some(l) = label {
        out.push(depth + 1, format!("<label value=\"{}\"/>", attr_escape(l)));
    }
    if let Some(loc) = location {
        push_location(out, depth + 1, loc);
    }
    out.push(depth + 1, escaped);
    out.push(depth, "</code>".to_string());
}

/// Emit the four `<location>` provenance tokens (`x0,y0,x1,y1`) as element
/// children — docling's element head for backends with real geometry.
fn push_location(out: &mut Out, depth: i32, loc: &[u16; 4]) {
    for v in loc {
        out.push(depth, format!("<location value=\"{v}\"/>"));
    }
}

/// A `<table>`: the element head — the location block, then the caption —
/// and the cells after it, the DocLang schema's `element_head` order
/// (docling-core writes it so too). The caption used to come first, ahead
/// of the location, which the schema rejects (#797).
fn emit_table(out: &mut Out, depth: i32, table: &Table) {
    out.push(depth, "<table>".to_string());
    // Layout provenance (PDF/spreadsheet/slide backends): the four
    // `<location>` tokens (x0,y0,x1,y1).
    if let Some(loc) = &table.location {
        push_location(out, depth + 1, loc);
    }
    if let Some(cap) = &table.caption {
        if has_styled_runs(cap) {
            // A mixed caption (docling-core#865) keeps its runs.
            out.push(depth + 1, "<caption>".to_string());
            emit_runs(out, depth + 2, inline_runs(cap));
            out.push(depth + 1, "</caption>".to_string());
        } else {
            // `caption` arrives already escaped (backend convention), so it
            // is emitted verbatim.
            let rtl = rtl_markup(cap.to_string(), &unescape_stored(cap));
            out.push(depth + 1, format!("<caption>{rtl}</caption>"));
        }
    }
    emit_table_rows(out, depth, table);
    out.push(depth, "</table>".to_string());
    // `_serialize_floating_satellites`: a table with footnotes is wrapped
    // with them in a `<group>`, the footnotes after it (the flat nodes do
    // not place them by layout). The post-processing lays the group out.
    let notes: Vec<&String> = table.footnotes.iter().filter(|n| !n.is_empty()).collect();
    if !notes.is_empty() {
        let at = out
            .lines
            .iter()
            .rposition(|(d, line)| *d == depth && line == "<table>")
            .unwrap_or(0);
        out.lines.insert(at, (depth, "<group>".to_string()));
        for note in notes {
            let body = rtl_markup(escape_text(note), note);
            out.push(depth, format!("<footnote>{body}</footnote>"));
        }
        out.push(depth, "</group>".to_string());
    }
}

/// A chart — docling's `PictureItem` with a tabular chart-data annotation:
/// `<picture class="chart">` wrapping a `<label value="{kind}"/>` and the data
/// grid as a `<tabular>` (same cell tokens as a table).
fn emit_chart(
    out: &mut Out,
    depth: i32,
    kind: &str,
    table: &Table,
    caption: Option<&str>,
    location: Option<&[u16; 4]>,
) {
    out.pic_index += 1;
    out.push(depth, "<picture class=\"chart\">".to_string());
    out.push(
        depth + 1,
        format!("<label value=\"{}\"/>", attr_escape(kind)),
    );
    if let Some(loc) = location {
        push_location(out, depth + 1, loc);
    }
    if let Some(cap) = caption {
        out.push(
            depth + 1,
            format!("<caption>{}</caption>", rtl_markup(escape_text(cap), cap)),
        );
    }
    out.push(depth + 1, "<tabular>".to_string());
    emit_table_rows(out, depth + 1, table);
    out.push(depth + 1, "</tabular>".to_string());
    out.push(depth, "</picture>".to_string());
}

/// Emit a grid's cells (the shared body of `<table>` and a chart's `<tabular>`):
/// each row's OTSL cell tokens at `depth + 1`. The element head (location,
/// caption) is the caller's.
fn emit_table_rows(out: &mut Out, depth: i32, table: &Table) {
    for (ri, row) in table.rows.iter().enumerate() {
        for (ci, cell) in row.iter().enumerate() {
            // A span continuation is a token-only cell (no text child):
            // horizontal → `<lcel/>`, vertical → `<ucel/>`. Otherwise
            // empty→`<ecel/>`, header→`<ched/>`, else `<fcel/>`.
            let cont = |grid: &Vec<Vec<bool>>| {
                grid.get(ri)
                    .and_then(|r| r.get(ci))
                    .copied()
                    .unwrap_or(false)
            };
            let is_lcel = table
                .structure
                .as_ref()
                .map(|s| cont(&s.col_continuation))
                .unwrap_or(false);
            let is_ucel = table
                .structure
                .as_ref()
                .map(|s| cont(&s.row_continuation))
                .unwrap_or(false);
            let is_header = match &table.structure {
                Some(s) if !s.col_header.is_empty() => s
                    .col_header
                    .get(ri)
                    .and_then(|r| r.get(ci))
                    .copied()
                    .unwrap_or(false),
                Some(s) => s.header_row.get(ri).copied().unwrap_or(false),
                None => ri == 0,
            };
            let is_row_header = table
                .structure
                .as_ref()
                .map(|s| {
                    s.row_header
                        .get(ri)
                        .and_then(|r| r.get(ci))
                        .copied()
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            let tok = if is_lcel && is_ucel {
                // Continues a span in both axes (a 2-D covered cell) → `<xcel/>`.
                "<xcel/>"
            } else if is_lcel {
                "<lcel/>"
            } else if is_ucel {
                "<ucel/>"
            } else if cell.trim().is_empty() {
                "<ecel/>"
            } else if is_header {
                "<ched/>"
            } else if is_row_header {
                "<rhed/>"
            } else {
                "<fcel/>"
            };
            out.push(depth + 1, tok.to_string());
            if !is_lcel && !is_ucel {
                // A rich cell (ODF lists / nested tables / multi-paragraph)
                // emits its structured blocks after the token; otherwise the
                // flat cell text renders inline.
                let blocks = table
                    .cell_blocks
                    .as_ref()
                    .and_then(|b| b.get(ri))
                    .and_then(|r| r.get(ci))
                    .filter(|b| !b.is_empty());
                if let Some(blocks) = blocks {
                    let mut bi = 0;
                    emit_nodes(out, depth + 1, blocks, &mut bi, 0);
                } else if !cell.trim().is_empty() {
                    emit_cell_text(out, depth + 1, cell);
                }
            }
        }
        out.push(depth + 1, "<nl/>".to_string());
    }
}

/// Table-cell content: virtual text (no wrapper), inline markers re-parsed.
fn emit_cell_text(out: &mut Out, depth: i32, text: &str) {
    let runs = inline_runs(text.trim());
    emit_runs(out, depth, runs);
}

/// Serialize the node stream to DocLang XML (no trailing newline) — the
/// archive's `document.xml`, as [`crate::DoclingDocument::export_to_doclang`]
/// writes it.
#[cfg(test)]
fn export_to_doclang(nodes: &[Node]) -> String {
    render(nodes, Pictures::Referenced { collect: false }).0
}

/// Serialize the node stream to DocLang XML (no trailing newline), pictures
/// written per `pictures`, plus the asset parts a `Referenced { collect }`
/// run's `<src>` references name — `(assets/image_….png, bytes)` in document
/// order, PNG for PNG and JPEG sources ([`crate::pixel_digest::asset_png`]),
/// the original encoding for the rest (the archive writer converts those).
pub(crate) fn render(nodes: &[Node], pictures: Pictures) -> (String, Vec<(String, Vec<u8>)>) {
    let digests = if matches!(pictures, Pictures::Referenced { .. }) {
        let mut images: Vec<&[u8]> = Vec::new();
        crate::document::for_each_picture_in(nodes, &mut |n| {
            if let Node::Picture {
                image: Some(img), ..
            } = n
            {
                images.push(img.data.as_slice());
            }
        });
        crate::pixel_digest::Assets::prepare(images)
    } else {
        crate::pixel_digest::Assets::empty()
    };
    let markers_only = nodes.iter().any(|n| matches!(n, Node::PageInfo { .. }))
        && !nodes.iter().any(is_page_break);
    let mut out = Out {
        lines: Vec::new(),
        pic_index: 0,
        assets: matches!(pictures, Pictures::Referenced { collect: true }).then(Vec::new),
        pictures,
        digests,
        threads: 0,
        tracks: 0,
        broken_onto: Vec::new(),
        pages: markers_only.then(PageBreaks::default),
        paging: Paging::new(nodes, markers_only),
    };
    out.push(0, "<doclang version=\"0.10\">".to_string());
    let mut i = 0usize;
    emit_nodes(&mut out, 1, nodes, &mut i, 0);
    // docling-core#993: the declared pages before the first content page
    // and after the last keep their places too.
    let (leading, trailing) = out.paging.edges();
    for _ in 0..leading {
        out.lines.insert(1, (1, "<page_break/>".to_string()));
    }
    for _ in 0..trailing {
        out.push(1, "<page_break/>".to_string());
    }
    out.push(0, "</doclang>".to_string());
    let assets = out.assets.take().unwrap_or_default();
    (out.finish(), assets)
}

/// Emit nodes at list-nesting `level`; consumes consecutive ListItems into
/// `<list>` blocks (recursing for deeper levels).
fn emit_nodes(out: &mut Out, depth: i32, nodes: &[Node], i: &mut usize, level: u8) {
    while *i < nodes.len() {
        // A page marker of a stream without explicit breaks: the next
        // element written starts this page ([`PageBreaks`]).
        if let (Node::PageInfo { .. }, Some(pages)) = (&nodes[*i], out.pages.as_mut()) {
            pages.page += 1;
            let page = pages.page;
            let number = out.paging.number(page);
            // A threaded item's fragment already broke onto this page.
            if let Some(k) = out.broken_onto.iter().position(|&b| b == number) {
                out.broken_onto.remove(k);
                if let Some(pages) = out.pages.as_mut() {
                    pages.written = Some(page);
                }
            }
            *i += 1;
            continue;
        }
        let start = out.lines.len();
        if !emit_node(out, depth, nodes, i, level) {
            break;
        }
        if out.lines.len() > start {
            if let Some(pages) = out.pages.as_mut() {
                let (page, written) = (pages.page, pages.written);
                // A threaded item's last fragment may sit on a later page.
                pages.written = Some(written.map_or(page, |w| w.max(page)));
                if let Some(w) = written.filter(|&w| page > w) {
                    let (prev, next) = (out.paging.number(w), out.paging.number(page));
                    for _ in 0..out.paging.breaks(Some(prev), Some(next)) {
                        out.lines
                            .insert(start, (depth, "<page_break/>".to_string()));
                    }
                } else if page > 0 {
                    let number = out.paging.number(page);
                    out.paging.content_on(number);
                }
            }
        }
    }
}

/// Write a page break of a node stream; the next node may name its page.
fn emit_page_break(out: &mut Out, depth: i32, nodes: &[Node], i: usize) {
    // Onto a page a threaded item's fragments already broke onto:
    // that break was written between them.
    let onto = match nodes.get(i + 1) {
        Some(Node::PageInfo { page_no, .. }) => Some(*page_no),
        _ => None,
    };
    match onto.and_then(|p| out.broken_onto.iter().position(|&b| b == p)) {
        Some(k) => {
            out.broken_onto.remove(k);
        }
        None => {
            let prev = out.paging.current;
            for _ in 0..out.paging.breaks(prev, onto) {
                out.push(depth, "<page_break/>".to_string());
            }
        }
    }
}

/// One element of [`emit_nodes`]' walk at `nodes[*i]`, advancing `i`;
/// `false` when the walk at this list level ends there.
fn emit_node(out: &mut Out, depth: i32, nodes: &[Node], i: &mut usize, level: u8) -> bool {
    {
        if let Some(next) = emit_threaded(out, depth, nodes, *i) {
            *i = next;
            return true;
        }
        match &nodes[*i] {
            Node::Heading { level, text } => {
                let open = if *level <= 1 {
                    "heading".to_string()
                } else {
                    // Clamp to the heading vocabulary (docling-core#688): deep
                    // section headers serialize as level 6 instead of raising.
                    format!("heading level=\"{}\"", (*level).min(6))
                };
                emit_text_element(out, depth, &open, "heading", text, None);
                *i += 1;
            }
            Node::Paragraph { text } | Node::ListText { text, .. } => {
                // A standalone display equation (docling's block `FormulaItem`) is
                // stored as a `$$…$$` paragraph so Markdown/JSON render the fenced
                // math; DocLang emits it as a `<formula>` element.
                if let Some(latex) = text
                    .strip_prefix("$$")
                    .and_then(|t| t.strip_suffix("$$"))
                    .filter(|t| !t.is_empty())
                {
                    out.push(depth, format!("<formula>{}</formula>", escape_text(latex)));
                } else {
                    emit_text_element(out, depth, "text", "text", text, None);
                }
                *i += 1;
            }
            Node::Caption { text, href } => {
                emit_standalone_caption(out, depth, text, href.as_deref(), None);
                *i += 1;
            }
            Node::LabeledText { .. } => {
                let para = nodes[*i].labeled_as_paragraph();
                emit_nodes(
                    out,
                    depth,
                    std::slice::from_ref(para.as_ref()),
                    &mut 0,
                    level,
                );
                *i += 1;
            }
            Node::CheckboxItem { checked, text } => {
                // A `<text>` opening with `<checkbox class="selected|unselected"/>`,
                // the label right after it — one body, so no space between.
                let class = if *checked { "selected" } else { "unselected" };
                out.push(
                    depth,
                    format!(
                        "<text><checkbox class=\"{class}\"/>{}</text>",
                        escape_text(text)
                    ),
                );
                *i += 1;
            }
            Node::Code { language, text, .. } => {
                emit_code(out, depth, language.as_deref(), text, None);
                *i += 1;
            }
            // A CodeFormula-decoded display formula: a `<formula>` element like
            // the inline-math one, with the layout location when present.
            Node::Formula {
                latex, location, ..
            } => {
                if let Some(loc) = location {
                    out.push(depth, "<formula>".to_string());
                    push_location(out, depth + 1, loc);
                    if !latex.is_empty() {
                        out.push(depth + 1, escape_text(latex));
                    }
                    out.push(depth, "</formula>".to_string());
                } else {
                    let body = escape_text(latex);
                    // A `<content>` wrapper (a multi-line formula: a LaTeX
                    // `equation` keeping its `\begin`/`\end`) is an element
                    // child, which minidom prints in block form.
                    if body.starts_with("<content>") {
                        out.push(depth, "<formula>".to_string());
                        out.push(depth + 1, body);
                        out.push(depth, "</formula>".to_string());
                    } else {
                        out.push(depth, format!("<formula>{body}</formula>"));
                    }
                }
                *i += 1;
            }
            Node::PageFurniture {
                footer,
                location,
                text,
            } => {
                let tag = if *footer {
                    "page_footer"
                } else {
                    "page_header"
                };
                out.push(depth, format!("<{tag}>"));
                out.push(depth + 1, "<layer value=\"furniture\"/>".to_string());
                push_location(out, depth + 1, location);
                if !text.is_empty() {
                    out.push(depth + 1, escape_text(text));
                }
                out.push(depth, format!("</{tag}>"));
                *i += 1;
            }
            Node::FurnitureText { label, text } => {
                out.push(depth, format!("<{label}>"));
                out.push(depth + 1, "<layer value=\"furniture\"/>".to_string());
                if !text.is_empty() {
                    out.push(depth + 1, escape_text(text));
                }
                out.push(depth, format!("</{label}>"));
                *i += 1;
            }
            Node::Table(t) => {
                emit_table(out, depth, t);
                *i += 1;
            }
            // Classifier predictions are JSON-only; DocLang keeps the plain
            // `<picture>` shape.
            Node::Picture {
                caption,
                caption_href,
                image,
                ..
            } => {
                emit_picture(
                    out,
                    depth,
                    caption.as_deref(),
                    caption_href.as_deref(),
                    image.as_ref(),
                    None,
                );
                *i += 1;
            }
            Node::Chart {
                kind,
                table,
                caption,
                location,
            } => {
                emit_chart(
                    out,
                    depth,
                    kind,
                    table,
                    caption.as_deref(),
                    location.as_ref(),
                );
                *i += 1;
            }
            Node::DoclangOnly(inner) => {
                if matches!(**inner, Node::PageBreak) {
                    emit_page_break(out, depth, nodes, *i);
                    *i += 1;
                    return true;
                }
                let mut j = 0;
                emit_nodes(out, depth, std::slice::from_ref(inner), &mut j, level);
                *i += 1;
            }
            Node::ListItem { level: l, .. } => {
                if *l < level {
                    return false; // caller's list continues / closes
                }
                emit_list(out, depth, nodes, i, *l);
            }
            Node::TrackItem { .. } => {
                emit_track(out, depth, None, &nodes[*i]);
                *i += 1;
            }
            // DocLang has no group element: a group's children render in place.
            // A layered group (a hidden sheet) stamps its layer on each child,
            // exactly as a `Node::Furniture` wrapper around each one would.
            Node::Group {
                children, layer, ..
            } => {
                match layer {
                    Some(l) => {
                        for child in children {
                            emit_furniture(out, depth, *l, child);
                        }
                    }
                    None => {
                        let mut j = 0usize;
                        emit_nodes(out, depth, children, &mut j, 0);
                    }
                }
                *i += 1;
            }
            Node::FieldRegion { items } => {
                emit_field_region(out, depth, items);
                *i += 1;
            }
            // DocLang has no element for a key-value graph.
            Node::KeyValueGraph { .. } => *i += 1,
            Node::InlineGroup {
                unwrapped, runs, ..
            } => {
                emit_inline_group(out, depth, *unwrapped, runs);
                *i += 1;
            }
            // Unlocated (the stage only marks located PDF items): the runs
            // as an inline group.
            Node::ScriptText { runs, .. } => {
                let runs: Vec<InlineRun> = runs.iter().map(script_inline_run).collect();
                emit_inline_group(out, depth, false, &runs);
                *i += 1;
            }
            Node::Furniture { layer, inner } => {
                emit_furniture(out, depth, *layer, inner);
                *i += 1;
            }
            // A docx comment serializes exactly like any notes-layer text —
            // upstream's DocLang carries no group for it, only the flat item.
            Node::CommentSection { text, .. } => {
                emit_furniture(
                    out,
                    depth,
                    ContentLayer::Notes,
                    &Node::Paragraph { text: text.clone() },
                );
                *i += 1;
            }
            // The annotation is a JSON-only cross-reference; DocLang emits the
            // item itself.
            Node::Commented { inner, .. } => {
                emit_nodes(out, depth, std::slice::from_ref(inner), &mut 0, level);
                *i += 1;
            }
            Node::Located { location, inner } => {
                emit_located(out, depth, location, inner);
                *i += 1;
            }
            // Exact page provenance feeds the JSON export only; DocLang takes
            // its `<location>` tokens from the grid wrapper inside.
            Node::Prov { inner, .. } | Node::Track { inner, .. } => {
                emit_nodes(out, depth, std::slice::from_ref(inner), &mut 0, level);
                *i += 1;
            }
            Node::PageBreak => {
                emit_page_break(out, depth, nodes, *i);
                *i += 1;
            }
            // Page markers feed the JSON export only — DocLang stays unchanged
            // (its geometry travels in the <location> tokens).
            Node::PageInfo { page_no, .. } => {
                // A page-tied stream's page ([`Paging`]): the first one walked
                // is the first content page.
                if !out.paging.declared.is_empty() && out.pages.is_none() {
                    out.paging.current = Some(*page_no);
                    out.paging.first.get_or_insert(*page_no);
                }
                *i += 1;
            }
            Node::ProvContinuation { .. } => {
                *i += 1;
            }
            // A link destination (#852) feeds the JSON export only.
            Node::Anchor { .. } => {
                *i += 1;
            }
            // A PDF picture's contained text feeds the JSON export only, so
            // the DocLang output is unchanged. (Upstream's DocLang picture
            // serializer does print a picture's children inside its body.)
            Node::PictureChildren(_) => {
                *i += 1;
            }
            Node::TextDump(text) => {
                emit_text_dump(out, depth, text);
                *i += 1;
            }
        }
    }
    true
}

/// A plain-text dump: one text item holding the whole text — docling-core's
/// `_escape_text` of it (a CDATA section when it holds XML-significant
/// characters, a `<content>` wrapper for its line breaks, which DocLang 0.9
/// would otherwise read as spaces).
fn emit_text_dump(out: &mut Out, depth: i32, text: &str) {
    out.push(depth, format!("<text>{}</text>", escape_text(text)));
}

/// A [`Node::ScriptText`] run as an inline run: its text at its script
/// position, no other formatting.
fn script_inline_run(run: &crate::ScriptRun) -> InlineRun {
    InlineRun {
        text: run.text.clone(),
        script: run.script,
        ..InlineRun::default()
    }
}

/// Render a [`Node::InlineGroup`] — docling's `InlineGroup`. Reproduces the
/// reference's `minidom.toprettyxml` layout, which is fully determined by how
/// `writexml` writes text nodes (`indent + data + newl`) once the runs are
/// joined by the `"\n"` record delimiter and the empty-line filter runs:
///
/// * A styled run becomes a nested element (`<italic><bold>…`) via
///   [`emit_styled`]; leaf elements inline, multi-layer ones in block form.
/// * A plain run is a bare text node. Its `"\n"`-delimited leading newline
///   pushes it to column 0 — except the *first* child of a `<text>` wrapper,
///   which has no leading newline and stays indented.
/// * `unwrapped` groups (docling parent is a heading/text) carry no `<text>`;
///   an all-plain wrapped group collapses to a single inline text node with a
///   trailing newline before `</text>`.
fn emit_inline_group(out: &mut Out, depth: i32, unwrapped: bool, runs: &[InlineRun]) {
    let body = inline_runs_markup(runs);
    if unwrapped {
        if !body.is_empty() {
            out.push(depth, body);
        }
    } else {
        out.push(depth, format!("<text>{body}</text>"));
    }
}

/// Emit the child runs of an inline group at `depth` (the body shared by a
/// wrapped `<text>` group and a list item's bare content). A `<content>`-wrapped
/// run is an *element* child → indented; a bare text/CDATA node sits at column 0
/// (its record delimiter's leading newline), except the first child, which has
/// no leading newline and stays indented. Styled/formula runs are elements.
fn emit_inline_runs_body(out: &mut Out, depth: i32, runs: &[InlineRun]) {
    let body = inline_runs_markup(runs);
    if !body.is_empty() {
        out.push(depth, body);
    }
}

/// An inline group's runs concatenated (`DocLangInlineSerializer`: no
/// delimiter — each run carries its own whitespace).
fn inline_runs_markup(runs: &[InlineRun]) -> String {
    runs.iter().map(inline_run_markup).collect()
}

/// One run of an inline group: a plain text node, a `<formula>`, or the
/// run's formatting tags around its escaped text.
fn inline_run_markup(run: &InlineRun) -> String {
    if run.is_plain() {
        escape_text(&run.text)
    } else if run.formula {
        format!("<formula>{}</formula>", escape_text(&run.text))
    } else {
        styled(&style_tags(run), &escape_text(&run.text))
    }
}

/// The DocLang wrapping tags for a run, outermost first. docling applies
/// formatting in the order bold → italic → underline → strikethrough → script,
/// each wrapping the previous result, so the *last* applied is the outermost.
fn style_tags(run: &InlineRun) -> Vec<&'static str> {
    let mut tags = Vec::new();
    match run.script {
        Script::Sub => tags.push("subscript"),
        Script::Super => tags.push("superscript"),
        Script::Baseline => {}
    }
    if run.strike {
        tags.push("strikethrough");
    }
    if run.underline {
        tags.push("underline");
    }
    if run.italic {
        tags.push("italic");
    }
    if run.bold {
        tags.push("bold");
    }
    if run.code {
        tags.push("code");
    }
    tags
}

/// Emit a linear chain of wrapping `tags` (outer→inner) around `inner` text. A
/// single tag renders inline (`<bold>x</bold>`); nested tags render block-form,
/// the innermost (a text child) inline — matching minidom's single-text-child
/// rule at each level.
fn styled(tags: &[&str], inner: &str) -> String {
    let mut s = inner.to_string();
    for tag in tags.iter().rev() {
        s = format!("<{tag}>{s}</{tag}>");
    }
    s
}

/// The `(anchor, uri)` of a text that is nothing but one `[anchor](uri)` link —
/// the shape docling serializes with an `<href uri=…/>` head element instead of
/// inline Markdown.
fn lone_link(text: &str) -> Option<(String, String)> {
    let mut runs = inline_runs(text);
    if runs.len() != 1 {
        return None;
    }
    match runs.pop() {
        Some(Run::Link { anchor, uri }) => Some((anchor, uri)),
        _ => None,
    }
}

/// Render a [`Node::Furniture`] wrapper: the inner element with a
/// `<layer value="{layer}"/>` head (which forces the block form). Headings (the
/// HTML `<title>`, section chrome) and body text (docx comments, nav items) are
/// emitted with the layer token; other nodes fall back to their body rendering.
fn emit_furniture(out: &mut Out, depth: i32, layer: ContentLayer, inner: &Node) {
    let token = format!(
        "<layer value=\"{}\"/>",
        crate::doclang_xml::layer_value(layer)
    );
    match inner {
        Node::Heading { level, text } => {
            let open = if *level <= 1 {
                "heading".to_string()
            } else {
                // Clamp to the heading vocabulary (docling-core#688): deep
                // section headers serialize as level 6 instead of raising.
                format!("heading level=\"{}\"", (*level).min(6))
            };
            out.push(depth, format!("<{open}>"));
            out.push(depth + 1, token);
            out.push(depth + 1, escape_text(text));
            out.push(depth, "</heading>".to_string());
        }
        Node::Paragraph { text } => {
            out.push(depth, "<text>".to_string());
            // A furniture item that is nothing but one link keeps the block
            // `<href>` head the body path gives it (docling's hyperlink
            // post-processing runs before the layer token is written, so the
            // href comes first) — nav chrome like "Jump to content" is exactly
            // this shape.
            match lone_link(text) {
                Some((anchor, uri)) => {
                    out.push(depth + 1, format!("<href uri=\"{}\"/>", attr_escape(&uri)));
                    out.push(depth + 1, token);
                    if !anchor.trim().is_empty() {
                        emit_runs(out, depth + 1, inline_runs(&anchor));
                    }
                }
                None => {
                    out.push(depth + 1, token);
                    if has_styled_runs(text) {
                        // A mixed furniture text (a page header with a bold
                        // run) keeps its runs, as a body text does.
                        emit_runs(out, depth + 1, inline_runs(text));
                    } else {
                        out.push(depth + 1, escape_text(text));
                    }
                }
            }
            out.push(depth, "</text>".to_string());
        }
        // A furniture checkbox (a collapsed nav menu's toggle): the layer token
        // precedes the `<checkbox>` head, like every other furniture element.
        Node::CheckboxItem { checked, text } => {
            let class = if *checked { "selected" } else { "unselected" };
            out.push(
                depth,
                format!(
                    "<text>{token}<checkbox class=\"{class}\"/>{}</text>",
                    escape_text(text)
                ),
            );
        }
        // A located notes text (PPTX speaker notes: docling gives them a zero
        // bbox provenance): layer token first, then the location tokens.
        Node::Located { location, inner } => {
            if let Node::Paragraph { text } = &**inner {
                out.push(depth, "<text>".to_string());
                out.push(depth + 1, token);
                push_location(out, depth + 1, location);
                out.push(depth + 1, escape_text(text));
                out.push(depth, "</text>".to_string());
            } else if let Node::Picture { .. } = &**inner {
                // A located picture on a layer (a hidden PPTX picture): the
                // layer's picture — its image a data URI, as docling's archive
                // keeps every picture off the body — with the location after
                // the layer token.
                let start = out.lines.len();
                emit_furniture(out, depth, layer, inner);
                let at = out.lines[start..]
                    .iter()
                    .position(|(d, line)| *d == depth + 1 && *line == token)
                    .map_or(start + 1, |p| start + p + 1);
                for (k, v) in location.iter().enumerate() {
                    out.lines
                        .insert(at + k, (depth + 1, format!("<location value=\"{v}\"/>")));
                }
            } else {
                // A located heading or table (a hidden PPTX slide's title, a
                // table hidden in the Selection Pane): rendered as the body
                // renders it, the layer token entering its head just ahead of
                // the location — the schema's `element_head` order, after an
                // `<href>`.
                let start = out.lines.len();
                emit_located(out, depth, location, inner);
                if out.lines.len() > start {
                    let at = out.lines[start..]
                        .iter()
                        .position(|(d, line)| *d == depth + 1 && line.starts_with("<location "))
                        .map_or(start + 1, |p| start + p);
                    out.lines.insert(at, (depth + 1, token));
                }
            }
        }
        // A furniture inline group (a mixed-formatting header/footer paragraph):
        // wrapped in `<text>`, with each child run carrying its own layer token
        // (docling stamps the layer on every text item of the group).
        Node::InlineGroup { runs, .. } => {
            // docling-core 2.106: the runs carry no layer of their own (an
            // inline run inherits its host's), the `<text>` wrapper carries
            // the group's.
            out.push(
                depth,
                format!("<text>{token}{}</text>", inline_runs_markup(runs)),
            );
        }
        // A furniture picture (site-chrome logo/banner, header/footer image):
        // the layer token, a caption that carries its own `<href>`/`<layer>`
        // head when the caption is a link, then an embedded-image `<src>` when
        // the picture carries pixels (docling's referenced-asset conversion
        // skips furniture, so the image stays a base64 data URI) — head before
        // body, as the schema orders them (#797).
        Node::Picture {
            caption,
            caption_href,
            image,
            ..
        } => {
            let caption = caption.as_deref().filter(|c| !c.trim().is_empty());
            out.push(depth, "<picture>".to_string());
            out.push(depth + 1, token.clone());
            if let Some(c) = caption {
                out.push(depth + 1, "<caption>".to_string());
                // The caption's link travels either as its own `caption_href`
                // (the backends that keep the target out of the text) or inline
                // in the caption Markdown; both render as an `<href>` head.
                let link = caption_href
                    .clone()
                    .map(|uri| (c.to_string(), uri))
                    .or_else(|| lone_link(c));
                match link {
                    Some((anchor, uri)) => {
                        out.push(depth + 2, format!("<href uri=\"{}\"/>", attr_escape(&uri)));
                        out.push(depth + 2, token);
                        out.push(depth + 2, rtl_markup(escape_text(&anchor), &anchor));
                    }
                    None => {
                        out.push(depth + 2, token);
                        out.push(depth + 2, rtl_markup(escape_text(c), c));
                    }
                }
                out.push(depth + 1, "</caption>".to_string());
            }
            // The `<src>` is the picture's body: after the head's caption.
            if let Some(img) = image
                .as_ref()
                .filter(|_| out.pictures != Pictures::Placeholder)
            {
                // docling embeds the PIL-re-encoded PNG; a JPEG is re-encoded
                // here too, any other source keeps its own type in the URI.
                let (_, uri) = crate::pixel_digest::docling_data_uri(img);
                out.push(depth + 1, format!("<src uri=\"{uri}\"/>"));
            }
            out.push(depth, "</picture>".to_string());
        }
        // An invisible-layer table (a hidden spreadsheet sheet): the layer
        // token precedes the location/cells inside the `<table>`.
        Node::Table(table) => {
            out.push(depth, "<table>".to_string());
            out.push(depth + 1, token);
            if let Some(loc) = &table.location {
                push_location(out, depth + 1, loc);
            }
            emit_table_rows(out, depth, table);
            out.push(depth, "</table>".to_string());
        }
        // JSON-only wrappers: the layer reaches the node inside (a hidden
        // sheet's located table sits in its page provenance).
        Node::Prov { inner, .. } | Node::Track { inner, .. } | Node::Commented { inner, .. } => {
            emit_furniture(out, depth, layer, inner);
        }
        other => {
            let mut i = 0usize;
            emit_nodes(out, depth, std::slice::from_ref(other), &mut i, 0);
        }
    }
}

/// Render a `<picture>` — with optional layout provenance and caption. Empty
/// (no location, no caption) collapses to `<picture></picture>`.
fn emit_picture(
    out: &mut Out,
    depth: i32,
    caption: Option<&str>,
    caption_href: Option<&str>,
    image: Option<&crate::document::PictureImage>,
    location: Option<&[u16; 4]>,
) {
    let caption = caption.filter(|c| !c.trim().is_empty());
    // An image-bearing picture carries a referenced-image `<src>` naming the
    // exported asset (`assets/image_{index:06}_{sha256}.png`), matching docling's
    // referenced-image mode. docling re-encodes every image to PNG through PIL, so
    // the extension is always `.png`, and the digest is over the decoded pixels
    // (`PIL img.tobytes()`) — reproduced exactly for PNG and JPEG sources, the
    // encoded bytes otherwise (pixel_digest.rs).
    // The index counts every body picture, image-less ones too — docling's
    // `_with_pictures_refs` bumps `img_count` per `PictureItem`, not per image.
    let src = picture_src(out, image);
    if location.is_none() && caption.is_none() && src.is_none() {
        out.push(depth, "<picture></picture>".to_string());
        return;
    }
    // The element head (location, caption), then the body's `<src>` — the
    // DocLang schema's order, and docling-core's; the caption used to
    // follow the `<src>` (#797).
    out.push(depth, "<picture>".to_string());
    if let Some(loc) = location {
        push_location(out, depth + 1, loc);
    }
    if let Some(c) = caption {
        emit_caption(out, depth + 1, c, caption_href);
    }
    if let Some(s) = src {
        out.push(depth + 1, format!("<src uri=\"{}\"/>", attr_escape(&s)));
    }
    out.push(depth, "</picture>".to_string());
}

/// The `<src>` URI of the next body picture's `image` per the image mode,
/// counting the picture whether it has an image or not.
fn picture_src(out: &mut Out, image: Option<&crate::document::PictureImage>) -> Option<String> {
    let idx = out.pic_index;
    out.pic_index += 1;
    let img = image?;
    match out.pictures {
        Pictures::Placeholder => return None,
        Pictures::Embedded => return Some(crate::pixel_digest::docling_data_uri(img).1),
        Pictures::Referenced { .. } => {}
    }
    let path = format!(
        "assets/image_{idx:06}_{}.png",
        out.digests.digest(&img.data)
    );
    if out.assets.is_some() {
        let bytes = out.digests.take_png(&img.data);
        if let Some(assets) = out.assets.as_mut() {
            assets.push((path.clone(), bytes));
        }
    }
    Some(path)
}

/// A written `<track>`'s recordings as archive parts — `audio/N.<ext>` and
/// `video/N.<ext>` for the `N`-th `<track>` (`out.tracks`), the extension
/// the media type's — when the run collects assets (the archive) and the
/// track holds the file (`keep_media`); one it only references is not
/// stored, as docling-core cannot read it either.
pub(crate) fn track_media_assets(
    track_no: usize,
    media: [Option<&crate::document::MediaRef>; 2],
) -> Vec<(String, Vec<u8>)> {
    let mut parts = Vec::new();
    for (kind, m) in ["audio", "video"].into_iter().zip(media) {
        let Some(m) = m else { continue };
        match &m.data {
            Some(data) => parts.push((
                format!("{kind}/{track_no}.{}", m.extension()),
                data.as_ref().clone(),
            )),
            None => crate::debug_log!(
                "doclang: the {kind} of track {track_no} is not stored: the track does not hold it"
            ),
        }
    }
    parts
}

fn push_track_media(out: &mut Out, media: [Option<&crate::document::MediaRef>; 2]) {
    if let Some(assets) = out.assets.as_mut() {
        assets.extend(track_media_assets(out.tracks, media));
    }
}

/// docling-core#940's `<track>` for a [`Node::TrackItem`] — an ASR or video
/// transcript: a cue block per time ([`track_cues_markup`]), each segment a
/// turn of its words (the [`Node::Track`]'s `cue`, not the `[time: …]`
/// paragraph Markdown shows), each frame its block's `<frame>` with the
/// picture's caption, description and `<src>`. A child that is no timed
/// item (a blank segment's paragraph) is left out, as upstream leaves out
/// a track child that is no cue. One minified fragment: the
/// post-processing lays it out as docling-core does.
fn emit_track(out: &mut Out, depth: i32, location: Option<&[u16; 4]>, track: &Node) {
    let Node::TrackItem {
        caption,
        cover,
        audio,
        video,
        children,
    } = track
    else {
        return;
    };
    let caption = caption.as_deref();
    // The archive stores the recording a track holds as `audio/N.*` /
    // `video/N.*`, `N` the `<track>`'s position (`_doclang_archive_media`).
    out.tracks += 1;
    push_track_media(out, [audio.as_ref(), video.as_ref()]);
    // `_with_pictures_refs` numbers a track (its cover) with the pictures,
    // cover or not — the frames after it count from the next index.
    let cover = picture_src(out, cover.as_ref());
    let mut cues = Vec::new();
    for child in children {
        let Node::Track { track, cue, inner } = child else {
            crate::debug_log!("doclang: a track child that is no timed item is not serialized");
            continue;
        };
        let (start, end) = (track_msecs(track.start_time), track_msecs(track.end_time));
        match inner.as_ref() {
            Node::Picture { .. } => cues.push((start, end, TrackCue::Frame(inner.as_ref()))),
            _ => cues.push((
                start,
                end,
                TrackCue::Turn(TrackTurn {
                    text: cue.clone(),
                    voice: track.voice.clone(),
                }),
            )),
        }
    }
    let body = track_cues_markup(cues, |frame| {
        let Node::Picture {
            caption,
            image,
            description,
            ..
        } = frame
        else {
            return String::new();
        };
        let mut s = String::new();
        if let Some(c) = caption.as_deref().filter(|c| !c.trim().is_empty()) {
            s.push_str(&format!(
                "<caption>{}</caption>",
                rtl_markup(escape_text(c), c)
            ));
        }
        if let Some(d) = description {
            s.push_str(&format!(
                "<description>{}</description>",
                crate::doclang_xml::escape_text(&d.text, true)
            ));
        }
        if let Some(src) = picture_src(out, image.as_ref()) {
            s.push_str(&format!("<src uri=\"{}\"/>", attr_escape(&src)));
        }
        s
    });
    let mut head = String::new();
    if let Some([x0, y0, x1, y1]) = location {
        for v in [x0, y0, x1, y1] {
            head.push_str(&format!("<location value=\"{v}\"/>"));
        }
    }
    if let Some(c) = caption.filter(|c| !c.trim().is_empty()) {
        head.push_str(&format!(
            "<caption>{}</caption>",
            rtl_markup(escape_text(c), c)
        ));
    }
    if let Some(src) = cover {
        head.push_str(&format!(
            "<cover><src uri=\"{}\"/></cover>",
            attr_escape(&src)
        ));
    }
    // An empty track is still written (`suppress_empty_elements` is off by
    // default): a slide's audio without a preview keeps its place.
    out.push(depth, format!("<track>{head}{body}</track>"));
}

/// A `<caption>` — inline when plain text, or block form with an `<href uri=…/>`
/// head + caption text when the caption carries a hyperlink annotation
/// (`href` — an `<a href>` wrapped the image, #328) or *is* a single Markdown
/// link (docling's linked image captions).
fn emit_caption(out: &mut Out, depth: i32, text: &str, href: Option<&str>) {
    if let Some(uri) = href {
        out.push(depth, "<caption>".to_string());
        out.push(depth + 1, format!("<href uri=\"{}\"/>", attr_escape(uri)));
        out.push(depth + 1, rtl_markup(escape_text(text), text));
        out.push(depth, "</caption>".to_string());
        return;
    }
    if let Some(Run::Link { anchor, uri }) = inline_runs(text).into_iter().next() {
        if inline_runs(text).len() == 1 {
            out.push(depth, "<caption>".to_string());
            out.push(depth + 1, format!("<href uri=\"{}\"/>", attr_escape(&uri)));
            out.push(depth + 1, rtl_markup(escape_text(&anchor), &anchor));
            out.push(depth, "</caption>".to_string());
            return;
        }
    }
    if has_styled_runs(text) {
        // A mixed caption (docling-core#865) keeps its runs.
        out.push(depth, "<caption>".to_string());
        emit_runs(out, depth + 1, inline_runs(text));
        out.push(depth, "</caption>".to_string());
        return;
    }
    let body = rtl_markup(escape_text(text), text);
    out.push(depth, format!("<caption>{body}</caption>"));
}

/// A caption no picture or table hosts (an unpaired PDF caption, #1091; an
/// HTML `<caption>`/`<figcaption>` outside its host): a `<text>` element, as
/// docling-core writes a body-level `CAPTION` item — the 0.9 schema allows
/// `<caption>` only in an element head, so a top-level one fails validation
/// (#1103). An `href` annotation rides in the head, ahead of the location.
fn emit_standalone_caption(
    out: &mut Out,
    depth: i32,
    text: &str,
    href: Option<&str>,
    location: Option<&[u16; 4]>,
) {
    let Some(uri) = href else {
        emit_text_element(out, depth, "text", "text", text, location);
        return;
    };
    out.push(depth, "<text>".to_string());
    out.push(depth + 1, format!("<href uri=\"{}\"/>", attr_escape(uri)));
    if let Some(loc) = location {
        push_location(out, depth + 1, loc);
    }
    if !text.is_empty() {
        emit_runs(out, depth + 1, inline_runs(text));
    }
    out.push(depth, "</text>".to_string());
}

/// If `text` is a single `[anchor](uri)` Markdown link, return just `anchor`;
/// otherwise return `text` unchanged. Used when the link's uri rides in a list
/// item's `<href>` head, so the content keeps only the anchor text.
fn strip_lone_link(text: &str) -> Cow<'_, str> {
    if let Some(rest) = text.strip_prefix('[') {
        if let Some(close) = rest.find("](") {
            if rest.ends_with(')') {
                let anchor = &rest[..close];
                let uri = &rest[close + 2..rest.len() - 1];
                if !anchor.contains(['[', ']']) && !uri.contains(['(', ')']) {
                    return Cow::Owned(anchor.to_string());
                }
            }
        }
    }
    Cow::Borrowed(text)
}

/// A located paragraph or heading followed by [`Node::ProvContinuation`]
/// markers — an item with several `prov` entries — as docling-core's
/// `DocLangTextSerializer` writes it (#1207): one element per fragment, each
/// with its box and a `<thread thread_id="N"/>` head shared by all, a
/// `<page_break/>` between two on different pages. Returns the index after
/// the markers, or `None` when `nodes[i]` is no such item.
///
/// Deliberate divergence: upstream cuts each fragment at its `charspan`
/// (`orig[start:end]`), and docling's merged paragraphs leave the joining
/// space in neither span (`ReadingOrderModel`: the next starts one past the
/// previous end), so its threads read back glued (`andcontinues`). Here a
/// fragment runs up to where the next one starts, which reads back as the
/// text it was; spans without a gap (a docling-JSON input's, upstream's own
/// fixtures) cut the same either way. Only a fragment of a known page — a
/// docling-JSON input's — gets its page break: the PDF stream writes no page
/// breaks yet.
fn emit_threaded(out: &mut Out, depth: i32, nodes: &[Node], i: usize) -> Option<usize> {
    let (head_page, located) = match &nodes[i] {
        Node::Prov { page_no, inner, .. } => (Some(*page_no), &**inner),
        other => (None, other),
    };
    let Node::Located { location, inner } = located else {
        return None;
    };
    let conts: Vec<&Node> = nodes[i + 1..]
        .iter()
        .take_while(|n| matches!(n, Node::ProvContinuation { .. }))
        .collect();
    if conts.is_empty() {
        return None;
    }
    let paragraph = inner.labeled_as_paragraph();
    let (open, tag, text) = match &*paragraph {
        Node::Heading { level, text } => (
            if *level <= 1 {
                "heading".to_string()
            } else {
                format!("heading level=\"{}\"", (*level).min(6))
            },
            "heading",
            text,
        ),
        Node::Paragraph { text } if !(text.starts_with("$$") && text.ends_with("$$")) => {
            ("text".to_string(), "text", text)
        }
        _ => return None,
    };
    // Fragments are cut from the plain text; a styled one keeps its one
    // element (its runs would not survive the cut).
    if !matches!(inline_runs(text).as_slice(), [Run::Plain(_)]) {
        return None;
    }
    let chars: Vec<char> = unescape_stored(text).chars().collect();
    let mut starts = vec![0usize];
    let head_page = head_page.or_else(|| {
        out.pages
            .as_ref()
            .filter(|p| p.page > 0)
            .map(|p| out.paging.number(p.page))
    });
    let mut boxes = vec![(*location, head_page)];
    for c in &conts {
        if let Node::ProvContinuation {
            location,
            span,
            exact,
            page_skip,
            ..
        } = c
        {
            let prev = *starts.last().unwrap_or(&0);
            starts.push(span[0].clamp(prev, chars.len()));
            // A PDF fragment's page counts in page markers from the
            // paragraph's, as the stream's page breaks do ([`PageBreaks`]).
            let page = exact.map(|p| p.page_no).or_else(|| {
                out.pages
                    .as_ref()
                    .filter(|p| p.page > 0)
                    .map(|p| out.paging.number(p.page + *page_skip))
            });
            boxes.push((*location, page));
        }
    }
    out.threads += 1;
    let thread = out.threads;
    for (k, &(loc, page)) in boxes.iter().enumerate() {
        if k > 0 {
            if let (Some(prev), Some(page)) = (boxes[k - 1].1, page) {
                if prev != page {
                    for _ in 0..out.paging.breaks(Some(prev), Some(page)) {
                        out.push(depth, "<page_break/>".to_string());
                    }
                    out.broken_onto.push(page);
                }
            }
        }
        let end = starts.get(k + 1).copied().unwrap_or(chars.len());
        let frag: String = chars[starts[k]..end].iter().collect();
        out.push(depth, format!("<{open}>"));
        out.push(depth + 1, format!("<thread thread_id=\"{thread}\"/>"));
        if loc != [0, 0, 0, 0] {
            push_location(out, depth + 1, &loc);
        }
        if !frag.is_empty() {
            let mut body = crate::doclang_xml::escape_text(&frag, true);
            if is_rtl(&frag) {
                body = format!("<rtl>{body}</rtl>");
            }
            out.push(depth + 1, body);
        }
        out.push(depth, format!("</{tag}>"));
    }
    Some(i + 1 + conts.len())
}

/// Render a [`Node::Located`] wrapper: the inner element with its `<location>`
/// tokens as the first children.
fn emit_located(out: &mut Out, depth: i32, location: &[u16; 4], inner: &Node) {
    match inner {
        // A slide's media object (docling#4752): the track's location
        // heads it.
        Node::TrackItem { .. } => emit_track(out, depth, Some(location), inner),
        Node::Heading { level, text } => {
            let open = if *level <= 1 {
                "heading".to_string()
            } else {
                // Clamp to the heading vocabulary (docling-core#688): deep
                // section headers serialize as level 6 instead of raising.
                format!("heading level=\"{}\"", (*level).min(6))
            };
            emit_text_element(out, depth, &open, "heading", text, Some(location));
        }
        Node::Paragraph { text } => {
            emit_text_element(out, depth, "text", "text", text, Some(location));
        }
        Node::LabeledText { .. } => {
            emit_located(out, depth, location, &inner.labeled_as_paragraph())
        }
        // A marked PDF item (#1005): its element with the item's location,
        // then the runs as docling-core's inline serializer writes them
        // (`E = mc<superscript>2</superscript> here`).
        Node::ScriptText { inner, runs } => {
            let tag = match inner.as_ref() {
                Node::LabeledText { label, .. } if label == "footnote" => "footnote",
                _ => "text",
            };
            out.push(depth, format!("<{tag}>"));
            push_location(out, depth + 1, location);
            let runs: Vec<InlineRun> = runs.iter().map(script_inline_run).collect();
            emit_inline_runs_body(out, depth + 1, &runs);
            out.push(depth, format!("</{tag}>"));
        }
        Node::Picture {
            caption,
            caption_href,
            image,
            ..
        } => {
            emit_picture(
                out,
                depth,
                caption.as_deref(),
                caption_href.as_deref(),
                image.as_ref(),
                Some(location),
            );
        }
        Node::Table(t) => {
            // The wrapper's location takes precedence over any on the table.
            let mut t = t.clone();
            t.location = Some(*location);
            emit_table(out, depth, &t);
        }
        Node::Code { language, text, .. } => {
            emit_code(out, depth, language.as_deref(), text, Some(location));
        }
        // An unpaired PDF caption (#1091) keeps its location (#1103).
        Node::Caption { text, href } => {
            emit_standalone_caption(out, depth, text, href.as_deref(), Some(location));
        }
        // Other node kinds carry no location today — render them as-is.
        // (Located list items are routed to emit_list by emit_nodes so they
        // still group into one `<list>`.)
        other => {
            let mut i = 0usize;
            emit_nodes(out, depth, std::slice::from_ref(other), &mut i, 0);
        }
    }
}

fn emit_list(out: &mut Out, depth: i32, nodes: &[Node], i: &mut usize, level: u8) {
    // The list kind follows the first item's DocLang overlay when it has one
    // (a docx multilevel item is a Markdown bullet but a DocLang ordered item).
    let ordered = match &nodes[*i] {
        Node::ListItem { ordered, dclx, .. } => dclx.as_ref().map_or(*ordered, |d| d.ordered),
        _ => false,
    };
    let open = if ordered {
        "<list class=\"ordered\">"
    } else {
        "<list>"
    };
    out.push(depth, open.to_string());
    let start = *i;
    while *i < nodes.len() {
        match &nodes[*i] {
            Node::ListItem {
                level: l,
                text,
                marker,
                ordered: o,
                number,
                first_in_list,
                location,
                dclx,
                split: _,
                href,
                layer,
                anchors: _,
            } if *l == level => {
                // The DocLang overlay wins over the flat Markdown fields for the
                // list kind and marker (see `ListItemDclx`).
                let eff_marker = dclx.as_ref().map_or(marker.as_ref(), |d| d.marker.as_ref());
                // A new sibling list at this depth closes this one (the caller
                // re-opens): the backend flagged a fresh list — the one
                // boundary rule shared with the Markdown and JSON serializers
                // (#385; the kind-flip and number-gap guesses are gone).
                if *i != start && *first_in_list {
                    break;
                }
                // docling wraps a list item's content in `<text>` when a nested
                // list follows it *anywhere* inside the same `<list>` — its
                // `_list_item_has_segment_siblings` scans the parent group's
                // children after the item; a plain item with no later nested
                // list stays bare.
                let has_nested = {
                    let mut found = false;
                    let mut j = *i + 1;
                    while let Some(Node::ListItem {
                        level: nl,
                        first_in_list: nf,
                        ..
                    }) = nodes.get(j)
                    {
                        if *nl > level {
                            found = true;
                            break;
                        }
                        if *nl < level {
                            break;
                        }
                        // The same run-break rule as the main loop: a sibling
                        // list at this depth ends this `<list>` element.
                        if *nf {
                            break;
                        }
                        j += 1;
                    }
                    found
                };
                // An enumeration marker (HTML/DOCX ordered items) rides inside
                // the `<ldiv>`; without one the delimiter is self-closing.
                match eff_marker {
                    Some(m) => {
                        out.push(depth + 1, "<ldiv>".to_string());
                        out.push(depth + 2, format!("<marker>{}</marker>", escape_text(m)));
                        out.push(depth + 1, "</ldiv>".to_string());
                    }
                    None => out.push(depth + 1, "<ldiv/>".to_string()),
                }
                // docling emits an `<href>` head only when the item's whole
                // content is a lone link (`[anchor](uri)`); a mixed item
                // (`text [anchor](uri) …`) keeps the anchor inline with no
                // head. A non-body layer always rides in the head.
                let stripped = strip_lone_link(text);
                let eff_href = href
                    .as_deref()
                    .filter(|_| matches!(stripped, Cow::Owned(_)));
                let head = dclx.is_none() && (eff_href.is_some() || layer.is_some());
                // Layout provenance (PPTX shapes): the four `<location>` tokens
                // follow the `<ldiv>` and precede the item's content, matching
                // docling's element head inside the list — after an `<href>`
                // or `<layer>` token when the item has one.
                if let Some(loc) = location.as_ref().filter(|_| !head) {
                    push_location(out, depth + 1, loc);
                }
                match dclx {
                    // Structured DocLang content (equations/formatting): the runs
                    // render directly. The same `<text>` wrap rule as plain items
                    // applies — a nested list following the item wraps its
                    // content (docling's `_list_item_has_segment_siblings`).
                    Some(d) if !d.runs.is_empty() => {
                        if has_nested {
                            out.push(depth + 1, "<text>".to_string());
                            emit_inline_runs_body(out, depth + 2, &d.runs);
                            out.push(depth + 1, "</text>".to_string());
                        } else {
                            emit_inline_runs_body(out, depth + 1, &d.runs);
                        }
                    }
                    // A clean-text override (multilevel numbering) re-parses like
                    // a normal item but from the overlay's text.
                    Some(d) => emit_list_item_content(out, depth + 1, &d.text, has_nested),
                    None => {
                        if head {
                            let content: &str = if eff_href.is_some() {
                                stripped.as_ref()
                            } else {
                                text.as_str()
                            };
                            emit_list_item_with_head(
                                out,
                                depth + 1,
                                content,
                                has_nested,
                                eff_href,
                                *layer,
                                location.as_ref(),
                            );
                        } else {
                            emit_list_item_content(out, depth + 1, text, has_nested);
                        }
                    }
                }
                *i += 1;
            }
            Node::ListItem { level: l, .. } if *l > level => {
                emit_list(out, depth + 1, nodes, i, *l);
            }
            // An empty paragraph between two items of the *same* list run is
            // absorbed (docling deletes the empty text it added on close when
            // it reuses the ListGroup for the same numId). When the next item
            // starts a *new* list (the backend's fresh-list flag), no reuse
            // happens and the empty text survives.
            Node::Paragraph { text }
                if text.is_empty()
                    && matches!(
                        nodes.get(*i + 1),
                        Some(Node::ListItem { level: nl, first_in_list: nf, .. })
                            if *nl > level || (*nl == level && !*nf)
                    ) =>
            {
                *i += 1;
            }
            _ => break,
        }
    }
    out.push(depth, "</list>".to_string());
}

/// Render a list item's content after its `<ldiv/>`. docling wraps the content
/// in `<text>` when the item has a "segment sibling" — a nested list following
/// it — and otherwise emits it bare (a plain item as indented text, a formatted
/// one as its inline elements). (A uniformly-formatted item that docling stores
/// with direct formatting rather than an inline group is also wrapped, but that
/// backend-structural distinction isn't recoverable from the flat model.)
/// A list item whose head carries an `<href>` and/or `<layer>` (HTML links /
/// site chrome). Bare content puts the head right after the `<ldiv>` then the
/// anchor text; wrapped content (a `<text>` element, e.g. an item with a nested
/// sublist) puts the head *inside* the `<text>`.
fn emit_list_item_with_head(
    out: &mut Out,
    depth: i32,
    text: &str,
    has_nested: bool,
    href: Option<&str>,
    layer: Option<ContentLayer>,
    location: Option<&[u16; 4]>,
) {
    // docling's head order: the link, the layer, then the location.
    let head = |out: &mut Out, d: i32| {
        if let Some(uri) = href {
            out.push(d, format!("<href uri=\"{}\"/>", attr_escape(uri)));
        }
        if let Some(l) = layer {
            out.push(
                d,
                format!("<layer value=\"{}\"/>", crate::doclang_xml::layer_value(l)),
            );
        }
        if let Some(loc) = location {
            push_location(out, d, loc);
        }
    };
    if has_nested {
        out.push(depth, "<text>".to_string());
        head(out, depth + 1);
        emit_runs(out, depth + 1, inline_runs(text));
        out.push(depth, "</text>".to_string());
    } else {
        head(out, depth);
        emit_runs(out, depth, inline_runs(text));
    }
}

fn emit_list_item_content(out: &mut Out, depth: i32, text: &str, has_nested: bool) {
    // docling models an HTML list item's inline content as an InlineGroup: each
    // text node / inline element becomes a separate child, links flatten to
    // their anchor (the href is dropped in inline scope), and the children are
    // rendered on their own lines. Re-parse the Markdown markers into runs and
    // mirror that layout.
    // A linked item: an href applies to all content of its element, so a
    // link the whole item shares is a `<text>` with that head and a linked
    // run is a `<text>` of its own (docling-core#1019) — the Markdown runs
    // below carry no links.
    let link_runs = inline_runs(text);
    if link_runs.iter().any(|r| matches!(r, Run::Link { .. })) && !text.contains("~~") {
        if shared_link(&link_runs).is_some() || has_nested {
            emit_text_element(out, depth, "text", "text", text, None);
        } else {
            emit_runs(out, depth, link_runs);
        }
        return;
    }
    let runs = inline_runs_from_markdown(text);
    let single_plain = runs.len() <= 1 && runs.first().is_none_or(|r| r.is_plain());
    if single_plain {
        if has_nested {
            emit_text_element(out, depth, "text", "text", text, None);
        } else if !text.trim().is_empty() {
            // The original text, not the re-parsed run: an unformatted item keeps
            // its raw boundary whitespace (docling stores the backend's run text
            // verbatim, and the serializer preserves it with `<content>`).
            emit_text_node(out, depth, text);
        }
    } else if has_nested {
        emit_inline_group(out, depth, false, &runs);
    } else {
        // Bare multi-segment item: the runs render at the item's own depth, the
        // first indented and the rest column-0 (minidom's text-child layout).
        emit_inline_runs_body(out, depth, &runs);
    }
}

fn emit_field_region(out: &mut Out, depth: i32, items: &[FieldItem]) {
    out.push(depth, "<field_region>".to_string());
    for item in items {
        out.push(depth + 1, "<field_item>".to_string());
        if let Some(m) = item.marker.as_ref().filter(|s| !s.is_empty()) {
            out.push(depth + 2, format!("<marker>{}</marker>", escape_text(m)));
        }
        if let Some(k) = item.key.as_ref().filter(|s| !s.is_empty()) {
            out.push(depth + 2, format!("<key>{}</key>", escape_text(k)));
        }
        if let Some(v) = item.value.as_ref().filter(|s| !s.is_empty()) {
            out.push(depth + 2, format!("<value>{}</value>", escape_text(v)));
        }
        out.push(depth + 1, "</field_item>".to_string());
    }
    out.push(depth, "</field_region>".to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// docling-core#940's cue blocks: turns with the same times share a
    /// block, a voice before each turn that has one and an empty one ending
    /// a speaker's turn, a frame joining the block that starts at its time
    /// (else a block of its own, an instant with no end), the blocks in
    /// start order; times rounded half to even, as Python's `round`.
    #[test]
    fn track_cue_blocks_follow_docling_core() {
        let turn = |text: &str, voice: Option<&str>| {
            TrackCue::<&str>::Turn(TrackTurn {
                text: text.into(),
                voice: voice.map(str::to_string),
            })
        };
        let cues = vec![
            (4_000, 6_500, turn("Second", None)),
            (0, 3_723_500, turn("Hi", Some("Ann"))),
            (0, 3_723_500, turn("there", None)),
            (4_000, 4_000, TrackCue::Frame("f1")),
            (9_000, 9_000, TrackCue::Frame("f2")),
        ];
        assert_eq!(
            track_cues_markup(cues, |f| format!("<src uri=\"{f}\"/>")),
            "<bdiv/><seconds value=\"0\"/><hours value=\"1\"/><minutes value=\"2\"/>\
             <seconds value=\"3\"/><msecs value=\"500\"/><voice>Ann</voice>Hi<voice></voice>there\
             <bdiv/><seconds value=\"4\"/><seconds value=\"6\"/><msecs value=\"500\"/>\
             <frame><src uri=\"f1\"/></frame>Second\
             <bdiv/><seconds value=\"9\"/><frame><src uri=\"f2\"/></frame>"
        );
        assert_eq!(track_msecs(0.0005), 0);
        assert_eq!(track_msecs(0.0015), 2);
        assert_eq!(track_msecs(2.12), 2120);
    }

    /// #1207: a PDF paragraph the assembler joined across a page break
    /// (#1127) is one threaded fragment per box. docling's spans leave the
    /// joining space in neither fragment; ours run each fragment up to the
    /// next, so the thread reads back as the text it was. Without page
    /// markers no page is known, so no break comes between them (with
    /// them, `pdf_thread_breaks_between_its_pages`).
    #[test]
    fn joined_paragraph_is_a_thread_of_its_boxes() {
        let text = "starts here and continues there";
        let head = "starts here and".chars().count();
        let doclang = export_to_doclang(&[
            Node::Located {
                location: [10, 400, 250, 500],
                inner: Box::new(Node::Paragraph { text: text.into() }),
            },
            Node::ProvContinuation {
                location: [10, 10, 250, 60],
                prev_end: head,
                span: [head + 1, text.chars().count()],
                page_skip: 1,
                exact: None,
            },
        ]);
        let want = concat!(
            "  <text>\n    <thread thread_id=\"1\"/>\n",
            "    <location value=\"10\"/>\n    <location value=\"400\"/>\n",
            "    <location value=\"250\"/>\n    <location value=\"500\"/>\n",
            "    <content>starts here and </content>\n  </text>\n",
            "  <text>\n    <thread thread_id=\"1\"/>\n",
            "    <location value=\"10\"/>\n    <location value=\"10\"/>\n",
            "    <location value=\"250\"/>\n    <location value=\"60\"/>\n",
            "    continues there\n  </text>\n",
        );
        assert!(doclang.contains(want), "got:\n{doclang}");
        assert!(!doclang.contains("<page_break/>"), "got:\n{doclang}");
    }

    fn page(n: usize) -> Node {
        Node::PageInfo {
            page_no: n,
            width: 612.0,
            height: 792.0,
        }
    }

    fn para(text: &str) -> Node {
        Node::Paragraph { text: text.into() }
    }

    fn breaks(doclang: &str) -> usize {
        doclang.matches("<page_break/>").count()
    }

    /// A stream that marks its pages only (the PDF pipeline's): docling-
    /// core's page breaks (docling-core#993) — one per page from the one
    /// after the last element's up to the next element's, so the empty page
    /// 2 keeps its place, and a trailing one for the empty page 4.
    #[test]
    fn page_markers_write_docling_page_breaks() {
        let doclang = export_to_doclang(&[
            page(1),
            para("one"),
            para("still one"),
            page(2),
            page(3),
            para("three"),
            page(4),
        ]);
        let want = "<text>still one</text>\n  <page_break/>\n  <page_break/>\n  <text>three</text>\n  <page_break/>\n</doclang>";
        assert!(doclang.ends_with(want), "got:\n{doclang}");
        assert_eq!(breaks(&doclang), 3, "got:\n{doclang}");
    }

    /// docling-core#993's unit cases on the declared pages {1, 2, 3}: content
    /// on page 2 alone is wrapped in a leading and a trailing break; a
    /// document with no content writes one break per page after the first.
    #[test]
    fn declared_pages_write_leading_and_trailing_breaks() {
        let doclang = export_to_doclang(&[page(1), page(2), para("two"), page(3)]);
        let want = "<doclang version=\"0.10\">\n  <page_break/>\n  <text>two</text>\n  <page_break/>\n</doclang>";
        assert_eq!(doclang, want);
        let doclang = export_to_doclang(&[page(1), page(2), page(3)]);
        assert_eq!(breaks(&doclang), 2, "got:\n{doclang}");
        // A page-range window's markers are its declared pages: none before.
        let doclang = export_to_doclang(&[page(3), para("three"), page(4), para("four")]);
        assert_eq!(breaks(&doclang), 1, "got:\n{doclang}");
    }

    /// A stream with its own page breaks writes those, none more for its page
    /// markers; when each break opens a marked page (the docling-JSON
    /// reader's), a break across an empty declared page counts it, and the
    /// pages no item sits on (marked after the body) give the edges.
    #[test]
    fn explicit_page_breaks_are_not_doubled() {
        let doclang =
            export_to_doclang(&[page(1), para("one"), Node::PageBreak, page(2), para("two")]);
        assert_eq!(breaks(&doclang), 1, "got:\n{doclang}");
        // Pages {1, 2, 3}, content on 1 and 3 → two breaks (docling-core#993).
        let doclang = export_to_doclang(&[
            page(1),
            para("one"),
            Node::PageBreak,
            page(3),
            para("three"),
            page(2),
        ]);
        assert_eq!(breaks(&doclang), 2, "got:\n{doclang}");
        // Content on page 2 only, pages 1 and 3 marked after it.
        let doclang = export_to_doclang(&[page(2), para("two"), page(1), page(3)]);
        let want = "<doclang version=\"0.10\">\n  <page_break/>\n  <text>two</text>\n  <page_break/>\n</doclang>";
        assert_eq!(doclang, want);
        // Breaks not tied to page markers (slides, sheets) stay one each.
        let doclang =
            export_to_doclang(&[page(1), para("one"), Node::PageBreak, para("two"), page(3)]);
        assert_eq!(breaks(&doclang), 1, "got:\n{doclang}");
    }

    /// #1207 on a page-marked stream: a paragraph joined across a page break
    /// is its thread with the break between its fragments, and the
    /// document's own break to that page is left out
    /// (`_suppress_document_page_break`).
    #[test]
    fn pdf_thread_breaks_between_its_pages() {
        let text = "starts here and continues there";
        let head = "starts here and".chars().count();
        let doclang = export_to_doclang(&[
            page(1),
            Node::Located {
                location: [10, 400, 250, 500],
                inner: Box::new(para(text)),
            },
            Node::ProvContinuation {
                location: [10, 10, 250, 60],
                prev_end: head,
                span: [head + 1, text.chars().count()],
                page_skip: 1,
                exact: None,
            },
            page(2),
            para("next on two"),
        ]);
        assert_eq!(breaks(&doclang), 1, "got:\n{doclang}");
        let at = |s: &str| doclang.find(s).unwrap();
        assert!(at("starts here") < at("<page_break/>"));
        assert!(at("<page_break/>") < at("continues there"));
        assert!(at("continues there") < at("next on two"));
    }

    /// docling-core#687 (#253): XML-1.0-illegal characters render as visible
    /// `[U+XXXX]` markers so the archive stays parseable; tab/LF/CR are legal
    /// and pass through.
    #[test]
    fn xml_illegal_characters_become_visible_markers() {
        let doclang = export_to_doclang(&[Node::Paragraph {
            text: "Before break\u{0B}After\u{FFFF} tab\tok".into(),
        }]);
        assert!(
            doclang.contains("Before break[U+000B]After[U+FFFF] tab\tok"),
            "got:\n{doclang}"
        );
    }

    /// docling-core#689 (#253): a literal `]]>` inside CDATA-escaped text
    /// splits across adjacent CDATA sections, preserving the exact characters
    /// instead of producing unparseable XML.
    #[test]
    fn cdata_closing_delimiter_splits_sections() {
        let doclang = export_to_doclang(&[Node::Paragraph {
            text: "a]]>b & c".into(),
        }]);
        assert!(
            doclang.contains("<![CDATA[a]]]]><![CDATA[>b & c]]>"),
            "got:\n{doclang}"
        );
    }

    /// docling-core#688 (#253): heading levels past the vocabulary clamp to 6
    /// instead of emitting an out-of-range token.
    #[test]
    fn deep_heading_levels_clamp_to_six() {
        let doclang = export_to_doclang(&[
            Node::Heading {
                level: 6,
                text: "Deep".into(),
            },
            Node::Heading {
                level: 42,
                text: "Deeper".into(),
            },
        ]);
        assert!(doclang.contains("<heading level=\"6\">Deep</heading>"));
        assert!(
            doclang.contains("<heading level=\"6\">Deeper</heading>"),
            "got:\n{doclang}"
        );
    }

    fn red_pixel() -> crate::document::PictureImage {
        crate::document::PictureImage {
            mimetype: "image/png".into(),
            width: 1,
            height: 1,
            data: crate::base64::decode(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC",
            )
            .unwrap(),
            dpi: 72,
            display_size: None,
        }
    }

    /// The position of each needle in `hay`, in the order given.
    fn positions(hay: &str, needles: &[&str]) -> Vec<usize> {
        needles
            .iter()
            .map(|n| hay.find(n).unwrap_or_else(|| panic!("{n:?} in:\n{hay}")))
            .collect()
    }

    /// #1103: a caption no picture or table hosts is a `<text>` — the 0.9
    /// schema has `<caption>` only in an element head, never top-level — and
    /// keeps its location, as docling-core writes a body-level caption item.
    #[test]
    fn standalone_captions_are_located_text() {
        let doclang = export_to_doclang(&[
            Node::Located {
                location: [54, 205, 247, 308],
                inner: Box::new(Node::Caption {
                    text: "Figure 4: Examples".into(),
                    href: None,
                }),
            },
            Node::Caption {
                text: "Table 2".into(),
                href: None,
            },
            Node::Caption {
                text: "Mallard".into(),
                href: Some("/w/M".into()),
            },
        ]);
        assert!(!doclang.contains("<caption"), "{doclang}");
        let p = positions(
            &doclang,
            &[
                "<text>",
                "<location value=\"54\"/>",
                "<location value=\"308\"/>",
                "Figure 4: Examples",
                "</text>",
                "<text>Table 2</text>",
                "<href uri=\"/w/M\"/>",
                "Mallard",
            ],
        );
        assert!(p.windows(2).all(|w| w[0] < w[1]), "{doclang}");
    }

    /// #797: the DocLang schema's `element_head` is the location block,
    /// then `caption`; the element's content (a table's cells, a picture's
    /// `<src>`) follows the head. docling-core writes it in that order too.
    #[test]
    fn captions_follow_the_location_and_precede_the_content() {
        let table = Table {
            rows: vec![vec!["a".into(), "b".into()]],
            caption: Some("Table 1. Caption".into()),
            ..Default::default()
        };
        let doclang = export_to_doclang(&[Node::Located {
            location: [54, 205, 247, 308],
            inner: Box::new(Node::Table(table)),
        }]);
        let p = positions(
            &doclang,
            &[
                "<table>",
                "<location value=\"308\"/>",
                "<caption>Table 1. Caption</caption>",
                "<ched/>",
            ],
        );
        assert!(p.windows(2).all(|w| w[0] < w[1]), "{doclang}");

        let picture = |caption: &str| Node::Picture {
            caption: Some(caption.into()),
            caption_href: None,
            image: Some(red_pixel()),
            classification: None,
            description: None,
            caption_parent: Default::default(),
            caption_location: None,
        };
        let doclang = export_to_doclang(&[Node::Located {
            location: [61, 351, 267, 460],
            inner: Box::new(picture("Figure 7-26. Self-locking nuts.")),
        }]);
        let p = positions(
            &doclang,
            &[
                "<picture>",
                "<location value=\"460\"/>",
                "<caption>Figure 7-26.",
                "<src uri=",
            ],
        );
        assert!(p.windows(2).all(|w| w[0] < w[1]), "{doclang}");

        // A furniture picture: the layer token, the caption, then the `<src>`.
        let doclang = export_to_doclang(&[Node::Furniture {
            layer: ContentLayer::Furniture,
            inner: Box::new(picture("Logo")),
        }]);
        let p = positions(
            &doclang,
            &[
                "<picture>",
                "<layer value=\"furniture\"/>",
                "<caption>",
                "<src uri=",
            ],
        );
        assert!(p.windows(2).all(|w| w[0] < w[1]), "{doclang}");
    }

    #[test]
    fn located_heading_emits_location_tokens_in_block_form() {
        let doclang = export_to_doclang(&[Node::Located {
            location: [44, 170, 340, 386],
            inner: Box::new(Node::Heading {
                level: 1,
                text: "X-Library".into(),
            }),
        }]);
        assert!(
            doclang.contains(
                "<heading>\n    <location value=\"44\"/>\n    <location value=\"170\"/>\n    \
                 <location value=\"340\"/>\n    <location value=\"386\"/>\n    X-Library\n  </heading>"
            ),
            "got:\n{doclang}"
        );
    }

    fn code(language: Option<&str>, text: &str) -> String {
        export_to_doclang(&[Node::Code {
            language: language.map(String::from),
            text: text.into(),
            orig: None,
            pretty: None,
        }])
    }

    #[test]
    fn code_with_language_emits_linguist_label_block_form() {
        // Fence language folds through the docling value onto the Linguist
        // key: a head element, so the body goes on a line of its own.
        assert_eq!(
            code(Some("python"), "print(\"Hello world!\")"),
            "<doclang version=\"0.10\">\n  <code>\n    <label value=\"Python\"/>\n    \
             <![CDATA[print(\"Hello world!\")]]>\n  </code>\n</doclang>"
        );
        // Aliased label: bash -> Shell.
        assert!(code(Some("bash"), "ls -la").contains("<label value=\"Shell\"/>"));
    }

    fn plain(text: &str) -> InlineRun {
        InlineRun {
            text: text.into(),
            ..Default::default()
        }
    }
    fn bold(text: &str) -> InlineRun {
        InlineRun {
            text: text.into(),
            bold: true,
            ..Default::default()
        }
    }
    fn ig(unwrapped: bool, runs: Vec<InlineRun>) -> String {
        let body = export_to_doclang(&[Node::InlineGroup {
            unwrapped,
            runs,
            md_text: String::new(),
        }]);
        // strip the <doclang> envelope for readable assertions
        body.trim_start_matches("<doclang version=\"0.10\">\n")
            .trim_end_matches("\n</doclang>")
            .to_string()
    }

    /// docling-core 2.106's `DocLangInlineSerializer`: the runs concatenated
    /// as they are (each carries its own whitespace), the body on one line.
    #[test]
    fn inline_group_matches_reference_layout() {
        assert_eq!(
            ig(
                false,
                vec![plain("This is a "), bold("bold"), plain(" example")]
            ),
            "  <text>This is a <bold>bold</bold> example</text>"
        );
        // Unwrapped (its parent is a text item): the runs alone.
        assert_eq!(
            ig(
                true,
                vec![
                    plain("aa "),
                    bold("bb"),
                    plain(" cc "),
                    bold("dd"),
                    plain(" ee")
                ]
            ),
            "  aa <bold>bb</bold> cc <bold>dd</bold> ee"
        );
        assert_eq!(
            ig(false, vec![plain("aa"), plain("bb")]),
            "  <text>aabb</text>"
        );
        assert_eq!(ig(false, vec![plain("aa")]), "  <text>aa</text>");
        assert_eq!(
            ig(false, vec![bold("bb")]),
            "  <text><bold>bb</bold></text>"
        );
        // A run's edge space beside the block edge needs its `<content>`.
        assert_eq!(
            ig(false, vec![bold("bb"), plain(" tail ")]),
            "  <text><bold>bb</bold><content> tail </content></text>"
        );
    }

    #[test]
    fn nested_styles_wrap_outermost_last_applied() {
        let bi = InlineRun {
            text: "bi".into(),
            bold: true,
            italic: true,
            ..Default::default()
        };
        // italic (applied after bold) is outermost.
        assert_eq!(ig(true, vec![bi]), "  <italic><bold>bi</bold></italic>");
        let sub = InlineRun {
            text: "2".into(),
            script: Script::Sub,
            ..Default::default()
        };
        assert_eq!(ig(true, vec![sub]), "  <subscript>2</subscript>");
    }

    #[test]
    fn furniture_heading_gets_layer_head() {
        let out = export_to_doclang(&[Node::Furniture {
            layer: ContentLayer::Furniture,
            inner: Box::new(Node::Heading {
                level: 1,
                text: "Anchor Links Test".into(),
            }),
        }]);
        assert_eq!(
            out,
            "<doclang version=\"0.10\">\n  <heading>\n    <layer value=\"furniture\"/>\n    Anchor Links Test\n  </heading>\n</doclang>"
        );
    }

    /// A hidden PPTX slide's title, table and picture: the layer token heads
    /// the element ahead of its location, as docling-core writes them.
    #[test]
    fn located_furniture_keeps_layer_and_location() {
        let hidden = |inner: Node| Node::Furniture {
            layer: ContentLayer::Invisible,
            inner: Box::new(Node::Located {
                location: [1, 2, 3, 4],
                inner: Box::new(inner),
            }),
        };
        let out = export_to_doclang(&[
            hidden(Node::Heading {
                level: 1,
                text: "Hidden slide".into(),
            }),
            hidden(Node::Table(Table {
                rows: vec![vec!["a".into()]],
                ..Table::default()
            })),
            hidden(Node::Picture {
                caption: None,
                caption_href: None,
                image: None,
                classification: None,
                description: None,
                caption_parent: Default::default(),
                caption_location: None,
            }),
        ]);
        // DocLang has no invisible layer: docling-core maps it to background.
        let head = "    <layer value=\"background\"/>\n    <location value=\"1\"/>\n    <location value=\"2\"/>\n    <location value=\"3\"/>\n    <location value=\"4\"/>\n";
        assert_eq!(
            out,
            format!(
                "<doclang version=\"0.10\">\n  <heading>\n{head}    Hidden slide\n  </heading>\n  <table>\n{head}    <ched/>\n    a\n    <nl/>\n  </table>\n  <picture>\n{head}  </picture>\n</doclang>"
            )
        );
    }

    #[test]
    fn furniture_checkbox_keeps_its_layer() {
        // A collapsed nav menu's toggle: the layer token precedes `<checkbox>`.
        let out = export_to_doclang(&[Node::Furniture {
            layer: ContentLayer::Furniture,
            inner: Box::new(Node::CheckboxItem {
                checked: false,
                text: "Main menu".into(),
            }),
        }]);
        assert_eq!(
            out,
            "<doclang version=\"0.10\">\n  <text>\n    <layer value=\"furniture\"/>\n    <checkbox class=\"unselected\"/>Main menu\n  </text>\n</doclang>"
        );
    }

    #[test]
    fn furniture_text_that_is_one_link_gets_an_href_head() {
        // docling's hyperlink post-processing runs before the layer token, so
        // the `<href>` comes first — site chrome like "Jump to content".
        let out = export_to_doclang(&[Node::Furniture {
            layer: ContentLayer::Furniture,
            inner: Box::new(Node::Paragraph {
                text: "[Jump to content](#bodyContent)".into(),
            }),
        }]);
        assert_eq!(
            out,
            "<doclang version=\"0.10\">\n  <text>\n    <href uri=\"#bodyContent\"/>\n    <layer value=\"furniture\"/>\n    Jump to content\n  </text>\n</doclang>"
        );
        // Text around the link is not the lone-link shape: layer token first.
        let mixed = export_to_doclang(&[Node::Furniture {
            layer: ContentLayer::Furniture,
            inner: Box::new(Node::Paragraph {
                text: "see [here](#x) now".into(),
            }),
        }]);
        assert!(
            mixed.contains("<layer value=\"furniture\"/>\n    see [here](#x) now"),
            "{mixed}"
        );
    }

    #[test]
    fn link_destinations_balance_their_parentheses() {
        // CommonMark nests parentheses in a bare destination — Wikipedia's
        // interwiki links (`/wiki/Houad_(evn)`) are exactly this case, and
        // stopping at the first `)` used to leak the tail into the text.
        let out = export_to_doclang(&[Node::Paragraph {
            text: "[Brezhoneg](https://br.wikipedia.org/wiki/Houad_(evn))".into(),
        }]);
        assert_eq!(
            out,
            "<doclang version=\"0.10\">\n  <text>\n    <href uri=\"https://br.wikipedia.org/wiki/Houad_(evn)\"/>\n    Brezhoneg\n  </text>\n</doclang>"
        );
    }

    #[test]
    fn right_to_left_text_is_wrapped_in_rtl() {
        // docling-core's `serialize_rtl`: a text whose direction resolves to
        // right-to-left carries the `<rtl>` marker.
        let out = export_to_doclang(&[
            Node::Paragraph {
                text: "العربية".into(),
            },
            Node::Paragraph {
                text: "Aragonés".into(),
            },
        ]);
        assert_eq!(
            out,
            "<doclang version=\"0.10\">\n  <text><rtl>العربية</rtl></text>\n  <text>Aragonés</text>\n</doclang>"
        );
        // The rule is docling's: a strong-RTL first character, or an RTL
        // majority. A Latin lead with a minority of Hebrew stays left-to-right.
        assert!(is_rtl("עברית"));
        assert!(!is_rtl("Hebrew: עב"));
        assert!(!is_rtl(""));
        // Arabic-Indic digits are `AN`/`EN`, not strong RTL.
        assert!(!is_rtl("١٢٣"));
    }

    #[test]
    fn text_dump_is_one_literal_text() {
        let out = export_to_doclang(&[Node::TextDump("a \"b\"\n*c*".into())]);
        assert_eq!(
            out,
            "<doclang version=\"0.10\">\n  <text><content><![CDATA[a \"b\"\n*c*]]></content></text>\n</doclang>"
        );
    }

    #[test]
    fn code_without_language_stays_inline_and_unlabeled() {
        assert_eq!(
            code(None, "print(\"Hi!\")"),
            "<doclang version=\"0.10\">\n  <code><![CDATA[print(\"Hi!\")]]></code>\n</doclang>"
        );
        // Unknown fence language: no label, still inline.
        assert!(!code(Some("brainfuck"), "+++.").contains("<label"));
    }
}
