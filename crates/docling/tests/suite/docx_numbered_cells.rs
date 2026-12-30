//! #1611: a plain DOCX table cell numbered by a Word list keeps its number
//! (`1.`, `2.`), as Word and LibreOffice show it — docling reads the cell
//! with python-docx's `cell.text` and leaves the column empty (a deliberate
//! divergence). The counter goes on across the cells and into the list
//! after the table.

use std::path::Path;

use docling::{DocumentConverter, SourceDocument};

#[test]
fn a_numbered_cell_keeps_its_number() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/docx/sources/docx_numbered_cells.docx");
    let doc = DocumentConverter::new()
        .convert(SourceDocument::from_file(&path).expect("fixture"))
        .expect("convert")
        .document;
    let md = doc.export_to_markdown();
    for row in [
        "| 1.         | Apple",
        "| 2.         | Pear",
        "| 3. checked | Plum",
    ] {
        assert!(md.contains(row), "{row:?} in\n{md}");
    }
    assert!(md.contains("\n4. Next item"), "{md}");

    let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
    let cells = json["tables"][0]["data"]["table_cells"].as_array().unwrap();
    let texts: Vec<&str> = cells.iter().map(|c| c["text"].as_str().unwrap()).collect();
    assert!(texts.contains(&"1.") && texts.contains(&"2."), "{texts:?}");
}
