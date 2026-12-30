//! #1625 / #1626 / #1628 (deliberate divergences from docling, which reads
//! all three as it reads plain text): a table cell that is nothing but a
//! link keeps its address, a `Caption` paragraph right above a table is the
//! table's caption, and a comment on a plain cell is linked from the cell's
//! item, so the Pandoc export writes it.

use std::path::Path;

use docling::{DocumentConverter, SourceDocument};
use docling_core::pandoc::{to_pandoc, PandocExportOptions};
use serde_json::Value;

fn convert() -> docling_core::DoclingDocument {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/docx/sources/docx_table_cell_links_captions_comments.docx");
    DocumentConverter::new()
        .convert(SourceDocument::from_file(&path).expect("fixture"))
        .expect("convert")
        .document
}

fn pandoc_tables(doc: &docling_core::DoclingDocument) -> Vec<Value> {
    let (text, _) = to_pandoc(doc, &PandocExportOptions::default()).expect("pandoc");
    let ast: Value = serde_json::from_str(&text).unwrap();
    ast["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["t"] == "Table")
        .cloned()
        .collect()
}

#[test]
fn a_link_filling_a_cell_keeps_its_address() {
    let doc = convert();
    let md = doc.export_to_markdown();
    assert!(
        md.contains("| [Portal Specification Link](https://example.org/table-cell-doc) "),
        "{md}"
    );
    let tables = pandoc_tables(&doc);
    let first = serde_json::to_string(&tables[0]).unwrap();
    assert!(
        first.contains(r#""t":"Link""#) && first.contains("https://example.org/table-cell-doc"),
        "{first}"
    );
}

#[test]
fn a_caption_paragraph_above_a_table_is_its_caption() {
    let doc = convert();
    let json: Value = serde_json::from_str(&doc.export_to_json()).unwrap();
    let tables = json["tables"].as_array().unwrap();
    let captioned: Vec<usize> = (0..tables.len())
        .filter(|&i| !tables[i]["captions"].as_array().unwrap().is_empty())
        .collect();
    // The formatted caption, the plain one; not the table after an
    // ordinary paragraph, nor the first and the commented one.
    assert_eq!(captioned, vec![1, 3], "{tables:#?}");
    let html = doc.export_to_html();
    assert!(html.contains("<caption>"), "{html}");
    assert!(
        html.contains("Table 2: a plain caption</div></caption>"),
        "{html}"
    );
    // The caption that belongs to no table stays a paragraph.
    let loose = json["texts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["text"] == "Figure 9: nothing follows")
        .unwrap();
    assert_eq!(loose["label"], "text");

    let tables = pandoc_tables(&doc);
    let caption = |i: usize| serde_json::to_string(&tables[i]["c"][1]).unwrap();
    assert_eq!(caption(0), "[null,[]]");
    assert!(
        caption(1).contains("https://example.org/caption") && caption(1).contains("Multi-run"),
        "{}",
        caption(1)
    );
    assert_eq!(caption(2), "[null,[]]");
    assert!(caption(3).contains(r#""plain""#), "{}", caption(3));
}

#[test]
fn a_comment_on_a_plain_cell_is_linked() {
    let doc = convert();
    let json: Value = serde_json::from_str(&doc.export_to_json()).unwrap();
    let alpha = json["texts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["text"] == "Alpha")
        .expect("the cell's text item");
    assert_eq!(
        alpha["comments"].as_array().map(Vec::len),
        Some(1),
        "{alpha}"
    );
    let tables = pandoc_tables(&doc);
    let last = serde_json::to_string(tables.last().unwrap()).unwrap();
    assert!(
        last.contains("comment-start") && last.contains("Check"),
        "{last}"
    );
}
