//! Fuzzes OpenDocument (ODF) ZIP containers.
//! Selector byte: `0` = ODT, `1` = ODS, `2` = ODP.

#![no_main]

use docling::InputFormat;
use docling_fuzz::fuzz_selected_format;
use libfuzzer_sys::{fuzz_target, Corpus};

const VARIANTS: &[(&str, InputFormat)] = &[
    ("fuzz.odt", InputFormat::Odt),
    ("fuzz.ods", InputFormat::Ods),
    ("fuzz.odp", InputFormat::Odp),
];

fuzz_target!(|data: &[u8]| -> Corpus { fuzz_selected_format(data, VARIANTS) });
