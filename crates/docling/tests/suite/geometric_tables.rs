//! #1330: `geometric_tables` — table regions from the geometric grid, no
//! TableFormer. `no_table_former` (docling's `do_table_structure=False`,
//! since #1142) leaves a table region's words as text; with
//! `geometric_tables` the same region is a table again, rows and columns
//! from the words' positions, as a missing TableFormer model gives. Needs
//! the layout and OCR models; skips without them.

use std::path::{Path, PathBuf};

use docling::{DocumentConverter, SourceDocument};
use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn ml_stack_ready() -> bool {
    let root = repo_root();
    let models_ready = ["layout_heron.onnx", "ocr_rec.onnx", "ppocr_keys_v1.txt"]
        .iter()
        .all(|m| root.join(".models").join(m).exists());
    models_ready && std::env::set_current_dir(&root).is_ok()
}

/// The JSON's tables and how many cells each has.
fn tables(converter: DocumentConverter) -> Vec<usize> {
    let path = repo_root().join("tests/data/pdf/sources/2305.03393v1-pg9.pdf");
    let doc = converter
        .convert(SourceDocument::from_file(&path).expect("fixture"))
        .expect("converts")
        .document;
    let v: Value = serde_json::from_str(&doc.export_to_json()).unwrap();
    v["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["data"]["table_cells"].as_array().map_or(0, Vec::len))
        .collect()
}

#[test]
fn geometric_tables_rebuild_what_no_table_former_leaves_as_text() {
    if !ml_stack_ready() {
        eprintln!("skipping: needs the layout and OCR models");
        return;
    }
    let plain = tables(DocumentConverter::new().no_table_former(true));
    assert!(
        plain.is_empty(),
        "no_table_former keeps the words as text: {plain:?}"
    );
    let geometric = tables(DocumentConverter::new().geometric_tables(true));
    assert!(
        !geometric.is_empty() && geometric.iter().all(|&cells| cells > 4),
        "{geometric:?}"
    );
    // It wins over `no_table_former`: the same grid.
    let both = tables(
        DocumentConverter::new()
            .no_table_former(true)
            .geometric_tables(true),
    );
    assert_eq!(both, geometric);
}
