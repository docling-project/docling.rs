//! The places a document's internal links lead to, in the LaTeX and Typst
//! exports (#1629).
//!
//! A link `[the oak](#oak)` is a place in the document, not an address on
//! the Web, and its destination ([`Node::Anchor`](crate::Node): a DOCX or
//! `.doc` bookmark, an HTML `id` a link asks for) has to be written for it
//! to lead anywhere: LaTeX `\label{oak}` / `\hyperref[oak]{…}`, Typst
//! `<oak>` / `#link(<oak>)[…]` (Pandoc's shape). docling writes neither — a
//! documented divergence.
//!
//! The two ends are only known together at the end of the export: a table
//! of contents links ahead of its targets, a bookmark may have no link,
//! and a Typst link to a label the document lacks does not compile. So the
//! writers put a placeholder for each end — `NUL kind name NUL` — and
//! [`resolve`] decides once the whole text is there: a destination is
//! written when some link leads to it (the first one of a name only), a
//! link is a link into the document when its destination is written, and
//! the address it was before otherwise.
//!
//! The placeholders are written only inside an export's [`scope`]: the
//! table renderer the chunker shares with the LaTeX export keeps its plain
//! `\href`.

use std::cell::RefCell;
use std::collections::HashSet;

/// Opens and closes a placeholder. Document text holding a NUL is not
/// mistaken for one: a placeholder's name is checked by [`name_ok`].
const MARK: char = '\u{0}';

/// The placeholder kind of a link.
const LINK: char = 'L';

thread_local! {
    /// `Some` inside an export: the destinations met that wait for the
    /// next block to be written in front of.
    static PENDING: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// An export's span: placeholders are written while it lives.
pub(crate) struct Scope(());

impl Drop for Scope {
    fn drop(&mut self) {
        PENDING.set(None);
    }
}

/// Start an export that writes placeholders, [`resolve`]d at its end.
pub(crate) fn scope() -> Scope {
    PENDING.set(Some(Vec::new()));
    Scope(())
}

/// A name both LaTeX (`\label`) and Typst (`<…>`, letters, digits, `_`,
/// `-`, `:`, `.`) take as it is. Other identifiers keep the old address.
fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | ':' | '.'))
}

/// The placeholder of a link to `url`, when it leads into the document
/// (`#oak`) and an export is open; `None` keeps the writer's own link.
pub(crate) fn link(url: &str) -> Option<String> {
    let name = url.strip_prefix('#').filter(|n| name_ok(n))?;
    PENDING
        .with_borrow(Option::is_some)
        .then(|| format!("{MARK}{LINK}{name}{MARK}"))
}

/// A destination ([`Node::Anchor`](crate::Node)) met: it waits for the next
/// block, [`take`]n by the writer.
pub(crate) fn met(name: &str) {
    if name_ok(name) {
        PENDING.with_borrow_mut(|p| {
            if let Some(p) = p {
                p.push(name.to_string());
            }
        });
    }
}

/// The placeholders of destinations that sit inside a block — a list item's,
/// a table cell's (#1629) — for the writer to put in front of its text;
/// empty without an open export.
pub(crate) fn inside<'a>(kind: char, names: impl IntoIterator<Item = &'a String>) -> String {
    debug_assert!(kind != LINK);
    if !PENDING.with_borrow(Option::is_some) {
        return String::new();
    }
    names
        .into_iter()
        .filter(|name| name_ok(name))
        .map(|name| format!("{MARK}{kind}{name}{MARK}"))
        .collect()
}

/// Render something inside a block — a table cell's own blocks — with the
/// destinations waiting for that block kept from the blocks in it.
pub(crate) fn nested<T>(render: impl FnOnce() -> T) -> T {
    let outer = PENDING.with_borrow_mut(|p| p.as_mut().map(std::mem::take));
    let out = render();
    PENDING.with_borrow_mut(|p| {
        if let (Some(p), Some(mut outer)) = (p.as_mut(), outer) {
            outer.append(p);
            *p = outer;
        }
    });
    out
}

/// Whether destinations wait for a block.
pub(crate) fn waiting() -> bool {
    PENDING.with_borrow(|p| p.as_ref().is_some_and(|p| !p.is_empty()))
}

/// The waiting destinations, as placeholders: the first of kind `first`,
/// the others of kind `rest` (the writer's own letters for its shapes, not
/// `L`).
pub(crate) fn take(first: char, rest: char) -> Vec<String> {
    debug_assert!(first != LINK && rest != LINK);
    PENDING
        .with_borrow_mut(|p| p.as_mut().map(std::mem::take))
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            let kind = if i == 0 { first } else { rest };
            format!("{MARK}{kind}{name}{MARK}")
        })
        .collect()
}

/// The placeholders of `text` at the export's end: `link(name, written)`
/// renders a link's (whether its destination is written), `anchor(kind,
/// name)` a destination some link leads to — the first one of a name; the
/// others go.
pub(crate) fn resolve(
    text: String,
    link: impl Fn(&str, bool) -> String,
    anchor: impl Fn(char, &str) -> String,
) -> String {
    if !text.contains(MARK) {
        return text;
    }
    let mut linked: HashSet<&str> = HashSet::new();
    let mut targets: HashSet<&str> = HashSet::new();
    for (kind, name) in placeholders(&text).filter_map(|p| p.1) {
        if kind == LINK {
            linked.insert(name);
        } else {
            targets.insert(name);
        }
    }
    let mut written: HashSet<&str> = HashSet::new();
    let mut out = String::with_capacity(text.len());
    for (piece, ph) in placeholders(&text) {
        out.push_str(piece);
        match ph {
            Some((LINK, name)) => out.push_str(&link(name, targets.contains(name))),
            // A destination: written once, and only when a link leads to it.
            Some((kind, name)) if linked.contains(name) && written.insert(name) => {
                out.push_str(&anchor(kind, name));
            }
            _ => {}
        }
    }
    out
}

/// `text` as its pieces of text, each followed by the placeholder after
/// it (kind, name), if any.
fn placeholders(text: &str) -> impl Iterator<Item = (&str, Option<(char, &str)>)> {
    let mut piece_start = 0usize;
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        let mut from = piece_start;
        loop {
            let Some(open) = text
                .get(from..)
                .and_then(|r| r.find(MARK))
                .map(|o| o + from)
            else {
                done = true;
                return Some((text.get(piece_start..).unwrap_or(""), None));
            };
            let body_start = open + MARK.len_utf8();
            let parsed = text.get(body_start..).and_then(|r| {
                let close = r.find(MARK)?;
                let mut chars = r.get(..close)?.chars();
                let kind = chars.next().filter(char::is_ascii_uppercase)?;
                let name = chars.as_str();
                name_ok(name).then_some((kind, name, body_start + close + MARK.len_utf8()))
            });
            match parsed {
                Some((kind, name, end)) => {
                    let piece = text.get(piece_start..open).unwrap_or("");
                    piece_start = end;
                    return Some((piece, Some((kind, name))));
                }
                // A NUL of the document's own: text.
                None => from = body_start,
            }
        }
    })
}

/// The writers' test document: links to destinations in a nested list and in
/// a table — its own, a header cell's, a plain and a rich cell's — and
/// destinations no link asks for.
#[cfg(test)]
pub(crate) fn linked_places() -> crate::DoclingDocument {
    use crate::{Node, Table};
    let item = |text: &str, level: u8, first_in_list: bool, anchors: &[&str]| Node::ListItem {
        ordered: false,
        number: 0,
        first_in_list,
        text: text.into(),
        level,
        marker: None,
        location: None,
        split: None,
        anchors: anchors.iter().map(|a| a.to_string()).collect(),
        dclx: None,
        href: None,
        layer: None,
    };
    let paragraph = |text: &str| Node::Paragraph { text: text.into() };
    let mut table = Table {
        rows: [["Tree", "Height"], ["Cedar", "40"], ["Yew", "20"]]
            .map(|r| r.map(String::from).to_vec())
            .to_vec(),
        ..Table::default()
    };
    table.cell_blocks = Some(vec![
        vec![Vec::new(), Vec::new()],
        vec![Vec::new(), Vec::new()],
        vec![vec![paragraph("Yew"), paragraph("Slow")], Vec::new()],
    ]);
    table.cell_anchors = vec![
        (0, 1, "height".into()),
        (1, 0, "cedar".into()),
        (1, 1, "unused2".into()),
        (2, 0, "yew".into()),
    ];
    let mut doc = crate::DoclingDocument::new("t");
    doc.set_nodes(vec![
        paragraph("[a](#oak) [b](#pine) [c](#sizes) [d](#height) [e](#cedar) [f](#yew)"),
        item("Oak", 0, true, &["oak", "unused"]),
        item("Pine", 1, true, &["pine"]),
        item("Fir", 0, false, &[]),
        Node::Anchor { id: "sizes".into() },
        Node::Table(table),
    ]);
    doc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str) -> String {
        resolve(
            text.to_string(),
            |name, written| {
                if written {
                    format!("<{name}>")
                } else {
                    format!("\"#{name}\"")
                }
            },
            |kind, name| format!("[{kind}:{name}]"),
        )
    }

    #[test]
    fn links_and_destinations_resolve_together() {
        let _s = scope();
        let l = |n| link(n).unwrap();
        let text = format!(
            "{} {} {}\n{}\0Aoak\0Oak\0Aoak\0 again\0Bunused\0",
            l("#oak"),
            l("#missing"),
            l("#oak"),
            "x"
        );
        assert_eq!(run(&text), "<oak> \"#missing\" <oak>\nx[A:oak]Oak again");
        // A NUL of the text's own is left as it is.
        assert_eq!(run("a\0b c\0"), "a\0b c\0");
        assert_eq!(run("plain"), "plain");
    }

    #[test]
    fn placeholders_only_inside_an_export() {
        assert_eq!(link("#oak"), None);
        {
            let _s = scope();
            assert!(link("#oak").is_some());
            assert_eq!(link("#a b"), None);
            assert_eq!(link("https://x.org/#oak"), None);
            met("oak");
            met("not ok");
            assert!(waiting());
            met("pine");
            assert_eq!(take('H', 'C'), ["\0Hoak\0", "\0Cpine\0"]);
            assert!(!waiting());
        }
        assert_eq!(link("#oak"), None);
    }
}
