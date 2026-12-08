//! The legacy Word reader's run structure, as docling reads a `.doc` through
//! its `.docx` save (`MsWordDocumentBackend` converts it with LibreOffice
//! first). The fixtures are LibreOffice 24.2 saves of small RTF documents;
//! their `.docx` saves convert to exactly what is asserted here.
//!
//! * #1347: a paragraph of mixed formatting is an `inline` group of text
//!   items, each with its `formatting` and `hyperlink`, not one text item
//!   with the Markdown markers baked in; the Markdown is unchanged.
//! * #1348: Hidden text (`sprmCFVanish`, on the run, its character style or
//!   its paragraph style) is out of the default export — a hidden run of a
//!   shown paragraph is dropped, a fully hidden paragraph goes to the
//!   `invisible` layer, one in a table cell is cut out.

use docling::{DocumentConverter, SourceDocument};
use serde_json::Value;
use std::path::PathBuf;

fn convert(name: &str) -> docling::DoclingDocument {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/doc/sources")
        .join(name);
    DocumentConverter::new()
        .convert(SourceDocument::from_file(path).unwrap())
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .document
}

/// `(content_layer, text, the set formatting flags, hyperlink, parent)` of
/// every text item.
fn texts(doc: &docling::DoclingDocument) -> Vec<(String, String, String, Option<String>, String)> {
    let json: Value = serde_json::from_str(&doc.export_to_json()).unwrap();
    json["texts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            let flags = ["bold", "italic", "underline", "strikethrough"]
                .into_iter()
                .filter(|k| t["formatting"][k] == Value::Bool(true))
                .collect::<Vec<_>>()
                .join(",");
            (
                t["content_layer"].as_str().unwrap().to_string(),
                t["text"].as_str().unwrap().to_string(),
                flags,
                t["hyperlink"].as_str().map(str::to_string),
                t["parent"]["$ref"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn item(
    layer: &str,
    text: &str,
    flags: &str,
    link: Option<&str>,
    parent: &str,
) -> (String, String, String, Option<String>, String) {
    (
        layer.into(),
        text.into(),
        flags.into(),
        link.map(str::to_string),
        parent.into(),
    )
}

#[test]
fn mixed_formatting_is_an_inline_group_of_formatted_runs() {
    let doc = convert("doc_run_formatting.doc");
    assert_eq!(
        texts(&doc),
        [
            item("body", "Call ", "", None, "#/groups/0"),
            item("body", "Smith", "bold", None, "#/groups/0"),
            item("body", " on ", "", None, "#/groups/0"),
            item("body", "Monday", "italic", None, "#/groups/0"),
            item("body", ".", "", None, "#/groups/0"),
            item("body", "See ", "", None, "#/groups/1"),
            item(
                "body",
                "the link",
                "",
                Some("https://example.org/x"),
                "#/groups/1"
            ),
            item("body", " here.", "", None, "#/groups/1"),
            item("body", "All bold.", "bold", None, "#/body"),
            item(
                "body",
                "Plain paragraph with a_snake and <angle> & co.",
                "",
                None,
                "#/body"
            ),
        ]
    );
    let json: Value = serde_json::from_str(&doc.export_to_json()).unwrap();
    for g in json["groups"].as_array().unwrap() {
        assert_eq!(g["label"], "inline");
        assert_eq!(g["parent"]["$ref"], "#/body");
    }
    // The Markdown is what it was, and what the `.docx` save gives.
    assert_eq!(
        doc.export_to_markdown(),
        "Call **Smith** on *Monday*.\n\nSee [the link](https://example.org/x) here.\n\n\
         **All bold.**\n\nPlain paragraph with a\\_snake and &lt;angle&gt; &amp; co.\n"
    );
}

#[test]
fn hidden_text_is_left_out_or_invisible() {
    let doc = convert("doc_hidden_text.doc");
    assert_eq!(
        texts(&doc),
        [
            item("body", "Date: 2026-11-25", "", None, "#/body"),
            item("invisible", "Hidden paragraph", "bold", None, "#/body"),
            item(
                "invisible",
                "Paragraph in a hidden style.",
                "",
                None,
                "#/body"
            ),
            item("body", "Shown text.", "", None, "#/body"),
            item("body", "Visible paragraph.", "", None, "#/body"),
        ]
    );
    assert_eq!(
        doc.export_to_markdown(),
        "Date: 2026-11-25\n\nShown text.\n\n| Cell one   |    |\n|------------|----|\n\n\
         Visible paragraph.\n"
    );
}
