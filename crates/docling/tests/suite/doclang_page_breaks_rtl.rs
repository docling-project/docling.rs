//! #1287 K7 — the DocLang writer's page breaks and `<rtl>` satellites, as
//! docling-core 2.109 writes them:
//!
//! - docling-core#993: one `<page_break/>` per *declared* page in
//!   `(prev, next]`, plus leading breaks for the declared pages before the
//!   first content page and trailing ones after the last.
//! - docling-core#1087: `<rtl>` also on captions, footnotes and plain table
//!   cells.
//!
//! `tests/data/doclang/upstream/page_breaks_rtl/<name>.{input.json,dclg}`
//! are documents built with docling-core 2.109.0 and its
//! `export_to_doclang()` of them: `p13` (pages {1,2,3}, content on 1 and 3),
//! `p2` (content on page 2 alone), `p0` (three pages, no content) and `rtl`
//! (a table with an Arabic caption, header cell, body cell and footnote, a
//! picture with an Arabic caption).

use std::fs;
use std::path::{Path, PathBuf};

use docling::{DocumentConverter, InputFormat, SourceDocument};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/doclang/upstream/page_breaks_rtl")
}

fn doclang(name: &str, format: InputFormat, bytes: Vec<u8>) -> String {
    DocumentConverter::new()
        .convert(SourceDocument::from_bytes(name, format, bytes))
        .expect("convert")
        .document
        .export_to_doclang()
}

/// docling-core's DocLang of each document, byte for byte.
#[test]
fn docling_json_doclang_matches_docling_core() {
    for name in ["p13", "p2", "p0", "rtl"] {
        let input = fs::read(dir().join(format!("{name}.input.json"))).unwrap();
        let got = doclang(&format!("{name}.json"), InputFormat::JsonDocling, input);
        let want = fs::read_to_string(dir().join(format!("{name}.dclg"))).unwrap();
        assert_eq!(got.trim_end(), want.trim_end(), "{name}");
    }
}

/// The item-tree writer (LaTeX's DocLang) marks a right-to-left caption and
/// plain cell too.
#[test]
fn tree_writer_marks_rtl_captions_and_cells() {
    let tex = r"\documentclass{article}
\begin{document}
\begin{table}
\caption{عنوان الجدول}
\begin{tabular}{ll}
رأس & Head \\
خلية & cell \\
\end{tabular}
\end{table}
\end{document}
";
    let got = doclang("t.tex", InputFormat::Latex, tex.as_bytes().to_vec());
    assert!(
        got.contains("<caption><rtl>عنوان الجدول</rtl></caption>"),
        "{got}"
    );
    assert!(got.contains("<rtl>خلية</rtl>"), "{got}");
    assert!(got.contains("cell"), "{got}");
    assert!(!got.contains("<rtl>cell"), "{got}");
}
