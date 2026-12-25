//! An edit made through `DoclingDocument::tables_mut` shows in every export
//! (#1426). The flat nodes and the item tree each hold a copy of a table; the
//! edit lands in the nodes' copy, and the exports that read the tree — JSON,
//! HTML, Pandoc, DocLang — kept printing the old text for every backend that
//! builds a tree (HTML, DOCX, Markdown, …), silently. The PDF pipeline, which
//! builds none, was the only case the API's own test covered.

use docling::{DocumentConverter, InputFormat, SourceDocument};
use docling_core::DoclingDocument;

fn convert(name: &str, format: InputFormat, text: &str) -> DoclingDocument {
    DocumentConverter::new()
        .convert(SourceDocument::from_bytes(
            name,
            format,
            text.as_bytes().to_vec(),
        ))
        .expect("conversion")
        .document
}

/// Every export of `doc`, by name.
fn exports(doc: &DoclingDocument) -> Vec<(&'static str, String)> {
    vec![
        ("markdown", doc.export_to_markdown()),
        ("json", doc.export_to_json()),
        ("html", doc.export_to_html()),
        ("doclang", doc.export_to_doclang()),
        ("pandoc", doc.export_to_pandoc_json()),
        ("latex", doc.export_to_latex()),
        ("text", doc.export_to_text()),
    ]
}

fn assert_edit_everywhere(doc: &DoclingDocument, old: &str, new: &str) {
    for (kind, out) in exports(doc) {
        assert!(
            out.contains(new),
            "{kind} lacks the edited text {new:?}:\n{out}"
        );
        assert!(
            !out.contains(old),
            "{kind} still has the old text {old:?}:\n{out}"
        );
    }
}

#[test]
fn an_edited_cell_shows_in_every_export_of_a_tree_backed_document() {
    let cases: [(&str, InputFormat, &str); 2] = [
        (
            "t.html",
            InputFormat::Html,
            "<h1>Report</h1><table><tr><th>Year</th><th>Total</th></tr>\
             <tr><td>2024</td><td>WRONGVALUE</td></tr></table><p>After.</p>",
        ),
        (
            "t.md",
            InputFormat::Md,
            "# Report\n\n| Year | Total |\n|------|-------|\n| 2024 | WRONGVALUE |\n\nAfter.\n",
        ),
    ];
    for (name, format, text) in cases {
        let mut doc = convert(name, format, text);
        assert!(
            doc.tree.is_some(),
            "{name}: the backend builds an item tree"
        );
        let before = exports(&doc);
        let table = doc.tables_mut().next().expect("a table");
        assert_eq!(table.cell_text(1, 1), Some("WRONGVALUE"), "{name}");
        // The usual shape of a repair: the reference outlives the call.
        assert!(table.set_cell_text(1, 1, "FIXEDVALUE"));
        assert_edit_everywhere(&doc, "WRONGVALUE", "FIXEDVALUE");
        // Nothing else moved: the outputs differ in that one word.
        for ((kind, was), (_, now)) in before.iter().zip(exports(&doc)) {
            assert_eq!(
                was.replace("WRONGVALUE", "FIXEDVALUE"),
                now,
                "{name} {kind}"
            );
        }
        // A second edit, and one that restores the first.
        let table = doc.tables_mut().next().unwrap();
        table.set_cell_text(1, 0, "2025");
        table.set_cell_text(1, 1, "WRONGVALUE");
        for (kind, out) in exports(&doc) {
            assert!(
                out.contains("2025") && !out.contains("2024"),
                "{name} {kind}"
            );
            assert!(
                out.contains("WRONGVALUE") && !out.contains("FIXEDVALUE"),
                "{name} {kind}"
            );
        }
    }
}

/// The same on a DOCX — the format the repair API meets most after PDF —
/// through `update_cell_by_bbox`'s sibling, a plain grid position.
#[test]
fn an_edited_docx_cell_shows_in_every_export() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data/docx/sources/word_tables.docx");
    let mut doc = DocumentConverter::new()
        .convert(SourceDocument::from_file(&path).expect("the fixture"))
        .expect("conversion")
        .document;
    assert!(doc.tree.is_some());
    let table = doc.tables_mut().next().expect("a table");
    let old = table.cell_text(1, 0).expect("a cell").to_string();
    assert!(!old.is_empty());
    let occurrences = |out: &str, word: &str| out.matches(word).count();
    let before: Vec<usize> = exports(&doc)
        .iter()
        .map(|(_, o)| occurrences(o, &old))
        .collect();
    doc.tables_mut()
        .next()
        .unwrap()
        .set_cell_text(1, 0, "ZZEDITEDZZ");
    for ((kind, out), had) in exports(&doc).into_iter().zip(before) {
        assert!(out.contains("ZZEDITEDZZ"), "{kind} lacks the edit");
        // (Pandoc's AST splits the cell into words: no occurrence to lose.)
        assert!(
            had == 0 || occurrences(&out, &old) < had,
            "{kind} still has every {old:?}"
        );
    }
}

/// With several tables, the edit lands in the table it was made in — a
/// nested table and a furniture one are not top-level tables on either side.
#[test]
fn the_edit_lands_in_the_table_it_was_made_in() {
    let html = "<table><tr><td>a1</td><td>a2</td></tr></table>\
                <p>between</p>\
                <table><tr><td>b1</td><td><table><tr><td>inner1</td><td>inner2</td></tr></table></td></tr></table>\
                <table><tr><td>c1</td><td>c2</td></tr></table>";
    let mut doc = convert("three.html", InputFormat::Html, html);
    let count = doc.tables().count();
    let last = doc.tables_mut().nth(count - 1).unwrap();
    assert_eq!(last.cell_text(0, 0), Some("c1"));
    last.set_cell_text(0, 0, "EDITED");
    for (kind, out) in exports(&doc) {
        assert!(
            out.contains("EDITED") && !out.contains("c1"),
            "{kind}:\n{out}"
        );
        for kept in ["a1", "a2", "b1", "inner1", "c2"] {
            assert!(out.contains(kept), "{kind} lost {kept}:\n{out}");
        }
    }
}

/// A cell that held more than text (a list) is the plain cell of the new
/// text afterwards: the items of its old content are gone from the JSON, not
/// left behind under the table.
#[test]
fn an_edited_rich_cell_becomes_a_plain_one() {
    let html = "<table><tr><td>plain</td><td><ul><li>OLDITEM one</li><li>OLDITEM two</li></ul></td></tr></table>";
    let mut doc = convert("rich.html", InputFormat::Html, html);
    assert!(
        doc.export_to_json().contains("rich_cell_group"),
        "the fixture's cell is rich"
    );
    doc.tables_mut()
        .next()
        .unwrap()
        .set_cell_text(0, 1, "REPLACED");
    for (kind, out) in exports(&doc) {
        assert!(out.contains("REPLACED"), "{kind}:\n{out}");
        assert!(
            !out.contains("OLDITEM"),
            "{kind} still has the old content:\n{out}"
        );
    }
    assert!(!doc.export_to_json().contains("rich_cell_group"));
}

/// Asking for the tables without changing them changes nothing.
#[test]
fn looking_at_the_tables_leaves_the_exports_alone() {
    let html = "<table><tr><td>R&amp;D <b>bold</b></td><td><ul><li>x</li></ul></td></tr></table>";
    let mut doc = convert("same.html", InputFormat::Html, html);
    let before = exports(&doc);
    assert_eq!(doc.tables_mut().count(), 1);
    assert_eq!(before, exports(&doc));
}
