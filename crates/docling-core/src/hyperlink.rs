//! Hyperlink destinations as the serializers write them (#860; docling-core
//! 2.104.0's `is_safe_hyperlink` / `markdown_link_destination`).
//!
//! A destination comes from the converted document, where any string is a
//! valid `hyperlink` — a DOCX relationship, an HTML `href`, a PDF link
//! annotation. One with an active scheme (`javascript:`, `data:`,
//! `vbscript:`) must not reach a reader as a clickable link, and one with a
//! space or a `)` must not end a Markdown inline link early and leave its
//! tail to be read as Markdown or raw HTML. The backends bake links into an
//! item's text as `[text](url)` (the flat chain), so the sanitizing lives in
//! one helper every bake site and every serializer goes through: an unsafe
//! destination keeps the link text and drops the link; a safe one is written
//! percent-escaped. The JSON export keeps the raw URI, as docling's model
//! does — a consumer of the JSON decides for itself.

/// URI schemes that are written as live hyperlinks; any other scheme keeps
/// only the link text (docling-core's `SAFE_HYPERLINK_SCHEMES`).
pub const SAFE_HYPERLINK_SCHEMES: &[&str] = &[
    "http", "https", "ftp", "ftps", "sftp", "mailto", "tel", "file",
];

/// Whether a hyperlink destination may be rendered as a live link.
///
/// The scheme is read the way browsers do: control characters and spaces
/// ahead of it are ignored and tabs / newlines are removed anywhere, so
/// `" java\nscript:alert(1)"` is `javascript:`. A destination without a
/// scheme is a relative reference, and a one-letter scheme is a Windows
/// drive (`C:\…`) — both are safe.
pub fn is_safe_hyperlink(uri: &str) -> bool {
    let cleaned: String = uri
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .skip_while(|&c| (c as u32) < 0x21)
        .collect();
    let mut chars = cleaned.chars();
    let Some(first) = chars.next().filter(char::is_ascii_alphabetic) else {
        return true;
    };
    let mut scheme = first.to_string();
    for c in chars {
        if c == ':' {
            return scheme.len() == 1
                || SAFE_HYPERLINK_SCHEMES.contains(&scheme.to_ascii_lowercase().as_str());
        }
        if c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-') {
            scheme.push(c);
        } else {
            // Not a scheme at all (`a b:c`, `my/page:1`) — a relative reference.
            return true;
        }
    }
    true
}

/// The destination as it can stand inside `[text](…)`: control characters,
/// whitespace, parentheses, angle brackets, double quotes and backslashes are
/// percent-encoded — each would otherwise end the destination or open raw
/// HTML — and an `&` that starts an entity (`&amp;`, `&#39;`) becomes
/// `&amp;`, since Markdown renderers decode entities in a destination. Every
/// other byte, an existing `%XX` included, is kept as it is.
pub fn markdown_link_destination(uri: &str) -> String {
    let mut out = String::with_capacity(uri.len());
    let bytes = uri.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'&' if starts_entity(&bytes[i + 1..]) => out.push_str("&amp;"),
            0x00..=0x20 | 0x7f | b'(' | b')' | b'<' | b'>' | b'"' | b'\\' => {
                out.push_str(&format!("%{b:02X}"));
            }
            _ => {
                // Copy a whole UTF-8 sequence; only ASCII is ever escaped.
                let len = utf8_len(b);
                out.push_str(&uri[i..i + len]);
                i += len;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `&` followed by `#?\w+;` — the regex docling-core matches an entity with
/// (`\w` there is Unicode-aware; an entity name is ASCII in practice).
fn starts_entity(rest: &[u8]) -> bool {
    let rest = rest.strip_prefix(b"#").unwrap_or(rest);
    let n = rest
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
        .count();
    n > 0 && rest.get(n) == Some(&b';')
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

/// A Markdown inline link `[text](destination)` around `text` — or `text`
/// alone when the destination is not [safe](is_safe_hyperlink), the way
/// docling-core's Markdown serializer writes an item's `hyperlink`.
pub fn markdown_link(text: &str, uri: &str) -> String {
    if is_safe_hyperlink(uri) {
        format!("[{text}]({})", markdown_link_destination(uri))
    } else {
        text.to_string()
    }
}

/// The destination escaped for an HTML `href="…"` attribute (Python's
/// `html.escape`: `&`, `<`, `>`, `"`, `'`), for a [safe](is_safe_hyperlink)
/// destination — the caller leaves the `<a>` out for an unsafe one.
pub fn html_href(uri: &str) -> String {
    let mut out = String::with_capacity(uri.len());
    for c in uri.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

/// Neutralize literal Markdown link syntax whose destination uses an unsafe
/// scheme (anything rejected by [`is_safe_hyperlink`]) in prose emitted by
/// the Markdown serializer.
///
/// Backends do not escape `[` / `]` / `(` in plain text (doing so would break
/// `[1]`, `[Figure 1]`, and upstream fixture parity), so text like
/// `[click](javascript:alert(1))` would otherwise bypass [`markdown_link`]
/// and reach a Markdown renderer as a live unsafe link. This pass inserts a
/// single backslash only at the offending boundary — `](` → `]\(`,
/// `]:` → `]\:`, or `<` → `\<` for an unsafe CommonMark autolink — leaving
/// `data:image/` images (excluding SVG), single-line code spans, fenced code
/// blocks, safe links, and ordinary prose untouched. Literal unsafe links
/// inside 4-space indented code blocks also receive the backslash.
///
/// Runs in `O(n)` worst-case time (backtick runs are indexed per line) and
/// returns [`std::borrow::Cow::Borrowed`] without allocating when nothing
/// changes.
pub(crate) fn neutralize_unsafe_markdown_links(text: &str) -> std::borrow::Cow<'_, str> {
    let mut state = MarkdownBlockState::new(false);
    neutralize_with_state(text, true, Some(&mut state))
}

/// Like [`neutralize_unsafe_markdown_links`], but tailored for GFM table cells:
/// skips link reference definition (`[label]: url`) checks (cells may hold
/// format codes like `[h]:mm:ss`) and skips block-level state tracking (fenced
/// code blocks and HTML blocks Types 1–7 cannot open inside a `| cell |`).
pub(crate) fn neutralize_unsafe_markdown_links_in_cell(text: &str) -> std::borrow::Cow<'_, str> {
    neutralize_with_state(text, false, None)
}

/// Like [`neutralize_unsafe_markdown_links`], but allows 4+-column indented
/// code fences when they do not immediately follow a prose line (the form
/// `render_list_run` emits for code blocks folded inside list items).
pub(crate) fn neutralize_unsafe_markdown_links_in_list(text: &str) -> std::borrow::Cow<'_, str> {
    let mut state = MarkdownBlockState::new(true);
    neutralize_with_state(text, true, Some(&mut state))
}

#[cfg(test)]
/// Document-level variant of [`neutralize_unsafe_markdown_links`] that tracks
/// CommonMark fenced code blocks and HTML blocks Types 1–7 across the whole
/// serialized document, matching how `pulldown-cmark` parses it.
pub(crate) fn neutralize_unsafe_markdown_links_document(text: &str) -> std::borrow::Cow<'_, str> {
    let mut state = MarkdownBlockState::new(true);
    state.neutralize(text)
}

fn push_slice<R>(buf: &mut String, text: &str, range: R)
where
    R: std::slice::SliceIndex<str, Output = str>,
{
    if let Some(seg) = text.get(range) {
        buf.push_str(seg);
    } else {
        debug_assert!(
            false,
            "hyperlink sanitizer sliced at non-UTF-8 or out-of-bounds offset"
        );
    }
}

/// Split the line starting at `pos` using CommonMark §2.2 line endings
/// (`\r\n`, `\n`, or bare `\r`). Returns `(line_end, next_pos)`.
fn next_line(bytes: &[u8], pos: usize) -> (usize, usize) {
    let len = bytes.len();
    let mut p = pos;
    while p < len {
        match bytes[p] {
            b'\n' => return (p, p + 1),
            b'\r' => {
                let next = if bytes.get(p + 1) == Some(&b'\n') {
                    p + 2
                } else {
                    p + 1
                };
                return (p, next);
            }
            _ => p += 1,
        }
    }
    (len, len)
}

fn neutralize_with_state<'a>(
    text: &'a str,
    check_ref_defs: bool,
    mut state: Option<&mut MarkdownBlockState>,
) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;

    let has_candidate = (text.contains(':') || text.contains('&'))
        && (text.contains("](") || text.contains('<') || (check_ref_defs && text.contains("]:")));
    if !has_candidate {
        if let Some(st) = state {
            if st.is_open() || text.contains(['`', '~', '<']) {
                st.advance(text);
            } else {
                st.prev_was_prose = last_line_is_prose(text.as_bytes());
            }
        }
        return Cow::Borrowed(text);
    }

    let bytes = text.as_bytes();
    let len = bytes.len();

    // Per-line maximal backtick runs grouped by run length so matching an
    // opener of length `n` to the next closer of exact length `n` within the
    // same line is O(1) amortized. Reused across lines to keep memory O(line).
    let mut backtick_runs: std::collections::HashMap<usize, (Vec<usize>, usize)> =
        std::collections::HashMap::new();
    // Per-line caches for `inline_link_end`.
    let mut link_line = InlineLinkLineState::new();

    #[derive(Clone, Copy)]
    struct Bracket {
        is_image: bool,
        at_line_start: bool,
        active: bool,
    }

    let mut stack: Vec<Bracket> = Vec::new();
    // Prefix of `stack` in which every non-image bracket already has `active == false`,
    // keeping link-nesting deactivation O(n) amortized across the whole input.
    let mut deactivated_links_end: usize = 0;
    let mut no_code_span_until = 0usize;
    let mut at_line_start = true;
    let mut line_allows_ref_def = false;
    let mut line_end = 0usize;
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut i = 0usize;

    while i < len {
        if at_line_start {
            let (end, line_next) = next_line(bytes, i);
            line_end = end;
            let line = &bytes[i..line_end];
            if let Some(st) = state.as_deref_mut() {
                match st.step(line) {
                    LineKind::InBlock | LineKind::Blank => {
                        stack.clear();
                        deactivated_links_end = 0;
                        i = line_next;
                        continue;
                    }
                    LineKind::Prose => {}
                }
            }

            backtick_runs.clear();
            link_line.reset();
            no_code_span_until = 0;
            if line.contains(&b'`') {
                let mut k = i;
                while k < line_end {
                    if bytes[k] == b'`' {
                        let start = k;
                        while k < line_end && bytes[k] == b'`' {
                            k += 1;
                        }
                        backtick_runs.entry(k - start).or_default().0.push(start);
                    } else {
                        k += 1;
                    }
                }
            }

            at_line_start = false;
            if check_ref_defs {
                i += ref_def_prefix_len(line);
                line_allows_ref_def = true;
            }
            if i >= line_end {
                i = line_next;
                at_line_start = true;
                line_allows_ref_def = false;
                continue;
            }
        }

        let b = bytes[i];
        match b {
            b'\n' => {
                i += 1;
                at_line_start = true;
                line_allows_ref_def = false;
            }
            b'\r' => {
                i = if bytes.get(i + 1) == Some(&b'\n') {
                    i + 2
                } else {
                    i + 1
                };
                at_line_start = true;
                line_allows_ref_def = false;
            }
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => {
                line_allows_ref_def = false;
                i += 2;
            }
            b'`' => {
                line_allows_ref_def = false;
                let mut n = 0;
                while i + n < line_end && bytes[i + n] == b'`' {
                    n += 1;
                }
                if i < no_code_span_until {
                    i += n;
                    continue;
                }
                if let Some((positions, cursor)) = backtick_runs.get_mut(&n) {
                    while *cursor < positions.len() && positions[*cursor] < i + n {
                        *cursor += 1;
                    }
                    if let Some(&close) = positions.get(*cursor) {
                        *cursor += 1;
                        i = close + n;
                        continue;
                    }
                }
                i += n;
            }
            b'!' if bytes.get(i + 1) == Some(&b'[') => {
                line_allows_ref_def = false;
                stack.push(Bracket {
                    is_image: true,
                    at_line_start: false,
                    active: true,
                });
                i += 2;
            }
            b'[' => {
                stack.push(Bracket {
                    is_image: false,
                    at_line_start: line_allows_ref_def,
                    active: true,
                });
                line_allows_ref_def = false;
                i += 1;
            }
            b']' => {
                line_allows_ref_def = false;
                let top = stack.pop();
                deactivated_links_end = deactivated_links_end.min(stack.len());
                let next = bytes.get(i + 1).copied();
                if next == Some(b'(')
                    && (top.is_none_or(|br| !br.is_image) || !is_data_image(&bytes[i + 2..]))
                    && dest_has_unsafe_scheme(&bytes[i + 2..], false).is_some()
                {
                    let buf = out.get_or_insert_with(|| String::with_capacity(len + 8));
                    push_slice(buf, text, copied..i + 1);
                    buf.push_str("\\(");
                    i += 2;
                    copied = i;
                    continue;
                }
                if next == Some(b'(') && top.is_some_and(|br| br.active) {
                    if let Some(end) = inline_link_end(bytes, i + 1, line_end, &mut link_line) {
                        if top.is_some_and(|br| !br.is_image) {
                            // CommonMark §6.3: a link cannot contain another link.
                            if let Some(pending) = stack.get_mut(deactivated_links_end..) {
                                for br in pending {
                                    if !br.is_image {
                                        br.active = false;
                                    }
                                }
                            }
                            deactivated_links_end = stack.len();
                        }
                        no_code_span_until = no_code_span_until.max(end);
                        i += 1;
                        continue;
                    }
                }
                if check_ref_defs
                    && next == Some(b':')
                    && top.is_some_and(|br| !br.is_image && br.at_line_start)
                    && ref_def_has_unsafe_scheme(&bytes[i + 2..])
                {
                    let buf = out.get_or_insert_with(|| String::with_capacity(len + 8));
                    push_slice(buf, text, copied..i + 1);
                    buf.push_str("\\:");
                    i += 2;
                    copied = i;
                    continue;
                }
                i += 1;
            }
            b'<' => {
                line_allows_ref_def = false;
                if let Some((end, is_unsafe)) = uri_autolink_end(&bytes[i..line_end]) {
                    if is_unsafe {
                        let buf = out.get_or_insert_with(|| String::with_capacity(len + 8));
                        push_slice(buf, text, copied..i);
                        buf.push_str("\\<");
                        i += 1;
                        copied = i;
                    } else {
                        no_code_span_until = no_code_span_until.max(i + end);
                        i += 1;
                    }
                    continue;
                }
                i += 1;
            }
            _ => {
                line_allows_ref_def = false;
                i += utf8_len(b).min(len - i);
            }
        }
    }

    match out {
        None => Cow::Borrowed(text),
        Some(mut buf) => {
            push_slice(&mut buf, text, copied..);
            Cow::Owned(buf)
        }
    }
}

fn last_line_is_prose(bytes: &[u8]) -> bool {
    let start = bytes
        .iter()
        .rposition(|&b| b == b'\n' || b == b'\r')
        .map_or(0, |p| p + 1);
    !bytes[start..]
        .iter()
        .all(|&b| matches!(b, b' ' | b'\t' | b'\r'))
}

/// Skip optional spaces, tabs, blockquote `>` markers, and list item markers
/// (`-`, `*`, `+`, or digits + `.`/`)`) at the start of a line.
fn ref_def_prefix_len(line: &[u8]) -> usize {
    let mut i = 0;
    let n = line.len();
    loop {
        while i < n && matches!(line[i], b' ' | b'\t') {
            i += 1;
        }
        if i < n && line[i] == b'>' {
            i += 1;
            continue;
        }
        if i < n && matches!(line[i], b'-' | b'*' | b'+') {
            if i + 1 < n && matches!(line[i + 1], b' ' | b'\t') {
                i += 2;
                continue;
            }
            break;
        }
        let digit_start = i;
        while i < n && line[i].is_ascii_digit() && i - digit_start < 9 {
            i += 1;
        }
        if i > digit_start
            && i < n
            && matches!(line[i], b'.' | b')')
            && i + 1 < n
            && matches!(line[i + 1], b' ' | b'\t')
        {
            i += 2;
            continue;
        }
        i = digit_start;
        break;
    }
    i
}

#[derive(Clone, Copy, Debug)]
enum LineKind {
    InBlock,
    Blank,
    Prose,
}

#[derive(Clone, Copy, Debug)]
enum HtmlBlockKind {
    Type1(&'static [u8]),
    Type2,
    Type3,
    Type4,
    Type5,
    BlankTerminated,
}

impl HtmlBlockKind {
    fn matches_end(self, line: &[u8]) -> bool {
        match self {
            HtmlBlockKind::Type1(end) => contains_ignore_ascii_case(line, end),
            HtmlBlockKind::Type2 => contains_bytes(line, b"-->"),
            HtmlBlockKind::Type3 => contains_bytes(line, b"?>"),
            HtmlBlockKind::Type4 => line.contains(&b'>'),
            HtmlBlockKind::Type5 => contains_bytes(line, b"]]>"),
            HtmlBlockKind::BlankTerminated => false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum OpenBlock {
    Fence {
        ch: u8,
        len: usize,
        quote_depth: usize,
        /// Minimum indent for continuing the container (for 4+ indented fences
        /// or list-scoped fences).
        min_indent: usize,
        list_scoped: bool,
    },
    Html {
        kind: HtmlBlockKind,
        quote_depth: usize,
        min_indent: usize,
    },
}

/// Persistent line-level tracker for CommonMark §4.5 fenced code blocks and
/// §4.6 HTML blocks Types 1–7, shared by buffered document export and
/// [`crate::MarkdownStreamer`] so streaming and buffered output stay
/// byte-identical.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MarkdownBlockState {
    open: Option<OpenBlock>,
    allow_indented_fences: bool,
    prev_was_prose: bool,
}

impl MarkdownBlockState {
    pub(crate) fn new(allow_indented_fences: bool) -> Self {
        Self {
            open: None,
            allow_indented_fences,
            prev_was_prose: false,
        }
    }

    fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Advance across a blank line separating two emitted blocks or chunks.
    pub(crate) fn step_blank(&mut self) {
        self.step(b"");
    }

    /// Advance block state across `text` without allocating or rewriting.
    pub(crate) fn advance(&mut self, text: &str) {
        let prev_allow = self.allow_indented_fences;
        self.allow_indented_fences = false;
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut pos = 0usize;
        while pos < len {
            let (end, next) = next_line(bytes, pos);
            self.step(&bytes[pos..end]);
            pos = next;
        }
        self.allow_indented_fences = prev_allow;
    }

    #[cfg(test)]
    /// Neutralize literal unsafe Markdown link syntax in `text`, updating
    /// this state machine so subsequent chunks see the same fence/HTML-block
    /// state as buffered serialization.
    pub(crate) fn neutralize<'a>(&mut self, text: &'a str) -> std::borrow::Cow<'a, str> {
        neutralize_with_state(text, true, Some(self))
    }

    /// Like [`Self::neutralize`], overriding `allow_indented_fences` for this
    /// block (e.g., `true` for list blocks, `false` for prose/code blocks).
    pub(crate) fn neutralize_block<'a>(
        &mut self,
        text: &'a str,
        allow_indented_fences: bool,
    ) -> std::borrow::Cow<'a, str> {
        let prev_allow = self.allow_indented_fences;
        self.allow_indented_fences = allow_indented_fences;
        let out = neutralize_with_state(text, true, Some(self));
        self.allow_indented_fences = prev_allow;
        out
    }

    fn step(&mut self, line: &[u8]) -> LineKind {
        let is_blank = line.iter().all(|&b| matches!(b, b' ' | b'\t' | b'\r'));

        if let Some(open) = self.open {
            match open {
                OpenBlock::Fence {
                    ch,
                    len,
                    quote_depth: open_qd,
                    min_indent,
                    list_scoped,
                } => {
                    if is_blank {
                        if open_qd > 0 {
                            // A blank line ends a blockquote in CommonMark.
                            self.open = None;
                            self.prev_was_prose = false;
                            return LineKind::Blank;
                        }
                        self.prev_was_prose = false;
                        return LineKind::InBlock;
                    }
                    let (matched_qd, indent_cols, content_start) = strip_n_quotes(line, open_qd);
                    if matched_qd < open_qd || (list_scoped && indent_cols < min_indent) {
                        // Container ended without a closing fence; re-process as prose.
                        self.open = None;
                    } else if matched_qd == open_qd
                        && (!list_scoped || indent_cols >= min_indent)
                        && (min_indent < 4 || indent_cols >= min_indent.saturating_sub(3))
                        && is_closing_fence(&line[content_start..], ch, len)
                    {
                        self.open = None;
                        self.prev_was_prose = false;
                        return LineKind::InBlock;
                    } else if min_indent >= 4 && indent_cols < min_indent {
                        // Indented fence ended without a closing fence; re-process.
                        self.open = None;
                    } else {
                        self.prev_was_prose = false;
                        return LineKind::InBlock;
                    }
                }
                OpenBlock::Html {
                    kind,
                    quote_depth: open_qd,
                    min_indent,
                } => {
                    if is_blank {
                        if matches!(kind, HtmlBlockKind::BlankTerminated) || open_qd > 0 {
                            self.open = None;
                            self.prev_was_prose = false;
                            return LineKind::Blank;
                        }
                        self.prev_was_prose = false;
                        return LineKind::InBlock;
                    }
                    let (matched_qd, indent_cols, content_start) = strip_n_quotes(line, open_qd);
                    let html_content = &line[content_start..];
                    let content_is_blank = html_content
                        .iter()
                        .all(|&b| matches!(b, b' ' | b'\t' | b'\r'));
                    if matched_qd < open_qd || (min_indent > 0 && indent_cols < min_indent) {
                        // Container ended without closing the HTML block; re-process.
                        self.open = None;
                    } else if matches!(kind, HtmlBlockKind::BlankTerminated) && content_is_blank {
                        self.open = None;
                        self.prev_was_prose = false;
                        return LineKind::InBlock;
                    } else {
                        if kind.matches_end(html_content) {
                            self.open = None;
                        }
                        self.prev_was_prose = false;
                        return LineKind::InBlock;
                    }
                }
            }
        }

        if is_blank {
            self.prev_was_prose = false;
            return LineKind::Blank;
        }

        let (quote_depth, indent_cols, content_start) = quote_depth_and_indent(line);

        let content = &line[content_start..];
        let can_open_fence =
            indent_cols <= 3 || (self.allow_indented_fences && !self.prev_was_prose);
        if can_open_fence {
            if let Some((marker_bytes, content_col)) = list_marker_prefix(content, indent_cols) {
                let item_content = &content[marker_bytes..];
                if let Some((ch, len)) = opening_fence(item_content) {
                    self.open = Some(OpenBlock::Fence {
                        ch,
                        len,
                        quote_depth,
                        min_indent: content_col,
                        list_scoped: true,
                    });
                    self.prev_was_prose = false;
                    return LineKind::InBlock;
                }
                if let Some(kind) = opening_html_block(item_content, true) {
                    if !kind.matches_end(item_content) {
                        self.open = Some(OpenBlock::Html {
                            kind,
                            quote_depth,
                            min_indent: content_col,
                        });
                    }
                    self.prev_was_prose = false;
                    return LineKind::InBlock;
                }
            }

            if let Some((ch, len)) = opening_fence(content) {
                self.open = Some(OpenBlock::Fence {
                    ch,
                    len,
                    quote_depth,
                    min_indent: indent_cols,
                    list_scoped: false,
                });
                self.prev_was_prose = false;
                return LineKind::InBlock;
            }
        }

        if indent_cols <= 3 {
            if let Some(kind) = opening_html_block(content, !self.prev_was_prose) {
                // For Type 4 (`<!ALPHA`), `pulldown-cmark` scans for `>`
                // starting at `line_start_ix`, so an opening line like
                // `<!DOCTYPE unclosed` does not match itself. For all other
                // Types 1–5, check the end delimiter on the full content.
                if !kind.matches_end(content) {
                    self.open = Some(OpenBlock::Html {
                        kind,
                        quote_depth,
                        min_indent: 0,
                    });
                }
                self.prev_was_prose = false;
                return LineKind::InBlock;
            }
        }

        self.prev_was_prose = true;
        LineKind::Prose
    }
}

/// If `content` starts with a CommonMark list item marker followed by spaces
/// or tabs, return `(byte_len_consumed, content_indent_col)`.
fn list_marker_prefix(content: &[u8], base_col: usize) -> Option<(usize, usize)> {
    let n = content.len();
    let mut i = 0usize;
    let mut col = base_col;
    if i < n && matches!(content[i], b'-' | b'*' | b'+') {
        i += 1;
        col += 1;
    } else {
        let start = i;
        while i < n && content[i].is_ascii_digit() && i - start < 9 {
            i += 1;
            col += 1;
        }
        if i == start || i >= n || !matches!(content[i], b'.' | b')') {
            return None;
        }
        i += 1;
        col += 1;
    }
    let ws_start = i;
    while i < n && matches!(content[i], b' ' | b'\t') {
        col += if content[i] == b'\t' {
            4 - (col % 4)
        } else {
            1
        };
        i += 1;
    }
    if i == ws_start {
        return None;
    }
    Some((i, col))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Fixed 62-tag table defined verbatim by CommonMark 0.31.2 §4.6 (HTML blocks,
/// condition 6), matching `pulldown-cmark` 0.13's `HTML_TAGS`. This list is
/// spec-frozen (only `search` was added between 0.30 and 0.31) and kept locally
/// because `pulldown-cmark` is optional behind the `chunking` feature.
///
/// Must stay strictly sorted lowercase ASCII for binary search.
const HTML_BLOCK_TYPE6_TAGS: [&[u8]; 62] = [
    b"address",
    b"article",
    b"aside",
    b"base",
    b"basefont",
    b"blockquote",
    b"body",
    b"caption",
    b"center",
    b"col",
    b"colgroup",
    b"dd",
    b"details",
    b"dialog",
    b"dir",
    b"div",
    b"dl",
    b"dt",
    b"fieldset",
    b"figcaption",
    b"figure",
    b"footer",
    b"form",
    b"frame",
    b"frameset",
    b"h1",
    b"h2",
    b"h3",
    b"h4",
    b"h5",
    b"h6",
    b"head",
    b"header",
    b"hr",
    b"html",
    b"iframe",
    b"legend",
    b"li",
    b"link",
    b"main",
    b"menu",
    b"menuitem",
    b"nav",
    b"noframes",
    b"ol",
    b"optgroup",
    b"option",
    b"p",
    b"param",
    b"search",
    b"section",
    b"summary",
    b"table",
    b"tbody",
    b"td",
    b"tfoot",
    b"th",
    b"thead",
    b"title",
    b"tr",
    b"track",
    b"ul",
];

/// Detect CommonMark §4.6 HTML block start conditions (Types 1–7) matching
/// `pulldown-cmark` 0.13.
fn opening_html_block(content: &[u8], allow_type7: bool) -> Option<HtmlBlockKind> {
    let rest = content.strip_prefix(b"<")?;

    // Type 1: <pre, <script, <style, <textarea (followed by whitespace, >, or EOL)
    const TYPE1: [(&[u8], &[u8]); 4] = [
        (b"pre", b"</pre>"),
        (b"style", b"</style>"),
        (b"script", b"</script>"),
        (b"textarea", b"</textarea>"),
    ];
    for (open, close) in TYPE1 {
        if rest.len() >= open.len()
            && rest[..open.len()].eq_ignore_ascii_case(open)
            && (rest.len() == open.len()
                || matches!(rest[open.len()], b' ' | b'\t' | b'\r' | b'\n' | b'>'))
        {
            return Some(HtmlBlockKind::Type1(close));
        }
    }

    // Types 2, 3, 5
    if rest.starts_with(b"!--") {
        return Some(HtmlBlockKind::Type2);
    }
    if rest.starts_with(b"?") {
        return Some(HtmlBlockKind::Type3);
    }
    if rest.starts_with(b"![CDATA[") {
        return Some(HtmlBlockKind::Type5);
    }

    // Type 4: <! followed by ASCII letter (pulldown-cmark matches any ASCII alpha)
    if rest.len() >= 2 && rest[0] == b'!' && rest[1].is_ascii_alphabetic() {
        return Some(HtmlBlockKind::Type4);
    }

    // Type 6: known block tag name (optionally preceded by '/')
    if starts_html_block_type6(rest) {
        return Some(HtmlBlockKind::BlankTerminated);
    }

    // Type 7: complete open or close tag followed only by horizontal whitespace
    // until end of line (cannot interrupt a paragraph).
    if allow_type7 && starts_html_block_type7(rest) {
        return Some(HtmlBlockKind::BlankTerminated);
    }

    None
}

fn starts_html_block_type6(rest: &[u8]) -> bool {
    let tail = rest.strip_prefix(b"/").unwrap_or(rest);
    let name_len = tail
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric())
        .count();
    if name_len == 0 {
        return false;
    }
    let name = &tail[..name_len];
    let is_tag = HTML_BLOCK_TYPE6_TAGS
        .binary_search_by(|probe| {
            probe
                .iter()
                .zip(name.iter())
                .find_map(|(&a, &b)| match a.cmp(&b.to_ascii_lowercase()) {
                    std::cmp::Ordering::Equal => None,
                    ord => Some(ord),
                })
                .unwrap_or_else(|| probe.len().cmp(&name.len()))
        })
        .is_ok();
    if !is_tag {
        return false;
    }
    let after = &tail[name_len..];
    after.is_empty()
        || matches!(after[0], b' ' | b'\t' | b'\r' | b'\n' | b'>')
        || after.starts_with(b"/>")
}

/// Scan a single-line CommonMark Type 7 HTML open or closing tag (followed only
/// by spaces, tabs, or `\r` to end of line).
fn starts_html_block_type7(rest: &[u8]) -> bool {
    let n = rest.len();
    let (closing, mut i) = match rest.first().copied() {
        Some(b'/') => (true, 1),
        _ => (false, 0),
    };
    if !rest.get(i).is_some_and(u8::is_ascii_alphabetic) {
        return false;
    }
    i += 1;
    while i < n && (rest[i].is_ascii_alphanumeric() || rest[i] == b'-') {
        i += 1;
    }
    if closing {
        while i < n && matches!(rest[i], b' ' | b'\t') {
            i += 1;
        }
        if rest.get(i) != Some(&b'>') {
            return false;
        }
        i += 1;
    } else {
        loop {
            let ws_start = i;
            while i < n && matches!(rest[i], b' ' | b'\t') {
                i += 1;
            }
            if i >= n {
                return false;
            }
            if rest[i] == b'>' {
                i += 1;
                break;
            }
            if rest[i..].starts_with(b"/>") {
                i += 2;
                break;
            }
            if i == ws_start {
                return false;
            }
            // Attribute name: [A-Za-z_:][A-Za-z0-9_.:-]*
            if !(rest[i].is_ascii_alphabetic() || matches!(rest[i], b'_' | b':')) {
                return false;
            }
            i += 1;
            while i < n
                && (rest[i].is_ascii_alphanumeric() || matches!(rest[i], b'_' | b'.' | b':' | b'-'))
            {
                i += 1;
            }
            // Optional attribute value specification
            let eq_ws = i;
            while i < n && matches!(rest[i], b' ' | b'\t') {
                i += 1;
            }
            if rest.get(i) == Some(&b'=') {
                i += 1;
                while i < n && matches!(rest[i], b' ' | b'\t') {
                    i += 1;
                }
                match rest.get(i).copied() {
                    Some(q @ (b'"' | b'\'')) => {
                        i += 1;
                        let Some(rel) = rest[i..].iter().position(|&b| b == q) else {
                            return false;
                        };
                        i += rel + 1;
                    }
                    Some(b)
                        if !matches!(
                            b,
                            b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b'=' | b'<' | b'>' | b'`'
                        ) =>
                    {
                        while i < n
                            && !matches!(
                                rest[i],
                                b' ' | b'\t'
                                    | b'\r'
                                    | b'\n'
                                    | b'"'
                                    | b'\''
                                    | b'='
                                    | b'<'
                                    | b'>'
                                    | b'`'
                            )
                        {
                            i += 1;
                        }
                    }
                    _ => return false,
                }
            } else {
                i = eq_ws;
            }
        }
    }
    rest[i..].iter().all(|&b| matches!(b, b' ' | b'\t' | b'\r'))
}

/// Whether `bytes` (immediately after `](`) starts with a literal
/// `data:image/` destination (excluding SVG, which can carry active script),
/// after optional ASCII control/whitespace bytes and an optional `<`.
fn is_data_image(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() && bytes[i] < 0x21 {
        i += 1;
    }
    if bytes.get(i) == Some(&b'<') {
        i += 1;
    }
    let Some(rest) = bytes.get(i..) else {
        return false;
    };
    const PREFIX: &[u8] = b"data:image/";
    let Some(sub) = rest.get(..PREFIX.len()) else {
        return false;
    };
    if !sub.eq_ignore_ascii_case(PREFIX) {
        return false;
    }
    let after = rest.get(PREFIX.len()..).unwrap_or_default();
    !after
        .get(..3)
        .is_some_and(|s| s.eq_ignore_ascii_case(b"svg"))
}

/// Consume up to `max_quotes` leading CommonMark blockquote `>` markers (each
/// preceded by at most 3 indentation columns) and return `(matched_quotes,
/// indent_cols_after_last_quote, content_start)`.
fn strip_n_quotes(line: &[u8], max_quotes: usize) -> (usize, usize, usize) {
    let mut i = 0;
    let mut quote_depth = 0;
    let mut indent_cols = 0;
    while i < line.len() {
        match line[i] {
            b' ' => {
                indent_cols += 1;
                i += 1;
            }
            b'\t' => {
                indent_cols += 4 - (indent_cols % 4);
                i += 1;
            }
            b'>' if quote_depth < max_quotes && indent_cols <= 3 => {
                quote_depth += 1;
                indent_cols = 0;
                i += 1;
            }
            _ => break,
        }
    }
    (quote_depth, indent_cols, i)
}

/// Count leading CommonMark blockquote `>` markers, the indentation columns
/// after the last `>`, and the byte index of the first content byte.
fn quote_depth_and_indent(line: &[u8]) -> (usize, usize, usize) {
    strip_n_quotes(line, usize::MAX)
}

/// Return `(byte, len)` for a CommonMark opening code fence (` ``` ` with no
/// `` ` `` in the info string, or `~~~`) at the start of `content`.
fn opening_fence(content: &[u8]) -> Option<(u8, usize)> {
    let ch = *content.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let mut i = 0;
    while i < content.len() && content[i] == ch {
        i += 1;
    }
    if i < 3 {
        return None;
    }
    if ch == b'`' && content[i..].contains(&b'`') {
        return None;
    }
    Some((ch, i))
}

fn is_closing_fence(content: &[u8], fch: u8, flen: usize) -> bool {
    let mut i = 0;
    while i < content.len() && content[i] == fch {
        i += 1;
    }
    if i < flen {
        return false;
    }
    content[i..]
        .iter()
        .all(|&b| matches!(b, b' ' | b'\t' | b'\r'))
}

/// If `after_open` begins a Markdown link destination with an unsafe scheme,
/// return `(byte_offset_after_colon, in_angle)`.
///
/// Decodes CommonMark backslash escapes and HTML character references in a
/// single pass (no double-decoding: `&amp;` produces `&` and ends the scheme).
/// Because any non-scheme byte (including `]`, `(`, `/`, `?`, `#`) stops the
/// scan immediately, callers together visit every byte `O(1)` times.
fn dest_has_unsafe_scheme(bytes: &[u8], is_ref_def: bool) -> Option<(usize, bool)> {
    let mut i = 0usize;
    let mut saw_newline = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            if is_ref_def {
                if saw_newline {
                    return None;
                }
                saw_newline = true;
            }
            if b == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
            } else {
                i += 1;
            }
        } else if b < 0x21 {
            i += 1;
        } else {
            break;
        }
    }

    let in_angle = bytes.get(i) == Some(&b'<');
    if in_angle {
        i += 1;
    }

    let mut scheme = String::new();
    while i < bytes.len() {
        let (ch, step, from_entity) = match bytes[i] {
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => {
                (bytes[i + 1] as char, 2, false)
            }
            b'&' => match decode_scheme_entity(&bytes[i..]) {
                Some((c, n)) => (c, n, true),
                None => ('&', 1, false),
            },
            b if b < 0x80 => (b as char, 1, false),
            _ => return None,
        };
        i += step;

        if in_angle && !from_entity && matches!(ch, '\n' | '\r' | '<' | '>') {
            return None;
        }
        if matches!(ch, '\t' | '\r' | '\n') && (from_entity || in_angle) {
            continue;
        }
        if scheme.is_empty() && (ch as u32) < 0x21 {
            continue;
        }
        if ch == ':' {
            if scheme.len() <= 1 {
                return None;
            }
            let safe = SAFE_HYPERLINK_SCHEMES
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&scheme));
            return (!safe).then_some((i, in_angle));
        }
        let valid = if scheme.is_empty() {
            ch.is_ascii_alphabetic()
        } else {
            ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-')
        };
        if valid {
            scheme.push(ch);
        } else {
            return None;
        }
    }
    None
}

/// Check whether `bytes` (the slice immediately after `]:`) is a
/// CommonMark link reference definition whose destination uses an unsafe scheme.
fn ref_def_has_unsafe_scheme(bytes: &[u8]) -> bool {
    let Some((after_scheme, in_angle)) = dest_has_unsafe_scheme(bytes, true) else {
        return false;
    };
    let mut i = after_scheme;
    if in_angle {
        let mut closed = false;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 2,
                b'>' => {
                    i += 1;
                    closed = true;
                    break;
                }
                b'\n' | b'\r' | b'<' => return false,
                _ => i += 1,
            }
        }
        if !closed {
            return false;
        }
    } else {
        while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
    }
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    matches!(
        bytes.get(i).copied(),
        None | Some(b'\n' | b'\r' | b'"' | b'\'' | b'(')
    )
}

/// Decode a single HTML character reference that could participate in a URI
/// scheme name (`&#ddd;`, `&#xhhh;`, and the relevant named entities).
/// `&amp;` returns `'&'` so callers never double-decode.
fn decode_scheme_entity(bytes: &[u8]) -> Option<(char, usize)> {
    let rest = bytes.strip_prefix(b"&")?;
    let semi = rest.iter().take(13).position(|&b| b == b';')?;
    if semi == 0 {
        return None;
    }
    let ent = &rest[..semi];
    let total = semi + 2;
    if let Some(num) = ent.strip_prefix(b"#") {
        let val = if let Some(hex) = num.strip_prefix(b"x").or_else(|| num.strip_prefix(b"X")) {
            if hex.is_empty() || hex.len() > 6 || !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?
        } else {
            if num.is_empty() || num.len() > 7 || !num.iter().all(u8::is_ascii_digit) {
                return None;
            }
            std::str::from_utf8(num).ok()?.parse::<u32>().ok()?
        };
        let ch = char::from_u32(val)?;
        return Some((ch, total));
    }
    let ch = match ent {
        b"colon" => ':',
        b"Tab" | b"tab" => '\t',
        b"NewLine" => '\n',
        b"plus" => '+',
        b"period" => '.',
        b"hyphen" | b"dash" => '-',
        b"amp" => '&',
        _ => return None,
    };
    Some((ch, total))
}

/// Per-line caches for [`inline_link_end`]: balanced `(...)` matches for bare
/// inline link destinations plus unclosed title quote guards, guaranteeing O(n)
/// worst-case time across the line.
struct InlineLinkLineState {
    bare_paren_matches: std::collections::HashMap<usize, usize>,
    bare_token_scanned_end: usize,
    no_title_close: [usize; 3],
}

impl InlineLinkLineState {
    fn new() -> Self {
        Self {
            bare_paren_matches: std::collections::HashMap::new(),
            bare_token_scanned_end: 0,
            no_title_close: [usize::MAX; 3],
        }
    }

    fn reset(&mut self) {
        self.bare_paren_matches.clear();
        self.bare_token_scanned_end = 0;
        self.no_title_close = [usize::MAX; 3];
    }
}

/// If `bytes[open_paren..line_end]` starts a valid single-line CommonMark §6.3
/// inline link `(destination title?)`, return the byte offset immediately
/// after its closing `)`.
///
/// Suppressing code-span opening inside valid safe inline link
/// destinations/titles prevents backticks inside them (e.g.
/// `[a](/url`x) <data:image/svg+xml,/y> [b](/url`z)`) from being misread as
/// CommonMark code-span delimiters that mask a subsequent unsafe link or
/// autolink, while still scanning the interior in case the bracket stack
/// missed a block boundary or multi-line code span.
fn inline_link_end(
    bytes: &[u8],
    open_paren: usize,
    line_end: usize,
    line_state: &mut InlineLinkLineState,
) -> Option<usize> {
    if bytes.get(open_paren) != Some(&b'(') {
        return None;
    }
    let mut i = open_paren + 1;
    while i < line_end && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= line_end {
        return None;
    }
    if bytes[i] == b')' {
        return Some(i + 1);
    }

    if bytes[i] == b'<' {
        i += 1;
        let mut closed = false;
        while i < line_end {
            match bytes[i] {
                b'\\' if i + 1 < line_end && bytes[i + 1].is_ascii_punctuation() => i += 2,
                b'>' => {
                    i += 1;
                    closed = true;
                    break;
                }
                b'<' | b'\n' | b'\r' => return None,
                _ => i += 1,
            }
        }
        if !closed {
            return None;
        }
    } else {
        if i >= line_state.bare_token_scanned_end {
            let mut tok_end = i;
            let mut paren_stack: Vec<usize> = Vec::new();
            while tok_end < line_end && bytes[tok_end] > 0x20 && bytes[tok_end] != 0x7f {
                match bytes[tok_end] {
                    b'\\'
                        if tok_end + 1 < line_end && bytes[tok_end + 1].is_ascii_punctuation() =>
                    {
                        tok_end += 2;
                        continue;
                    }
                    b'(' => paren_stack.push(tok_end),
                    b')' => {
                        if let Some(open) = paren_stack.pop() {
                            line_state.bare_paren_matches.insert(open, tok_end);
                        }
                    }
                    _ => {}
                }
                tok_end += 1;
            }
            line_state.bare_token_scanned_end = tok_end;
        }
        while i < line_end && bytes[i] > 0x20 && bytes[i] != 0x7f {
            match bytes[i] {
                b'\\' if i + 1 < line_end && bytes[i + 1].is_ascii_punctuation() => {
                    i += 2;
                    continue;
                }
                b'(' => {
                    if let Some(&close) = line_state.bare_paren_matches.get(&i) {
                        i = close + 1;
                        continue;
                    }
                    return None;
                }
                b')' => return Some(i + 1),
                _ => {}
            }
            i += 1;
        }
    }

    let ws_start = i;
    while i < line_end && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= line_end {
        return None;
    }
    if bytes[i] == b')' {
        return Some(i + 1);
    }
    if i == ws_start {
        return None;
    }
    let (close_quote, guard_idx) = match bytes[i] {
        b'"' => (b'"', 0),
        b'\'' => (b'\'', 1),
        b'(' => (b')', 2),
        _ => return None,
    };
    i += 1;
    let title_start = i;
    if title_start >= line_state.no_title_close[guard_idx] {
        return None;
    }
    while i < line_end {
        match bytes[i] {
            b'\\' if i + 1 < line_end && bytes[i + 1].is_ascii_punctuation() => i += 2,
            b if b == close_quote => {
                i += 1;
                while i < line_end && matches!(bytes[i], b' ' | b'\t') {
                    i += 1;
                }
                return (i < line_end && bytes[i] == b')').then_some(i + 1);
            }
            b'(' if close_quote == b')' => return None,
            _ => i += 1,
        }
    }
    line_state.no_title_close[guard_idx] = title_start;
    None
}

/// If `bytes` starts with a CommonMark §6.5 URI autolink `<scheme:rest>`,
/// return `(len_including_gt, is_unsafe)` where `is_unsafe` is `true` when
/// the scheme is rejected by [`is_safe_hyperlink`].
fn uri_autolink_end(bytes: &[u8]) -> Option<(usize, bool)> {
    if bytes.first() != Some(&b'<') {
        return None;
    }
    if !bytes.get(1).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let mut i = 2;
    while i < bytes.len() && i <= 33 {
        let b = bytes[i];
        if b == b':' {
            break;
        }
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-') {
            i += 1;
        } else {
            return None;
        }
    }
    if i > 33 || bytes.get(i) != Some(&b':') || i <= 2 {
        return None;
    }
    let mut j = i + 1;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'>' {
            let is_unsafe = !SAFE_HYPERLINK_SCHEMES
                .iter()
                .any(|s| s.as_bytes().eq_ignore_ascii_case(&bytes[1..i]));
            return Some((j + 1, is_unsafe));
        }
        if b <= 0x20 || b == 0x7f || b == b'<' {
            return None;
        }
        j += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_allow_list_read_like_a_browser() {
        // (destination, safe) — docling-core 2.104.0's table, plus the
        // browser-style readings the ticket lists.
        let cases: &[(&str, bool)] = &[
            ("https://example.org/a", true),
            ("HTTP://EXAMPLE.ORG", true),
            ("mailto:a@b.c", true),
            ("tel:+1-555", true),
            ("ftp://host/x", true),
            ("sftp://host/x", true),
            ("file:///tmp/x", true),
            ("page.html#frag", true),
            ("#section", true),
            ("../up/there", true),
            ("", true),
            ("C:\\Users\\x\\doc.pdf", true),
            ("c:/x", true),
            ("my page: notes", true),
            ("javascript:alert(1)", false),
            ("JAVASCRIPT:alert(1)", false),
            ("JaVaScRiPt:alert(1)", false),
            (" javascript:alert(1)", false),
            ("\u{0}javascript:alert(1)", false),
            ("\u{1}\u{2} \tjavascript:alert(1)", false),
            ("java\nscript:alert(1)", false),
            ("java\tscript:alert(1)", false),
            ("java\r\nscript:alert(1)", false),
            ("data:text/html;base64,PHNjcmlwdD4=", false),
            ("vbscript:MsgBox", false),
            ("ms-word:ofe|u|https://x", false),
            ("x-custom+1.a:thing", false),
        ];
        for (uri, safe) in cases {
            assert_eq!(is_safe_hyperlink(uri), *safe, "{uri:?}");
        }
    }

    #[test]
    fn destination_escaping() {
        let cases: &[(&str, &str)] = &[
            ("https://x.org/a(b)%20c d", "https://x.org/a%28b%29%20c%20d"),
            ("https://x.org/?a=1&b=2", "https://x.org/?a=1&b=2"),
            (
                "https://x.org/?a=1&amp;b=2",
                "https://x.org/?a=1&amp;amp;b=2",
            ),
            ("https://x.org/&#39;", "https://x.org/&amp;#39;"),
            (
                "https://x.org/<b>\"q\"\\",
                "https://x.org/%3Cb%3E%22q%22%5C",
            ),
            ("https://x.org/\u{7f}\u{1}", "https://x.org/%7F%01"),
            ("https://x.org/ünïcödé/é", "https://x.org/ünïcödé/é"),
            ("Duck_(film)", "Duck_%28film%29"),
        ];
        for (uri, want) in cases {
            assert_eq!(markdown_link_destination(uri), *want, "{uri:?}");
        }
        assert_eq!(
            markdown_link("paren", "https://x.org/a(b)%20c d"),
            "[paren](https://x.org/a%28b%29%20c%20d)"
        );
        assert_eq!(markdown_link("click", "javascript:alert(1)"), "click");
        assert_eq!(markdown_link("click", "#top"), "[click](#top)");
    }

    #[test]
    fn href_escaping() {
        assert_eq!(
            html_href("https://x.org/?a=1&b=\"2\"<'>"),
            "https://x.org/?a=1&amp;b=&quot;2&quot;&lt;&#x27;&gt;"
        );
    }

    #[test]
    fn neutralize_unsafe_markdown_links_cases() {
        use std::borrow::Cow;

        let changed: &[(&str, &str)] = &[
            (
                "[click](javascript:alert(1))",
                "[click]\\(javascript:alert(1))",
            ),
            ("[x](vbscript:msgbox(1))", "[x]\\(vbscript:msgbox(1))"),
            (
                "[x](data:text/html;base64,PHNjcmlwdD4=)",
                "[x]\\(data:text/html;base64,PHNjcmlwdD4=)",
            ),
            (
                "[[[[[]][]]]]](javascript:e)",
                "[[[[[]][]]]]]\\(javascript:e)",
            ),
            (
                "[\x00`](\x00\x00vbscript:x)",
                "[\x00`]\\(\x00\x00vbscript:x)",
            ),
            (
                "[a](<  javascript:alert(1)>)",
                "[a]\\(<  javascript:alert(1)>)",
            ),
            (
                "[a](<java\tscript:alert(1)>)",
                "[a]\\(<java\tscript:alert(1)>)",
            ),
            ("[a](javascript\\:alert(1))", "[a]\\(javascript\\:alert(1))"),
            (
                "[a](&#106;avascript:alert(1))",
                "[a]\\(&#106;avascript:alert(1))",
            ),
            (
                "[a](javascript&colon;alert(1))",
                "[a]\\(javascript&colon;alert(1))",
            ),
            (
                "[a](java&#x09;script:alert(1))",
                "[a]\\(java&#x09;script:alert(1))",
            ),
            (
                "[![alt](data:image/png;base64,AAAA)](javascript:alert(1))",
                "[![alt](data:image/png;base64,AAAA)]\\(javascript:alert(1))",
            ),
            (
                "![a [b](javascript:alert(1))](https://example.com/i.png)",
                "![a [b]\\(javascript:alert(1))](https://example.com/i.png)",
            ),
            (
                "\\![click](javascript:alert(1))",
                "\\![click]\\(javascript:alert(1))",
            ),
            ("[r]: javascript:alert(1)", "[r]\\: javascript:alert(1)"),
            (
                "[r]: javascript:alert(1) \"title\"",
                "[r]\\: javascript:alert(1) \"title\"",
            ),
            (
                "[r]: <javascript:alert(1)>",
                "[r]\\: \\<javascript:alert(1)>",
            ),
            (
                "[\nfoo]: javascript:alert(1)",
                "[\nfoo]\\: javascript:alert(1)",
            ),
            ("<javascript:alert(1)>", "\\<javascript:alert(1)>"),
            ("<vbscript:msgbox>", "\\<vbscript:msgbox>"),
            ("<data:text/html,hi>", "\\<data:text/html,hi>"),
            (
                "<abcdefghijklmnopqrstuvwxyzabcdef:x>",
                "\\<abcdefghijklmnopqrstuvwxyzabcdef:x>",
            ),
            (
                "`unclosed\n\n[click](javascript:alert(1))\n\ntrailing `",
                "`unclosed\n\n[click]\\(javascript:alert(1))\n\ntrailing `",
            ),
            (
                "`unclosed\n```\n`\n```\n[click](javascript:alert(1))",
                "`unclosed\n```\n`\n```\n[click]\\(javascript:alert(1))",
            ),
            (
                "    ```\n\n[click](javascript:alert(1))",
                "    ```\n\n[click]\\(javascript:alert(1))",
            ),
            (
                "> ```\n> code\n[click](javascript:alert(1))",
                "> ```\n> code\n[click]\\(javascript:alert(1))",
            ),
            (
                "> ```\n\n[click](javascript:alert(1))",
                "> ```\n\n[click]\\(javascript:alert(1))",
            ),
            (
                "    ~~~\n    [x](javascript:1)\n    ~~~",
                "    ~~~\n    [x]\\(javascript:1)\n    ~~~",
            ),
            (
                "- a ` b\n- [x](javascript:alert(1)) `",
                "- a ` b\n- [x]\\(javascript:alert(1)) `",
            ),
            (
                "a ` b  \n# [x](javascript:alert(1)) `",
                "a ` b  \n# [x]\\(javascript:alert(1)) `",
            ),
            (
                "[x <http://a/![>](javascript:alert(1))",
                "[x <http://a/![>]\\(javascript:alert(1))",
            ),
            (
                "![alt](data:image/svg+xml,<svg/>)",
                "![alt]\\(data:image/svg+xml,<svg/>)",
            ),
            (
                "text\n    ```\n    [x](javascript:alert(1))",
                "text\n    ```\n    [x]\\(javascript:alert(1))",
            ),
            // Backticks inside safe link destinations, titles, or autolinks
            // must not pair as code-span delimiters and mask an unsafe link.
            (
                "[a](https://example.com/`x) <data:image/svg+xml,/y> [b](https://example.com/`z)",
                "[a](https://example.com/`x) \\<data:image/svg+xml,/y> [b](https://example.com/`z)",
            ),
            (
                "[a](<https://example.com/ `x>) <javascript:alert(1)> [b](<https://example.com/ `z>)",
                "[a](<https://example.com/ `x>) \\<javascript:alert(1)> [b](<https://example.com/ `z>)",
            ),
            (
                "[a](https://example.com/(p)`x) <javascript:alert(1)> [b](https://example.com/(p)`z)",
                "[a](https://example.com/(p)`x) \\<javascript:alert(1)> [b](https://example.com/(p)`z)",
            ),
            (
                "[a](https://example.com/ \"`x\") <javascript:alert(1)> [b](https://example.com/ \"`z\")",
                "[a](https://example.com/ \"`x\") \\<javascript:alert(1)> [b](https://example.com/ \"`z\")",
            ),
            (
                "<https://example.com/`x> <data:image/svg+xml,/y> <https://example.com/`z>",
                "<https://example.com/`x> \\<data:image/svg+xml,/y> <https://example.com/`z>",
            ),
            (
                "![img](https://example.com/`x) <data:image/svg+xml,/y> ![img2](https://example.com/`z)",
                "![img](https://example.com/`x) \\<data:image/svg+xml,/y> ![img2](https://example.com/`z)",
            ),
            (
                "[a](https://example.com/\\)`x) <javascript:alert(1)> [b](https://example.com/`z)",
                "[a](https://example.com/\\)`x) \\<javascript:alert(1)> [b](https://example.com/`z)",
            ),
            // Block boundary or multi-line code span between `[` and `](` (or inside a
            // safe-looking autolink): suppress backticks inside the range without
            // skipping unsafe links/autolinks inside it.
            (
                "[\n# x](/u \"t [k](javascript:alert(1)) \")",
                "[\n# x](/u \"t [k]\\(javascript:alert(1)) \")",
            ),
            (
                "[\n- x](/u<javascript:alert(1)>)",
                "[\n- x](/u\\<javascript:alert(1)>)",
            ),
            (
                "a [\n# b](/u<data:image/svg+xml,x>)",
                "a [\n# b](/u\\<data:image/svg+xml,x>)",
            ),
            (
                "`[x\n](https://a/`<javascript:alert(1)>)",
                "`[x\n](https://a/`\\<javascript:alert(1)>)",
            ),
            (
                "`a\n<https://a/`[x](javascript:alert(1))>",
                "`a\n<https://a/`[x]\\(javascript:alert(1))>",
            ),
        ];
        for (input, want) in changed {
            let got = neutralize_unsafe_markdown_links(input);
            assert_eq!(got.as_ref(), *want, "input={input:?}");
            assert!(matches!(got, Cow::Owned(_)), "expected Owned for {input:?}");
            // Idempotent: second pass borrows unchanged.
            assert!(
                matches!(neutralize_unsafe_markdown_links(&got), Cow::Borrowed(_)),
                "not idempotent for {input:?} -> {got:?}"
            );
        }

        let untouched: &[&str] = &[
            "[1]",
            "[a](https://example.com)",
            "[a](/rel/path)",
            "[a](C:\\foo\\bar)",
            "arr[i](x)",
            "![alt](data:image/png;base64,AAAA)",
            "`[x](javascript:1)`",
            "`` `[x](javascript:1)` ``",
            "```\n[x](javascript:1)\n```",
            "[a](&amp;#106;avascript:alert(1))",
            "[1]: doi:10.1234/abc Some Title",
            "[r]: https://example.com",
            "[r]: <unclosed:alert(1)",
            "<u>text</u>",
            "<!-- image -->",
            "<https://example.com>",
            "<a@b.c>",
            // Backtick inside link text still starts a code span (precedes `](`).
            "[a `b](https://example.com/) <javascript:alert(1)> `",
            // Unmatched `](` is not a link, so its backtick still opens a code span.
            "arr](https://example.com/`x) <javascript:alert(1)> `",
            // Nested outer link deactivated by inner link is not a link.
            "[outer [inner](https://x) ](https://y/`a) <javascript:alert(1)> `",
        ];
        for input in untouched {
            let got = neutralize_unsafe_markdown_links(input);
            assert!(
                matches!(got, Cow::Borrowed(_)),
                "expected Borrowed for {input:?}, got {got:?}"
            );
        }

        // Folded 4-space fences inside list items are preserved when preceded
        // by a blank line, while lazy-continuation 4-space fences are still checked.
        assert!(matches!(
            neutralize_unsafe_markdown_links_in_list(
                "- item\n\n    ~~~\n    [x](javascript:1)\n    ~~~"
            ),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            neutralize_unsafe_markdown_links_in_list("text\n    ```\n    [x](javascript:alert(1))")
                .as_ref(),
            "text\n    ```\n    [x]\\(javascript:alert(1))"
        );
    }

    #[test]
    fn neutralize_unsafe_markdown_links_is_linear() {
        let mut ticks = String::from("a ");
        for n in 1..=200 {
            for _ in 0..n {
                ticks.push('`');
            }
            ticks.push('a');
        }
        ticks.push_str("[x](javascript:1)");
        let start = std::time::Instant::now();
        let out = neutralize_unsafe_markdown_links(&ticks);
        assert!(out.ends_with("[x]\\(javascript:1)"));
        assert!(start.elapsed() < std::time::Duration::from_secs(30));

        let brackets = "[a](".repeat(20_000);
        let start = std::time::Instant::now();
        let out = neutralize_unsafe_markdown_links(&brackets);
        assert_eq!(out.as_ref(), brackets);
        assert!(start.elapsed() < std::time::Duration::from_secs(30));

        let nested = format!("{}{}", "[".repeat(50_000), "[a](b)".repeat(50_000));
        let start = std::time::Instant::now();
        let out = neutralize_unsafe_markdown_links(&nested);
        assert_eq!(out.as_ref(), nested);
        assert!(start.elapsed() < std::time::Duration::from_secs(30));
    }

    #[test]
    fn neutralize_unsafe_markdown_links_in_cell_skips_ref_defs() {
        use std::borrow::Cow;

        assert!(matches!(
            neutralize_unsafe_markdown_links_in_cell("[h]:mm:ss"),
            Cow::Borrowed("[h]:mm:ss")
        ));
        assert_eq!(
            neutralize_unsafe_markdown_links_in_cell("[click](javascript:alert(1))").as_ref(),
            "[click]\\(javascript:alert(1))"
        );
        assert_eq!(
            neutralize_unsafe_markdown_links_in_cell("<javascript:alert(1)>").as_ref(),
            "\\<javascript:alert(1)>"
        );
        // Block-level HTML and fence openers cannot start inside a table cell,
        // so unsafe links following them on the same cell must be neutralized.
        for (input, want) in [
            (
                "<!-- unclosed [a](data:text/html,x)",
                "<!-- unclosed [a]\\(data:text/html,x)",
            ),
            (
                "<!-- ok --> [a](data:text/html,x)",
                "<!-- ok --> [a]\\(data:text/html,x)",
            ),
            (
                "<script> [a](javascript:alert(1))",
                "<script> [a]\\(javascript:alert(1))",
            ),
            (
                "<div> [a](data:text/html,x)",
                "<div> [a]\\(data:text/html,x)",
            ),
            (
                "<!DOCTYPE html> <javascript:alert(1)>",
                "<!DOCTYPE html> \\<javascript:alert(1)>",
            ),
            (
                "<?xml [a](data:text/html,x)",
                "<?xml [a]\\(data:text/html,x)",
            ),
            (
                "<![CDATA[ [a](data:text/html,x)",
                "<![CDATA[ [a]\\(data:text/html,x)",
            ),
            ("``` [a](data:text/html,x)", "``` [a]\\(data:text/html,x)"),
            (
                "- <!-- unclosed\n  [a](data:text/html,x)",
                "- <!-- unclosed\n  [a]\\(data:text/html,x)",
            ),
            ("```\n[a](data:text/html,x)", "```\n[a]\\(data:text/html,x)"),
        ] {
            let got = neutralize_unsafe_markdown_links_in_cell(input);
            assert_eq!(got.as_ref(), want, "input={input:?}");
            assert!(
                matches!(
                    neutralize_unsafe_markdown_links_in_cell(&got),
                    Cow::Borrowed(_)
                ),
                "not idempotent for {got:?}"
            );
        }
        // Closed inline code spans inside a table cell stay untouched.
        assert!(matches!(
            neutralize_unsafe_markdown_links_in_cell("``` [a](data:text/html,x) ```"),
            Cow::Borrowed("``` [a](data:text/html,x) ```")
        ));
    }

    #[test]
    fn block_state_tracks_html_blocks_fences_and_cr() {
        use std::borrow::Cow;

        let neutralized = &[
            // Type 5 CDATA desync (finding 6d06d47a9bbb)
            (
                "<![CDATA[print\0]>\n\n```\n<![CDATA[print(\"Hi\")]]>\n```\n\n```\n<javascript:alert(1)>\n```",
                "<![CDATA[print\0]>\n\n```\n<![CDATA[print(\"Hi\")]]>\n```\n\n```\n\\<javascript:alert(1)>\n```",
            ),
            // Type 1 <script>, Type 2 <!--, Type 3 <?, Type 4 <!DOCTYPE
            (
                "<script>x\n\n```\n</script>\n```\n\n```\n<javascript:alert(1)>\n```",
                "<script>x\n\n```\n</script>\n```\n\n```\n\\<javascript:alert(1)>\n```",
            ),
            (
                "<!-- unclosed\n\n```\n-->\n```\n\n```\n<javascript:alert(1)>\n```",
                "<!-- unclosed\n\n```\n-->\n```\n\n```\n\\<javascript:alert(1)>\n```",
            ),
            (
                "<?php unclosed\n\n```\n?>\n```\n\n```\n<javascript:alert(1)>\n```",
                "<?php unclosed\n\n```\n?>\n```\n\n```\n\\<javascript:alert(1)>\n```",
            ),
            (
                "<!DOCTYPE unclosed\n\n```\n>\n```\n\n```\n<javascript:alert(1)>\n```",
                "<!DOCTYPE unclosed\n\n```\n>\n```\n\n```\n\\<javascript:alert(1)>\n```",
            ),
            // Blockquote `>` vs content `>` closing a Type 4 HTML block
            (
                "> <!DOCTYPE unclosed\n>\n> ```\n> >\n> ```\n>\n> ```\n> <javascript:alert(1)>\n> ```",
                "> <!DOCTYPE unclosed\n>\n> ```\n> >\n> ```\n>\n> ```\n> \\<javascript:alert(1)>\n> ```",
            ),
            // Type 6 and Type 7 HTML blocks swallowing opening fence before blank line
            (
                "<div>\n```\n\n[click](javascript:alert(1))",
                "<div>\n```\n\n[click]\\(javascript:alert(1))",
            ),
            (
                "<span id=\"a\">\n```\n\n[click](javascript:alert(1))",
                "<span id=\"a\">\n```\n\n[click]\\(javascript:alert(1))",
            ),
            // Unclosed fence inverting polarity of subsequent code block
            (
                "```\n\n```\n<javascript:alert(1)>\n```",
                "```\n\n```\n\\<javascript:alert(1)>\n```",
            ),
            // Backtick in backtick-fence info string does not open a fence
            (
                "```foo`bar\n<javascript:alert(1)>\n```",
                "```foo`bar\n\\<javascript:alert(1)>\n```",
            ),
            // Indented closing fence inside list item does not re-open a fence
            (
                "- item\n\n    ```\n    foo\n  ```\n\n    [x](javascript:alert(1))",
                "- item\n\n    ```\n    foo\n  ```\n\n    [x]\\(javascript:alert(1))",
            ),
            // List-scoped and blockquote-scoped unclosed blocks
            (
                "- <![CDATA[x]>\n\n  ```\n  <![CDATA[y]]>\n  ```\n\n  ```\n  <javascript:alert(1)>\n  ```",
                "- <![CDATA[x]>\n\n  ```\n  <![CDATA[y]]>\n  ```\n\n  ```\n  \\<javascript:alert(1)>\n  ```",
            ),
            (
                "> ```\n>\n> ```\n> <javascript:alert(1)>\n> ```",
                "> ```\n>\n> ```\n> \\<javascript:alert(1)>\n> ```",
            ),
            // Bare CR line ending terminates inline code span
            (
                "a ` b\r# [click](javascript:alert(1)) `",
                "a ` b\r# [click]\\(javascript:alert(1)) `",
            ),
        ];
        for (input, want) in neutralized {
            let got = neutralize_unsafe_markdown_links_document(input);
            assert_eq!(got.as_ref(), *want, "input={input:?}");
            assert!(
                matches!(
                    neutralize_unsafe_markdown_links_document(&got),
                    Cow::Borrowed(_)
                ),
                "not idempotent for {got:?}"
            );
        }

        // Single-line HTML blocks and properly closed code blocks stay untouched.
        let untouched = &[
            "<!-- image -->\n\n```\n<javascript:alert(1)>\n```",
            "<![CDATA[ok]]>\n\n```\n<javascript:alert(1)>\n```",
            "<script></script>\n\n```\n<javascript:alert(1)>\n```",
            "<!DOCTYPE html>\n\n```\n<javascript:alert(1)>\n```",
            "<?xml version=\"1.0\"?>\n\n```\n<javascript:alert(1)>\n```",
        ];
        for input in untouched {
            let got = neutralize_unsafe_markdown_links_document(input);
            assert!(
                matches!(got, Cow::Borrowed(_)),
                "expected Borrowed for {input:?}, got {got:?}"
            );
        }

        // Streaming MarkdownBlockState matches buffered document pass across chunk splits.
        let chunks = [
            "<![CDATA[unclosed]>",
            "```\n<![CDATA[ok]]>\n```",
            "```\n<javascript:alert(1)>\n```",
        ];
        let full = chunks.join("\n\n");
        let want = neutralize_unsafe_markdown_links_document(&full);
        let mut st = MarkdownBlockState::new(true);
        let mut streamed = String::new();
        for (idx, chunk) in chunks.iter().enumerate() {
            if idx > 0 {
                st.step_blank();
                streamed.push_str("\n\n");
            }
            streamed.push_str(&st.neutralize(chunk));
        }
        assert_eq!(streamed, want.as_ref());
    }

    #[test]
    fn html_block_type6_tags_are_sorted_lowercase_ascii() {
        for tag in HTML_BLOCK_TYPE6_TAGS {
            assert!(!tag.is_empty(), "empty tag in HTML_BLOCK_TYPE6_TAGS");
            assert!(
                tag.iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
                "tag must be lowercase ASCII alphanumeric: {tag:?}"
            );
        }
        for pair in HTML_BLOCK_TYPE6_TAGS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "HTML_BLOCK_TYPE6_TAGS is not strictly sorted: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
    }
}
