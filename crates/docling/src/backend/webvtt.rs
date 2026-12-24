//! WebVTT (`.vtt`) backend — a port of docling's `WebVTTDocumentBackend` on
//! top of docling-core's `WebVTTFile` parser.
//!
//! Each cue's payload becomes one paragraph per line. Cue-text spans are parsed:
//! `<b>`/`<i>`/`<u>` apply formatting (bold inner, italic outer, underline no
//! marker), `<v …>` records the voice, while `<c …>`, `<lang …>`, `<ruby>` and
//! cue timestamps are transparent (their inner text is kept, the tag dropped)
//! and ruby text (`<rt>`) is left out (docling#5476). Cues are read in start
//! time order (docling-core#1066). A
//! line's components are each wrapped in their Markdown markers and joined with
//! single spaces — docling-core's inline-group serialization.
//!
//! The JSON export gets docling's item tree: a `title` for the header's text,
//! one `text` item per single-component line, an inline group named
//! `WebVTT cue span` holding the components of a multi-span line, and on every
//! item the cue's `TrackSource` (`start_time`/`end_time` in seconds, the cue
//! identifier and the enclosing voice) plus the inherited `formatting`.

use docling_core::tree::{Formatting, ItemTree, TreeKind, TreeTrack};
use docling_core::{DoclingDocument, Node};

use crate::backend::markdown::escape_text;
use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

pub struct WebVttBackend;

/// docling's `AnnotatedText` metadata: the enclosing voice and the formatting
/// a text run inherits from every span around it.
#[derive(Default, Clone)]
struct Meta {
    voice: Option<String>,
    formatting: Option<Formatting>,
}

/// One text run of a cue paragraph with its inherited metadata.
struct Run {
    text: String,
    meta: Meta,
}

/// A cue component: a text line or a span with its nested components, each
/// with docling-core's optional line terminator after it — a span's is the
/// line break right after its end tag (docling-core#1029).
enum Comp {
    Text {
        text: String,
        terminator: bool,
    },
    Span {
        tag: Tag,
        annotation: Option<String>,
        children: Vec<Comp>,
        terminator: bool,
    },
}

impl Comp {
    fn terminator_mut(&mut self) -> &mut bool {
        match self {
            Comp::Text { terminator, .. } | Comp::Span { terminator, .. } => terminator,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tag {
    Bold,
    Italic,
    Underline,
    Voice,
    /// `<c>` and `<lang>`: no metadata of their own (docling-core parses the
    /// class list / language but the backend ignores both).
    Transparent,
    /// `<ruby>` (docling-core#935): transparent like `<c>`. `<rt>`, the
    /// reading aid of the base before it, is left out with its text
    /// (docling#5476: kept, `東京とうきょう` glued base and furigana).
    Ruby,
    RubyText,
}

/// Nesting depth past which a span is flattened into its parent (its tag
/// ignored) — docling-core recurses per span; we cap the recursion.
const MAX_SPAN_DEPTH: usize = 100;

struct Cue {
    start: f64,
    end: f64,
    identifier: Option<String>,
    payload: Vec<Comp>,
}

impl DeclarativeBackend for WebVttBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let content = source.text()?.replace("\r\n", "\n").replace('\r', "\n");
        let mut doc = DoclingDocument::new(&source.name);
        let mut tree = ItemTree::default();

        // The header is the first line only; docling-core's parser drops the
        // rest of its block (a cue-less block) — as our cue parser does.
        let (header, body) = content.split_once('\n').unwrap_or((&content, ""));
        if let Some(rest) = header.strip_prefix("WEBVTT") {
            let title = rest.trim();
            if !title.is_empty() {
                doc.push(Node::Heading {
                    level: 1,
                    text: escape_text(title),
                });
                tree.add(None, None, text_kind("title", title, None));
            }
        }
        append_cues(&mut doc, &mut tree, body);
        // A cue's runs keep their own whitespace, as docling-core's WebVTT
        // reader gives them (schema 1.11.0, #997).
        tree.inline_whitespace = true;
        doc.tree = Some(tree);
        // The nodes every other export reads are the tree's (#1426).
        super::lower::adopt(&mut doc, docling_core::tree::TreeFlavor::Backend);
        Ok(doc)
    }
}

/// Append the cues of a WebVTT body (everything after the header line) to
/// `doc` and `tree`: one paragraph per cue line, each tree item carrying the
/// cue's `TrackSource`, all of them under one track (docling#4752's
/// `add_track()`, docling-core#940 — made when the file has a cue block,
/// even one that gives no item). Shared with the YouTube transcript (#681),
/// which puts the video's title and description ahead of the cues.
pub(crate) fn append_cues(doc: &mut DoclingDocument, tree: &mut ItemTree, body: &str) {
    let body = strip_note_blocks(skip_header(body));
    let mut cues: Vec<Cue> = blank_line_blocks(&body)
        .iter()
        .filter_map(|block| parse_cue_block(block))
        .collect();
    // docling-core#1066: cues out of start time order are stably sorted by
    // start time (the file used to be rejected); equal starts keep file order.
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    if cues.is_empty() {
        return;
    }
    let track_item = tree.add(
        None,
        None,
        TreeKind::Track {
            captions: Vec::new(),
            image: None,
            dpi: None,
            audio: None,
            video: None,
        },
    );
    let mut cue_nodes = Vec::new();
    for cue in &cues {
        let mut paras: Vec<Vec<Run>> = vec![Vec::new()];
        extract_components(&cue.payload, &mut Vec::new(), &mut paras);
        for para in &paras {
            // Deliberate divergence (docling-core#1031 keeps the cue text as
            // written, so docling adds a `" "` item for the whitespace-only
            // line every YouTube cue starts with): a line of whitespace alone
            // carries no text and gets no item.
            if para.iter().all(|run| run.text.trim().is_empty()) {
                continue;
            }
            // The runs carry their own whitespace (the tree's are schema
            // 1.11.0's); concatenated as docling-core 2.106 does (#997).
            let text = para.iter().map(serialize_run).collect::<String>();
            let text = text.trim().to_string();
            if !text.is_empty() {
                cue_nodes.push(Node::Paragraph { text });
            }
            let track = |run: &Run| TreeTrack {
                start_time: cue.start,
                end_time: cue.end,
                identifier: cue.identifier.clone(),
                voice: run.meta.voice.clone().filter(|v| !v.is_empty()),
            };
            if let [run] = para.as_slice() {
                let id = tree.add(
                    Some(track_item),
                    None,
                    text_kind("text", &run.text, run.meta.formatting),
                );
                tree.items[id].source = Some(track(run));
            } else {
                let group = tree.add(
                    Some(track_item),
                    None,
                    TreeKind::Group {
                        label: "inline".into(),
                        name: "WebVTT cue span".into(),
                    },
                );
                for run in para {
                    let id = tree.add(
                        Some(group),
                        None,
                        text_kind("text", &run.text, run.meta.formatting),
                    );
                    tree.items[id].source = Some(track(run));
                }
            }
        }
    }
    doc.push(Node::TrackItem {
        caption: None,
        cover: None,
        audio: None,
        video: None,
        children: cue_nodes,
    });
}

fn text_kind(label: &str, text: &str, formatting: Option<Formatting>) -> TreeKind {
    TreeKind::Text {
        label: label.into(),
        text: text.into(),
        orig: None,
        formatting,
        hyperlink: None,
        level: None,
        list: None,
    }
}

/// docling-core#1031 (`WebVTTFile._pattern_header`): the lines after
/// `WEBVTT` — yt-dlp's `Kind: captions` / `Language: en` — are a header that
/// ends at the first empty line or where a cue timings line starts.
fn skip_header(body: &str) -> &str {
    let mut rest = body;
    while let Some(line) = rest.split('\n').next() {
        if line.is_empty() || line.contains("-->") {
            break;
        }
        rest = rest.get(line.len() + 1..).unwrap_or("");
    }
    rest.trim_start_matches('\n')
}

/// docling-core's `WebVTTFile._pattern` (docling-core#1031): a `NOTE`,
/// `STYLE` or `REGION` block — at the start of the body or after an empty
/// line — is removed up to the next empty line, or up to a line holding cue
/// timings (the cue that follows without a blank line is kept).
fn strip_note_blocks(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut pos = 0;
    let mut block_start = true;
    while pos < body.len() {
        let rest = &body[pos..];
        let keyword = ["STYLE", "NOTE", "REGION"].iter().find(|k| {
            rest.starts_with(*k)
                && !rest[k.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
        });
        if block_start && keyword.is_some() {
            // The block's end: the first `\n\n` (consumed) or `\n` before a
            // timings line (kept), whichever comes first; else the end.
            let mut end = body.len();
            for (i, _) in rest.match_indices('\n') {
                let next = &rest[i + 1..];
                if next.starts_with('\n') {
                    end = pos + i + 2;
                    break;
                }
                if next.split('\n').next().is_some_and(|l| l.contains("-->")) {
                    end = pos + i + 1;
                    break;
                }
            }
            // `(?<=\n\n)` looks at the original text: a block ended by an
            // empty line is followed by another block start.
            block_start = body[..end].ends_with("\n\n");
            pos = end;
            continue;
        }
        let line_end = rest.find('\n').map_or(body.len(), |i| pos + i + 1);
        out.push_str(&body[pos..line_end]);
        block_start = body[..line_end].ends_with("\n\n");
        pos = line_end;
    }
    out
}

/// docling-core's `WebVTTFile._split_blocks` (docling-core#975): blocks are
/// split at empty lines. A line holding only whitespace is cue text — the
/// `" "` line every cue of a YouTube caption file starts with — unless the
/// next cue starts right after it (its timings on the next line, or on the
/// one after an identifier), when it still separates the two. Splitting at
/// every whitespace-only line lost a YouTube file's first cue.
fn blank_line_blocks(body: &str) -> Vec<String> {
    let lines: Vec<&str> = body.trim_matches('\n').split('\n').collect();
    let mut blocks: Vec<Vec<&str>> = vec![Vec::new()];
    for (index, line) in lines.iter().enumerate() {
        let separates = line.is_empty()
            || (line.trim().is_empty()
                && lines[index + 1..]
                    .iter()
                    .take(2)
                    .any(|following| following.contains("-->")));
        if separates {
            blocks.push(Vec::new());
        } else {
            blocks.last_mut().expect("a block").push(line);
        }
    }
    blocks
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|b| b.join("\n"))
        .collect()
}

/// docling-core's `WebVTTCueBlock.parse`: an optional identifier line, the
/// timings line (cue settings ignored), then the cue text. A block whose
/// timings are missing or malformed is dropped, as upstream drops it.
fn parse_cue_block(block: &str) -> Option<Cue> {
    // Whitespace-only lines before the identifier or timings are skipped.
    let lines: Vec<&str> = block
        .trim_end_matches('\n')
        .split('\n')
        .skip_while(|l| l.trim().is_empty())
        .collect();
    let first = *lines.first()?;
    let (identifier, timing_line, cue_lines) = if !first.contains("-->") && lines.len() > 1 {
        (Some(first.to_string()), lines[1], &lines[2..])
    } else {
        (None, first, &lines[1..])
    };
    let mut parts = timing_line.split("-->");
    let start = parts.next()?.trim();
    let end = parts.next()?.trim();
    if parts.next().is_some() {
        return None;
    }
    let end = end.split([' ', '\t']).next().unwrap_or("");
    let (start, end) = (parse_timestamp(start)?, parse_timestamp(end)?);
    if end <= start {
        return None;
    }
    // A voice span that omits its end tag (it spans the whole cue) is closed
    // with every other span left open at the end of the cue. The cue text is
    // kept as written (docling-core#1031): a run keeps its leading spaces.
    let cue_text = cue_lines.join("\n");
    Some(Cue {
        start,
        end,
        identifier,
        payload: parse_components(&cue_text),
    })
}

/// `(?:(\d{2,}):)?([0-5]\d):([0-5]\d)\.(\d{3})` → seconds, computed exactly
/// as docling-core does so the JSON float is identical.
fn parse_timestamp(raw: &str) -> Option<f64> {
    let (rest, millis) = raw.split_once('.')?;
    if millis.len() != 3 || !millis.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let fields: Vec<&str> = rest.split(':').collect();
    let (hours, minutes, seconds) = match fields.as_slice() {
        [m, s] => ("", *m, *s),
        [h, m, s] if h.len() >= 2 => (*h, *m, *s),
        _ => return None,
    };
    let two_digits = |f: &str| {
        (f.len() == 2 && f.bytes().all(|b| b.is_ascii_digit()) && f.as_bytes()[0] <= b'5')
            .then(|| f.parse::<u64>().ok())
            .flatten()
    };
    let hours = if hours.is_empty() {
        0
    } else if hours.bytes().all(|b| b.is_ascii_digit()) {
        hours.parse::<u64>().ok()?
    } else {
        return None;
    };
    let (minutes, seconds) = (two_digits(minutes)?, two_digits(seconds)?);
    let millis: u64 = millis.parse().ok()?;
    Some((hours * 3600 + minutes * 60 + seconds) as f64 + millis as f64 / 1000.0)
}

/// Is `tag` (the text between `<` and `>`) a cue timestamp tag — stripped
/// from the text without splitting the run around it (docling-core#744:
/// `the<…> quick<…> brown` is one span).
fn is_timestamp_tag(tag: &str) -> bool {
    parse_timestamp(tag).is_some()
}

/// Tokenize the cue text into nested components, docling-core's
/// `_pattern_tag` walk: `<i|b|c|u|v|lang[.class…][ annotation]>` open and
/// `</…>` close; text between tags splits into one component per line, each
/// but the last carrying a line terminator. A span still open at the end of
/// the cue is closed there and keeps its text (docling-core#875, 2.102: `He
/// said <i>stop` is `He said <i>stop</i>`), and an end tag that does not close
/// the innermost open span is ignored (docling-core#1079, WebVTT 1, 6.4:
/// `<b><i>both</b></i>` is bold and italic `both` — the cue used to be
/// rejected).
fn parse_components(cue_text: &str) -> Vec<Comp> {
    // Open spans: the tag, whether it is kept (`false` past
    // `MAX_SPAN_DEPTH`), its annotation and the components parsed so far.
    let mut stack: Vec<OpenSpan> = Vec::new();
    let mut root: Vec<Comp> = Vec::new();
    let mut buf = String::new();
    let mut rest = cue_text;

    // A text run, its character references resolved (docling-core#926);
    // `false` when one resolves to a line terminator, which rejects the cue.
    // A line break at its start ends the component before it — a span just
    // closed included (docling-core#1029: `<i>a</i>\nb` is two paragraphs).
    // Right after a start tag it belongs to the span and ends nothing.
    let flush = |buf: &mut String, target: &mut Vec<Comp>| -> bool {
        if buf.is_empty() {
            return true;
        }
        let text = std::mem::take(buf);
        if text.starts_with('\n') {
            if let Some(last) = target.last_mut() {
                *last.terminator_mut() = true;
            }
        }
        let pieces: Vec<&str> = text.split('\n').collect();
        let n = pieces.len();
        for (i, line) in pieces.iter().enumerate() {
            if !line.is_empty() {
                let Some(text) = html_unescape(line) else {
                    return false;
                };
                target.push(Comp::Text {
                    text,
                    terminator: i + 1 < n,
                });
            }
        }
        true
    };

    while let Some(lt) = rest.find('<') {
        let Some(gt_rel) = rest[lt..].find('>') else {
            break;
        };
        let tag = &rest[lt + 1..lt + gt_rel];
        let after = &rest[lt + gt_rel + 1..];
        if is_timestamp_tag(tag) {
            buf.push_str(&rest[..lt]);
            rest = after;
            continue;
        }
        let Some((closing, kind, annotation)) = parse_tag(tag) else {
            // Not a cue span tag docling-core knows: kept as text upstream
            // (where the block then fails validation); we drop the tag and
            // keep the text.
            buf.push_str(&rest[..lt]);
            rest = after;
            continue;
        };
        buf.push_str(&rest[..lt]);
        if !flush(&mut buf, stack.last_mut().map_or(&mut root, |s| &mut s.3)) {
            return Vec::new();
        }
        rest = after;
        // WebVTT 1, 6.4 (docling-core#935): an `<rt>` applies only directly
        // inside a `<ruby>` — elsewhere its start tag, and its end tag when
        // no `<rt>` is open, are ignored; `</ruby>` closes an open `<rt>`
        // (its end tag may be omitted, 4.2.2).
        let top = stack.last().map(|s| s.0);
        if closing {
            if kind == Tag::Ruby && top == Some(Tag::RubyText) {
                let open = stack.pop().expect("an open rt");
                close_span(open, stack.last_mut().map_or(&mut root, |s| &mut s.3));
            }
            // A stray end tag (nothing open) or one that does not match the
            // innermost open span is ignored.
            if stack.last().map(|s| s.0) == Some(kind) {
                let open = stack.pop().expect("an open span");
                close_span(open, stack.last_mut().map_or(&mut root, |s| &mut s.3));
            }
        } else {
            if kind == Tag::RubyText && top != Some(Tag::Ruby) {
                continue;
            }
            let annotation = match annotation.map(|a| html_unescape(&a)) {
                Some(Some(a)) => Some(a),
                Some(None) => return Vec::new(),
                None => None,
            };
            stack.push((kind, stack.len() < MAX_SPAN_DEPTH, annotation, Vec::new()));
        }
    }
    buf.push_str(rest);
    if !flush(&mut buf, stack.last_mut().map_or(&mut root, |s| &mut s.3)) {
        return Vec::new();
    }
    while let Some(open) = stack.pop() {
        close_span(open, stack.last_mut().map_or(&mut root, |s| &mut s.3));
    }
    root
}

/// Python's `html.unescape` (docling-core#926 reads cue text and
/// annotations through it): every HTML5 character reference resolves —
/// named (`&eacute;`, legacy names without `;` too, `&copy` — the longest
/// name that matches), decimal and hex (`&#39;`, `&#xE9;`, the C1 range
/// read as windows-1252, a surrogate or out-of-range number as U+FFFD, a
/// noncharacter dropped); one that does not resolve stays as written
/// (`R&foo;d &`). `None` when a reference resolves to a line terminator
/// (`&#10;`, `&#13;`): the value would be written back across two lines, so
/// upstream rejects the cue.
fn html_unescape(text: &str) -> Option<String> {
    if !text.contains('&') {
        return Some(text.to_string());
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp + 1..];
        let (decoded, used) = char_reference(tail);
        if decoded.contains(['\n', '\r']) {
            return None;
        }
        out.push_str(&decoded);
        rest = &tail[used..];
    }
    out.push_str(rest);
    Some(out)
}

/// One reference after its `&`: the replacement and the bytes it consumed
/// (`&` kept and nothing consumed when none matches).
pub(crate) fn char_reference(tail: &str) -> (String, usize) {
    if let Some(num) = tail.strip_prefix('#') {
        let (hex, digits) = match num.strip_prefix(['x', 'X']) {
            Some(h) => (true, h),
            None => (false, num),
        };
        let len = digits
            .bytes()
            .take_while(|b| {
                if hex {
                    b.is_ascii_hexdigit()
                } else {
                    b.is_ascii_digit()
                }
            })
            .count();
        if len == 0 {
            return ("&".into(), 0);
        }
        let consumed = 1 + usize::from(hex) + len + usize::from(digits[len..].starts_with(';'));
        let n = u32::from_str_radix(&digits[..len], if hex { 16 } else { 10 }).unwrap_or(u32::MAX);
        return (numeric_reference(n), consumed);
    }
    // `[^\t\n\f <&#;]{1,32};?`
    let len = tail
        .char_indices()
        .take_while(|(i, c)| {
            *i < 128 && !matches!(c, '\t' | '\n' | '\x0c' | ' ' | '<' | '&' | '#' | ';')
        })
        .take(32)
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    if len == 0 {
        return ("&".into(), 0);
    }
    let with_semi = len + usize::from(tail[len..].starts_with(';'));
    // The table also lists every prefix of a name, as `(0, 0)` (the
    // tokenizer's lookahead): those are not references.
    let entity = |name: &str| {
        web_atoms::NAMED_ENTITIES
            .get(name)
            .filter(|&&(a, _)| a != 0)
            .map(|&(a, b)| {
                [a, b]
                    .into_iter()
                    .filter(|&c| c != 0)
                    .filter_map(char::from_u32)
                    .collect::<String>()
            })
    };
    if let Some(v) = entity(&tail[..with_semi]) {
        return (v, with_semi);
    }
    // The longest prefix that is a (legacy, semicolon-less) name.
    let ends: Vec<usize> = tail[..with_semi]
        .char_indices()
        .map(|(i, _)| i)
        .skip(2)
        .collect();
    for &end in ends.iter().rev() {
        if let Some(v) = entity(&tail[..end]) {
            return (v, end);
        }
    }
    ("&".into(), 0)
}

/// `html._replace_charref` for a number: NUL → U+FFFD, CR kept, the C1
/// range as windows-1252, surrogates and numbers past U+10FFFF → U+FFFD,
/// the other invalid code points dropped.
fn numeric_reference(n: u32) -> String {
    match n {
        0 => "\u{fffd}".into(),
        0x0d => "\r".into(),
        0x80..=0x9f => web_atoms::C1_REPLACEMENTS[(n - 0x80) as usize]
            .unwrap_or_else(|| char::from_u32(n).expect("a C1 control"))
            .to_string(),
        0xd800..=0xdfff | 0x110000.. => "\u{fffd}".into(),
        0x1..=0x8 | 0xb | 0xe..=0x1f | 0x7f | 0xfdd0..=0xfdef => String::new(),
        n if n & 0xfffe == 0xfffe => String::new(),
        n => char::from_u32(n).map(String::from).unwrap_or_default(),
    }
}

/// An open span: its tag, whether it is kept (`false` past
/// `MAX_SPAN_DEPTH`), its annotation and its components so far.
type OpenSpan = (Tag, bool, Option<String>, Vec<Comp>);

/// Append a closed span to its parent's components; one past
/// `MAX_SPAN_DEPTH` hands its children up instead.
fn close_span(open: OpenSpan, target: &mut Vec<Comp>) {
    match open {
        (tag, true, annotation, children) => target.push(Comp::Span {
            tag,
            annotation,
            children,
            terminator: false,
        }),
        (_, false, _, children) => target.extend(children),
    }
}

/// `(/?)(i|b|c|u|v|lang)((?:\.[^\t\n\r &<>.]+)*)(?:[ \t]([^\n\r&>]*))?` on the
/// text between `<` and `>`; `None` when the tag is not one docling-core
/// recognizes.
fn parse_tag(tag: &str) -> Option<(bool, Tag, Option<String>)> {
    let (closing, body) = match tag.strip_prefix('/') {
        Some(b) => (true, b),
        None => (false, tag),
    };
    let name_len = body
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(body.len());
    let (name, mut after) = body.split_at(name_len);
    let kind = match name {
        "i" => Tag::Italic,
        "b" => Tag::Bold,
        "u" => Tag::Underline,
        "v" => Tag::Voice,
        "c" | "lang" => Tag::Transparent,
        "ruby" => Tag::Ruby,
        "rt" => Tag::RubyText,
        _ => return None,
    };
    // Class list: `.name` segments without whitespace, `&`, `<`, `>` or `.`.
    while let Some(cls) = after.strip_prefix('.') {
        let len = cls
            .find(['\t', '\n', '\r', ' ', '&', '<', '>', '.'])
            .unwrap_or(cls.len());
        if len == 0 {
            return None;
        }
        after = &cls[len..];
    }
    // The annotation may hold `&`: its character references resolve
    // (docling-core#926), which [`parse_components`] checks.
    let annotation = match after.chars().next() {
        None => None,
        Some(' ' | '\t') => {
            let a = &after[1..];
            if a.contains(['\n', '\r']) {
                return None;
            }
            let a = a.trim();
            (!a.is_empty()).then(|| a.to_string())
        }
        Some(_) => return None,
    };
    Some((closing, kind, annotation))
}

/// docling's `_extract_components`: walk the components in reading order,
/// each text run taking the metadata of the spans around it; a component's
/// line terminator starts a new paragraph, so text after a multi-line span
/// joins the span's last paragraph (docling#4105).
fn extract_components(comps: &[Comp], parents: &mut Vec<Meta>, paras: &mut Vec<Vec<Run>>) {
    for comp in comps {
        let mut meta = parents.last().cloned().unwrap_or_default();
        match comp {
            Comp::Text { text, terminator } => {
                paras.last_mut().expect("paragraph").push(Run {
                    text: text.clone(),
                    meta,
                });
                if *terminator {
                    paras.push(Vec::new());
                }
            }
            Comp::Span {
                tag,
                annotation,
                children,
                terminator,
            } => {
                match tag {
                    Tag::Bold => {
                        meta.formatting.get_or_insert_with(Formatting::default).bold = true
                    }
                    Tag::Italic => {
                        meta.formatting
                            .get_or_insert_with(Formatting::default)
                            .italic = true
                    }
                    Tag::Underline => {
                        meta.formatting
                            .get_or_insert_with(Formatting::default)
                            .underline = true
                    }
                    Tag::Voice => meta.voice = annotation.clone(),
                    Tag::Transparent | Tag::Ruby | Tag::RubyText => {}
                }
                // Ruby text is left out, its terminator kept (docling#5476).
                if *tag != Tag::RubyText {
                    parents.push(meta);
                    extract_components(children, parents, paras);
                    parents.pop();
                }
                if *terminator {
                    paras.push(Vec::new());
                }
            }
        }
    }
}

/// Wrap a run's (escaped) text in its Markdown markers — bold inner, italic
/// outer, so bold+italic collapses to `***…***`. Underline carries none.
fn serialize_run(run: &Run) -> String {
    // Edge whitespace goes outside the markers; a whitespace-only run is
    // returned as it is (docling-core's `hoist_decoration_whitespace`).
    docling_core::inline::hoist(&run.text, |core| serialize_core(run, core))
}

fn serialize_core(run: &Run, text: &str) -> String {
    let mut s = escape_text(text);
    let fmt = run.meta.formatting.unwrap_or_default();
    if fmt.bold {
        s = format!("**{s}**");
    }
    if fmt.italic {
        s = format!("*{s}*");
    }
    // The Markdown formatting fallback (#1205): a `<u>` cue span as `<u>`.
    docling_core::fallback::underline(s, fmt.underline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    fn convert(vtt: &str) -> DoclingDocument {
        let src = SourceDocument::from_bytes("t", InputFormat::Vtt, vtt.as_bytes().to_vec());
        WebVttBackend.convert(&src).unwrap()
    }

    fn md(vtt: &str) -> String {
        convert(vtt).export_to_markdown()
    }

    /// The JSON texts of a cue file.
    fn texts(vtt: &str) -> Vec<String> {
        let v = convert(vtt).export_to_json_value();
        v["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["text"].as_str().unwrap().to_string())
            .collect()
    }

    /// docling-core#926 (`test_webvtt_cue_html_character_references`):
    /// every HTML character reference in cue text and annotations resolves;
    /// an unknown one stays literal, one that is a line terminator drops the
    /// cue.
    #[test]
    fn character_references_resolve() {
        let vtt = "WEBVTT\n\n00:01.000 --> 00:03.000\nIt&#39;s raining.\n\n\
                   00:03.000 --> 00:05.000\nCaf&eacute; or caf&#xE9;?\n\n\
                   00:05.000 --> 00:07.000\n<v Ren&eacute;>Tom &amp; Jerry</v>\n\n\
                   00:07.000 --> 00:09.000\nR&foo;d &\n\n\
                   00:09.000 --> 00:10.000\nbroken a&#10;b\n";
        assert_eq!(
            texts(vtt),
            ["It's raining.", "Café or café?", "Tom & Jerry", "R&foo;d &"]
        );
        let v = convert(vtt).export_to_json_value();
        assert_eq!(v["texts"][2]["source"][0]["voice"], "René");
        assert_eq!(
            html_unescape("Ask &copy and &amp; me &notit; &#128512; &#x80; &#0;").as_deref(),
            Some("Ask © and & me ¬it; 😀 € \u{fffd}")
        );
        assert_eq!(html_unescape("a&#13;b"), None);
        // `test_webvtt_export_keeps_text_literal`: written back escaped once.
        let out = convert(vtt).export_to_vtt();
        assert!(out.contains("\nIt's raining.\n"), "{out}");
        assert!(out.ends_with("\nR&amp;foo;d &amp;"), "{out}");
        assert!(out.contains("<v René>Tom &amp; Jerry"), "{out}");
    }

    /// docling-core#975 (`test_webvtt_parse_whitespace_only_line`): a
    /// whitespace-only line is cue text unless the next cue follows it.
    #[test]
    fn whitespace_only_line_is_cue_text() {
        let youtube = "WEBVTT\n\n00:00:00.160 --> 00:00:02.869 align:start position:0%\n \n\
                       hello<00:00:00.640><c> everyone</c>\n\n\
                       00:00:02.879 --> 00:00:05.110 align:start position:0%\nhello everyone\nwelcome back\n";
        assert_eq!(
            texts(youtube),
            ["hello", " everyone", "hello everyone", "welcome back"]
        );
        let separated =
            "WEBVTT\n\n1\n00:01.000 --> 00:02.000\none\n \n2\n00:02.000 --> 00:03.000\n\
                         two\n \n00:03.000 --> 00:04.000\nthree\n";
        assert_eq!(texts(separated), ["one", "two", "three"]);
        let v = convert(separated).export_to_json_value();
        assert_eq!(v["texts"][0]["source"][0]["identifier"], "1");
        assert!(v["texts"][2]["source"][0]
            .get("identifier")
            .is_none_or(|i| i.is_null()));
    }

    /// docling-core#935 (the `rt` nesting rules) and docling#5476: the
    /// ruby base is kept, the ruby text (`<rt>`) left out.
    #[test]
    fn ruby_text_is_left_out() {
        let runs = |cue: &str| texts(&format!("WEBVTT\n\n00:01.000 --> 00:02.000\n{cue}\n"));
        assert_eq!(
            md("WEBVTT\n\n00:01.000 --> 00:02.000\n<ruby>東京<rt>とうきょう</rt></ruby>\n").trim(),
            "東京"
        );
        assert_eq!(
            runs("<ruby>漢字<rt>かんじ</rt></ruby> is kanji"),
            ["漢字", " is kanji"]
        );
        assert_eq!(
            runs("<ruby>漢字<rt>かんじ</ruby> is kanji"),
            ["漢字", " is kanji"]
        );
        assert_eq!(runs("<ruby>日<rt>に</rt>本<rt>ほん</ruby>"), ["日", "本"]);
        // The `<rt>` start tag inside an open `<rt>` is ignored: its text
        // stays in the first annotation, left out with it.
        assert_eq!(runs("<ruby>日<rt>に<rt>ほん</rt></ruby>"), ["日"]);
        // Outside a `<ruby>` an `<rt>` is no span: its text is kept.
        assert_eq!(
            runs("<rt>x</rt> and <i><rt>y</rt></i>"),
            ["x", " and ", "y"]
        );
        // `</ruby>` over an open inner span is ignored; the spans close at
        // the end of the cue.
        assert_eq!(runs("<ruby>a<rt>b<i>c</ruby>"), ["a"]);
    }

    /// docling-core#1066: out-of-order cues are stably sorted by start time
    /// (the file used to be rejected).
    #[test]
    fn cues_are_sorted_by_start_time() {
        let vtt = "WEBVTT\n\n00:05.000 --> 00:06.000\nthird\n\n\
                   00:01.000 --> 00:02.000\nfirst\n\n\
                   00:01.000 --> 00:03.000\nsecond\n";
        assert_eq!(texts(vtt), ["first", "second", "third"]);
    }

    /// docling-core#1029: a line break after a span end tag ends the
    /// paragraph — two voices on two lines are two items.
    #[test]
    fn line_break_after_end_tag_ends_the_paragraph() {
        let cue = |text: &str| texts(&format!("WEBVTT\n\n00:01.000 --> 00:02.000\n{text}\n"));
        assert_eq!(cue("<i>a</i>\nb"), ["a", "b"]);
        assert_eq!(cue("<v Ann>Hello</v>\n<v Bob>Hi</v>"), ["Hello", "Hi"]);
        let v = convert("WEBVTT\n\n00:01.000 --> 00:02.000\n<v Ann>Hello</v>\n<v Bob>Hi</v>\n")
            .export_to_json_value();
        assert_eq!(v["texts"][0]["source"][0]["voice"], "Ann");
        assert_eq!(v["texts"][1]["source"][0]["voice"], "Bob");
        // A stray end tag keeps the line break after it.
        assert_eq!(cue("a</i>\nb"), ["a", "b"]);
        // A line break right after a start tag belongs to the span.
        assert_eq!(cue("Hi <i>\nfoo</i>"), ["Hi ", "foo"]);
    }

    /// docling-core's `webvtt_example_06.vtt` (`test_webvtt_file_line_break_
    /// after_start_tag`): line breaks right after start tags.
    #[test]
    fn example_06_line_breaks_after_start_tags() {
        let vtt = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/data/webvtt/sources/webvtt_example_06.vtt"),
        )
        .unwrap();
        assert_eq!(
            md(&vtt).trim(),
            "# Line breaks after start tags\n\n\
             *Previously on the show* we met the team.\n\n\
             Hello there\n\n\
             Text before **bold and underlined** **text**\n\n\
             No line break after this start tag"
        );
    }

    /// docling-core's `webvtt_example_07.vtt` (docling-core#1031): yt-dlp's
    /// `Kind` / `Language` header lines are skipped, not read as a cue
    /// identifier; a cue keeps its leading spaces.
    #[test]
    fn example_07_youtube_header_is_skipped() {
        let vtt = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/data/webvtt/sources/webvtt_example_07.vtt"),
        )
        .unwrap();
        assert_eq!(
            texts(&vtt),
            [
                "Welcome back to the channel. Today we are looking",
                "at a simple example.",
                "If you extract subtitles using yt-dlp,",
                "this is the structure you get.",
                "Each block has a timestamp and a line of text.",
                "   This cue starts with blank spaces.",
            ]
        );
        let v = convert(&vtt).export_to_json_value();
        assert!(v["texts"][0]["source"][0]
            .get("identifier")
            .is_none_or(|i| i.is_null()));
        // A header that runs straight into the first cue.
        assert_eq!(
            texts("WEBVTT\nKind: captions\n00:00.000 --> 00:01.000\nhi\n"),
            ["hi"]
        );
    }

    /// docling-core#1031: a NOTE / STYLE / REGION block also ends at a
    /// timings line.
    #[test]
    fn note_block_ends_at_a_timings_line() {
        let vtt = "WEBVTT\n\nNOTE a comment\n00:01.000 --> 00:02.000\nkept\n\n\
                   STYLE\n::cue { color: red }\n\nNOTE\nmore\n\n00:02.000 --> 00:03.000\nalso\n";
        assert_eq!(texts(vtt), ["kept", "also"]);
        // A NOTE keyword that is a cue identifier's prefix is no NOTE block.
        assert_eq!(
            texts("WEBVTT\n\nNOTES\n00:01.000 --> 00:02.000\nx\n"),
            ["x"]
        );
    }

    #[test]
    fn strips_voice_and_skips_notes() {
        let out = md("WEBVTT\n\nNOTE hi\n\n00:01.000 --> 00:02.000\n<v Roger>Hello world\n");
        assert_eq!(out.trim(), "Hello world");
    }

    /// docling#4105: a line terminator inside a voice span starts a new
    /// paragraph, and the text after the span's end joins *that* paragraph —
    /// upstream's items are `["Hello", "there", " and afterwards"]`.
    #[test]
    fn text_after_multiline_span_stays_in_reading_order() {
        let out =
            md("WEBVTT\n\n00:00:01.000 --> 00:00:05.000\n<v Bob>Hello\nthere</v> and afterwards\n");
        assert_eq!(out.trim(), "Hello\n\nthere and afterwards");
    }

    /// docling-core#744: karaoke cue timestamps (`<00:00:00.389>`) are stripped
    /// without splitting the span — one run, `the quick brown`.
    #[test]
    fn cue_timestamp_tags_are_stripped_from_the_run() {
        let out = md("WEBVTT\n\n00:00:00.030 --> 00:00:02.669\nthe<00:00:00.389> quick<00:00:00.750> brown\n");
        assert_eq!(out.trim(), "the quick brown");
    }

    /// docling-core#749 / docling#4157: bare CR and CRLF line terminators are
    /// valid WebVTT — signature, cue separation and payload all parse.
    #[test]
    fn cr_and_crlf_terminators_parse() {
        assert_eq!(
            md("WEBVTT\r\r00:00:00.000 --> 00:00:01.000\rHello world\r").trim(),
            "Hello world"
        );
        assert_eq!(
            md("WEBVTT\r\n\r\n00:00:00.000 --> 00:00:01.000\r\nHello\r\nworld\r\n").trim(),
            "Hello\n\nworld"
        );
    }

    #[test]
    fn nested_spans_serialize_with_the_faithful_join() {
        // bold inside italic → ***x***; lang is transparent; components joined
        // with single spaces (so the un-stripped span spacing is preserved).
        let out = md("WEBVTT\n\n00:01.000 --> 00:02.000\n\
             a <i>b <lang es>c</lang></i> d\n");
        assert_eq!(out.trim(), "a *b* *c* d");
    }

    /// The JSON tree: a `title`, then one track (docling#4752) holding a
    /// `text` per single-run line with the cue's `TrackSource` (seconds,
    /// identifier, voice) and inherited formatting, and an inline `WebVTT
    /// cue span` group for a multi-run line.
    #[test]
    fn tree_carries_track_source_and_formatting() {
        let doc = convert(
            "WEBVTT Kitchen talk\n\nid-1\n01:02:03.500 --> 01:02:04.750 line:0\n\
             <v Chef>Hello <b>there</b></v>\nBye\n",
        );
        let json = doc.export_to_json();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let texts = v["texts"].as_array().unwrap();
        assert_eq!(texts[0]["label"], "title");
        assert_eq!(texts[0]["text"], "Kitchen talk");
        assert!(texts[0].get("source").is_none());
        assert_eq!(v["groups"][0]["name"], "WebVTT cue span");
        assert_eq!(v["groups"][0]["label"], "inline");
        assert_eq!(texts[1]["parent"]["$ref"], "#/groups/0");
        assert_eq!(texts[1]["text"], "Hello ");
        assert_eq!(
            texts[1]["source"],
            serde_json::json!([{
                "kind": "track",
                "start_time": 3723.5,
                "end_time": 3724.75,
                "identifier": "id-1",
                "voice": "Chef",
            }])
        );
        assert!(texts[1].get("formatting").is_none());
        assert_eq!(texts[2]["text"], "there");
        assert_eq!(texts[2]["formatting"]["bold"], true);
        assert_eq!(texts[2]["source"][0]["voice"], "Chef");
        // The line after the voice span carries no voice — and, the line
        // break after `</v>` ending the paragraph (docling-core#1029), is an
        // item of its own.
        assert_eq!(texts[3]["text"], "Bye");
        assert_eq!(texts[3]["parent"]["$ref"], "#/tracks/0");
        assert!(texts[3]["source"][0].get("voice").is_none());
        // The title, then the track; the cues are the track's children.
        assert_eq!(
            v["body"]["children"],
            serde_json::json!([{ "$ref": "#/texts/0" }, { "$ref": "#/tracks/0" }])
        );
        assert_eq!(v["groups"][0]["parent"]["$ref"], "#/tracks/0");
        assert_eq!(
            v["tracks"][0]["children"],
            serde_json::json!([{ "$ref": "#/groups/0" }, { "$ref": "#/texts/3" }])
        );
    }

    /// docling-core#875 (2.102): a span still open at the end of the cue is
    /// closed there, keeping its text; a stray end tag is ignored, and so is
    /// a misnested one (docling-core#1079).
    #[test]
    fn unclosed_spans_close_at_the_end_of_the_cue() {
        let cue = |text: &str| md(&format!("WEBVTT\n\n00:01.000 --> 00:02.000\n{text}\n"));
        assert_eq!(cue("<i>I'm thinking about").trim(), "*I'm thinking about*");
        assert_eq!(cue("what she said</i>").trim(), "what she said");
        assert_eq!(cue("He said <i>stop").trim(), "He said *stop*");
        assert_eq!(cue("<v Bob>Hi <b>there").trim(), "Hi **there**");
        assert_eq!(cue("<i>a <b>b</i></b>").trim(), "*a* ***b***");
        assert_eq!(cue("<b><i>both</b></i>").trim(), "***both***");
        let v: serde_json::Value = serde_json::from_str(
            &convert("WEBVTT\n\n00:01.000 --> 00:02.000\n<v Bob>Hi <b>there\n").export_to_json(),
        )
        .unwrap();
        let texts = v["texts"].as_array().unwrap();
        assert_eq!(texts[1]["text"], "there");
        assert_eq!(texts[1]["formatting"]["bold"], true);
        assert_eq!(texts[1]["source"][0]["voice"], "Bob");
    }

    /// A block without valid timings is dropped like upstream; cue settings
    /// after the end time and an omitted `</v>` are accepted.
    #[test]
    fn malformed_timings_drop_the_block() {
        assert_eq!(md("WEBVTT\n\n00:01.000 -> 00:02.000\nlost\n").trim(), "");
        assert_eq!(md("WEBVTT\n\n00:02.000 --> 00:01.000\nlost\n").trim(), "");
        assert_eq!(
            md("WEBVTT\n\n00:01.000 --> 00:02.000 align:start\n<v Ann>kept\n").trim(),
            "kept"
        );
    }
}
