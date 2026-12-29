//! Fuzzes legacy OLE2 / CFB binary document containers.
//! Selector byte: `0` = DOC, `1` = PPT, `2` = XLS, `3` = Outlook MSG (`InputFormat::Email`).

#![no_main]

use docling::InputFormat;
use docling_fuzz::fuzz_selected_format;
use libfuzzer_sys::{fuzz_target, Corpus};

const VARIANTS: &[(&str, InputFormat)] = &[
    ("fuzz.doc", InputFormat::Doc),
    ("fuzz.ppt", InputFormat::Ppt),
    ("fuzz.xls", InputFormat::Xls),
    ("fuzz.msg", InputFormat::Email),
];

fuzz_target!(|data: &[u8]| -> Corpus { fuzz_selected_format(data, VARIANTS) });
