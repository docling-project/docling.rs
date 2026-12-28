//! What GitHub's and Pandoc's Markdown add to CommonMark beyond tables and
//! strikethrough, read off pulldown's events before the item tree
//! (`md_tree.rs`) and the strict flat walk (`markdown.rs`) see them, so both
//! have one reading: a heading's `{#id}` (#1525).

use std::collections::HashSet;
use std::ops::Range;

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd};

/// An event with its place in the source.
type Spanned<'a> = (Event<'a>, Range<usize>);

/// The events of a Markdown text, the extensions read.
pub(super) fn events(text: &str, options: Options) -> Vec<Spanned<'_>> {
    let mut events: Vec<Spanned> = Parser::new_ext(text, options).into_offset_iter().collect();
    heading_ids(&mut events, text);
    events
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
