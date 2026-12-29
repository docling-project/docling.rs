//! Fuzzes HTML and MHTML parsers, enforcing hyperlink XSS safety via shared oracles.
//! Selector byte: `0` = HTML, `1` = MHTML.

#![no_main]

use docling::InputFormat;
use docling_fuzz::fuzz_selected_format;
use libfuzzer_sys::{fuzz_target, Corpus};

const VARIANTS: &[(&str, InputFormat)] = &[
    ("fuzz.html", InputFormat::Html),
    ("fuzz.mhtml", InputFormat::Mhtml),
];

fuzz_target!(|data: &[u8]| -> Corpus { fuzz_selected_format(data, VARIANTS) });
