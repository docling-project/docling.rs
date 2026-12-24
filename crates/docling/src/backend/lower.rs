//! The flat nodes an item tree lowers to (#1426).
//!
//! A document has two representations: the flat [`Node`] stream the
//! Markdown, LaTeX, Typst and plain-text serializers and the chunkers read,
//! and docling's item tree, which the JSON export — and HTML, Pandoc and
//! DocLang with it — serializes. Most backends that build a tree build the
//! nodes too, several of them (DOCX, ODF, DocLang — and HTML and Markdown,
//! until they switched) by walking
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
//! file (`docs/PERFORMANCE.md`). So the lowering reads the tree itself —
//! [`super::tree_lower`], this reader's walk over the tree — and keeps, by
//! the tree's flavor (`ItemTree::flavor`), what docling's model is too
//! lossy for: a Markdown document converted to Markdown should not come
//! out rewritten, an HTML page's nodes carry its inline runs and cell
//! blocks. [`nodes_of`] takes that walk, and the JSON only for a tree the
//! walk does not read (one whose links do not hold); the JSON path is
//! what the walk is tested against.
//!
//! Until a backend has switched, [`super::tree_parity`] measures how far its
//! nodes are from this lowering, fixture by fixture and export by export —
//! what the switch would change — and holds the number.

use docling_core::tree::TreeKind;
use docling_core::{DoclingDocument, Node, PictureImage};

/// The nodes `doc`'s item tree lowers to; `None` when it has no tree: by a
/// walk of the tree ([`super::tree_lower`] — a Markdown document's own tree
/// with Markdown's markup kept, any other as the docling-JSON reader reads
/// it), or through the JSON for a tree that walk does not read.
pub(crate) fn nodes_of(doc: &mut DoclingDocument) -> Option<Vec<Node>> {
    match walked(doc) {
        Some(nodes) => Some(nodes),
        None => nodes_through_json(doc),
    }
}

/// [`nodes_of`] by the walk of the tree alone: `None` for a tree it does
/// not read.
pub(crate) fn walked(doc: &DoclingDocument) -> Option<Vec<Node>> {
    walked_as(doc, doc.tree.as_ref()?.flavor)
}

/// [`walked`] in a flavor of the caller's choosing.
pub(crate) fn walked_as(
    doc: &DoclingDocument,
    flavor: docling_core::tree::TreeFlavor,
) -> Option<Vec<Node>> {
    let tree = doc.tree.as_ref()?;
    super::tree_lower::nodes_paged(tree, flavor, &pages_of(&doc.nodes))
}

/// The nodes a backend's tree lowers to, whatever the tree: by the walk in
/// `flavor`, and — for a tree the walk does not read, which a backend's own
/// builder does not produce — through the tree's JSON and the reader.
pub(crate) fn lowered(
    tree: &docling_core::tree::ItemTree,
    flavor: docling_core::tree::TreeFlavor,
    pages: &[(usize, f32, f32)],
) -> Vec<Node> {
    if let Some(nodes) = super::tree_lower::nodes_paged(tree, flavor, pages) {
        return nodes;
    }
    let mut doc = DoclingDocument::new("");
    for &(page_no, width, height) in pages {
        doc.nodes.push(Node::PageInfo {
            page_no,
            width,
            height,
        });
    }
    doc.tree = Some(tree.clone());
    nodes_through_json(&mut doc).unwrap_or_default()
}

/// The nodes of a backend that builds only its tree: the tree's lowering
/// in `flavor`. What `doc.nodes` holds on entry is the page list — the
/// [`Node::PageInfo`] markers of a paged document, which the tree, holding
/// items and not pages, does not carry.
pub(crate) fn lower_tree(doc: &mut DoclingDocument, flavor: docling_core::tree::TreeFlavor) {
    let Some(tree) = doc.tree.as_mut() else {
        return;
    };
    tree.flavor = flavor;
    let pages = pages_of(&doc.nodes);
    doc.nodes = lowered(tree, flavor, &pages);
}

/// Make a backend's nodes its tree's: `doc.nodes` — which the backend
/// built beside the tree, in the same pass — are replaced by the tree's
/// lowering in `flavor`, so every export says what the tree says. `false`,
/// and the nodes as built, for a tree the walk does not read.
///
/// A backend that emits both from one pass over its model (PPTX, Keynote,
/// Numbers) never walked its input twice, but still described the document
/// twice; its own nodes stay as the fallback and as what `tree_parity.rs`
/// holds the lowering to, until the emission is deleted.
pub(crate) fn adopt(doc: &mut DoclingDocument, flavor: docling_core::tree::TreeFlavor) -> bool {
    let Some(tree) = doc.tree.as_mut() else {
        return false;
    };
    tree.flavor = flavor;
    #[cfg(test)]
    if KEEP_BUILT.with(std::cell::Cell::get) {
        return false;
    }
    let pages = pages_of(&doc.nodes);
    match super::tree_lower::nodes_paged(tree, flavor, &pages) {
        Some(nodes) => {
            doc.nodes = nodes;
            true
        }
        None => false,
    }
}

#[cfg(test)]
thread_local! {
    /// Set while [`with_built_nodes`] runs: [`adopt`] leaves the nodes a
    /// backend built.
    static KEEP_BUILT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run a conversion whose backends keep the nodes they built themselves
/// ([`adopt`] steps aside) — the reference the lowering is compared with.
#[cfg(test)]
pub(crate) fn with_built_nodes<T>(convert: impl FnOnce() -> T) -> T {
    KEEP_BUILT.with(|k| k.set(true));
    let out = convert();
    KEEP_BUILT.with(|k| k.set(false));
    out
}

/// The pages a document's flat nodes mark ([`Node::PageInfo`]), in order:
/// what the JSON export writes as the tree's `pages`, the tree holding
/// items and not pages.
pub(crate) fn pages_of(nodes: &[Node]) -> Vec<(usize, f32, f32)> {
    nodes
        .iter()
        .filter_map(|n| match n {
            Node::PageInfo {
                page_no,
                width,
                height,
            } => Some((*page_no, *width, *height)),
            _ => None,
        })
        .collect()
}

/// [`nodes_of`] through the tree's JSON and the docling-JSON reader — the
/// reference [`super::tree_lower`] is held to, and the way for a tree it
/// does not read. The document's own nodes are read only for what the tree
/// does not hold (the page sizes its JSON carries), and the document is
/// left as it was: `&mut` only so that the pictures' bitmaps can step aside
/// while the JSON is written — they are handed to the reader directly, by
/// picture number, rather than encoded as data URIs and decoded again.
pub(crate) fn nodes_through_json(doc: &mut DoclingDocument) -> Option<Vec<Node>> {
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
