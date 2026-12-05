//! DocLang `<track>` (docling-core#940, docling-core 2.108; the 2026-12 sync,
//! #1286 K3) read and written back as docling-core does.
//!
//! `tests/data/doclang/track/` holds docling-core's own track fixtures
//! (`test/data/doc/doclang_track/*.dclg` and `track.gt.dclg.xml`, as
//! `track.gt.dclg`). The references are **not** our output: each
//! `<name>.expected.md`, `<name>.json` and `<name>.expected.dclg` is what
//! docling-core 2.109.0's `DocLangDocDeserializer().deserialize_str()` makes
//! of `<name>.dclg` — `export_to_markdown()`, `export_to_dict()` (its
//! `origin` dropped) and `export_to_doclang()`. Re-create them with
//! docling-core, never from our own output.
//!
//! Known gaps, both older than tracks and not theirs:
//! - DocLang → DocLang drops every `<location>` (the flat reader keeps no
//!   geometry, and the item tree's DocLang writer declines a located
//!   document): `ok_track_element_head`, `track.gt`.
//! - DocLang's Markdown leaves `&` unescaped where docling writes `&amp;`
//!   (any `<text>`): `track.gt`.
use std::fs;
use std::path::{Path, PathBuf};

use docling::{DocumentConverter, SourceDocument};
use serde_json::Value;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/doclang/track")
}

/// The fixtures whose DocLang round trip loses their `<location>`s.
const LOCATED: &[&str] = &["ok_track_element_head", "track.gt"];
/// The fixtures whose Markdown has an `&`.
const AMPERSAND: &[&str] = &["track.gt"];

fn normalize(v: &mut Value) {
    if let Value::Object(m) = v {
        for k in ["origin", "name", "version"] {
            m.remove(k);
        }
    }
}

#[test]
fn tracks_read_and_write_like_docling_core() {
    let mut docs: Vec<PathBuf> = fs::read_dir(dir())
        .expect("doclang/track fixtures")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().is_some_and(|e| e == "dclg"))
        .filter(|p| !p.to_string_lossy().ends_with(".expected.dclg"))
        .collect();
    docs.sort();
    assert_eq!(docs.len(), 19);
    let mut failures = Vec::new();
    for path in &docs {
        let name = path.file_stem().unwrap().to_str().unwrap();
        let doc = DocumentConverter::new()
            .convert(SourceDocument::from_file(path).expect("document"))
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .document;
        let mut want: Value =
            serde_json::from_str(&fs::read_to_string(dir().join(format!("{name}.json"))).unwrap())
                .unwrap();
        let mut got: Value = serde_json::from_str(&doc.export_to_json()).unwrap();
        normalize(&mut want);
        normalize(&mut got);
        if got != want {
            failures.push(format!("{name} json: differs from docling-core's"));
        }
        if !AMPERSAND.contains(&name) {
            let want = fs::read_to_string(dir().join(format!("{name}.expected.md"))).unwrap();
            let got = doc.export_to_markdown();
            if got.trim_end() != want.trim_end() {
                failures.push(format!(
                    "{name} md:\n--- docling-core\n{want}\n--- ours\n{got}"
                ));
            }
        }
        if !LOCATED.contains(&name) {
            let want = fs::read_to_string(dir().join(format!("{name}.expected.dclg"))).unwrap();
            let got = doc.export_to_doclang();
            if got.trim_end() != want.trim_end() {
                failures.push(format!(
                    "{name} doclang:\n--- docling-core\n{want}\n--- ours\n{got}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
