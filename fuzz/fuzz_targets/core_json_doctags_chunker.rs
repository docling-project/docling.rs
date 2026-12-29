//! Fuzzes `docling-core` interchange formats plus chunkers and PII pattern redaction.
//! Selector byte: `0` = `JsonDocling`, `1` = `DocTags`, `2` = `XmlDoclang` (`.dclg`),
//! `3` = `Dclx` (`.dclx` OPC archive).

#![no_main]

use std::sync::OnceLock;

use docling::{ConversionError, DocumentConverter, InputFormat, SourceDocument, TextLayerOnly};
use docling_core::redact::{PatternDetector, RedactionOptions};
use docling_fuzz::byte_reader::ByteReader;
use docling_fuzz::{oracles, MAX_INPUT_BYTES};
use libfuzzer_sys::{fuzz_target, Corpus};

fn default_redaction() -> &'static (RedactionOptions, PatternDetector) {
    static DET: OnceLock<(RedactionOptions, PatternDetector)> = OnceLock::new();
    DET.get_or_init(|| {
        let opts = RedactionOptions::default();
        let detector = PatternDetector::new(&opts)
            .expect("default RedactionOptions must build PatternDetector");
        (opts, detector)
    })
}

fuzz_target!(|data: &[u8]| -> Corpus {
    if data.len() < 2 || data.len() > MAX_INPUT_BYTES {
        return Corpus::Reject;
    }
    let mut reader = ByteReader::new(data);
    let (name, format) = match reader.select(4) {
        0 => ("fuzz.json", InputFormat::JsonDocling),
        1 => ("fuzz.doctags", InputFormat::DocTags),
        2 => ("fuzz.dclg", InputFormat::XmlDoclang),
        _ => ("fuzz.dclx", InputFormat::Dclx),
    };
    let payload = reader.remaining();
    if payload.is_empty() {
        return Corpus::Reject;
    }

    let source = SourceDocument::from_bytes(name, format, payload.to_vec());
    let converter = DocumentConverter::new().text_layer_only(TextLayerOnly::On);
    let result = converter.convert(source);
    assert!(
        !matches!(result, Err(ConversionError::Panic(_))),
        "backend panicked while converting {name} ({format:?}): {result:?}"
    );
    if let Ok(mut result) = result {
        oracles::verify_post_conversion_chain(&result.document, payload.len());

        // Exercise PII redaction pass on parsed documents.
        let (opts, detector) = default_redaction();
        let _ = result.document.redact(opts, detector);
    }
    Corpus::Keep
});
