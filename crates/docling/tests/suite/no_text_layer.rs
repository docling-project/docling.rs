//! #1277: a PDF converted without OCR that yields no text is one typed
//! error — `ConversionError::no_text_layer()` — in the `pdf-text` build and
//! in the `pdf` build with `text_layer_only(TextLayerOnly::On)` alike. Run
//! in both: `cargo test -p docling --test suite no_text_layer::` and
//! `... --no-default-features --features pdf-text`.

use docling::{DocumentConverter, InputFormat, SourceDocument, TextLayerOnly};
use std::path::Path;

fn fixture(rel: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(rel),
    )
    .unwrap()
}

fn convert(bytes: Vec<u8>) -> Result<docling::ConversionResult, docling::ConversionError> {
    DocumentConverter::new()
        .text_layer_only(TextLayerOnly::On)
        .convert(SourceDocument::from_bytes("t.pdf", InputFormat::Pdf, bytes))
}

/// A one-page PDF with no content stream at all: blank.
fn blank_pdf() -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>",
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for o in offsets {
        pdf.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

#[test]
fn image_only_and_blank_pdfs_are_the_typed_error() {
    for (name, bytes) in [
        (
            "image-only",
            fixture("tests/data/scanned/sources/ocr_test_raster.pdf"),
        ),
        ("blank", blank_pdf()),
    ] {
        let err = match convert(bytes) {
            Ok(r) => panic!("{name}: {:?}", r.document.nodes()),
            Err(e) => e,
        };
        assert!(err.no_text_layer().is_some(), "{name}: {err}");
        assert!(
            err.encryption().is_none() && err.limit().is_none(),
            "{name}"
        );
        assert!(
            err.to_string()
                .starts_with("parse error: PDF has no embedded text layer (scanned/image-only?); "),
            "{name}: {err}"
        );
    }
}

#[test]
fn text_and_unreadable_pdfs_are_not_it() {
    let ok = convert(fixture("tests/data/pdf/sources/code_and_formula.pdf")).unwrap();
    assert!(!ok.document.nodes().is_empty());
    let err = convert(b"%PDF-1.4\n%%EOF".to_vec()).err().unwrap();
    assert!(err.no_text_layer().is_none(), "{err}");
}
