//! Slide media (#1286 K4, docling#4752 / docling#5566): `keep_media`,
//! `keep_source` and `convert_media` over our `slide_media.pptx` /
//! `slide_media.odp` fixtures (`scripts/dev/gen_slide_media_fixtures.py`)
//! and an audio input.
//!
//! The archive layout was checked against docling 2.156's `docling convert
//! --keep-media --keep-source --to dclx` of the same deck: every part but
//! the pictures' PNG bytes (pixel-identical) byte for byte, and
//! `[Content_Types].xml` but for the source's media type — docling reports
//! the deck as `presentationml.template`, we take the `.pptx` extension's.
use std::io::Read;
use std::path::{Path, PathBuf};

use docling::{ConversionStatus, DocumentConverter, ImageSources, SourceDocument};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)
}

fn parts(dclx: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(dclx)).expect("zip");
    (0..zip.len())
        .map(|i| {
            let mut f = zip.by_index(i).expect("entry");
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes).expect("read");
            (f.name().expect("name").to_string(), bytes)
        })
        .collect()
}

fn part<'a>(parts: &'a [(String, Vec<u8>)], name: &str) -> &'a [u8] {
    &parts
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no part {name}"))
        .1
}

/// `keep_media` holds each embedded slide medium — `audio/N.*` /
/// `video/N.*` by its `<track>`'s position, a linked one left out (no
/// fetch allowed) — and `keep_source` stores the deck as `source.pptx`,
/// named in `source-metadata.xml`; the relationships and content types are
/// the `doclang` package's. The archive reads back with its media held.
#[test]
fn kept_media_and_source_go_into_the_archive() {
    let path = fixture("tests/data/pptx/sources/slide_media.pptx");
    let deck = std::fs::read(&path).unwrap();
    let doc = DocumentConverter::new()
        .keep_media(true)
        .keep_source(true)
        .convert(SourceDocument::from_file(&path).unwrap())
        .expect("converts")
        .document;
    let dclx = docling::dclx::to_dclx_bytes(&doc);
    let p = parts(&dclx);
    let names: Vec<&str> = p.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names
            .iter()
            .filter(|n| !n.starts_with("assets/"))
            .copied()
            .collect::<Vec<_>>(),
        [
            "[Content_Types].xml",
            "_rels/.rels",
            "audio/2.m4a",
            "document.xml",
            "source-metadata.xml",
            "source.pptx",
            "video/1.mp4",
            "video/4.mp4",
            "video/5.mp4"
        ]
    );
    assert_eq!(part(&p, "video/1.mp4"), b"not decoded by the backend");
    assert_eq!(part(&p, "source.pptx"), deck.as_slice());
    assert_eq!(
        std::str::from_utf8(part(&p, "source-metadata.xml")).unwrap(),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<source xmlns=\"http://doclang.ai/ns/package/2026/source-metadata\" name=\"slide_media.pptx\"/>\n"
    );
    let rels = std::str::from_utf8(part(&p, "_rels/.rels")).unwrap();
    assert!(rels.contains("Type=\"http://doclang.ai/ns/package/2026/relationships/source\"\n    Target=\"source.pptx\"/>"), "{rels}");
    let types = std::str::from_utf8(part(&p, "[Content_Types].xml")).unwrap();
    for t in [
        "<Default Extension=\"m4a\" ContentType=\"audio/mp4\"/>",
        "<Default Extension=\"mp4\" ContentType=\"video/mp4\"/>",
        "<Default Extension=\"pptx\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.presentation\"/>",
        "<Override PartName=\"/source-metadata.xml\" ContentType=\"application/vnd.doclang.source-metadata+xml\"/>",
    ] {
        assert!(types.contains(t), "{t} in {types}");
    }
    // The JSON keeps the reference only.
    let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
    assert_eq!(
        json["tracks"][0]["video"],
        serde_json::json!({ "mimetype": "video/mp4", "uri": "ppt/media/media1.mp4" })
    );
    // Read back: the archive's media is the tracks' again, and written
    // out once more.
    let back = DocumentConverter::new()
        .convert(SourceDocument::from_bytes(
            "deck.dclx",
            docling::InputFormat::Dclx,
            dclx.clone(),
        ))
        .expect("reads")
        .document;
    let json: serde_json::Value = serde_json::from_str(&back.export_to_json()).unwrap();
    assert_eq!(
        json["tracks"][1]["audio"],
        serde_json::json!({ "mimetype": "audio/mp4", "uri": "audio/2.m4a" })
    );
    let again = parts(&docling::dclx::to_dclx_bytes(&back));
    assert_eq!(part(&again, "audio/2.m4a"), b"not decoded by the backend");
}

/// docling#5566: a slide's media file that cannot be converted keeps its
/// track (and cover) and makes the result a partial success, reported once
/// per file however many slides show it; the Markdown is the deck's.
#[test]
fn a_medium_that_cannot_be_converted_is_a_partial_success() {
    let path = fixture("tests/data/pptx/sources/slide_media.pptx");
    let plain = DocumentConverter::new()
        .convert(SourceDocument::from_file(&path).unwrap())
        .unwrap();
    let result = DocumentConverter::new()
        .convert_media(true)
        .convert(SourceDocument::from_file(&path).unwrap())
        .expect("converts");
    assert_eq!(result.status, ConversionStatus::PartialSuccess);
    let messages: Vec<&str> = result
        .errors
        .iter()
        .map(|e| e.error_message.as_str())
        .collect();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(
        messages[0].starts_with("Media file ppt/media/media1.mp4 cannot be converted: "),
        "{messages:?}"
    );
    assert_eq!(
        result.document.export_to_markdown(),
        plain.document.export_to_markdown()
    );
    assert_eq!(plain.status, ConversionStatus::Success);
}

/// A linked file is loaded only under the image-source policy, from inside
/// the document's folder: the ODP's `../sounds/tone.mp3` is outside it.
#[test]
fn a_linked_medium_outside_the_document_folder_is_not_loaded() {
    let path = fixture("tests/data/odf/sources/slide_media.odp");
    let without = DocumentConverter::new()
        .keep_media(true)
        .convert(SourceDocument::from_file(&path).unwrap())
        .unwrap();
    // Not allowed to fetch: skipped with a warning, no error.
    assert_eq!(without.status, ConversionStatus::Success);
    let with = DocumentConverter::new()
        .keep_media(true)
        .image_sources(ImageSources::Local)
        .convert(SourceDocument::from_file(&path).unwrap())
        .unwrap();
    assert_eq!(with.status, ConversionStatus::PartialSuccess);
    assert!(
        with.errors[0]
            .error_message
            .starts_with("Media file ../sounds/tone.mp3 cannot be loaded: "),
        "{:?}",
        with.errors
    );
}

/// docling's `_keep_media`: an audio input is its own track's recording; a
/// kept source that is that recording is stored once, the source
/// relationship pointing at `audio/1.mp3`. Needs the Whisper models.
#[test]
fn an_audio_input_is_its_tracks_recording() {
    let root = fixture("../..");
    if !root.join(".models/asr/encoder_model.onnx").exists() {
        eprintln!("skipping: needs the Whisper models");
        return;
    }
    std::env::set_current_dir(&root).unwrap();
    let path = root.join("tests/data/audio/sources/sample_10s.mp3");
    let doc = DocumentConverter::new()
        .keep_media(true)
        .keep_source(true)
        .convert(SourceDocument::from_file(&path).unwrap())
        .expect("transcribes")
        .document;
    let json: serde_json::Value = serde_json::from_str(&doc.export_to_json()).unwrap();
    assert_eq!(json["tracks"][0]["audio"]["mimetype"], "audio/mpeg");
    assert!(json["tracks"][0]["audio"]["uri"]
        .as_str()
        .unwrap()
        .ends_with("sample_10s.mp3"));
    let p = parts(&docling::dclx::to_dclx_bytes(&doc));
    let names: Vec<&str> = p.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "[Content_Types].xml",
            "_rels/.rels",
            "audio/1.mp3",
            "document.xml",
            "source-metadata.xml"
        ]
    );
    let rels = std::str::from_utf8(part(&p, "_rels/.rels")).unwrap();
    assert!(rels.contains("Target=\"audio/1.mp3\"/>"), "{rels}");
}
