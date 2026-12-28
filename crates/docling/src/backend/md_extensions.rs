//! What GitHub's and Pandoc's Markdown add to CommonMark beyond tables and
//! strikethrough, read off pulldown's events before the item tree
//! (`md_tree.rs`) and the strict flat walk (`markdown.rs`) see them, so both
//! have one reading: a heading's `{#id}` (#1525) and footnotes (#1523).

use std::collections::HashSet;
use std::ops::Range;

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd};

/// An event with its place in the source.
type Spanned<'a> = (Event<'a>, Range<usize>);

/// The events of a Markdown text, the extensions read.
pub(super) fn events(text: &str, options: Options) -> Vec<Spanned<'_>> {
    let options = options | Options::ENABLE_FOOTNOTES;
    let mut events: Vec<Spanned> = Parser::new_ext(text, options).into_offset_iter().collect();
    heading_ids(&mut events, text);
    events
}

/// GitHub's footnotes (docling#5950) as docling#5951 has them: a reference
/// stays in its sentence as written, `[^1]`, and the note's text opens with
/// `[^1]: `. Without them the definition of a one-word note is a link's, its
/// text lost and the reference a link to it. A reference without a
/// definition is text to pulldown already.
///
/// The marker of a definition becomes the first text of its first paragraph,
/// between the definition's own events, which stay.
pub(super) fn footnote_markers<'a>(raw: Vec<Spanned<'a>>, source: &'a str) -> Vec<Spanned<'a>> {
    let noted = |e: &Event| {
        matches!(
            e,
            Event::FootnoteReference(_) | Event::Start(Tag::FootnoteDefinition(_))
        )
    };
    if !raw.iter().any(|(e, _)| noted(e)) {
        return raw;
    }
    let mut out = Vec::with_capacity(raw.len() + 4);
    let mut raw = raw.into_iter().peekable();
    while let Some((event, range)) = raw.next() {
        match event {
            Event::FootnoteReference(label) => {
                let written = match source.get(range.clone()) {
                    Some(written) => CowStr::from(written),
                    None => format!("[^{label}]").into(),
                };
                out.push((Event::Text(written), range));
            }
            Event::Start(Tag::FootnoteDefinition(label)) => {
                let marker = format!("[^{label}]:");
                out.push((
                    Event::Start(Tag::FootnoteDefinition(label)),
                    range.start..range.end,
                ));
                match raw.next_if(|(e, _)| matches!(e, Event::Start(Tag::Paragraph))) {
                    Some(paragraph) => {
                        // An empty range where the text starts: the marker
                        // is one run with it.
                        let at = raw.peek().map_or(paragraph.1.start, |(_, r)| r.start);
                        out.push(paragraph);
                        out.push((Event::Text(format!("{marker} ").into()), at..at));
                    }
                    // A note that opens with a list or code, or is empty.
                    None => {
                        let at = range.start;
                        out.push((Event::Start(Tag::Paragraph), at..at));
                        out.push((Event::Text(marker.into()), at..at));
                        out.push((Event::End(TagEnd::Paragraph), at..at));
                    }
                }
            }
            event => out.push((event, range)),
        }
    }
    out
}

/// `## Last part {#end}`: the attribute block is no text, its `#id` the
/// heading's identifier (`Tag::Heading`'s `id`). pulldown's own option takes
/// whatever stands in braces at the end of a heading for attributes and
/// drops it — the words of `## The set {a, b}` were lost — so only a block
/// of well-formed attributes with an id among them is one here.
fn heading_ids<'a>(events: &mut [Spanned<'a>], source: &'a str) {
    let block = cached_regex!(
        r#"(?x)
        [\ \t]* \{ :? [\ \t]*
        (?: (?: \.[^\s{}"'\#]+ | [\w:-]+=(?:"[^"{}]*"|[^\s{}"']+) ) [\ \t]+ )*
        \#([^\s{}"'\#]+)
        (?: [\ \t]+ (?: \.[^\s{}"'\#]+ | [\w:-]+=(?:"[^"{}]*"|[^\s{}"']+) ) )*
        [\ \t]* \} $"#
    );
    let mut start = 0;
    for k in 0..events.len() {
        match &events[k].0 {
            Event::Start(Tag::Heading { .. }) => start = k,
            Event::End(TagEnd::Heading(_)) => {
                let Some(first) = events.get(start + 1).map(|(_, r)| r.start) else {
                    continue;
                };
                let end = events[k - 1].1.end;
                let Some(content) = source.get(first..end) else {
                    continue;
                };
                let Some(found) = block.captures(content) else {
                    continue;
                };
                let (Some(whole), Some(id)) = (found.get(0), found.get(1)) else {
                    continue;
                };
                let cut = first + whole.start();
                // An escaped brace (`\{#x}`) is text, and a heading needs
                // some text of its own.
                if whole.start() == 0
                    || content.get(..whole.start()).unwrap_or("\\").ends_with('\\')
                {
                    continue;
                }
                // The block is plain text in the events, or it is left alone.
                let tail = events[start + 1..k]
                    .iter()
                    .rposition(|(_, r)| r.start < cut)
                    .map_or(start + 1, |p| start + 1 + p);
                if !events[tail + 1..k]
                    .iter()
                    .all(|(e, _)| matches!(e, Event::Text(_)))
                {
                    continue;
                }
                if events[tail].1.end > cut {
                    let (Event::Text(t), range) = &events[tail] else {
                        continue;
                    };
                    let over = source.get(cut..range.end).unwrap_or_default();
                    let Some(kept) = t.strip_suffix(over) else {
                        continue;
                    };
                    events[tail] = (Event::Text(kept.to_string().into()), range.start..cut);
                }
                for (event, _) in &mut events[tail + 1..k] {
                    *event = Event::Text(CowStr::Borrowed(""));
                }
                let name = CowStr::from(id.as_str().to_string());
                if let Event::Start(Tag::Heading { id, .. }) = &mut events[start].0 {
                    *id = Some(name);
                }
            }
            _ => {}
        }
    }
}

/// The identifiers of a document's headings: the author's `{#id}`, else the
/// anchor GitHub gives the heading, which is what the links of a generated
/// table of contents point at.
#[derive(Default)]
pub(super) struct HeadingAnchors {
    taken: HashSet<String>,
}

impl HeadingAnchors {
    /// Keep an author's identifier from being generated for another heading.
    pub(super) fn reserve(&mut self, id: &str) {
        self.taken.insert(id.to_string());
    }

    /// GitHub's anchor of a heading: its text in lower case without
    /// punctuation, each space a hyphen; the second `Usage` is `usage-1`.
    /// `None` when nothing is left.
    pub(super) fn of(&mut self, text: &str) -> Option<String> {
        // A footnote it refers to is not of its name.
        let text = cached_regex!(r"\[\^[^\]\s]+\]").replace_all(text, "");
        let slug: String = (text.trim().chars())
            .filter_map(|c| match c {
                '-' | '_' => Some(c),
                c if c.is_whitespace() => Some('-'),
                c => c.is_alphanumeric().then_some(c),
            })
            .flat_map(char::to_lowercase)
            .collect();
        if slug.is_empty() {
            return None;
        }
        let id = std::iter::once(slug.clone())
            .chain((1..).map(|n| format!("{slug}-{n}")))
            .find(|id| !self.taken.contains(id))?;
        self.taken.insert(id.clone());
        Some(id)
    }
}

#[cfg(test)]
mod tests {
    use crate::backend::{DeclarativeBackend, MarkdownBackend};
    use crate::{InputFormat, SourceDocument};
    use docling_core::DoclingDocument;
    use serde_json::Value;

    fn convert(md: &str, strict: bool) -> DoclingDocument {
        let src = SourceDocument::from_bytes("t", InputFormat::Md, md.as_bytes().to_vec());
        let backend = MarkdownBackend {
            strict,
            images: Default::default(),
        };
        backend.convert(&src).unwrap()
    }

    fn pandoc(md: &str) -> Vec<Value> {
        let ast: Value = serde_json::from_str(&convert(md, false).export_to_pandoc_json()).unwrap();
        ast["blocks"].as_array().unwrap().clone()
    }

    /// `(label, text)` of the text items.
    fn texts(md: &str) -> Vec<(String, String)> {
        let json = convert(md, false).export_to_json_value();
        let items = json["texts"].as_array().unwrap().iter();
        let s = |v: &Value| v.as_str().unwrap().to_string();
        items.map(|t| (s(&t["label"]), s(&t["text"]))).collect()
    }

    /// #1523, docling#5951 (`test_footnotes_keep_marker_and_note_text` and
    /// the tests beside it): the reference stays in its sentence, the note is
    /// a `footnote` item, and a marker without a definition is text.
    #[test]
    fn footnotes_are_items_of_their_own() {
        type Texts<'a> = &'a [(&'a str, &'a str)];
        let cases: [(&str, Texts); 5] = [
            (
                "First[^1] and second[^Note].\n\n[^1]: One.\n[^Note]: Second note\n    \
                 continued.\n\n    Second paragraph.\n\nAfter.\n",
                &[
                    ("text", "First[^1] and second[^Note]."),
                    ("footnote", "[^1]: One."),
                    ("footnote", "[^Note]: Second note continued."),
                    ("footnote", "Second paragraph."),
                    ("text", "After."),
                ],
            ),
            ("Unused[^x] marker.", &[("text", "Unused[^x] marker.")]),
            (
                "- a[^1]\n[^1]: note\n",
                &[("list_item", "a[^1]"), ("footnote", "[^1]: note")],
            ),
            (
                "a[^1]\n\n[^1]: see *this*\n",
                &[
                    ("text", "a[^1]"),
                    ("footnote", "[^1]: see "),
                    ("footnote", "this"),
                ],
            ),
            (
                "a[^1]\n\n[^1]:\n    - x\n",
                &[("text", "a[^1]"), ("footnote", "[^1]:"), ("list_item", "x")],
            ),
        ];
        for (md, want) in cases {
            let want: Vec<(String, String)> = (want.iter())
                .map(|(l, t)| (l.to_string(), t.to_string()))
                .collect();
            assert_eq!(texts(md), want, "{md:?}");
        }
        for strict in [false, true] {
            let md = "First[^1], **second[^n]**.\n\n[^1]: One.\n[^n]: A *longer* [note](u.md).\n";
            assert_eq!(
                convert(md, strict).export_to_markdown().trim_end(),
                "First[^1], **second[^n]**.\n\n[^1]: One.\n\n[^n]: A *longer* [note](u.md)."
            );
        }
    }

    /// In Pandoc a note stands at its reference, once per reference, and is
    /// no block of its own; one that nothing Pandoc shows refers to is.
    #[test]
    fn a_footnote_is_a_pandoc_note_where_it_is_referred_to() {
        use docling_core::pandoc::ast;
        let words = |text: &str| -> Vec<Value> {
            let mut out = Vec::new();
            for word in text.split(' ') {
                if !out.is_empty() {
                    out.push(ast::space());
                }
                out.push(ast::str_(word));
            }
            out
        };
        let note = |paragraphs: &[&str]| {
            ast::note(paragraphs.iter().map(|p| ast::para(words(p))).collect())
        };
        let found = pandoc(
            "Ä[^n]: b[^N] c\n\n[^n]: See *the* [docs](https://e.org/d).\n\n    - last\n\n\
             | t |\n|---|\n| x[^t] |\n\n[^t]: Tabled.\n",
        );
        let body = note(&["See the docs (https://e.org/d).", "last"]);
        let para = ast::para(vec![
            ast::str_("Ä"),
            body.clone(),
            ast::str_(":"),
            ast::space(),
            ast::str_("b"),
            body,
            ast::space(),
            ast::str_("c"),
        ]);
        assert_eq!(found[0], para);
        let kinds: Vec<&str> = found.iter().map(|b| b["t"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["Para", "Table", "Div"]);
        // A citation beside a note is still one.
        let cited = pandoc("As [@doe] says[^1].\n\n[^1]: n\n");
        assert_eq!(cited[0]["c"][2]["t"], "Cite");
        assert_eq!(headings("## Set up[^1]\n\n[^1]: n\n")[0].0, "set-up");
    }

    /// `(identifier, text)` of the headings.
    fn headings(md: &str) -> Vec<(String, String)> {
        let doc = convert(md, false);
        let texts: Vec<String> = (doc.export_to_markdown().lines())
            .filter(|l| l.starts_with('#'))
            .map(|l| l.trim_start_matches('#').trim_start().to_string())
            .collect();
        let ids = (pandoc(md).iter())
            .filter(|b| b["t"] == "Header")
            .map(|b| b["c"][1][0].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), texts.len(), "{md:?}");
        ids.into_iter().zip(texts).collect()
    }

    /// #1525: `{#id}` is the heading's identifier, any other heading has the
    /// anchor GitHub gives it, and an internal link leads to either.
    #[test]
    fn headings_have_the_identifiers_links_point_at() {
        let cases = [
            ("## Last part {#end}\n", "end", "Last part"),
            ("## Last part {#end} ##\n", "end", "Last part"),
            ("Last part {#my_end}\n---\n", "my_end", "Last part"),
            ("## A *b* {#x .wide data-n=\"1 2\"}\n", "x", "A *b*"),
            ("## A *b*{: .wide #x }\n", "x", "A *b*"),
            ("## Set up\n", "set-up", "Set up"),
            ("## 2. What's `new`, really?\n", "2-whats-new-really", ""),
            ("## Überblick & Ziele\n", "überblick--ziele", ""),
            ("# *Whole*\n", "whole", "*Whole*"),
            // No attributes: the words stay.
            ("## The set {a, b}\n", "the-set-a-b", "The set {a, b}"),
            ("## The class {.b}\n", "the-class-b", "The class {.b}"),
            ("## Not \\{#x}\n", "not-x", "Not {#x}"),
            ("## {#x}\n", "x", "{#x}"),
            ("## `{#x}`\n", "x", "`{#x}`"),
        ];
        for (md, id, text) in cases {
            let found = headings(md);
            assert_eq!(found.len(), 1, "{md:?}");
            assert_eq!(found[0].0, id, "{md:?}");
            if !text.is_empty() {
                assert_eq!(found[0].1, text, "{md:?}");
                let strict = convert(md, true).export_to_markdown();
                assert_eq!(strict.trim_start_matches('#').trim(), text, "{md:?}");
            }
        }
        let ids: Vec<String> = headings("## Use\n\n## Use\n\n## Use-1\n\n## Last {#use}\n")
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, ["use-1", "use-2", "use-1-1", "use"]);
    }
}
