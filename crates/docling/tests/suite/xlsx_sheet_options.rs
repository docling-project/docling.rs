//! #1640: docling's two workbook options — `gap_tolerance`
//! (`MsExcelBackendOptions`) and the sheet names as `##` headings
//! (docling-core's `MsExcelMarkdownDocSerializer`). Both are off by default,
//! where the output stays docling's default.

use docling::{DocumentConverter, SourceDocument};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn json(converter: &DocumentConverter, path: &Path) -> serde_json::Value {
    let source = SourceDocument::from_file(path).unwrap();
    let doc = converter.convert(source).unwrap().document;
    serde_json::from_str(&doc.export_to_json()).unwrap()
}

/// docling's `test_gap_tolerance_comparison` and the table counts its
/// backend gives `xlsx_07_gap_tolerance_.xlsx`: 15 tables at tolerance 0,
/// 2 at 1, 1 at 2; at 1 the "Rated system voltage" table reaches back over
/// the empty column B to the "1" in column A.
#[test]
fn gap_tolerance_joins_tables_across_empty_rows_and_columns() {
    let path = root().join("tests/data/xlsx/sources/xlsx_07_gap_tolerance_.xlsx");
    let mut start_cols = Vec::new();
    for (gap, want) in [(0, 15), (1, 2), (2, 1)] {
        let doc = json(&DocumentConverter::new().gap_tolerance(gap), &path);
        let tables = doc["tables"].as_array().unwrap();
        assert_eq!(tables.len(), want, "gap_tolerance={gap}");
        let voltage = tables
            .iter()
            .find(|t| {
                (t["data"]["table_cells"].as_array().unwrap())
                    .iter()
                    .any(|c| c["text"] == "Rated system voltage")
            })
            .expect("the 'Power system' table");
        start_cols.push(voltage["prov"][0]["bbox"]["l"].as_f64().unwrap());
    }
    assert_eq!(start_cols[..2], [2.0, 0.0]);
}

/// The groundtruth files upstream writes with `export_to_markdown()`.
const PLAIN_GROUNDTRUTH: &[&str] = &[
    "xlsx_chart_sheet.xlsx",
    "xlsx_empty_merge_before_data.xlsx",
    "xlsx_merged_range.xlsx",
];

/// With the sheet headings on, the Markdown's headings are those of
/// upstream's own XLSX groundtruth — `MsExcelMarkdownDocSerializer`'s, one
/// per visible sheet, in order — on every workbook of the corpus; without
/// them there is none. (The tables differ in their padding: the
/// groundtruth is written with docling-core's `compact_tables=True`.)
#[test]
fn sheet_headings_give_upstreams_excel_markdown() {
    let dir = root().join("tests/data/xlsx");
    let headings = |md: &str| -> Vec<String> {
        md.lines()
            .filter(|l| l.starts_with("## "))
            .map(str::to_string)
            .collect()
    };
    let mut checked = 0;
    let mut failures = Vec::new();
    for entry in std::fs::read_dir(dir.join("groundtruth")).unwrap() {
        let path = entry.unwrap().path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(source) = name.strip_suffix(".md") else {
            continue;
        };
        // Written by upstream tests that export with the default serializer.
        if PLAIN_GROUNDTRUTH.contains(&source) {
            continue;
        }
        let want = headings(&std::fs::read_to_string(&path).unwrap());
        let convert = |converter: DocumentConverter| {
            let source = SourceDocument::from_file(dir.join("sources").join(source)).unwrap();
            converter
                .convert(source)
                .unwrap()
                .document
                .export_to_markdown()
        };
        let got = headings(&convert(DocumentConverter::new().sheet_headings(true)));
        if got != want {
            failures.push(format!("{source}: want {want:?}, got {got:?}"));
        }
        let plain = convert(DocumentConverter::new());
        assert!(
            headings(&plain).is_empty(),
            "{source}: a heading without the option"
        );
        checked += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(checked >= 14, "{checked} workbooks");
}
