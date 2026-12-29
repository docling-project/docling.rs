//! Fuzzes MIME email (`.eml`) parsing and bounded ZIP archive extraction (`convert_archive_merged`).
//! Selector byte: `0` = `.eml`, `1` = `.zip` archive with `ArchiveLimits`.

#![no_main]

use std::io::Cursor;

use docling::{
    ArchiveLimits, ConversionError, DocumentConverter, InputFormat, SourceDocument, TextLayerOnly,
};
use docling_fuzz::byte_reader::ByteReader;
use docling_fuzz::{oracles, MAX_INPUT_BYTES};
use libfuzzer_sys::{fuzz_target, Corpus};

fuzz_target!(|data: &[u8]| -> Corpus {
    if data.len() < 2 || data.len() > MAX_INPUT_BYTES {
        return Corpus::Reject;
    }
    let mut reader = ByteReader::new(data);
    let mode = reader.select(2);
    let payload = reader.remaining();
    if payload.is_empty() {
        return Corpus::Reject;
    }

    match mode {
        0 => {
            // `.eml` MIME/attachment parsing.
            let source =
                SourceDocument::from_bytes("fuzz.eml", InputFormat::Email, payload.to_vec());
            let converter = DocumentConverter::new().text_layer_only(TextLayerOnly::On);
            let result = converter.convert(source);
            assert!(
                !matches!(result, Err(ConversionError::Panic(_))),
                "backend panicked while converting fuzz.eml: {result:?}"
            );
            if let Ok(result) = result {
                oracles::verify_post_conversion_chain(&result.document, payload.len());
            }
        }
        _ => {
            // ZIP archive container limits, zip-slip filtering, and nested archive depth.
            let limits = ArchiveLimits {
                max_entries: 128,
                max_entry_size: 4 * 1024 * 1024,
                max_total_size: 8 * 1024 * 1024,
                max_compression_ratio: 100,
                max_depth: 3,
            };
            let converter = DocumentConverter::new()
                .text_layer_only(TextLayerOnly::On)
                .archive_limits(limits);
            let merged = converter.convert_archive_merged("fuzz.zip", Cursor::new(payload));
            assert!(
                !matches!(merged, Err(ConversionError::Panic(_))),
                "backend panicked while converting fuzz.zip: {merged:?}"
            );
            if let Ok(merged) = merged {
                oracles::verify_post_conversion_chain(&merged.document, payload.len());
            }
        }
    }
    Corpus::Keep
});
