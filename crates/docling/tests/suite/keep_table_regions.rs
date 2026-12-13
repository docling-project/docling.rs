//! #1371: `keep_table_regions` — with table structure off
//! (`no_table_former`, docling's `do_table_structure=False`) each layout
//! table region comes back as an empty table: its page and box as
//! provenance, no cells, its words still text items as without the flag.
//! A caller that builds the cells itself (from the page's ruling lines)
//! learns where the tables are without TableFormer. Needs the layout and
//! OCR models; skips without them.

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

/// The document's JSON and Markdown.
fn convert(converter: DocumentConverter) -> (Value, String) {
    let path = repo_root().join("tests/data/pdf/sources/2305.03393v1-pg9.pdf");
    let doc = converter
        .convert(SourceDocument::from_file(&path).expect("fixture"))
        .expect("converts")
        .document;
    (
        serde_json::from_str(&doc.export_to_json()).unwrap(),
        doc.export_to_markdown(),
    )
}

#[test]
fn keep_table_regions_adds_the_empty_tables_beside_the_words() {
    if !ml_stack_ready() {
        eprintln!("skipping: needs the layout and OCR models");
        return;
    }
    let (plain, plain_md) = convert(DocumentConverter::new().no_table_former(true));
    assert!(plain["tables"].as_array().unwrap().is_empty());
    let (kept, kept_md) = convert(
        DocumentConverter::new()
            .no_table_former(true)
            .keep_table_regions(true),
    );
    let tables = kept["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 1, "the page's one table region: {tables:?}");
    let table = &tables[0];
    assert_eq!(table["label"], "table");
    let prov = &table["prov"][0];
    assert_eq!(prov["page_no"], 1);
    // docling's box for the region is l=139 t=455 r=475 b=322 (bottom-left).
    let bbox = &prov["bbox"];
    let (l, r) = (bbox["l"].as_f64().unwrap(), bbox["r"].as_f64().unwrap());
    assert!(
        (120.0..160.0).contains(&l) && (455.0..495.0).contains(&r),
        "{bbox}"
    );
    assert!(
        table["data"]["table_cells"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "no structure: {}",
        table["data"]
    );
    // The words stay text items, and the Markdown is `no_table_former`'s.
    assert_eq!(
        kept["texts"].as_array().unwrap().len(),
        plain["texts"].as_array().unwrap().len()
    );
    assert_eq!(kept_md, plain_md);
    // Without `no_table_former` the flag changes nothing: TableFormer (or
    // the grid, without its model) builds the table.
    let (structured, _) = convert(DocumentConverter::new().keep_table_regions(true));
    let (default, _) = convert(DocumentConverter::new());
    assert_eq!(structured["tables"], default["tables"]);
}
