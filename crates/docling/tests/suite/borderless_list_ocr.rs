//! A list without rules under `force_full_page_ocr`: the layout model finds no
//! table in it, so every cell is a text of its own, and the ink boxes OCR
//! reads them at differ in height — `Workshop` reaches below `Denis`. Rows came
//! apart and were read into each other. They read as the page's own text layer
//! does now (`reading_order::level_rows`). Needs the models; skips without them
//! so CI without models stays green.

use std::path::{Path, PathBuf};

use docling::InputFormat;
use docling::{DocumentConverter, SourceDocument};

const NAMES: [&str; 14] = [
    "Alma", "Boris", "Clara", "Denis", "Erika", "Felix", "Gita", "Henrik", "Irina", "Jonas",
    "Karla", "Leo", "Mona", "Nils",
];
const PLACES: [&str; 6] = ["Gate", "Desk", "Archive", "Workshop", "Kitchen", "Garden"];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn ml_stack_ready() -> bool {
    let root = repo_root();
    let models_ready = [
        "layout_heron.onnx",
        "ocr_rec.onnx",
        "ppocr_keys_v1.txt",
        "ocr_det.onnx",
    ]
    .iter()
    .all(|m| root.join(".models").join(m).exists());
    models_ready && std::env::set_current_dir(&root).is_ok()
}

/// The cells of the list, row by row.
fn rows() -> Vec<[String; 5]> {
    (0..14)
        .map(|i| {
            [
                NAMES[i].to_string(),
                PLACES[i % 6].to_string(),
                NAMES[(i * 5 + 3) % 14].to_string(),
                PLACES[(i * 5 + 2) % 6].to_string(),
                format!("{}:30", 7 + i % 5),
            ]
        })
        .collect()
}

/// A one-page PDF of the list, each cell its own text show.
fn write_pdf() -> Vec<u8> {
    let mut stream = String::from("BT /F1 16 Tf 54 730 Td (Shift plan) Tj ET\n");
    for (i, row) in rows().iter().enumerate() {
        for (k, cell) in row.iter().enumerate() {
            let (x, y) = (54 + 97 * k, 700 - 20 * i);
            stream.push_str(&format!("BT /F1 10.5 Tf {x} {y} Td ({cell}) Tj ET\n"));
        }
    }
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
             /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_string(),
        format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn words(force_ocr: bool) -> Vec<String> {
    DocumentConverter::new()
        .force_full_page_ocr(force_ocr)
        .convert(SourceDocument::from_bytes(
            "list.pdf",
            InputFormat::Pdf,
            write_pdf(),
        ))
        .expect("conversion")
        .document
        .export_to_markdown()
        .split_whitespace()
        .filter(|w| !w.starts_with('#'))
        .map(str::to_string)
        .collect()
}

#[test]
fn a_list_without_rules_reads_row_by_row_under_forced_ocr() {
    if !ml_stack_ready() {
        eprintln!("skipping: models not found");
        return;
    }
    let mut want = vec!["Shift".to_string(), "plan".to_string()];
    want.extend(rows().into_iter().flatten());
    assert_eq!(words(false), want, "the text layer");
    assert_eq!(words(true), want, "forced OCR");
}
