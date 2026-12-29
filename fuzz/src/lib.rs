pub mod byte_reader;
pub mod oracles;

use docling::{ConversionError, DocumentConverter, InputFormat, SourceDocument, TextLayerOnly};
use libfuzzer_sys::Corpus;

use crate::byte_reader::ByteReader;

/// Hard per-input cap (128 KiB) across all fuzz targets.
pub const MAX_INPUT_BYTES: usize = 128 * 1024;

/// Converts `payload` as `format` in pure-Rust text-layer-only mode, asserting
/// that no backend panic occurred and running the shared post-conversion oracles
/// on `Ok`.
///
/// Typed `Err(ConversionError)` rejections are expected for malformed inputs;
/// only `ConversionError::Panic` is treated as a bug.
pub fn fuzz_convert(name: &str, format: InputFormat, payload: &[u8]) {
    let source = SourceDocument::from_bytes(name, format, payload.to_vec());
    let converter = DocumentConverter::new().text_layer_only(TextLayerOnly::On);
    let result = converter.convert(source);
    assert!(
        !matches!(result, Err(ConversionError::Panic(_))),
        "backend panicked while converting {name} ({format:?}): {result:?}"
    );
    if let Ok(result) = result {
        oracles::verify_post_conversion_chain(&result.document, payload.len());
    }
}

/// Dispatches a multiplexed fuzz input using one leading selector byte into
/// `variants`, rejecting empty or oversized inputs from the corpus.
pub fn fuzz_selected_format(data: &[u8], variants: &[(&str, InputFormat)]) -> Corpus {
    if data.len() < 2 || data.len() > MAX_INPUT_BYTES || variants.is_empty() {
        return Corpus::Reject;
    }
    let mut reader = ByteReader::new(data);
    let (name, format) = variants[reader.select(variants.len())];
    let payload = reader.remaining();
    if payload.is_empty() {
        return Corpus::Reject;
    }
    fuzz_convert(name, format, payload);
    Corpus::Keep
}
