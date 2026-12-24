//! #1426: how far every backend's flat nodes are from the nodes its item
//! tree lowers to ([`super::lower::nodes_of`]) — measured on the whole
//! fixture corpus and held by a ratchet.
//!
//! A document with an item tree is described twice, and the two
//! descriptions feed different exports (the tree: JSON, HTML, Pandoc,
//! DocLang; the nodes: Markdown, LaTeX, Typst, plain text, the chunks). When
//! they disagree, one export says something another does not — #532, #533,
//! #534, #546, #589 and #593 were each that, found by a user.
//! `docx_chain_parity` compares the two for DOCX by the *set of words* each
//! carries; order, count, digits, markers and formatting are invisible to
//! it, and no other format has even that.
//!
//! This compares what the exports actually print. Each tree-bearing fixture
//! is converted once, with the nodes its backend builds itself
//! ([`super::lower::with_built_nodes`]); the nodes are then replaced by the
//! tree's lowering, and every node-reading export is rendered both ways. A
//! fixture whose exports all agree is one a backend could take from the
//! tree alone; one that differs is listed in `tests/data/tree_parity.tsv`
//! with the exports that differ. The list is a ratchet in both directions:
//! a new difference fails (the two descriptions drifted), and so does one
//! that went away (record the progress: `DOCLING_RS_REGEN=1`).
//!
//! For a backend that has not switched, a line is what switching it would
//! change. For one whose nodes are the lowering already (`lower::adopt`:
//! PPTX, Keynote, Numbers, JATS, YouTube), it is what the switch did
//! change — there the lowering is the conversion and the built nodes the
//! reference. The backends with one walk (Markdown, HTML, DOCX, ODF) do
//! not appear: their nodes are the lowering whichever way they are
//! converted here, and their own tests hold them to their flat walks.
//!
//! A difference is not always a bug of the built nodes: some are gaps of
//! the lowering (a block inside an AsciiDoc list item, a LaTeX item's
//! continuation), some are a backend's convention (a calendar's text
//! printed unescaped). And agreeing on every fixture is not enough to
//! switch — the backend's unit tests cover constructs the fixtures do not.
//!
//! To work on a line: `TREE_PARITY_ONLY=<part of format/file>` keeps the
//! run to the fixtures that match (and skips the comparison with the list),
//! `TREE_PARITY_DUMP=<dir>` writes each differing export both ways
//! (`<file>.<export>.nodes` / `.tree`) to diff.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::{DocumentConverter, InputFormat, SourceDocument};
use docling_core::DoclingDocument;

const BASELINE: &str = "tests/data/tree_parity.tsv";

/// The exports that differ between two conversions of one input — the flat
/// walk's nodes and the tree's lowering (a backend's
/// `the_tree_lowers_to_what_the_flat_walk_builds`).
pub(super) fn differing_exports(
    mut flat: DoclingDocument,
    mut one: DoclingDocument,
) -> Vec<&'static str> {
    // What the converter's finishing pass does to the flat tables.
    flat.derive_table_cells();
    one.derive_table_cells();
    let (a, b) = (exports(&flat), exports(&one));
    if let Some(dir) = std::env::var_os("TREE_PARITY_DUMP").map(PathBuf::from) {
        let _ = std::fs::create_dir_all(&dir);
        let stem = dir.join(flat.name.replace('/', "__"));
        if a != b {
            let _ = std::fs::write(
                format!("{}.flat-nodes", stem.display()),
                format!("{:#?}", flat.nodes),
            );
            let _ = std::fs::write(
                format!("{}.tree-nodes", stem.display()),
                format!("{:#?}", one.nodes),
            );
            let _ = std::fs::write(format!("{}.json", stem.display()), one.export_to_json());
        }
        for ((kind, x), (_, y)) in a.iter().zip(&b).filter(|(x, y)| x.1 != y.1) {
            let _ = std::fs::write(format!("{}.{kind}.nodes", stem.display()), x);
            let _ = std::fs::write(format!("{}.{kind}.tree", stem.display()), y);
        }
    }
    a.iter()
        .zip(&b)
        .filter(|(x, y)| x.1 != y.1)
        .map(|(x, _)| x.0)
        .collect()
}

/// The files of the fixture corpora's `formats` directories, and — to look
/// at more than the fixtures — of the directory `TREE_PARITY_EXTRA` names.
pub(super) fn corpus(formats: &[&str]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fixtures()
        .into_iter()
        .filter(|(key, _)| formats.iter().any(|f| key.split('/').next() == Some(f)))
        .map(|(_, path)| path)
        .collect();
    if let Some(dir) = std::env::var_os("TREE_PARITY_EXTRA") {
        let mut stack = vec![PathBuf::from(dir)];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path);
                }
            }
        }
    }
    out
}

/// The exports that read the flat nodes, each rendered from a document.
fn exports(doc: &DoclingDocument) -> Vec<(&'static str, String)> {
    let all_layers = docling_core::MarkdownExportOptions {
        layers: docling_core::ContentLayers::ALL,
        traverse_pictures: true,
        ..Default::default()
    };
    let chunks: String = docling_core::chunker::HierarchicalChunker
        .chunk(doc)
        .iter()
        .map(|c| format!("{:?}\n{}\n{:?}\n", c.headings, c.text, c.doc_items))
        .collect();
    vec![
        ("md", doc.export_to_markdown()),
        ("strict", doc.export_to_markdown_with(true)),
        ("layers", doc.export_to_markdown_with_options(&all_layers).0),
        ("text", doc.export_to_text()),
        ("tex", doc.export_to_latex()),
        ("typst", doc.export_to_typst()),
        ("chunks", chunks),
        // Reads the tree — and falls back to the nodes for a tree it does
        // not cover, which is when the two can differ here.
        ("doclang", doc.export_to_doclang()),
    ]
}

/// The fixtures of both corpora that convert without the ML models.
fn fixtures() -> Vec<(String, PathBuf)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut out = Vec::new();
    for base in [
        root.join("tests/data"),
        root.join("crates/docling/tests/data"),
    ] {
        for format in std::fs::read_dir(&base).into_iter().flatten().flatten() {
            let dir = format.path().join("sources");
            for file in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = file.path();
                if !path.is_file() {
                    continue;
                }
                let key = format!(
                    "{}/{}",
                    format.file_name().to_string_lossy(),
                    file.file_name().to_string_lossy()
                );
                out.push((key, path));
            }
        }
    }
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

/// The exports of `path` that differ between its nodes and its tree's
/// lowering; `None` for a fixture that is out of scope (an ML format, one
/// that does not convert, one without a tree).
fn differing(key: &str, path: &Path) -> Option<Vec<&'static str>> {
    let source = SourceDocument::from_file(path).ok()?;
    if matches!(
        source.format,
        InputFormat::Pdf
            | InputFormat::Image
            | InputFormat::Audio
            | InputFormat::Video
            | InputFormat::MetsGbs
            | InputFormat::Djvu
    ) {
        return None;
    }
    // Without the pictures' bitmaps: every export below is in placeholder
    // mode, and the chunker and DocLang write the document's JSON on the way
    // — megabytes of base64 for a fixture with photographs in its cells.
    // …and with the nodes each backend built itself: one that hands over
    // its tree's lowering (`lower::adopt`) is compared as one that does not.
    let mut doc = super::lower::with_built_nodes(|| {
        DocumentConverter::new()
            .keep_picture_images(false)
            .convert(source)
    })
    .ok()?
    .document;
    // `TREE_PARITY_FLAVOR=office|html|docling`: lower in a flavor other
    // than the tree's own, to see which one a backend's nodes are closest
    // to before switching it.
    use docling_core::tree::TreeFlavor;
    let lowered = match std::env::var("TREE_PARITY_FLAVOR").as_deref() {
        Ok("office") => super::lower::walked_as(&doc, TreeFlavor::Office)?,
        Ok("html") => super::lower::walked_as(&doc, TreeFlavor::Html)?,
        Ok("docling") => super::lower::walked_as(&doc, TreeFlavor::Docling)?,
        Ok("backend") => super::lower::walked_as(&doc, TreeFlavor::Backend)?,
        _ => super::lower::nodes_of(&mut doc)?,
    };
    let flat = exports(&doc);
    let flat_nodes = std::env::var_os("TREE_PARITY_DUMP")
        .map(|_| format!("{:#?}", doc.nodes))
        .unwrap_or_default();
    let mut twin = doc;
    twin.nodes = lowered;
    // What the converter's finishing pass did to the flat tables.
    twin.derive_table_cells();
    let tree = exports(&twin);
    let dump = std::env::var_os("TREE_PARITY_DUMP").map(PathBuf::from);
    if let Some(dir) = &dump {
        // The two node lists themselves, to look at a difference.
        let stem = dir.join(key.replace('/', "__"));
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(format!("{}.flat-nodes", stem.display()), flat_nodes);
        let _ = std::fs::write(
            format!("{}.tree-nodes", stem.display()),
            format!("{:#?}", twin.nodes),
        );
    }
    Some(
        flat.into_iter()
            .zip(tree)
            .filter(|((_, a), (_, b))| a != b)
            .map(|((kind, a), (_, b))| {
                if let Some(dir) = &dump {
                    let stem = dir.join(key.replace('/', "__"));
                    let _ = std::fs::create_dir_all(dir);
                    let _ = std::fs::write(format!("{}.{kind}.nodes", stem.display()), a);
                    let _ = std::fs::write(format!("{}.{kind}.tree", stem.display()), b);
                }
                kind
            })
            .collect(),
    )
}

#[test]
fn the_nodes_and_the_tree_differ_only_where_recorded() {
    use rayon::prelude::*;
    let mut fixtures = fixtures();
    assert!(
        fixtures.len() > 400,
        "fixture dirs moved? {}",
        fixtures.len()
    );
    let only = std::env::var("TREE_PARITY_ONLY").ok();
    if let Some(only) = &only {
        fixtures.retain(|(key, _)| key.contains(only.as_str()));
    }
    let measured: Vec<(String, Option<Vec<&'static str>>)> = fixtures
        .par_iter()
        .map(|(key, path)| (key.clone(), differing(key, path)))
        .collect();
    if only.is_some() {
        for (key, kinds) in &measured {
            println!(
                "{key}\t{}",
                kinds.as_ref().map_or("-".into(), |k| k.join(","))
            );
        }
        return;
    }
    let with_tree = measured.iter().filter(|(_, d)| d.is_some()).count();
    assert!(
        with_tree > 250,
        "only {with_tree} fixtures have an item tree"
    );
    let now: BTreeMap<String, String> = measured
        .into_iter()
        .filter_map(|(key, d)| Some((key, d?.join(","))))
        .filter(|(_, kinds)| !kinds.is_empty())
        .collect();

    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(BASELINE);
    let header = format!(
        "# Fixtures whose flat nodes and item tree print differently (#1426), with the\n\
         # node-reading exports that differ — see src/backend/tree_parity.rs.\n\
         # {} of {with_tree} tree-bearing fixtures. Regenerate: DOCLING_RS_REGEN=1.\n",
        now.len()
    );
    if docling_core::env::flag("DOCLING_RS_REGEN") {
        let body: String = now.iter().map(|(k, v)| format!("{k}\t{v}\n")).collect();
        std::fs::write(&file, header + &body).expect("write the baseline");
        return;
    }
    let recorded: BTreeMap<String, String> = std::fs::read_to_string(&file)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| l.split_once('\t'))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let mut report = Vec::new();
    for (key, kinds) in &now {
        match recorded.get(key) {
            None => report.push(format!("new:     {key}\t{kinds}")),
            Some(was) if was != kinds => report.push(format!("changed: {key}\t{was} -> {kinds}")),
            Some(_) => {}
        }
    }
    for key in recorded.keys().filter(|k| !now.contains_key(*k)) {
        report.push(format!("gone:    {key}"));
    }
    assert!(
        report.is_empty(),
        "the flat nodes and the item tree moved relative to {BASELINE} — a `new` or \
         `changed` line is a drift between a backend's two walks (or its tree and the \
         lowering) to look at; a `gone` one is progress to record with \
         DOCLING_RS_REGEN=1:\n{}",
        report.join("\n")
    );
}

/// How the tree walk ([`super::tree_lower`]) lowers a fixture, against the
/// lowering through the JSON: `None` out of scope, `Ok(true)` the same
/// nodes, `Ok(false)` a tree the walk does not read, `Err` where they
/// differ.
fn walked(path: &Path) -> Option<Result<bool, String>> {
    let source = SourceDocument::from_file(path).ok()?;
    if matches!(
        source.format,
        InputFormat::Pdf
            | InputFormat::Image
            | InputFormat::Audio
            | InputFormat::Video
            | InputFormat::MetsGbs
            | InputFormat::Djvu
    ) {
        return None;
    }
    let mut doc = DocumentConverter::new().convert(source).ok()?.document;
    doc.tree.as_ref()?;
    // As the reader reads it, whatever the tree's own flavor: a Markdown
    // or HTML document's nodes keep more than the reader's, by design.
    let Some(walk) = super::lower::walked_as(&doc, docling_core::tree::TreeFlavor::Docling) else {
        return Some(Ok(false));
    };
    let json = super::lower::nodes_through_json(&mut doc)?;
    if walk == json {
        return Some(Ok(true));
    }
    let k = walk
        .iter()
        .zip(&json)
        .position(|(a, b)| a != b)
        .unwrap_or(walk.len().min(json.len()));
    Some(Err(format!(
        "{} nodes against {}, the first difference at {k}:\n  walk: {:?}\n  json: {:?}",
        walk.len(),
        json.len(),
        walk.get(k),
        json.get(k)
    )))
}

/// The walk of the tree is the docling-JSON reader's walk: on every
/// tree-bearing fixture it lowers to the nodes the tree's JSON reads back
/// as — provenance, pages, footnotes and tracks included.
#[test]
fn the_tree_walk_lowers_to_what_the_json_reader_reads() {
    use rayon::prelude::*;
    let mut fixtures = fixtures();
    if let Ok(only) = std::env::var("TREE_PARITY_ONLY") {
        fixtures.retain(|(key, _)| key.contains(only.as_str()));
    }
    let results: Vec<(String, Result<bool, String>)> = fixtures
        .par_iter()
        .filter_map(|(key, path)| Some((key.clone(), walked(path)?)))
        .collect();
    let differ: Vec<String> = results
        .iter()
        .filter_map(|(key, r)| Some(format!("{key}: {}", r.as_ref().err()?)))
        .collect();
    assert!(differ.is_empty(), "{}", differ.join("\n\n"));
    let unread: Vec<&str> = results
        .iter()
        .filter(|(_, r)| *r == Ok(false))
        .map(|(key, _)| key.as_str())
        .collect();
    if std::env::var_os("TREE_PARITY_ONLY").is_some() {
        println!(
            "{} walked, not read: {unread:?}",
            results.len() - unread.len()
        );
        return;
    }
    let read = results.len() - unread.len();
    println!(
        "{read} walked, {} through the JSON: {unread:?}",
        unread.len()
    );
    assert!(
        unread.is_empty() && read > 250,
        "the walk reads {read} of {} trees, not {unread:?}",
        results.len()
    );
}
