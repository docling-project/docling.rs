//! ODF against docling's own output, for the documents of upstream tests
//! that docling.rs ports: hidden sections and slides (#753, docling#4767 and
//! docling#4860), pictures anchored to a sheet (#758, docling#4678), list
//! items holding only an image, a chart or a note (#759, docling#4693).
//!
//! `tests/data/odf/upstream/<name>.{md,json}` is **not** our output: it is
//! what docling 2.140.0's OpenDocument backends write for the document
//! (`Od{t,s,p}DocumentBackend(...).convert()`, then `export_to_markdown()`
//! and `export_to_dict()`). The documents are upstream's test documents,
//! rebuilt by `make_docs.py` next to them. Re-create a reference with
//! upstream's backend, never from our own output.
use std::fs;
use std::path::{Path, PathBuf};

use docling::{DocumentConverter, SourceDocument};
use serde_json::Value;

/// `list_item_only_image.odt`: docling's Markdown and the picture, the chart
/// and the picture its items hold.
const LIST_PICTURES_MD: &str = "\
1. First
2. 

<!-- image -->

3. 

<!-- image -->

Bar chart

|       |   Column 1 |   Column 2 |   Column 3 |
|-------|------------|------------|------------|
| Row 1 |        9.1 |        3.2 |       4.54 |
| Row 2 |        2.4 |        8.8 |       9.65 |
| Row 3 |        3.1 |        1.5 |        3.7 |
| Row 4 |        4.3 |       9.02 |        6.2 |

4. 
5. 

<!-- image -->

- 1) Nested one
6. Last";

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/odf/upstream")
}

/// Drop what never depends on the conversion: the file's origin (hash, path)
/// and the schema version stamp.
fn normalize(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.remove("origin");
            m.remove("version");
            m.values_mut().for_each(normalize);
        }
        Value::Array(a) => a.iter_mut().for_each(normalize),
        _ => {}
    }
}

/// docling.rs keeps a picture's alt text as its description (#676,
/// `created_by: "alt_text"`); docling does not. a picture's alt text is the one
/// deliberate difference these documents can show.
fn drop_alt_text(doc: &mut Value) {
    for pic in doc["pictures"].as_array_mut().into_iter().flatten() {
        let alt = pic["meta"]["description"]["created_by"] == "alt_text";
        if alt {
            pic.as_object_mut().unwrap().remove("meta");
            pic["annotations"]
                .as_array_mut()
                .unwrap()
                .retain(|a| a["provenance"] != "alt_text");
        }
    }
}

/// docling.rs keeps the pictures and charts of list items (#1544), which
/// docling 2.140 drops (docling#6214): take them out of `doc` and return how
/// many there were, so that the rest can be compared.
fn drop_list_item_pictures(doc: &mut Value) -> usize {
    let mut refs = Vec::new();
    for pic in doc["pictures"].as_array().into_iter().flatten() {
        let parent = pic["parent"]["$ref"].as_str().unwrap();
        let in_item = doc
            .pointer(parent.trim_start_matches('#'))
            .is_some_and(|p| p["label"] == "list_item");
        if in_item {
            refs.push(pic["self_ref"].clone());
        }
    }
    if refs.is_empty() {
        return 0;
    }
    // The references of a picture left behind would need renumbering.
    let pictures = doc["pictures"].as_array_mut().unwrap();
    assert_eq!(pictures.len(), refs.len(), "pictures outside the lists too");
    pictures.clear();
    for text in doc["texts"].as_array_mut().unwrap() {
        if let Some(children) = text["children"].as_array_mut() {
            children.retain(|c| !refs.contains(&c["$ref"]));
        }
    }
    refs.len()
}

fn convert(name: &str) -> docling_core::DoclingDocument {
    let path = dir().join(name);
    DocumentConverter::new()
        .convert(SourceDocument::from_file(&path).expect("document"))
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .document
}

/// Every document's Markdown and JSON item tree equal docling's — but for the
/// pictures in list items, which docling drops ([`drop_list_item_pictures`]).
#[test]
fn documents_follow_docling() {
    let mut docs: Vec<String> = fs::read_dir(dir())
        .expect("odf/upstream fixtures")
        .map(|e| e.expect("entry").path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e == "odt" || e == "ods" || e == "odp")
        })
        .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
        .collect();
    docs.sort();
    assert!(!docs.is_empty());
    let mut failures = Vec::new();
    for name in &docs {
        let document = convert(name);
        let base = dir().join(name);
        let mut want_md = fs::read_to_string(base.with_extension("md")).expect("reference .md");
        let in_lists = name == "list_item_only_image.odt";
        if in_lists {
            want_md = LIST_PICTURES_MD.to_string();
        }
        let got_md = document.export_to_markdown();
        if got_md.trim_end() != want_md.trim_end() {
            failures.push(format!(
                "{name} md:\n--- docling\n{want_md}\n--- ours\n{got_md}"
            ));
        }
        let mut want: Value =
            serde_json::from_str(&fs::read_to_string(base.with_extension("json")).unwrap())
                .unwrap();
        let mut got: Value = serde_json::from_str(&document.export_to_json()).unwrap();
        normalize(&mut want);
        normalize(&mut got);
        drop_alt_text(&mut got);
        let dropped = drop_list_item_pictures(&mut got);
        assert_eq!(dropped, if in_lists { 3 } else { 0 }, "{name}");
        if got != want {
            failures.push(format!("{name} json: item tree differs from docling's"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
