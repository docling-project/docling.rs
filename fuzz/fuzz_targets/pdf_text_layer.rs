//! Fuzzes pure-Rust PDF repair inspection and text-layer conversion
//! (`DocumentConverter` with `TextLayerOnly::On`), plus post-conversion oracles.

#![no_main]

use docling::{ConversionError, DocumentConverter, InputFormat, SourceDocument, TextLayerOnly};
use docling_fuzz::{oracles, MAX_INPUT_BYTES};
use libfuzzer_sys::{fuzz_target, Corpus};

fuzz_target!(|data: &[u8]| -> Corpus {
    if data.is_empty() || data.len() > MAX_INPUT_BYTES {
        return Corpus::Reject;
    }

    // 1. Repair inspection probe.
    let _ = docling_pdf::try_pdf_repairs(data, Some(16 * 1024 * 1024));

    // 2. Full converter facade (text-layer-only, pure Rust).
    // With `pdf-text`, this already runs `convert_text_layer_pages_unfiltered`
    // and confidence scoring, so avoid parsing & running oracles twice.
    let source = SourceDocument::from_bytes("fuzz.pdf", InputFormat::Pdf, data.to_vec());
    let converter = DocumentConverter::new().text_layer_only(TextLayerOnly::On);
    let result = converter.convert(source);
    assert!(
        !matches!(result, Err(ConversionError::Panic(_))),
        "backend panicked while converting fuzz.pdf: {result:?}"
    );
    if let Ok(result) = result {
        oracles::verify_post_conversion_chain(&result.document, data.len());
    }
    Corpus::Keep
});
