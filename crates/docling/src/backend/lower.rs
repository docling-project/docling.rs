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
//! Note backend has worked this way from the start (#1033); a backend
//! switches by building only its tree and calling [`nodes_of`].
//!
//! The JSON in between is a `serde_json::Value` of the whole document: fine
//! for a note, five times the cost of the conversion for a large Markdown
//! file (`docs/PERFORMANCE.md`). So the first backend switched for good has
//! its lowering read the tree itself — [`super::md_lower`], which is this
//! reader's walk over the part of the model Markdown uses, and keeps what
//! docling's model is too lossy for (a Markdown document converted to
//! Markdown should not come out rewritten: `ItemTree::markdown_source`,
//! `TreeItem::language_hint` / `href_source`). [`nodes_of`] takes it for
//! such a tree; the next backends to switch want the same.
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
    // A Markdown document's own tree has its own lowering, straight from
    // the tree and with Markdown's markup kept ([`super::md_lower`]).
    if let Some(nodes) = doc.tree.as_ref().and_then(super::md_lower::nodes) {
        return Some(nodes);
    }
    // `#/pictures/N` numbers the tree's live pictures in creation order.
    let mut images: Vec<Option<PictureImage>> = Vec::new();
    for item in doc.tree.as_mut()?.items.iter_mut().filter(|i| !i.deleted) {
        if let TreeKind::Picture { image, .. } = &mut item.kind {
            images.push(image.take());
        }
    }
    let json = doc.export_to_json_value();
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
