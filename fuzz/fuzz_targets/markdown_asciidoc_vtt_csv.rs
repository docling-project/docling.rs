//! Fuzzes text-based declarative formats and post-conversion oracles.
//! Selector byte: `0` = Markdown, `1` = AsciiDoc, `2` = WebVTT, `3` = CSV,
//! `4` = reStructuredText, `5` = Org, `6` = DocBook.

#![no_main]

use docling::InputFormat;
use docling_fuzz::fuzz_selected_format;
use libfuzzer_sys::{fuzz_target, Corpus};

const VARIANTS: &[(&str, InputFormat)] = &[
    ("fuzz.md", InputFormat::Md),
    ("fuzz.adoc", InputFormat::Asciidoc),
    ("fuzz.vtt", InputFormat::Vtt),
    ("fuzz.csv", InputFormat::Csv),
    ("fuzz.rst", InputFormat::Rst),
    ("fuzz.org", InputFormat::Org),
    ("fuzz.docbook", InputFormat::XmlDocbook),
];

fuzz_target!(|data: &[u8]| -> Corpus { fuzz_selected_format(data, VARIANTS) });
