//! Fuzzes OOXML presentation and spreadsheet containers.
//! Selector byte: `0` = PPTX, `1` = XLSX.

#![no_main]

use docling::InputFormat;
use docling_fuzz::fuzz_selected_format;
use libfuzzer_sys::{fuzz_target, Corpus};

const VARIANTS: &[(&str, InputFormat)] = &[
    ("fuzz.pptx", InputFormat::Pptx),
    ("fuzz.xlsx", InputFormat::Xlsx),
];

fuzz_target!(|data: &[u8]| -> Corpus { fuzz_selected_format(data, VARIANTS) });
