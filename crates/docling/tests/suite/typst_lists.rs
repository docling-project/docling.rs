//! The Typst export numbers a list as the document does (#1538): Typst
//! counts `+` items 1, 2, 3 on its own, whatever the marker was, and reads
//! lists in a row as one.

use std::path::Path;

use docling::{DocumentConverter, SourceDocument};

fn typst(fixture: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(fixture);
    DocumentConverter::new()
        .convert(SourceDocument::from_file(&path).unwrap())
        .unwrap()
        .document
        .export_to_typst()
}

#[test]
fn letters_and_roman_numbers_with_their_start() {
    let own = "crates/docling/tests/data";
    for fixture in [
        "docx/sources/pandoc_ordered_lists.docx",
        "odf/sources/pandoc_ordered_lists.odt",
    ] {
        let out = typst(&format!("{own}/{fixture}"));
        for want in [
            "#enum(\n  numbering: \"a)\",\n  [First alpha item],",
            "#enum(\n  numbering: \"i.\",\n  start: 3,\n  [Third roman item],",
            "#enum(\n  numbering: \"(1)\",\n  start: 3,\n  [Third parenthesized item],",
        ] {
            assert!(out.contains(want), "{fixture}: {want}\n{out}");
        }
    }
}

#[test]
fn restarts_and_multilevel_numbers() {
    let out = typst("tests/data/docx/sources/docx_lists.docx");
    for want in [
        // Two lists in a row, each starting at 1.
        "\n\n1. Single item of a new list\n\n1. Single item of a new list\n",
        "  #enum(\n    numbering: n => (\"2.1.\", \"2.2.\").at(n - 1),\n    [Market Stops\n",
    ] {
        assert!(out.contains(want), "{want}\n{out}");
    }
    // A list that goes on after a table.
    let out = typst("tests/data/docx/sources/docx_list_resumed_after_table.docx");
    assert!(out.contains("\n3. Item after the table"), "{out}");
}
