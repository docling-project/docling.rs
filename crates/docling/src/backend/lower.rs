//! The flat nodes an item tree lowers to (#1426).
//!
//! A document has two representations: the flat [`Node`] stream the
//! Markdown, LaTeX, Typst and plain-text serializers and the chunkers read,
//! and docling's item tree, which the JSON export — and HTML, Pandoc and
//! DocLang with it — serializes. Most backends that build a tree build the
//! nodes too, several of them (HTML, DOCX, Markdown, ODF, DocLang) by walking
//! the input a second time, and two walks drift: text one keeps and the other
//! loses, a heading placed differently, a list numbered by one and not the
//! other. Each such drift is a bug somebody reports from one export.
//!
//! The way out is one walk — the tree — and the nodes taken from it, here:
//! the tree written as docling JSON and read back by the docling-JSON
//! reader ([`super::docling_json::read_document`]), which lowers docling's
//! structure to nodes the way docling-core's serializers read it. The Box
//! Note backend has worked this way from the start (#1033), a Markdown
//! document without raw HTML does in the default mode; a backend switches
//! by building only its tree and calling [`nodes_of`].
//!
//! docling's item model is lossier than a source format: it keeps
//! formatting per run, a link's destination as pydantic reads it, a code
//! block's language as a label. Where the nodes should keep more — a
//! Markdown document converted to Markdown should not come out rewritten —
//! the tree carries it beside the model (`ItemTree::markdown_source`,
//! `TreeItem::language_hint` / `href_source`) and this module hands it to
//! the reader on the JSON it lowers, which is its own copy.
//!
//! Until a backend has switched, [`super::tree_parity`] measures how far its
//! nodes are from this lowering, fixture by fixture and export by export —
//! what the switch would change — and holds the number.

use docling_core::tree::TreeKind;
use docling_core::{DoclingDocument, Node, PictureImage};

/// The nodes `doc`'s item tree lowers to; `None` when it has no tree. The
/// document's own nodes are read only for what the tree does not hold (the
/// page sizes its JSON carries), and the document is left as it was: `&mut`
/// only so that the pictures' bitmaps can step aside while the JSON is
/// written — they are handed to the reader directly, by picture number,
/// rather than encoded as data URIs and decoded again.
pub(crate) fn nodes_of(doc: &mut DoclingDocument) -> Option<Vec<Node>> {
    // `#/pictures/N` numbers the tree's live pictures in creation order.
    let mut images: Vec<Option<PictureImage>> = Vec::new();
    for item in doc.tree.as_mut()?.items.iter_mut().filter(|i| !i.deleted) {
        if let TreeKind::Picture { image, .. } = &mut item.kind {
            images.push(image.take());
        }
    }
    let mut json = doc.export_to_json_value();
    // A Markdown document's own tree lowers with Markdown's markup kept
    // (`ItemTree::markdown_source`); the reader finds the mode in the JSON.
    if let Some(tree) = doc.tree.as_ref().filter(|t| t.markdown_source) {
        json[super::docling_json::LOWERING] = serde_json::json!("markdown");
        // A code block's language as the source wrote it (`rust`, `R`,
        // none at all): the tree keeps it beside docling's label for the
        // JSON (`Rust`, a detection, `unknown`). `#/texts/N` numbers the
        // tree's live text and code items in creation order.
        let texts = tree
            .items
            .iter()
            .filter(|i| !i.deleted)
            .filter(|i| matches!(i.kind, TreeKind::Text { .. } | TreeKind::Code { .. }));
        for (n, item) in texts.enumerate() {
            if matches!(item.kind, TreeKind::Code { .. }) {
                let slot = &mut json["texts"][n];
                if slot["label"].as_str() == Some("code") {
                    slot[super::docling_json::CODE_LANGUAGE] =
                        serde_json::json!(item.language_hint.as_deref().unwrap_or(""));
                }
            }
            // A link's destination as written, in place of docling's reading
            // of it — this JSON is the lowering's own copy.
            if let Some(source) = &item.href_source {
                let slot = &mut json["texts"][n];
                if slot["hyperlink"].is_string() {
                    slot["hyperlink"] = serde_json::json!(source);
                }
            }
        }
    }
    let restore = images.clone();
    let lowered = super::docling_json::read_document_with_images(json, &doc.name, None, images);
    let mut restore = restore.into_iter();
    for item in doc.tree.as_mut()?.items.iter_mut().filter(|i| !i.deleted) {
        if let TreeKind::Picture { image, .. } = &mut item.kind {
            *image = restore.next().flatten();
        }
    }
    lowered.ok().map(|lowered| lowered.nodes)
}
