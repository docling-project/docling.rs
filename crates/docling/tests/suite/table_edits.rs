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

/// The table cells of a document's JSON, with every `bbox` taken out and
/// returned apart: `(table, start row, start column) → [l, t, r, b]`.
fn take_cell_boxes(json: &mut serde_json::Value) -> Vec<((usize, usize, usize), [f64; 4])> {
    fn take(cell: &mut serde_json::Value) -> Option<((usize, usize), [f64; 4])> {
        let cell = cell.as_object_mut()?;
        let bbox = cell.remove("bbox")?;
        let at = |key: &str| cell[key].as_u64().expect(key) as usize;
        let side = |key: &str| bbox[key].as_f64().expect(key);
        Some((
            (at("start_row_offset_idx"), at("start_col_offset_idx")),
            ["l", "t", "r", "b"].map(side),
        ))
    }
    let mut out = Vec::new();
    for (t, table) in json["tables"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        let data = &mut table["data"];
        for cell in data["table_cells"].as_array_mut().unwrap() {
            out.extend(take(cell).map(|((r, c), b)| ((t, r, c), b)));
        }
        // The grid repeats each cell at every position it covers.
        for cell in data["grid"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .flat_map(|row| row.as_array_mut().unwrap())
        {
            take(cell);
        }
    }
    out
}

/// A box set on a cell through `tables_mut()` (`Table::set_cell_bbox`,
/// #1427) is in the JSON of a tree-backed document — the one export that
/// writes a cell's geometry, and one that reads the tree's copy of the
/// table. Nothing else moves: the tree's table keeps the spans and header
/// roles its structure overlay says, which a bare `set_cell_bbox` on a table
/// without first-class cells would have flattened to 1×1 body cells.
#[test]
fn a_cell_box_set_on_a_tree_backed_document_is_in_its_json() {
    let html = "<p>Before.</p><table><tr><td>other</td></tr></table>\
                <table><tr><th colspan=\"2\">Wide head</th><th>Head</th></tr>\
                <tr><th>row</th><td rowspan=\"2\">tall</td><td>x</td></tr>\
                <tr><th>row2</th><td>y</td></tr></table>";
    let docx = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data/docx/sources/word_tables.docx");
    let docs = [
        ("html", convert("boxes.html", InputFormat::Html, html), 1),
        (
            "docx",
            DocumentConverter::new()
                .convert(SourceDocument::from_file(&docx).expect("the fixture"))
                .expect("conversion")
                .document,
            0,
        ),
    ];
    for (name, mut doc, which) in docs {
        assert!(doc.tree.is_some(), "{name}");
        let before = exports(&doc);
        let mut json_before: serde_json::Value =
            serde_json::from_str(&doc.export_to_json()).unwrap();
        assert!(
            take_cell_boxes(&mut json_before).is_empty(),
            "{name}: no geometry yet"
        );

        let table = doc.tables_mut().nth(which).expect("the table");
        // Two cells, the second through a position its span covers.
        assert!(table.set_cell_bbox(0, 0, [10.0, 20.0, 110.0, 40.0]));
        let last = (table.rows.len() - 1, table.rows[0].len() - 1);
        assert!(table.set_cell_bbox(last.0, last.1, [1.5, 2.5, 3.5, 4.5]));
        let anchor = table
            .cell_at(last.0, last.1)
            .map_or(last, |c| (c.start_row, c.start_col));

        let mut json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        let boxes = take_cell_boxes(&mut json);
        assert_eq!(
            boxes,
            [
                ((which, 0, 0), [10.0, 20.0, 110.0, 40.0]),
                ((which, anchor.0, anchor.1), [1.5, 2.5, 3.5, 4.5]),
            ],
            "{name}"
        );
        assert_eq!(json, json_before, "{name}: only the boxes were added");
        for ((kind, was), (_, now)) in before.iter().zip(exports(&doc)) {
            if *kind != "json" {
                assert_eq!(*was, now, "{name} {kind}");
            }
        }

        // A box replaced, and the cell's text fixed in the same pass.
        let table = doc.tables_mut().nth(which).unwrap();
        assert!(table.set_cell_bbox(0, 0, [11.0, 21.0, 111.0, 41.0]));
        assert!(table.set_cell_text(0, 0, "ZZBOXEDZZ"));
        let out = doc.export_to_json();
        let mut json: serde_json::Value = serde_json::from_str(&out).unwrap();
        let boxes = take_cell_boxes(&mut json);
        assert_eq!(
            boxes[0],
            ((which, 0, 0), [11.0, 21.0, 111.0, 41.0]),
            "{name}"
        );
        assert_eq!(boxes.len(), 2, "{name}");
        assert!(out.contains("ZZBOXEDZZ"), "{name}");
        assert!(doc.export_to_markdown().contains("ZZBOXEDZZ"), "{name}");
    }
}

/// `for t in doc.tables_mut()` edits show in the public `doc.tree` field's
/// own table items, `item_tree()`, and every export without needing a
/// `nodes_mut()` materialization in between.
#[test]
fn a_loop_through_tables_mut_updates_the_public_tree_field_too() {
    let mut doc = convert(
        "loop.html",
        InputFormat::Html,
        "<p>Intro.</p><table><tr><th>K</th><th>V</th></tr>\
         <tr><td>row1</td><td>OLDCELL</td></tr></table><p>End.</p>",
    );
    for t in doc.tables_mut() {
        assert!(t.set_cell_text(1, 1, "LOOPEDCELL"));
    }
    // Read `doc.tree` directly, before any method could rebuild anything.
    let tree = doc.tree.as_ref().expect("tree kept on document");
    assert!(tree.body_tables().iter().any(|&id| {
        matches!(&tree.items[id].kind, docling_core::tree::TreeKind::Table { table, .. } if table.cell_text(1, 1) == Some("LOOPEDCELL"))
    }));
    let item_tree = doc.item_tree().expect("item tree");
    assert!(item_tree.items.iter().any(|i| {
        matches!(&i.kind, docling_core::tree::TreeKind::Table { table, .. } if table.cell_text(1, 1) == Some("LOOPEDCELL"))
    }));
    for (kind, out) in exports(&doc) {
        assert!(out.contains("LOOPEDCELL"), "{kind} lacks edit: {out}");
        assert!(!out.contains("OLDCELL"), "{kind} kept old text: {out}");
    }
}
