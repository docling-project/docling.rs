//! docling-core's `FormattingFallbackMode` (docling-core#661, #1205): how the
//! Markdown export renders the formatting Markdown has no syntax for —
//! underline, subscript and superscript. `none` (the default) drops it, as
//! every docling Markdown has; `html` writes `<u>…</u>`, `<sub>…</sub>` and
//! `<sup>…</sup>` (`MarkdownParams.formatting_fallback_mode=HTML`), in
//! docling-core's decoration order — bold, italic, underline, strikethrough,
//! sub/superscript, then the link.
//!
//! The flat nodes carry Markdown the backends rendered at conversion time,
//! by when a run's underline or script is gone. So the fallback is decided
//! there too: while a conversion runs [`with_fallback`] (the converter's
//! `markdown_formatting_fallback(Html)`), a backend's run renderer wraps
//! such a run in invisible marks — Unicode noncharacters, which no
//! interchanged text holds — through [`underline`] and [`script`]. The
//! Markdown export turns the marks into the tags ([`render`]); every other
//! export strips them ([`strip`]): DocLang, LaTeX, the chunks and the plain
//! text read the same node text, and keep their own rendering of the runs
//! (or none). Without the fallback no mark is ever written, so the default
//! output is untouched.
//!
//! The same noncharacter block holds the **literal marks**: a `*`, a
//! backtick, a `[`, a `]` or a `~~` that is the source's own text, not a
//! marker a backend wrote. Node text is Markdown — docling's, which escapes none of
//! them — so a reader of it cannot tell `2*3*4` from an italic `3`, or the
//! words `[click](javascript:alert(1))` in a plain-text mail from a link;
//! the exports that read the runs back (the JSON of a flat document in
//! docling's item structure, DocLang, the plain text, LaTeX, Typst) took
//! each for the markup it resembles. Where a backend's text is read back
//! that way ([`with_literals`]: the flat formats docling has no backend
//! for), [`literal`] stores such a character as its mark: no reader sees a
//! marker, and every export puts the character back — [`strip`] and
//! [`render`] where a mark of the fallback is dropped, the LaTeX and Typst
//! escapers before they escape. The Markdown is what it was.

use std::borrow::Cow;
use std::cell::Cell;

use crate::Script;

/// docling-core's `FormattingFallbackMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FormattingFallback {
    /// Underline and sub/superscript print as plain text (docling's default).
    #[default]
    None,
    /// `<u>`, `<sub>`, `<sup>` tags.
    Html,
}

impl FormattingFallback {
    /// The wire value: `none` | `html`.
    pub fn as_str(self) -> &'static str {
        match self {
            FormattingFallback::None => "none",
            FormattingFallback::Html => "html",
        }
    }
}

impl std::fmt::Display for FormattingFallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for FormattingFallback {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(FormattingFallback::None),
            "html" => Ok(FormattingFallback::Html),
            other => Err(format!(
                "unknown formatting fallback {other:?} (expected none | html)"
            )),
        }
    }
}

/// The marks, open and close per tag: noncharacters U+FDD0–U+FDD5.
const MARKS: [(char, &str); 6] = [
    ('\u{FDD0}', "<u>"),
    ('\u{FDD1}', "</u>"),
    ('\u{FDD2}', "<sub>"),
    ('\u{FDD3}', "</sub>"),
    ('\u{FDD4}', "<sup>"),
    ('\u{FDD5}', "</sup>"),
];

/// The literal marks and the character each stands for: U+FDD6–U+FDDA.
const LITERALS: [(char, char); 5] = [
    ('\u{FDD6}', '*'),
    ('\u{FDD7}', '`'),
    ('\u{FDD8}', '['),
    ('\u{FDD9}', '~'),
    ('\u{FDDA}', ']'),
];

fn is_mark(c: char) -> bool {
    ('\u{FDD0}'..='\u{FDDA}').contains(&c)
}

/// The character a literal mark stands for.
fn literal_char(c: char) -> Option<char> {
    LITERALS.iter().find(|(m, _)| *m == c).map(|(_, ch)| *ch)
}

/// `c` as text: a literal mark is the character it stands for. For
/// comparing node text held with the marks against text held without.
pub(crate) fn as_text(c: char) -> char {
    literal_char(c).unwrap_or(c)
}

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static LITERAL: Cell<bool> = const { Cell::new(false) };
    static KEEP_LITERALS: Cell<bool> = const { Cell::new(false) };
}

/// A mark was ever written in this process ([`any_marks`]).
static EVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Run `f` — a backend's conversion — with the HTML fallback on (`on`) or
/// off; the previous state is restored afterwards, also on a panic.
pub fn with_fallback<R>(on: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ACTIVE.with(|a| a.set(self.0));
        }
    }
    let _restore = Restore(ACTIVE.with(|a| a.replace(on)));
    f()
}

/// Whether the current conversion writes the marks.
pub fn active() -> bool {
    ACTIVE.with(Cell::get)
}

fn wrap(text: String, open: char, close: char) -> String {
    if text.is_empty() {
        return text;
    }
    EVER.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut s = String::with_capacity(text.len() + 6);
    s.push(open);
    s.push_str(&text);
    s.push(close);
    s
}

/// An underlined run's Markdown `text` — wrapped for `<u>` under the
/// fallback, unchanged otherwise. Call it where docling-core's
/// `serialize_underline` sits: after italic, before strikethrough.
pub fn underline(text: String, on: bool) -> String {
    if on && active() {
        wrap(text, '\u{FDD0}', '\u{FDD1}')
    } else {
        text
    }
}

/// A run's Markdown `text` with its script — wrapped for `<sub>` / `<sup>`
/// under the fallback, unchanged otherwise. Call it after strikethrough,
/// before the link (docling-core's `serialize_subscript` / `_superscript`).
pub fn script(text: String, script: Script) -> String {
    if !active() {
        return text;
    }
    match script {
        Script::Sub => wrap(text, '\u{FDD2}', '\u{FDD3}'),
        Script::Super => wrap(text, '\u{FDD4}', '\u{FDD5}'),
        Script::Baseline => text,
    }
}

/// Run `f` — a backend's conversion — writing the literal marks (`on`) or
/// not; the previous state is restored afterwards, also on a panic. On for
/// a backend whose node text an export reads back into runs, see the module
/// docs.
pub fn with_literals<R>(on: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            LITERAL.with(|a| a.set(self.0));
        }
    }
    let _restore = Restore(LITERAL.with(|a| a.replace(on)));
    f()
}

/// Whether the current conversion writes the literal marks.
pub fn literals() -> bool {
    LITERAL.with(Cell::get)
}

/// Run `f` — an export a backend takes its own text from — leaving the
/// literal marks in what [`strip`] and [`render`] return: a mail's HTML
/// body is converted, exported as Markdown and split into the mail's
/// paragraphs, and the marks its text was given must reach the mail's
/// nodes. The fallback's marks are handled as ever.
pub fn keeping_literals<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            KEEP_LITERALS.with(|a| a.set(self.0));
        }
    }
    let _restore = Restore(KEEP_LITERALS.with(|a| a.replace(true)));
    f()
}

/// Whether [`keeping_literals`] is active on this thread.
pub(crate) fn is_keeping_literals() -> bool {
    KEEP_LITERALS.with(Cell::get)
}

/// The character a literal mark is written as: the one it stands for, or
/// itself inside [`keeping_literals`].
fn literal_out(c: char) -> Option<char> {
    let ch = literal_char(c)?;
    Some(if KEEP_LITERALS.with(Cell::get) { c } else { ch })
}

/// A run's own text — escaped, before any marker is put around it — with
/// the characters a reader would take for a marker stored as their literal
/// marks: every `*`, backtick, `[` and `]` (a reader pairs the brackets of
/// a link's text, so the text's own must not count), and a `~` beside
/// another (`~~` is the strikethrough marker, a lone `~` is nothing). Unchanged outside
/// [`with_literals`]. Not for code: a code span's text is literal already,
/// and its fence is sized by the backticks in it.
pub fn literal(text: String) -> String {
    if !literals() || !text.contains(['*', '`', '[', ']', '~']) {
        return text;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    let mut marked = false;
    for (i, &c) in chars.iter().enumerate() {
        let mark = match c {
            '*' => Some('\u{FDD6}'),
            '`' => Some('\u{FDD7}'),
            '[' => Some('\u{FDD8}'),
            ']' => Some('\u{FDDA}'),
            '~' if (i > 0 && chars[i - 1] == '~') || chars.get(i + 1) == Some(&'~') => {
                Some('\u{FDD9}')
            }
            _ => None,
        };
        marked |= mark.is_some();
        out.push(mark.unwrap_or(c));
    }
    if marked {
        EVER.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    out
}

/// `text` with each literal mark as its character and the fallback's marks
/// left in — for a pass over node text that looks at the characters
/// themselves (the strict Markdown's cleanup of `[ x ]`) ahead of
/// [`render`].
pub(crate) fn literals_as_text(text: &str) -> Cow<'_, str> {
    if text.contains(|c| literal_char(c).is_some()) {
        Cow::Owned(text.chars().map(|c| literal_out(c).unwrap_or(c)).collect())
    } else {
        Cow::Borrowed(text)
    }
}

/// The Markdown export's view of node text: the fallback's marks as tags
/// under [`FormattingFallback::Html`], dropped otherwise; a literal mark as
/// its character either way.
pub fn render(text: &str, mode: FormattingFallback) -> Cow<'_, str> {
    if !text.contains(is_mark) {
        return Cow::Borrowed(text);
    }
    match mode {
        FormattingFallback::None => strip(text),
        FormattingFallback::Html => {
            let mut s = String::with_capacity(text.len() + 16);
            for c in text.chars() {
                match MARKS.iter().find(|(m, _)| *m == c) {
                    Some((_, tag)) => s.push_str(tag),
                    None => s.push(literal_out(c).unwrap_or(c)),
                }
            }
            Cow::Owned(s)
        }
    }
}

/// `text` without the marks — every export but Markdown: the fallback's are
/// dropped, a literal mark is the character it stands for.
pub fn strip(text: &str) -> Cow<'_, str> {
    if text.contains(is_mark) {
        Cow::Owned(
            text.chars()
                .filter_map(|c| match literal_out(c) {
                    Some(ch) => Some(ch),
                    None => (!is_mark(c)).then_some(c),
                })
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

/// [`strip`] on an owned string, without a copy when there is nothing to do.
pub fn strip_owned(text: String) -> String {
    match strip(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(s) => s,
    }
}

/// Whether any mark was ever written in this process: until then no node
/// holds one, and the exports skip the strip entirely.
pub(crate) fn any_marks() -> bool {
    EVER.load(std::sync::atomic::Ordering::Relaxed)
}

/// A writer passing everything on but the marks — the JSON writers' strip,
/// streaming: a mark is the UTF-8 sequence `EF B7 90`–`9A`, held back
/// across a write boundary until it is complete. The fallback's (`90`–`95`)
/// are dropped, a literal mark (`96`–`9A`) is written as its character —
/// each of the five is itself in a JSON string.
pub(crate) struct MarkFilter<W> {
    inner: W,
    pending: [u8; 2],
    pending_len: usize,
}

impl<W: std::io::Write> MarkFilter<W> {
    pub(crate) fn new(inner: W) -> Self {
        MarkFilter {
            inner,
            pending: [0; 2],
            pending_len: 0,
        }
    }
}

impl<W: std::io::Write> std::io::Write for MarkFilter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pending_len == 0 && !buf.contains(&0xEF) {
            self.inner.write_all(buf)?;
            return Ok(buf.len());
        }

        let mut i = 0;
        if self.pending_len == 1 {
            if buf[0] != 0xB7 {
                self.pending_len = 0;
                self.inner.write_all(&[0xEF])?;
            } else if buf.len() == 1 {
                self.pending = [0xEF, 0xB7];
                self.pending_len = 2;
                return Ok(1);
            } else {
                let b2 = buf[1];
                self.pending_len = 0;
                if (0x90..=0x95).contains(&b2) {
                    i = 2;
                } else if (0x96..=0x9A).contains(&b2) {
                    self.inner.write_all(&[b"*`[~]"[usize::from(b2 - 0x96)]])?;
                    i = 2;
                } else {
                    self.inner.write_all(&[0xEF, 0xB7])?;
                    i = 1;
                }
            }
        } else if self.pending_len == 2 {
            let b2 = buf[0];
            self.pending_len = 0;
            if (0x90..=0x95).contains(&b2) {
                i = 1;
            } else if (0x96..=0x9A).contains(&b2) {
                self.inner.write_all(&[b"*`[~]"[usize::from(b2 - 0x96)]])?;
                i = 1;
            } else {
                self.inner.write_all(&[0xEF, 0xB7])?;
            }
        }

        while i < buf.len() {
            let rest = &buf[i..];
            let Some(rel) = rest.iter().position(|&b| b == 0xEF) else {
                self.inner.write_all(rest)?;
                break;
            };
            if rel > 0 {
                self.inner.write_all(&rest[..rel])?;
            }
            let at = i + rel;
            let tail = &buf[at..];
            if tail.len() == 1 {
                self.pending[0] = 0xEF;
                self.pending_len = 1;
                break;
            }
            if tail[1] != 0xB7 {
                self.inner.write_all(&[0xEF])?;
                i = at + 1;
                continue;
            }
            if tail.len() == 2 {
                self.pending = [0xEF, 0xB7];
                self.pending_len = 2;
                break;
            }
            let b2 = tail[2];
            if (0x90..=0x95).contains(&b2) {
                i = at + 3;
            } else if (0x96..=0x9A).contains(&b2) {
                self.inner.write_all(&[b"*`[~]"[usize::from(b2 - 0x96)]])?;
                i = at + 3;
            } else {
                self.inner.write_all(&[0xEF, 0xB7])?;
                i = at + 2;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.pending_len > 0 {
            let n = self.pending_len;
            self.pending_len = 0;
            self.inner.write_all(&self.pending[..n])?;
        }
        self.inner.flush()
    }
}

/// [`strip`] over every string of a JSON value.
pub fn strip_value(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => {
            if s.contains(is_mark) {
                *s = strip(s).into_owned();
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(strip_value),
        serde_json::Value::Object(o) => o.values_mut().for_each(strip_value),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The literal marks: written only inside `with_literals`, for the
    /// characters a reader of node text takes for a marker, and put back by
    /// every way out — `strip`, `render`, the streaming filter.
    #[test]
    fn literal_marks_stand_for_their_characters() {
        let words = "2*3*4 `e` [g](h) ~~f~~ a~b [1]";
        assert_eq!(literal(words.into()), words, "off by default");
        let marked = with_literals(true, || literal(words.into()));
        assert!(!marked.contains(['*', '`', '[', ']']), "{marked:?}");
        // `~~` is the marker; a lone tilde is nothing and stays.
        assert_eq!(marked.matches('~').count(), 1, "{marked:?}");
        assert_eq!(marked.chars().count(), words.chars().count());
        assert_eq!(strip(&marked), words);
        assert_eq!(render(&marked, FormattingFallback::None), words);
        assert_eq!(render(&marked, FormattingFallback::Html), words);
        assert_eq!(strip_owned(marked.clone()), words);

        // Beside the fallback's own marks: those are dropped or rendered.
        let both = with_fallback(true, || underline(marked.clone(), true));
        assert_eq!(strip(&both), words);
        assert_eq!(
            render(&both, FormattingFallback::Html),
            format!("<u>{words}</u>")
        );

        // The JSON writers' filter, a byte at a time.
        let mut out = Vec::new();
        {
            use std::io::Write;
            let mut w = MarkFilter::new(&mut out);
            for b in both.as_bytes() {
                w.write_all(&[*b]).unwrap();
            }
            w.flush().unwrap();
        }
        assert_eq!(String::from_utf8(out).unwrap(), words);

        let mut v = serde_json::json!({ "t": [marked.clone()] });
        strip_value(&mut v);
        assert_eq!(v["t"][0], words);

        // An export a backend reads its own text from keeps them.
        assert_eq!(keeping_literals(|| strip(&both).into_owned()), marked);
        assert_eq!(strip(&both), words, "and only there");
    }

    #[test]
    fn with_literals_is_scoped() {
        assert!(!literals());
        with_literals(true, || {
            assert!(literals());
            with_literals(false, || assert!(!literals()));
            assert!(literals());
        });
        assert!(!literals());
    }

    #[test]
    fn marks_only_under_the_fallback() {
        assert_eq!(underline("x".into(), true), "x");
        assert_eq!(script("2".into(), Script::Sub), "2");
        with_fallback(true, || {
            let u = underline("&lt;tag&gt;".into(), true);
            let sub = script("2".into(), Script::Sub);
            let sup = script("2".into(), Script::Super);
            let text = format!("H{sub}O, mc{sup}, {u}");
            assert_eq!(
                render(&text, FormattingFallback::Html),
                "H<sub>2</sub>O, mc<sup>2</sup>, <u>&lt;tag&gt;</u>"
            );
            assert_eq!(
                render(&text, FormattingFallback::None),
                "H2O, mc2, &lt;tag&gt;"
            );
            assert_eq!(strip(&text), "H2O, mc2, &lt;tag&gt;");
            // Not underlined: unchanged even under the fallback.
            assert_eq!(underline("x".into(), false), "x");
        });
        assert!(!active());
    }

    #[test]
    fn parses_the_wire_values() {
        assert_eq!("HTML".parse(), Ok(FormattingFallback::Html));
        assert_eq!("none".parse(), Ok(FormattingFallback::None));
        assert!("tags".parse::<FormattingFallback>().is_err());
    }

    #[test]
    fn mark_filter_handles_boundaries_and_consecutive_ef() {
        use std::io::Write;
        let run = |chunks: &[&[u8]]| {
            let mut out = Vec::new();
            {
                let mut w = MarkFilter::new(&mut out);
                for c in chunks {
                    assert_eq!(w.write(c).unwrap(), c.len());
                }
                w.flush().unwrap();
            }
            out
        };

        // Fast path without 0xEF.
        assert_eq!(run(&[b"hello ", b"world"]), b"hello world");
        // Consecutive 0xEF before a dropped mark (single write and split).
        assert_eq!(run(&[&[0xEF, 0xEF, 0xB7, 0x90]]), &[0xEF]);
        assert_eq!(run(&[&[0xEF, 0xEF], &[0xB7, 0x90]]), &[0xEF]);
        // Consecutive 0xEF before a literal mark (split across the boundary).
        assert_eq!(run(&[&[0xEF, 0xEF], &[0xB7, 0x96]]), &[0xEF, b'*']);
        // 0xEF followed by non-0xB7, then a literal mark.
        assert_eq!(
            run(&[&[0xEF, 0x41], &[0xEF, 0xB7, 0x96]]),
            &[0xEF, 0x41, b'*']
        );
        // Incomplete 0xEF B7 followed immediately by a real mark.
        assert_eq!(
            run(&[&[0xEF, 0xB7], &[0xEF, 0xB7, 0x96]]),
            &[0xEF, 0xB7, b'*']
        );
        // Trailing incomplete sequences flushed as-is.
        assert_eq!(run(&[&[b'a', 0xEF]]), &[b'a', 0xEF]);
        assert_eq!(run(&[&[b'a', 0xEF, 0xB7]]), &[b'a', 0xEF, 0xB7]);
        // Every split point of a mixed input produces the same output.
        let src: &[u8] = &[
            b'x', 0xEF, 0xB7, 0x90, 0xEF, 0xEF, 0xB7, 0x97, 0xEF, 0xB7, 0x41, 0xEF, 0xB7, 0x9A,
            0xEF,
        ];
        let expected: &[u8] = &[b'x', 0xEF, b'`', 0xEF, 0xB7, 0x41, b']', 0xEF];
        assert_eq!(run(&[src]), expected);
        for split in 0..=src.len() {
            assert_eq!(
                run(&[&src[..split], &src[split..]]),
                expected,
                "split={split}"
            );
        }
        let byte_chunks: Vec<&[u8]> = src.chunks(1).collect();
        assert_eq!(run(&byte_chunks), expected);
    }
}
