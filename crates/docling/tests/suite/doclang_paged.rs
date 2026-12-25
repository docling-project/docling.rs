//! #1454: the DocLang of a located document — provenance on declared pages —
//! is docling-core's. Each fixture under `tests/data/doclang/paged/` is a
//! small document built with docling-core
//! (`scripts/conformance/gen_doclang_paged_fixtures.py`) and saved as its JSON, with
//! docling-core 2.110's own `export_to_doclang()` beside it. Read as a
//! tree, the JSON must serialize to that file: location tokens, a page
//! break per declared page, a paragraph / list / table threaded over its
//! boxes, footnotes placed by layout.
//!
//! The version in the root tag is ours (docling-core writes the one after):
//! the body is what is compared.

use std::fs;
use std::path::{Path, PathBuf};

use docling::{DocumentConverter, SourceDocument};
use docling_core::ImageMode;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/doclang/paged")
}

/// The markup without its root tag's `version` attribute.
fn body(xml: &str) -> String {
    let (root, rest) = xml.split_once('>').unwrap_or((xml, ""));
    assert!(root.starts_with("<doclang"), "{root}");
    rest.trim_end().to_string()
}

#[test]
fn a_located_document_serializes_as_docling_core_does() {
    let mut checked = Vec::new();
    for entry in fs::read_dir(dir()).expect("the paged fixtures") {
        let path = entry.expect("entry").path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let name = path.file_stem().unwrap().to_string_lossy().to_string();
        let want = fs::read_to_string(path.with_extension("dclg")).expect("the reference");
        let doc = DocumentConverter::new()
            .convert(SourceDocument::from_file(&path).expect("the fixture"))
            .expect("converts")
            .document;
        // Read as a tree: the serializer under test is the tree's.
        assert!(doc.tree.is_some(), "{name}: read by the flat walk");
        let got = doc.export_to_doclang_with_images(ImageMode::Placeholder).0;
        assert_eq!(body(&got), body(&want), "{name}");
        checked.push(name);
    }
    checked.sort();
    assert_eq!(
        checked,
        [
            "declared_pages",
            "footnotes_by_layout",
            "list_across_pages",
            "paragraph_thread",
            "table_across_pages",
            "table_two_boxes",
        ]
    );
}
