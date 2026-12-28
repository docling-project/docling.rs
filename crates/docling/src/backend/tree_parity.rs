//! #1426: how far every backend's flat nodes are from the nodes its item
//! tree lowers to ([`super::lower::nodes_of`]) — measured on the whole
//! fixture corpus and held by a ratchet.
//!
//! A document with an item tree is described twice, and the two
//! descriptions feed different exports (the tree: JSON, HTML, Pandoc,
//! DocLang; the nodes: Markdown, LaTeX, Typst, plain text, the chunks). When
//! they disagree, one export says something another does not — #532, #533,
//! #534, #546, #589 and #593 were each that, found by a user.
//! A word-set comparison (#628, for DOCX) could not see order, count,
//! digits, markers or formatting, and no other format had even that.
//!
//! This compares what the exports actually print. Each tree-bearing fixture
//! is converted once; its nodes are then replaced by the tree's lowering,
//! and every node-reading export is rendered both ways. A
//! fixture whose exports all agree is one a backend could take from the
//! tree alone; one that differs is listed in `tests/data/tree_parity.tsv`
//! with the exports that differ. The list is a ratchet in both directions:
//! a new difference fails (the two descriptions drifted), and so does one
//! that went away (record the progress: `DOCLING_RS_REGEN=1`).
//!
//! The list is empty: every backend with a tree takes its nodes from it
//! (the lowering is the conversion), so a line that appears is a backend
//! whose nodes drifted from its tree — a new builder of nodes beside a
//! tree, or a lowering that stopped reading what the tree holds. It went
//! from 138 fixtures of 280 to none as the backends switched (#1426).
//! Agreeing on every fixture was never enough to switch one — a backend's
//! unit tests cover constructs the fixtures do not.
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

/// The exports that read the flat nodes, each rendered from a document.
fn exports(doc: &DoclingDocument) -> Vec<(&'static str, String)> {
    exports_except(doc, &[])
}

/// [`exports`] without the ones named in `skip` — not rendered at all, for
/// a test that would not compare them.
fn exports_except(doc: &DoclingDocument, skip: &[&str]) -> Vec<(&'static str, String)> {
    type Export = fn(&DoclingDocument) -> String;
    fn layers(doc: &DoclingDocument) -> String {
        let all_layers = docling_core::MarkdownExportOptions {
            layers: docling_core::ContentLayers::ALL,
            traverse_pictures: true,
            ..Default::default()
        };
        doc.export_to_markdown_with_options(&all_layers).0
    }
    fn chunks(doc: &DoclingDocument) -> String {
        docling_core::chunker::HierarchicalChunker
            .chunk(doc)
            .iter()
            .map(|c| format!("{:?}\n{}\n{:?}\n", c.headings, c.text, c.doc_items))
            .collect()
    }
    let all: [(&'static str, Export); 8] = [
        ("md", |d| d.export_to_markdown()),
        ("strict", |d| d.export_to_markdown_with(true)),
        ("layers", layers),
        ("text", |d| d.export_to_text()),
        ("tex", |d| d.export_to_latex()),
        ("typst", |d| d.export_to_typst()),
        ("chunks", chunks),
        // Reads the tree — and falls back to the nodes for a tree it does
        // not cover, which is when the two can differ here.
        ("doclang", |d| d.export_to_doclang()),
    ];
    all.into_iter()
        .filter(|(name, _)| !skip.contains(name))
        .map(|(name, export)| (name, export(doc)))
        .collect()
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
    let mut doc = DocumentConverter::new()
        .keep_picture_images(false)
        .convert(source)
        .ok()?
        .document;
    // A conversion owes a tree-backed document its nodes: nothing on the
    // way — the backend, the picture pass, the finishing pass — may build
    // them, or a JSON export pays for a list it never reads (#1426).
    assert!(
        doc.tree.is_none() || doc.nodes_deferred(),
        "{}: the conversion built the nodes of a document with an item tree",
        doc.name
    );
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
        .map(|_| format!("{:#?}", doc.nodes()))
        .unwrap_or_default();
    let mut twin = doc;
    twin.set_nodes(lowered);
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
            format!("{:#?}", twin.nodes()),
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

/// #1448: the lowering handed over in pieces ([`super::tree_lower::stream`])
/// is the lowering — every tree-bearing fixture, a piece per node (the
/// smallest the walk will cut), against the list built whole.
#[test]
fn the_lowering_in_pieces_is_the_lowering() {
    let mut checked = 0;
    let mut pieces_total = 0;
    for (key, path) in fixtures() {
        let Ok(source) = SourceDocument::from_file(&path) else {
            continue;
        };
        if matches!(
            source.format,
            InputFormat::Pdf
                | InputFormat::Image
                | InputFormat::Audio
                | InputFormat::Video
                | InputFormat::MetsGbs
                | InputFormat::Djvu
        ) {
            continue;
        }
        let Ok(result) = DocumentConverter::new()
            .keep_picture_images(false)
            .convert(source)
        else {
            continue;
        };
        let doc = result.document;
        let Some(tree) = doc.tree.as_ref() else {
            continue;
        };
        let pages = super::lower::pages_of(doc.page_marker_nodes());
        let Some(whole) = super::tree_lower::nodes_paged(tree, tree.flavor, &pages) else {
            continue;
        };
        let mut joined = Vec::new();
        let mut pieces = 0;
        let read = super::tree_lower::stream(tree, tree.flavor, &pages, 1, &mut |piece| {
            assert!(!piece.is_empty(), "{key}: an empty piece");
            pieces += 1;
            joined.extend(piece);
        });
        assert!(
            read,
            "{key}: the walk reads the tree whole but not in pieces"
        );
        assert!(joined == whole, "{key}: the pieces are not the lowering");
        checked += 1;
        pieces_total += pieces;
    }
    assert!(checked > 250, "only {checked} fixtures checked");
    assert!(
        pieces_total > checked * 3,
        "{pieces_total} pieces over {checked} fixtures: the walk hardly cuts"
    );
}

/// One node-reading export of `doc`, by name ([`exports`]' names).
fn export(doc: &DoclingDocument, name: &str) -> String {
    match name {
        "md" => doc.export_to_markdown(),
        "strict" => doc.export_to_markdown_with(true),
        "layers" => {
            let all_layers = docling_core::MarkdownExportOptions {
                layers: docling_core::ContentLayers::ALL,
                traverse_pictures: true,
                ..Default::default()
            };
            doc.export_to_markdown_with_options(&all_layers).0
        }
        "text" => doc.export_to_text(),
        "tex" => doc.export_to_latex(),
        "typst" => doc.export_to_typst(),
        "chunks" => docling_core::chunker::HierarchicalChunker
            .chunk(doc)
            .iter()
            .map(|c| format!("{:?}\n{}\n{:?}\n", c.headings, c.text, c.doc_items))
            .collect(),
        other => unreachable!("no export named {other}"),
    }
}

/// The exports that read the nodes a run at a time, as they are lowered
/// (#1448): written from a document that owes its nodes, they leave it
/// owing them.
const STREAMED: &[&str] = &["md", "strict", "layers", "text", "tex", "typst", "chunks"];

/// #1448: an export written from a document that still owes its nodes —
/// read a run at a time, the list never built — is the export written from
/// the list; and the exports in [`STREAMED`] do not build it.
#[test]
fn an_export_from_owed_nodes_is_the_export_from_the_list() {
    let only = std::env::var("TREE_PARITY_ONLY").ok();
    let mut failures = Vec::new();
    let mut checked = 0;
    for (key, path) in fixtures() {
        if only.as_deref().is_some_and(|o| !key.contains(o)) {
            continue;
        }
        let Ok(source) = SourceDocument::from_file(&path) else {
            continue;
        };
        if matches!(
            source.format,
            InputFormat::Pdf
                | InputFormat::Image
                | InputFormat::Audio
                | InputFormat::Video
                | InputFormat::MetsGbs
                | InputFormat::Djvu
        ) {
            continue;
        }
        let Ok(result) = DocumentConverter::new()
            .keep_picture_images(false)
            .convert(source)
        else {
            continue;
        };
        let owed = result.document;
        if owed.tree.is_none() || !owed.nodes_deferred() {
            continue;
        }
        let built = owed.clone();
        let _ = built.nodes();
        for name in ["md", "strict", "layers", "text", "tex", "typst", "chunks"] {
            let from_list = export(&built, name);
            // A piece per node cuts wherever the walk can cut; the size a
            // conversion uses cuts where it will.
            for piece in [1, 7, 64] {
                let doc = owed.clone();
                let from_owed = super::lower::with_piece(piece, || export(&doc, name));
                if STREAMED.contains(&name) && !doc.nodes_deferred() {
                    failures.push(format!("{key}\t{name}\tbuilt the list"));
                }
                if from_owed != from_list {
                    failures.push(format!("{key}\t{name}\tdiffers at {piece} a piece"));
                }
            }
        }
        checked += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        only.is_some() || checked > 250,
        "only {checked} fixtures checked"
    );
}

/// #1448: the Markdown stream of a document — a chunk per run of nodes as
/// its tree is lowered — put together is its Markdown, in the default mode
/// and in strict, on every fixture that converts without the models.
#[test]
fn the_markdown_stream_is_the_markdown() {
    let mut failures = Vec::new();
    let mut checked = 0;
    for (key, path) in fixtures() {
        for strict in [false, true] {
            let Ok(source) = SourceDocument::from_file(&path) else {
                continue;
            };
            if matches!(
                source.format,
                InputFormat::Pdf
                    | InputFormat::Image
                    | InputFormat::Audio
                    | InputFormat::Video
                    | InputFormat::MetsGbs
                    | InputFormat::Djvu
            ) {
                continue;
            }
            let converter = DocumentConverter::new().strict(strict);
            let Ok(result) = converter.convert(source.clone()) else {
                continue;
            };
            let markdown = result.document.export_to_markdown();
            let streamed: Result<String, _> = super::lower::with_piece(1, || {
                converter
                    .convert_streaming(source)
                    .map(|stream| stream.collect::<Result<Vec<String>, _>>())
            })
            .and_then(|chunks| chunks)
            .map(|chunks| chunks.concat());
            match streamed {
                Ok(streamed) if streamed == markdown => checked += 1,
                Ok(_) => failures.push(format!("{key} (strict {strict}): the stream differs")),
                Err(e) => failures.push(format!("{key} (strict {strict}): {e}")),
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(checked > 800, "only {checked} streams checked");
}

/// #1448: docling JSON read into an item tree
/// ([`docling_core::tree_json::tree_from_json`]) is the tree it was written
/// from — the JSON export of that tree is the JSON read, item for item, on
/// every JSON file of the corpora the reader takes: this crate's expected
/// files (all of them are taken) and upstream's groundtruth, whose files
/// hold what no tree of ours writes and must be refused, not rewritten.
/// `JSON_TREE_REPORT=1` prints what it does not take and why.
#[test]
fn json_read_into_a_tree_writes_back_the_json() {
    let report = std::env::var_os("JSON_TREE_REPORT").is_some();
    let (mut read, mut refused) = (0, std::collections::BTreeMap::<String, usize>::new());
    let mut failures = Vec::new();
    for path in json_corpus() {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if json.get("texts").is_none() {
            continue;
        }
        let name = path.to_string_lossy().replace('\\', "/");
        let name = name
            .split("/tests/data/")
            .last()
            .unwrap_or(&name)
            .to_string();
        let ours = name.contains("/expected/");
        let built = match docling_core::tree_json::tree_from_json(&json) {
            Ok(built) => built,
            Err(why) => {
                // The reason without the item it names: what kind of thing
                // the tree has no place for.
                let kind = why.split_once(": ").map_or(why.as_str(), |(_, k)| k);
                *refused.entry(kind.to_string()).or_default() += 1;
                if report {
                    println!("REFUSED {name}\t{why}");
                }
                if ours {
                    failures.push(format!("{name}: an expected file is refused ({why})"));
                }
                continue;
            }
        };
        let mut doc = DoclingDocument::new(json["name"].as_str().unwrap_or_default());
        for &(page_no, width, height) in &built.pages {
            doc.push(docling_core::Node::PageInfo {
                page_no,
                width,
                height,
            });
        }
        doc.tree = Some(built.tree);
        doc.page_images.extend(built.page_images);
        let back = doc.export_to_json_value();
        for part in [
            "body",
            "furniture",
            "groups",
            "texts",
            "pictures",
            "tables",
            "tracks",
            "pages",
        ] {
            if back.get(part) != json.get(part) {
                failures.push(format!("{name}: `{part}` comes back different"));
                if report {
                    let (a, b) = (json.get(part), back.get(part));
                    let (a, b) = (
                        serde_json::to_string(&a).unwrap_or_default(),
                        serde_json::to_string(&b).unwrap_or_default(),
                    );
                    let at = a
                        .bytes()
                        .zip(b.bytes())
                        .position(|(x, y)| x != y)
                        .unwrap_or(a.len().min(b.len()));
                    let from = at.saturating_sub(120);
                    println!(
                        "DIFFERS {name} {part}\n  read:    {}\n  written: {}",
                        a.get(from..(at + 120).min(a.len())).unwrap_or_default(),
                        b.get(from..(at + 120).min(b.len())).unwrap_or_default()
                    );
                }
                break;
            }
        }
        read += 1;
    }
    if report {
        for (why, n) in &refused {
            println!("REFUSES {n}\t{why}");
        }
        println!("READ {read}, refused {}", refused.values().sum::<usize>());
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(read > 600, "only {read} JSON files read into a tree");
}

/// Every docling JSON file in the repository's corpora: upstream's
/// groundtruth, this crate's expected files, the docling-JSON sources.
fn json_corpus() -> Vec<PathBuf> {
    fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(&path, out);
            } else if path.extension().is_some_and(|e| e == "json")
                && !path.to_string_lossy().ends_with(".pandoc.json")
            {
                out.push(path);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut out = Vec::new();
    collect(&root.join("tests/data"), &mut out);
    collect(&root.join("crates/docling/tests/data"), &mut out);
    out.sort();
    out
}

/// #1448: a docling JSON file read as a tree lowers to what the flat walk
/// of the same file reads — every export that reads nodes comes out the
/// same, on every JSON file of the corpora the tree takes. The two exports
/// that read the tree are meant to differ and are not compared: DocLang is
/// docling-core's serializer over the file's own items (on the 269 files
/// where the two differ, 1 036 lines from docling-core's export against
/// the flat walk's 21 175), and a chunk's `doc_items` name the file's own
/// refs, every run of an inline group among them — its text and headings
/// are the same. `JSON_TREE_REPORT=1` prints what is refused and what
/// differs, `TREE_PARITY_ONLY` narrows, `TREE_PARITY_DUMP=<dir>` writes
/// both sides (those two exports included).
#[test]
fn a_json_file_read_as_a_tree_lowers_to_the_flat_walk() {
    let report = std::env::var_os("JSON_TREE_REPORT").is_some();
    let only = std::env::var("TREE_PARITY_ONLY").ok();
    let dump = std::env::var_os("TREE_PARITY_DUMP").map(PathBuf::from);
    let mut refused = std::collections::BTreeMap::<String, usize>::new();
    let (mut same, mut differ) = (0, Vec::new());
    for path in json_corpus() {
        let key = path.to_string_lossy().replace('\\', "/");
        let key = key.split("/tests/data/").last().unwrap_or(&key).to_string();
        if only.as_deref().is_some_and(|o| !key.contains(o)) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if json.get("texts").is_none() || json.get("body").is_none() {
            continue;
        }
        let Ok((tree, flat)) = super::docling_json::read_both_ways(json, "doc", path.parent())
        else {
            continue;
        };
        let tree = match tree {
            Ok(tree) => tree,
            Err(why) => {
                let kind = why.split_once(": ").map_or(why.as_str(), |(_, k)| k);
                *refused.entry(kind.to_string()).or_default() += 1;
                if report {
                    println!("REFUSED {key}\t{why}");
                }
                continue;
            }
        };
        // DocLang and the chunks are meant to differ (above) and are not
        // compared, so they are rendered only to be dumped: DocLang alone
        // was three quarters of this test, 70 s of its 94.
        let skip: &[&str] = if dump.is_some() {
            &[]
        } else {
            &["doclang", "chunks"]
        };
        let (a, b) = (exports_except(&flat, skip), exports_except(&tree, skip));
        let names: Vec<&str> = a
            .iter()
            .zip(&b)
            .filter(|(x, y)| x.1 != y.1)
            .map(|(x, _)| x.0)
            .collect();
        if let Some(dir) = dump.as_ref().filter(|_| !names.is_empty()) {
            std::fs::create_dir_all(dir).unwrap();
            let stem = key.replace('/', "__");
            for ((name, x), (_, y)) in a.iter().zip(&b) {
                if x != y {
                    std::fs::write(dir.join(format!("{stem}.{name}.flat")), x).unwrap();
                    std::fs::write(dir.join(format!("{stem}.{name}.tree")), y).unwrap();
                }
            }
        }
        let names: Vec<&str> = names
            .into_iter()
            .filter(|n| !matches!(*n, "doclang" | "chunks"))
            .collect();
        if names.is_empty() {
            same += 1;
            continue;
        }
        differ.push(format!("{key}\t{}", names.join(",")));
    }
    if report {
        for line in &differ {
            println!("DIFF {line}");
        }
        for (why, n) in &refused {
            println!("REFUSES {n}\t{why}");
        }
    }
    if report {
        println!(
            "JSON-TREE same {same}, differ {}, refused {}",
            differ.len(),
            refused.values().sum::<usize>()
        );
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
    assert!(same > 600, "only {same} JSON files read as a tree");
}

/// #1454: every document has an item tree
/// ([`DoclingDocument::item_tree`]), and the tree's JSON is the document's —
/// the backend's own tree, or, for a backend without one, the tree its
/// export reads into. On every fixture that converts without the models;
/// `JSON_TREE_REPORT=1` prints the ones that have none and why.
#[test]
fn every_document_has_an_item_tree_whose_json_is_its_json() {
    use rayon::prelude::*;
    let report = std::env::var_os("JSON_TREE_REPORT").is_some();
    let only = std::env::var("TREE_PARITY_ONLY").ok();
    let mut fixtures = fixtures();
    if let Some(only) = &only {
        fixtures.retain(|(key, _)| key.contains(only.as_str()));
    }
    let outcomes: Vec<Option<Result<(), String>>> = fixtures
        .par_iter()
        .map(|(key, path)| {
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
            // Without the bitmaps: `json_read_into_a_tree_writes_back_the_json`
            // holds a picture's image through the tree on the corpus files.
            let doc = DocumentConverter::new()
                .keep_picture_images(false)
                .convert(source)
                .ok()?
                .document;
            let json = doc.export_to_json_value();
            let Some(tree) = doc.item_tree() else {
                let why = docling_core::tree_json::tree_from_json(&json)
                    .err()
                    .unwrap_or_default();
                return Some(Err(format!("{key}: no item tree ({why})")));
            };
            let mut twin = doc.clone();
            twin.tree = Some(tree.into_owned());
            Some(if twin.export_to_json_value() == json {
                Ok(())
            } else {
                Err(format!("{key}: the tree's JSON is not the document's"))
            })
        })
        .collect();
    let seen = outcomes.iter().flatten().count();
    let failures: Vec<&String> = outcomes
        .iter()
        .flatten()
        .filter_map(|o| o.as_ref().err())
        .collect();
    if report {
        for f in &failures {
            println!("NO-TREE {f}");
        }
        println!("ITEM-TREE {seen} documents, {} without", failures.len());
    }
    if only.is_some() {
        return;
    }
    assert!(seen > 400, "only {seen} fixtures converted");
    assert!(
        failures.is_empty(),
        "{}",
        failures
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// #1454, a measurement: the DocLang of every corpus JSON file whose items
/// carry provenance (docling's own PDF output, ours), read as a tree —
/// `PAGED_DUMP=<dir>` writes `<stem>.nodes.dclg` (the nodes' writer) and,
/// where the tree's serializer covers the file, `<stem>.tree.dclg`;
/// docling-core's `export_to_doclang()` of the same file is the reference.
/// `PAGED_EXTRA=<dir>` adds a directory of JSON files (our own PDF output).
#[test]
#[ignore = "a measurement, run by hand: --ignored --nocapture"]
fn paged_json_doclang_from_nodes_and_from_the_tree() {
    let Some(dir) = std::env::var_os("PAGED_DUMP").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let only = std::env::var("TREE_PARITY_ONLY").ok();
    let mut files = json_corpus();
    if let Some(extra) = std::env::var_os("PAGED_EXTRA") {
        for entry in std::fs::read_dir(extra).into_iter().flatten().flatten() {
            if entry.path().extension().is_some_and(|e| e == "json") {
                files.push(entry.path());
            }
        }
    }
    let (mut paged, mut covered) = (0, 0);
    for path in files {
        let key = path.to_string_lossy().replace('\\', "/");
        let key = key.split("/tests/data/").last().unwrap_or(&key).to_string();
        if only.as_deref().is_some_and(|o| !key.contains(o)) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let has_prov = ["texts", "tables", "pictures"].iter().any(|bucket| {
            json[bucket].as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|i| i["prov"].as_array().is_some_and(|p| !p.is_empty()))
            })
        });
        if !has_prov || json.get("body").is_none() {
            continue;
        }
        let Ok((Ok(tree), _flat)) = super::docling_json::read_both_ways(json, "doc", path.parent())
        else {
            continue;
        };
        paged += 1;
        let stem = key.replace('/', "__");
        std::fs::write(
            dir.join(format!("{stem}.src")),
            path.to_string_lossy().as_bytes(),
        )
        .unwrap();
        std::fs::write(
            dir.join(format!("{stem}.nodes.dclg")),
            tree.doclang_from_nodes(),
        )
        .unwrap();
        if let Some(xml) = tree.doclang_from_tree() {
            covered += 1;
            std::fs::write(dir.join(format!("{stem}.tree.dclg")), xml).unwrap();
        }
    }
    println!("PAGED {paged} files with provenance, {covered} covered by the tree serializer");
}

/// #1454, a measurement with the models: every PDF of the corpus converted
/// once, its DocLang written by the nodes' writer (what a PDF exported
/// before) and as it is exported now (the tree of its JSON, serialized by
/// docling-core's port). `PDF_DOCLANG_DUMP=<dir>` writes `<name>.nodes.dclg`
/// and `<name>.dclg`; score both against docling's archive, or against
/// docling-core's export of docling's groundtruth JSON. Run the test binary
/// from the repo root, where `.models/` and the docling-parse shim resolve.
#[test]
#[ignore = "a measurement with the models, run by hand"]
#[cfg(feature = "pdf")]
fn pdf_doclang_from_nodes_and_as_exported() {
    let Some(dir) = std::env::var_os("PDF_DOCLANG_DUMP").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let only = std::env::var("TREE_PARITY_ONLY").ok();
    let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/pdf/sources");
    let mut files: Vec<PathBuf> = std::fs::read_dir(sources)
        .expect("the PDF corpus")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "pdf"))
        .collect();
    files.sort();
    let converter = crate::DocumentConverter::new();
    for path in files {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if only.as_deref().is_some_and(|o| !name.contains(o)) {
            continue;
        }
        let Ok(result) = converter.convert(crate::SourceDocument::from_file(&path).unwrap()) else {
            println!("PDF {name}: not converted");
            continue;
        };
        let doc = result.document;
        let nodes = doc.doclang_from_nodes();
        let exported = doc
            .export_to_doclang_with_images(docling_core::ImageMode::Placeholder)
            .0;
        println!(
            "PDF {name}: {} lines from the nodes, {} exported{}",
            nodes.lines().count(),
            exported.lines().count(),
            if doc.derived_tree().is_some() {
                ""
            } else {
                " (no tree: the nodes' writer)"
            }
        );
        std::fs::write(dir.join(format!("{name}.nodes.dclg")), nodes).unwrap();
        std::fs::write(dir.join(format!("{name}.dclg")), exported).unwrap();
    }
}

/// Where the DocLang ratchet is recorded.
const DOCLANG_BASELINE: &str = "tests/data/doclang_parity.tsv";

/// #1448: the distance between the two DocLang writers on the documents
/// without an item tree. Their DocLang is written from the flat nodes
/// (`doclang.rs`); the tree their JSON reads into
/// ([`DoclingDocument::derived_tree`]) serializes through docling-core's
/// port (`doclang_tree.rs`) — to docling-core's own
/// `export_to_doclang()` of that JSON, byte for byte, on every fixture
/// (measured with docling-core 2.110). Where the two differ the nodes are
/// usually the *better* document: the flat JSON bakes Markdown into a list
/// item's, a cell's and a linked heading's text, which the nodes' writer
/// reads back into `<bold>` and `<href>`. So each line of
/// `tests/data/doclang_parity.tsv` is something the JSON of a flat
/// document does not say yet (or a rule the nodes' writer has not
/// learned), with the count of lines that differ; when it is empty the
/// nodes' writer has nothing left to add and the tree's can take over. A
/// ratchet both ways: `DOCLING_RS_REGEN=1` records a move.
/// `TREELESS_DUMP=<dir>` writes both and the JSON, `TREE_PARITY_ONLY`
/// narrows.
#[test]
fn the_nodes_doclang_and_the_derived_trees_differ_only_where_recorded() {
    use rayon::prelude::*;
    let dump = std::env::var_os("TREELESS_DUMP").map(PathBuf::from);
    if let Some(dir) = &dump {
        std::fs::create_dir_all(dir).unwrap();
    }
    let only = std::env::var("TREE_PARITY_ONLY").ok();
    let mut fixtures = fixtures();
    if let Some(only) = &only {
        fixtures.retain(|(key, _)| key.contains(only.as_str()));
    }
    let measured: Vec<(String, Option<usize>)> = fixtures
        .par_iter()
        .map(|(key, path)| {
            let lines = (|| {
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
                let doc = DocumentConverter::new()
                    .keep_picture_images(false)
                    .convert(source)
                    .ok()?
                    .document;
                let tree = doc.derived_tree()?;
                let placeholder = docling_core::ImageMode::Placeholder;
                let from_nodes = doc.doclang_from_nodes();
                let mut twin = doc.clone();
                twin.tree = Some(tree);
                let from_tree = twin.export_to_doclang_with_images(placeholder).0;
                if let Some(dir) = &dump {
                    let stem = key.replace('/', "__");
                    let json = twin.export_to_json_value().to_string();
                    std::fs::write(dir.join(format!("{stem}.json")), json).unwrap();
                    std::fs::write(dir.join(format!("{stem}.nodes.dclg")), &from_nodes).unwrap();
                    std::fs::write(dir.join(format!("{stem}.tree.dclg")), &from_tree).unwrap();
                }
                // Lines of one that the other does not have, both ways.
                let mut count: std::collections::HashMap<&str, i64> = Default::default();
                for line in from_nodes.lines() {
                    *count.entry(line.trim()).or_default() += 1;
                }
                for line in from_tree.lines() {
                    *count.entry(line.trim()).or_default() -= 1;
                }
                Some(count.values().map(|n| n.unsigned_abs() as usize).sum())
            })();
            (key.clone(), lines)
        })
        .collect();
    if only.is_some() {
        for (key, lines) in &measured {
            println!("{key}\t{}", lines.map_or("-".into(), |n| n.to_string()));
        }
        return;
    }
    let derived = measured.iter().filter(|(_, d)| d.is_some()).count();
    assert!(derived > 150, "only {derived} fixtures derive a tree");
    let now: BTreeMap<String, String> = measured
        .into_iter()
        .filter_map(|(key, d)| Some((key, d?)))
        .filter(|(_, lines)| *lines > 0)
        .map(|(key, lines)| (key, lines.to_string()))
        .collect();
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(DOCLANG_BASELINE);
    let header = format!(
        "# Fixtures without an item tree whose DocLang differs between the flat nodes'\n\
         # writer and the tree their JSON reads into (#1448), with the lines that differ\n\
         # — see src/backend/tree_parity.rs. {} of {derived} fixtures.\n\
         # Regenerate: DOCLING_RS_REGEN=1.\n",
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
    for (key, lines) in &now {
        match recorded.get(key) {
            None => report.push(format!("new:     {key}\t{lines}")),
            Some(was) if was != lines => report.push(format!("changed: {key}\t{was} -> {lines}")),
            Some(_) => {}
        }
    }
    for key in recorded.keys().filter(|k| !now.contains_key(*k)) {
        report.push(format!("gone:    {key}"));
    }
    assert!(
        report.is_empty(),
        "the two DocLang writers moved relative to {DOCLANG_BASELINE} — record an \
         intended move with DOCLING_RS_REGEN=1:\n{}",
        report.join("\n")
    );
}

/// #1448, a measurement: for every fixture **without** an item tree, the
/// exports of its nodes against the exports of the nodes its own JSON
/// reads back to — what giving the backend a tree (its JSON's) and
/// lowering it would change. `TREELESS_DUMP=<dir>` writes what differs.
#[test]
#[ignore = "a measurement, run by hand: --ignored --nocapture"]
fn treeless_fixtures_against_their_json() {
    let dump = std::env::var_os("TREELESS_DUMP").map(PathBuf::from);
    let only = std::env::var("TREE_PARITY_ONLY").ok();
    let mut by_format: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
    let mut lines = Vec::new();
    let mut refused = 0;
    for (key, path) in fixtures() {
        if only.as_deref().is_some_and(|o| !key.contains(o)) {
            continue;
        }
        let Ok(source) = SourceDocument::from_file(&path) else {
            continue;
        };
        if matches!(
            source.format,
            InputFormat::Pdf
                | InputFormat::Image
                | InputFormat::Audio
                | InputFormat::Video
                | InputFormat::MetsGbs
                | InputFormat::Djvu
        ) {
            continue;
        }
        let Ok(result) = DocumentConverter::new()
            .keep_picture_images(false)
            .convert(source)
        else {
            continue;
        };
        let doc = result.document;
        if doc.tree.is_some() {
            continue;
        }
        let before = exports(&doc);
        let json = doc.export_to_json_value();
        // Through the tree the JSON reads into, lowered in the flavor asked
        // for (`TREE_PARITY_FLAVOR`, the reader's own by default).
        use docling_core::tree::TreeFlavor;
        let flavor = match std::env::var("TREE_PARITY_FLAVOR").as_deref() {
            Ok("office") => TreeFlavor::Office,
            Ok("html") => TreeFlavor::Html,
            Ok("backend") => TreeFlavor::Backend,
            Ok("markdown") => TreeFlavor::Markdown,
            _ => TreeFlavor::Docling,
        };
        let built = match docling_core::tree_json::tree_from_json(&json) {
            Ok(built) => built,
            Err(why) => {
                lines.push(format!("{key}\tREFUSED {why}"));
                by_format
                    .entry(key.split('/').next().unwrap_or("").to_string())
                    .or_default()
                    .0 += 1;
                refused += 1;
                continue;
            }
        };
        let mut back = doc.clone();
        back.set_nodes(super::lower::lowered(&built.tree, flavor, &built.pages));
        back.derive_table_cells();
        let after = exports(&back);
        let differ: Vec<&str> = before
            .iter()
            .zip(&after)
            .filter(|(a, b)| a.1 != b.1)
            .map(|(a, _)| a.0)
            .collect();
        let format = key.split('/').next().unwrap_or("").to_string();
        let slot = by_format.entry(format).or_default();
        slot.0 += 1;
        if !differ.is_empty() {
            slot.1 += 1;
            lines.push(format!("{key}\t{}", differ.join(",")));
            if let Some(dir) = &dump {
                std::fs::create_dir_all(dir).unwrap();
                let stem = key.replace('/', "__");
                for ((name, a), (_, b)) in before.iter().zip(&after) {
                    if a != b {
                        std::fs::write(dir.join(format!("{stem}.{name}.nodes")), a).unwrap();
                        std::fs::write(dir.join(format!("{stem}.{name}.json")), b).unwrap();
                    }
                }
            }
        }
    }
    for line in &lines {
        println!("DIFF {line}");
    }
    let (total, differing) = by_format
        .values()
        .fold((0, 0), |acc, v| (acc.0 + v.0, acc.1 + v.1));
    for (format, (n, d)) in &by_format {
        println!("FORMAT {format}: {d} of {n} differ");
    }
    println!("TOTAL {differing} of {total} treeless fixtures differ, {refused} have no tree");
}
