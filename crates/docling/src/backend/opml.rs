//! OPML (`.opml`, #1693) — the Outline Processor Markup Language of feed
//! reader subscription lists and outliners. docling has no OPML reader, so
//! this is a docling.rs extension; a `.opml`, or a bare `.xml` whose root is
//! `<opml>` ([`looks_like_opml`], read by the `xml` route's dialect sniff),
//! comes here, where it used to be kept as one `xml` code block.
//!
//! * `head/title` is the document's title; `dateCreated`, `ownerName` and
//!   the other head fields are metadata and skipped;
//! * `body`'s `outline`s are a list, each nested `outline` a list under
//!   its parent's item, in source order. An item reads its `text`
//!   attribute (else `title`); an outline with neither but children is
//!   still an item (`Untitled`), so its children keep their place;
//! * the links: an item links to its `htmlUrl` (the site), else its `url`
//!   (`type="link"`, `type="include"`), else its `xmlUrl` (the feed). A
//!   feed with a site as well is an item of two links — `Title (feed)`,
//!   the title to the site and `feed` to the `xmlUrl` — so a subscription
//!   list loses neither address;
//! * a `_note` attribute (OmniOutliner, Fargo) follows its item as a
//!   paragraph of the item.
//!
//! The backend builds its item tree alone; the nodes the Markdown-family
//! exports read are lowered from it (#1426).

use docling_core::tree::{ItemTree, ListMeta, TreeFlavor, TreeKind};
use docling_core::DoclingDocument;
use roxmltree::Node as XmlNode;

use crate::backend::DeclarativeBackend;
use crate::error::ConversionError;
use crate::source::SourceDocument;

/// Whether the head of an XML file is an OPML document's: its first
/// element is `<opml>`.
pub(crate) fn looks_like_opml(head: &str) -> bool {
    let Some(tag) = crate::backend::feed::first_element_tag(head) else {
        return false;
    };
    let name = tag
        .trim_start_matches('<')
        .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .next()
        .unwrap_or("");
    name.rsplit(':').next() == Some("opml")
}

/// The OPML reader (#1693): see the module docs.
#[derive(Debug, Default, Clone, Copy)]
pub struct OpmlBackend;

impl DeclarativeBackend for OpmlBackend {
    fn convert(&self, source: &SourceDocument) -> Result<DoclingDocument, ConversionError> {
        let text = super::fb2::xml_text(source)?;
        let dom = super::fb2::parse_xml(&text, "opml")?;
        let root = dom.root_element();
        if root.tag_name().name() != "opml" {
            return crate::backend::text::convert_xml_text(source);
        }
        let mut tree = ItemTree::default();
        if let Some(title) = element(root, "head")
            .and_then(|h| element(h, "title"))
            .and_then(|t| t.text())
            .map(squash)
            .filter(|t| !t.is_empty())
        {
            tree.add_title(None, title);
        }
        if let Some(body) = element(root, "body") {
            outlines(&mut tree, body, None);
        }
        let mut doc = DoclingDocument::new(&source.name);
        tree.inline_whitespace = true;
        doc.tree = Some(tree);
        super::lower::lower_tree(&mut doc, TreeFlavor::Backend);
        Ok(doc)
    }
}

fn element<'a, 'i>(el: XmlNode<'a, 'i>, name: &str) -> Option<XmlNode<'a, 'i>> {
    el.children()
        .find(|n| n.is_element() && n.tag_name().name() == name)
}

fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// An attribute's value, trimmed; `None` when missing or blank.
fn attr<'a>(el: XmlNode<'a, '_>, name: &str) -> Option<&'a str> {
    el.attribute(name).map(str::trim).filter(|v| !v.is_empty())
}

fn text_kind(label: &str, text: String, link: Option<&str>) -> TreeKind {
    TreeKind::Text {
        label: label.into(),
        text,
        orig: None,
        formatting: None,
        hyperlink: link.map(str::to_string),
        level: None,
        list: (label == "list_item").then(ListMeta::default),
    }
}

/// `el`'s `outline` children as a list under `parent` (`None` = the body).
fn outlines(tree: &mut ItemTree, el: XmlNode, parent: Option<usize>) {
    let items: Vec<XmlNode> = el
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "outline")
        .collect();
    if items.is_empty() {
        return;
    }
    let list = tree.add_list(parent);
    for outline in items {
        let has_children = outline
            .children()
            .any(|n| n.is_element() && n.tag_name().name() == "outline");
        let text = attr(outline, "text")
            .or_else(|| attr(outline, "title"))
            .map(squash);
        let Some(text) = text.or_else(|| has_children.then(|| "Untitled".to_string())) else {
            continue;
        };
        let feed = attr(outline, "xmlUrl");
        let site = attr(outline, "htmlUrl").or_else(|| attr(outline, "url"));
        let item = match (site, feed) {
            (Some(site), Some(feed)) if site != feed => {
                // Two links: the title to the site, `feed` to the feed.
                let item = tree.add(
                    Some(list),
                    None,
                    text_kind("list_item", String::new(), None),
                );
                let g = tree.add(
                    Some(item),
                    None,
                    TreeKind::Group {
                        label: "inline".into(),
                        name: "group".into(),
                    },
                );
                tree.add(Some(g), None, text_kind("text", text, Some(site)));
                tree.add(Some(g), None, text_kind("text", " (".into(), None));
                tree.add(Some(g), None, text_kind("text", "feed".into(), Some(feed)));
                tree.add(Some(g), None, text_kind("text", ")".into(), None));
                item
            }
            (site, feed) => tree.add(
                Some(list),
                None,
                text_kind("list_item", text, site.or(feed)),
            ),
        };
        if let Some(note) = attr(outline, "_note").map(squash) {
            tree.add(Some(item), None, text_kind("text", note, None));
        }
        outlines(tree, outline, Some(item));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::InputFormat;

    fn convert(xml: &str) -> DoclingDocument {
        let source =
            SourceDocument::from_bytes("subs.opml", InputFormat::Opml, xml.as_bytes().to_vec());
        OpmlBackend.convert(&source).expect("converts")
    }

    #[test]
    fn reads_the_outline_as_nested_lists_with_links() {
        let doc = convert(
            "<?xml version=\"1.0\"?><opml version=\"2.0\"><head><title>My feeds</title></head>\
             <body><outline text=\"Tech\">\
             <outline text=\"Blog\" type=\"rss\" xmlUrl=\"https://b.example/feed\"/>\
             <outline text=\"News\" type=\"rss\" xmlUrl=\"https://n.example/rss\" htmlUrl=\"https://n.example/\"/>\
             </outline><outline text=\"Docs\" type=\"link\" url=\"https://d.example/\"/></body></opml>",
        );
        let md = doc.export_to_markdown();
        assert!(md.starts_with("# My feeds\n\n- Tech\n"), "{md}");
        assert!(md.contains("[Blog](https://b.example/feed)"), "{md}");
        assert!(md.contains("[News](https://n.example/)"), "{md}");
        assert!(md.contains("[feed](https://n.example/rss)"), "{md}");
        assert!(md.contains("- [Docs](https://d.example/)"), "{md}");
        let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        assert_eq!(json["groups"][0]["label"], "list");
    }

    #[test]
    fn sniffs_the_root() {
        assert!(looks_like_opml(
            "<?xml version=\"1.0\"?>\n<opml version=\"1.0\">"
        ));
        assert!(!looks_like_opml("<rss version=\"2.0\">"));
    }
}
