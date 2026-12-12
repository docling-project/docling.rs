//! #1370: a spreadsheet printed to PDF — outlined, filled blocks, no ruling
//! lines, a value column standing apart from the labels
//! (`tests/fixtures/table_as_picture/cost_breakdown.pdf`). The default int8
//! layout graph read every block as a picture (its table proposals scored
//! just under 0.5), so the page's figures became picture children and the
//! Markdown held only `<!-- image -->`. A page whose numeric cells are
//! mostly buried in table-like pictures now re-runs on the fp32 graph,
//! docling's own model, which keeps the value columns as tables. Needs the
//! models; skips without them so CI without models stays green.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use docling::{DocumentConverter, SourceDocument};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn ml_stack_ready() -> bool {
    let root = repo_root();
    let models_ready = ["layout_heron.onnx", "ocr_rec.onnx", "ppocr_keys_v1.txt"]
        .iter()
        .all(|m| root.join(".models").join(m).exists())
        && root.join(".models/tableformer").exists();
    models_ready && std::env::set_current_dir(&root).is_ok()
}

/// The distinct thousands-grouped figures (`240,891`) in `md`.
fn figures(md: &str) -> BTreeSet<String> {
    md.split(|c: char| !(c.is_ascii_digit() || c == ','))
        .map(|w| w.trim_matches(','))
        .filter(|w| {
            let groups: Vec<&str> = w.split(',').collect();
            groups.len() > 1
                && (1..=3).contains(&groups[0].len())
                && groups[1..].iter().all(|g| g.len() == 3)
        })
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_spreadsheet_page_keeps_its_figures() {
    if !ml_stack_ready() {
        eprintln!("skipping: models not found");
        return;
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/table_as_picture/cost_breakdown.pdf");
    let doc = DocumentConverter::new()
        .no_ocr(true)
        .convert(SourceDocument::from_file(path).expect("fixture"))
        .expect("conversion")
        .document;
    let md = doc.export_to_markdown();
    let found = figures(&md);
    // 30 figures on the page: the six block totals and 24 item values reach
    // the value-column tables; a few labels' blocks may stay pictures (as in
    // docling, whose own scores sit at the threshold here too).
    assert!(found.len() >= 20, "only {} figures: {md}", found.len());
    assert!(found.contains("4,512,300"), "{md}");
}
