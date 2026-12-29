//! Fuzzes `HybridChunker` backed by `HuggingFaceTokenizer` (loading the in-repo
//! `tests/data/chunks/tokenizer.json`) and direct `count_tokens` on hostile UTF-8.
//! Selector byte: `0` = Markdown + `HybridChunker`, `1` = `JsonDocling` + `HybridChunker`,
//! `2` = direct `count_tokens`.

#![no_main]

use std::sync::OnceLock;

use docling::{ConversionError, DocumentConverter, InputFormat, SourceDocument};
use docling_core::chunker::{ChunkTokenizer, HuggingFaceTokenizer, HybridChunker};
use docling_fuzz::byte_reader::ByteReader;
use docling_fuzz::MAX_INPUT_BYTES;
use libfuzzer_sys::{fuzz_target, Corpus};

/// Thin adapter so `HybridChunker::new` can reuse the cached default `HuggingFaceTokenizer`
/// without reparsing `tokenizer.json` on every fuzz input.
struct StaticTok(&'static HuggingFaceTokenizer);

impl ChunkTokenizer for StaticTok {
    fn count_tokens(&self, text: &str) -> usize {
        self.0.count_tokens(text)
    }

    fn max_tokens(&self) -> usize {
        self.0.max_tokens()
    }
}

fn default_tokenizer() -> &'static HuggingFaceTokenizer {
    static TOK: OnceLock<HuggingFaceTokenizer> = OnceLock::new();
    TOK.get_or_init(|| {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../tests/data/chunks/tokenizer.json"
        );
        HuggingFaceTokenizer::from_file_auto(path)
            .expect("default repository tokenizer.json must load cleanly")
    })
}

fuzz_target!(|data: &[u8]| -> Corpus {
    if data.len() < 2 || data.len() > MAX_INPUT_BYTES {
        return Corpus::Reject;
    }
    let tok = default_tokenizer();
    let mut reader = ByteReader::new(data);
    let mode = reader.select(3);
    let payload = reader.remaining();
    if payload.is_empty() {
        return Corpus::Reject;
    }

    match mode {
        0 => {
            // Markdown -> default DocumentConverter -> default HybridChunker(HuggingFaceTokenizer).
            let source = SourceDocument::from_bytes("fuzz.md", InputFormat::Md, payload.to_vec());
            let result = DocumentConverter::new().convert(source);
            assert!(
                !matches!(result, Err(ConversionError::Panic(_))),
                "backend panicked while converting fuzz.md: {result:?}"
            );
            if let Ok(result) = result {
                let _ = HybridChunker::new(StaticTok(tok)).chunk(&result.document);
            }
        }
        1 => {
            // Docling JSON -> default DocumentConverter -> default HybridChunker(HuggingFaceTokenizer).
            let source =
                SourceDocument::from_bytes("fuzz.json", InputFormat::JsonDocling, payload.to_vec());
            let result = DocumentConverter::new().convert(source);
            assert!(
                !matches!(result, Err(ConversionError::Panic(_))),
                "backend panicked while converting fuzz.json: {result:?}"
            );
            if let Ok(result) = result {
                let _ = HybridChunker::new(StaticTok(tok)).chunk(&result.document);
            }
        }
        _ => {
            // Direct HuggingFaceTokenizer encoding on hostile UTF-8 text.
            match std::str::from_utf8(payload) {
                Ok(text) => {
                    let _ = tok.count_tokens(text);
                }
                Err(_) => {
                    let text = String::from_utf8_lossy(payload);
                    let _ = tok.count_tokens(&text);
                }
            }
        }
    }
    Corpus::Keep
});
