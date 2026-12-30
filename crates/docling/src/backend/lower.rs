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
#[cfg(test)]
pub(crate) fn nodes_of(doc: &mut DoclingDocument) -> Option<Vec<Node>> {
    match walked(doc) {
        Some(nodes) => Some(nodes),
        None => nodes_through_json(doc),
    }
}

/// [`nodes_of`] by the walk of the tree alone: `None` for a tree it does
/// not read.
#[cfg(test)]
pub(crate) fn walked(doc: &DoclingDocument) -> Option<Vec<Node>> {
    walked_as(doc, doc.tree.as_ref()?.flavor)
}

/// [`walked`] in a flavor of the caller's choosing.
#[cfg(test)]
pub(crate) fn walked_as(
    doc: &DoclingDocument,
    flavor: docling_core::tree::TreeFlavor,
) -> Option<Vec<Node>> {
    let tree = doc.tree.as_ref()?;
    super::tree_lower::nodes_paged(tree, flavor, &pages_of(doc.page_marker_nodes()))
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
        doc.nodes_mut().push(Node::PageInfo {
            page_no,
            width,
            height,
        });
    }
    doc.tree = Some(tree.clone());
    nodes_through_json(&mut doc).unwrap_or_default()
}

/// The nodes of a backend that builds only its tree: owed to the tree, in
/// `flavor` ([`DoclingDocument::defer_nodes`]) — lowered the first time an
/// export reads them, never when only the tree's exports (JSON, HTML,
/// Pandoc, DocLang) are written: the nodes of a 7 MB page are 40 MB a JSON
/// conversion built and dropped. What `doc`'s nodes hold on entry is the
/// page list — the [`Node::PageInfo`] markers of a paged document, which
/// the tree, holding items and not pages, does not carry.
pub(crate) fn lower_tree(doc: &mut DoclingDocument, flavor: docling_core::tree::TreeFlavor) {
    let Some(tree) = doc.tree.as_mut() else {
        return;
    };
    tree.flavor = flavor;
    doc.defer_nodes(owed);
}

/// The lowering a document owes its nodes to: its tree's, in the tree's
/// flavor, over the page list the backend left.
fn owed(tree: &docling_core::tree::ItemTree, pages: &[Node], sink: &mut dyn FnMut(Vec<Node>)) {
    let pages = pages_of(pages);
    // In pieces (#1448), so that a writer reading them never holds the
    // whole list; a tree the walk does not read goes through its JSON,
    // whole.
    #[cfg(test)]
    let piece = PIECE_IN_TESTS.with(std::cell::Cell::get).unwrap_or(PIECE);
    #[cfg(not(test))]
    let piece = PIECE;
    if !super::tree_lower::stream(tree, tree.flavor, &pages, piece, sink) {
        sink(lowered(tree, tree.flavor, &pages));
    }
}

/// How many nodes the lowering hands over at a time: enough that the
/// hand-over costs nothing, few enough that a piece is a few kilobytes.
const PIECE: usize = 64;

#[cfg(test)]
thread_local! {
    /// A test's piece size: one node a piece cuts at every place the walk
    /// can cut, which the fixtures' few dozen nodes otherwise never reach.
    static PIECE_IN_TESTS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with the owed lowering handing over `piece` nodes at a time.
#[cfg(test)]
pub(crate) fn with_piece<T>(piece: usize, f: impl FnOnce() -> T) -> T {
    PIECE_IN_TESTS.with(|p| p.set(Some(piece)));
    let out = f();
    PIECE_IN_TESTS.with(|p| p.set(None));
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
            images.push(image.take().map(|image| *image));
        }
    }
    let json = doc.export_to_json_value();
    let restore = images.clone();
    let lowered = super::docling_json::read_document_with_images(json, &doc.name, None, images);
    let mut restore = restore.into_iter();
    for item in doc.tree.as_mut()?.items.iter_mut().filter(|i| !i.deleted) {
        if let TreeKind::Picture { image, .. } = &mut item.kind {
            *image = restore.next().flatten().map(Box::new);
        }
    }
    lowered.ok().map(DoclingDocument::into_nodes)
}

#[cfg(test)]
mod tests {
    use crate::{DocumentConverter, InputFormat, SourceDocument};

    /// #1426: a conversion that built a tree owes its nodes. The tree's
    /// exports — JSON, HTML, Pandoc, DocLang — are written without lowering
    /// them, and (#1448) the writers that read nodes read them as they are
    /// lowered; asking for the list lowers it, once, to what an eager
    /// lowering gives.
    #[test]
    fn a_tree_backed_document_owes_its_nodes_until_an_export_reads_them() {
        let html = "<html><body><h1>T</h1><p>a <b>b</b> c</p><ul><li>one</li></ul>\
            <table><tr><th>h</th></tr><tr><td>x</td></tr></table></body></html>";
        let adoc = "= T\n\nA paragraph.\n\n* one\n* two\n";
        let cases = [
            ("t.html", InputFormat::Html, html),
            ("t.md", InputFormat::Md, "# T\n\na **b** c\n\n- one\n"),
            ("t.adoc", InputFormat::Asciidoc, adoc),
        ];
        for (name, format, text) in cases {
            let source = SourceDocument::from_bytes(name, format, text.as_bytes().to_vec());
            let doc = DocumentConverter::new()
                .convert(source)
                .expect("converts")
                .document;
            assert!(doc.tree.is_some(), "{name}");
            assert!(
                doc.nodes_deferred(),
                "{name}: the conversion lowered the nodes"
            );
            let json = doc.export_to_json();
            let _ = doc.export_to_html();
            let _ = doc.export_to_pandoc_json();
            let _ = doc.export_to_doclang();
            assert!(
                doc.nodes_deferred(),
                "{name}: an export of the tree lowered the nodes"
            );
            // The writers that read nodes read them a run at a time, as
            // they are lowered (#1448): the list is still not built.
            let markdown = doc.export_to_markdown();
            let _ = doc.export_to_latex();
            let _ = doc.export_to_typst();
            let _ = doc.export_to_text();
            assert!(doc.nodes_deferred(), "{name}: a writer built the node list");
            assert!(markdown.contains('T'), "{name}: {markdown}");
            // Asking for the list builds it.
            let _ = doc.nodes();
            assert!(!doc.nodes_deferred(), "{name}");
            assert_eq!(doc.export_to_markdown(), markdown, "{name}");
            // Lowered once: the same list on every read, and the list an
            // eager lowering of the same tree gives.
            // (…with the cells the converter's finishing pass derives for
            // every table, asked for while the nodes were still owed.)
            let tree = doc.tree.as_ref().expect("a tree");
            let mut eager = doc.clone();
            eager.set_nodes(super::lowered(tree, tree.flavor, &[]));
            eager.derive_table_cells();
            assert_eq!(doc.nodes(), eager.nodes(), "{name}");
            assert_eq!(doc.export_to_json(), json, "{name}");
            // A copy is the same document, whichever of the two has read
            // its nodes; changing the nodes makes them the copy's own.
            let source = SourceDocument::from_bytes(name, format, text.as_bytes().to_vec());
            let mut fresh = DocumentConverter::new()
                .convert(source)
                .expect("converts")
                .document;
            assert!(fresh.nodes_deferred() && fresh == doc, "{name}");
            fresh.nodes_mut().clear();
            assert!(
                !fresh.nodes_deferred() && fresh.nodes().is_empty(),
                "{name}"
            );
            assert!(fresh != doc, "{name}");
        }
    }
}
