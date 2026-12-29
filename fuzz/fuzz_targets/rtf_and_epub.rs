//! Fuzzes RTF and EPUB parsers and post-conversion oracles.
//! Selector byte: `0` = RTF, `1` = EPUB.

#![no_main]

use docling::InputFormat;
use docling_fuzz::fuzz_selected_format;
use libfuzzer_sys::{fuzz_target, Corpus};

const VARIANTS: &[(&str, InputFormat)] = &[
    ("fuzz.rtf", InputFormat::Rtf),
    ("fuzz.epub", InputFormat::Epub),
];

fuzz_target!(|data: &[u8]| -> Corpus { fuzz_selected_format(data, VARIANTS) });
