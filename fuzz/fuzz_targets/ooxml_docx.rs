//! Fuzzes OOXML Word (`.docx`) parsing and post-conversion oracles.
//! Raw payload (no selector byte).

#![no_main]

use docling::InputFormat;
use docling_fuzz::{fuzz_convert, MAX_INPUT_BYTES};
use libfuzzer_sys::{fuzz_target, Corpus};

fuzz_target!(|data: &[u8]| -> Corpus {
    if data.is_empty() || data.len() > MAX_INPUT_BYTES {
        return Corpus::Reject;
    }
    fuzz_convert("fuzz.docx", InputFormat::Docx, data);
    Corpus::Keep
});
