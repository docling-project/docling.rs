//! `.dclx` packaging: the DocLang OPC archive (`doclang.pack` counterpart).
//!
//! Layout, as the Python `doclang` package's `pack` writes it:
//! `[Content_Types].xml` and `_rels/.rels`, one
//! `assets/image_NNNNNN_<sha256>.png` part per picture the markup references
//! (docling's `save_as_doclang_archive` stores every picture asset as PNG),
//! each track's held recording (`audio/N.*`, `video/N.*`), the kept source
//! (`source.<ext>`, `source-metadata.xml`), and `document.xml` — the
//! [`DoclingDocument::export_to_doclang`] markup plus a single trailing
//! newline. Entries are deflate-compressed and written in the reference's
//! lexicographic order. Page images (`pages/`) are not emitted: the backends
//! keep none by default, like docling.

use std::io::Write;

use docling_core::DoclingDocument;
use zip::write::SimpleFileOptions;

/// The `doclang` package's `_DEFAULT_CONTENT_TYPES`, in its order: an
/// extension's `<Default>` is declared when a part of the archive has it.
const DEFAULT_CONTENT_TYPES: &[(&str, &str)] = &[
    (
        "rels",
        "application/vnd.openxmlformats-package.relationships+xml",
    ),
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("webp", "image/webp"),
    ("svg", "image/svg+xml"),
    ("mp3", "audio/mpeg"),
    ("m4a", "audio/mp4"),
    ("aac", "audio/aac"),
    ("ogg", "audio/ogg"),
    ("opus", "audio/ogg"),
    ("wav", "audio/wav"),
    ("flac", "audio/flac"),
    ("wma", "audio/x-ms-wma"),
    ("aif", "audio/x-aiff"),
    ("aiff", "audio/x-aiff"),
    ("mp4", "video/mp4"),
    ("webm", "video/webm"),
    ("mkv", "video/x-matroska"),
    ("mov", "video/quicktime"),
    ("m4v", "video/x-m4v"),
    ("wmv", "video/x-ms-wmv"),
    ("asf", "video/x-ms-asf"),
    ("avi", "video/x-msvideo"),
    ("mpg", "video/mpeg"),
    ("mpeg", "video/mpeg"),
    ("flv", "video/x-flv"),
    ("pdf", "application/pdf"),
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    ("doc", "application/msword"),
    ("xls", "application/vnd.ms-excel"),
    ("ppt", "application/vnd.ms-powerpoint"),
];

const DOCUMENT_CONTENT_TYPE: &str = "application/vnd.doclang.document+xml";
const SOURCE_METADATA_CONTENT_TYPE: &str = "application/vnd.doclang.source-metadata+xml";
const RELATIONSHIP_TYPES: &str = "http://doclang.ai/ns/package/2026/relationships/";

/// `_extension`: a part's extension, lowercased.
fn extension(part: &str) -> Option<String> {
    let name = part.rsplit('/').next().unwrap_or(part);
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())
}

/// `_source_part_name`: `source.<ext>` with up to two extensions of the
/// original name (`source.tar.gz`), `source` without a reliable one.
fn source_part_name(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut pieces = lower.split('.');
    let stem = pieces.next().unwrap_or("");
    let extensions: Vec<&str> = pieces.collect();
    if stem.is_empty() || extensions.is_empty() || extensions.last() == Some(&"rels") {
        return "source".into();
    }
    let ok = |e: &str| {
        (1..=16).contains(&e.len())
            && e.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    };
    let mut kept: Vec<&str> = Vec::new();
    for e in extensions.iter().rev().take(2) {
        if !ok(e) {
            break;
        }
        kept.insert(0, e);
    }
    if kept.is_empty() {
        "source".into()
    } else {
        format!("source.{}", kept.join("."))
    }
}

/// `quoteattr`: an XML attribute value with its quotes.
fn quote_attr(v: &str) -> String {
    let escaped = v
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\n', "&#10;")
        .replace('\r', "&#13;")
        .replace('\t', "&#9;");
    if !escaped.contains('"') {
        format!("\"{escaped}\"")
    } else if !escaped.contains('\'') {
        format!("'{escaped}'")
    } else {
        format!("\"{}\"", escaped.replace('"', "&quot;"))
    }
}

/// Serialize `doc` into `.dclx` bytes — the `doclang` package's `pack` as
/// docling-core's `save_as_doclang_archive` calls it: `document.xml`, the
/// pictures' `assets/`, each track's held recording as `audio/N.*` /
/// `video/N.*` (`N` its `<track>`'s position, #1286), the original source
/// when the document keeps one ([`DoclingDocument::archive_source`]:
/// `source.<ext>` plus `source-metadata.xml` naming it — or, when it is the
/// track's recording itself, that part, stored once), then `_rels/.rels`
/// and `[Content_Types].xml` declaring only the extensions the archive
/// uses. Entries in the staged tree's lexicographic order, deflated.
pub fn to_dclx_bytes(doc: &DoclingDocument) -> Vec<u8> {
    let (xml, assets) = doc.export_to_doclang_with_assets();
    let xml = format!("{xml}\n");
    // Pictures: PNG and JPEG arrive as PNG, anything else is converted
    // here; an image no decoder reads is left out (its `<src>` still names
    // it, as a docling archive would name a picture PIL failed to save).
    // A track's recording is stored as it is.
    let mut parts: Vec<(String, Vec<u8>)> = assets
        .into_iter()
        .filter_map(|(path, bytes)| {
            if path.starts_with("audio/")
                || path.starts_with("video/")
                || bytes.starts_with(b"\x89PNG\r\n\x1a\n")
            {
                return Some((path, bytes));
            }
            let img = image::load_from_memory(&bytes).ok()?;
            let mut png = std::io::Cursor::new(Vec::new());
            img.write_to(&mut png, image::ImageFormat::Png).ok()?;
            Some((path, png.into_inner()))
        })
        .collect();
    let mut defaults: Vec<(String, String)> = DEFAULT_CONTENT_TYPES
        .iter()
        .map(|(e, c)| (e.to_string(), c.to_string()))
        .collect();
    let mut overrides: Vec<(String, String)> =
        vec![("document.xml".into(), DOCUMENT_CONTENT_TYPE.into())];
    let mut relationships = vec![(
        format!("{RELATIONSHIP_TYPES}document"),
        "document.xml".to_string(),
    )];
    if let Some(src) = &doc.archive_source {
        // `_place_source`: a source that is a part already (the recording
        // of an ASR or video input under `keep_media`) is not stored twice.
        let part = match parts
            .iter()
            .find(|(_, b)| b.as_slice() == src.data.as_slice())
        {
            Some((path, _)) => path.clone(),
            None => {
                let part = source_part_name(&src.name);
                parts.push((part.clone(), src.data.as_ref().clone()));
                part
            }
        };
        // `_declare_content_type`: a `<Default>` for a new extension, an
        // `<Override>` where the extension's differs.
        let ext = extension(&part);
        let current = overrides
            .iter()
            .find(|(p, _)| *p == part)
            .map(|(_, c)| c.clone())
            .or_else(|| {
                ext.as_ref().and_then(|e| {
                    defaults
                        .iter()
                        .find(|(d, _)| d == e)
                        .map(|(_, c)| c.clone())
                })
            });
        if current.as_deref() != Some(src.mimetype.as_str()) {
            match ext {
                Some(e) if !defaults.iter().any(|(d, _)| *d == e) => {
                    defaults.push((e, src.mimetype.clone()))
                }
                _ => overrides.push((part.clone(), src.mimetype.clone())),
            }
        }
        relationships.push((format!("{RELATIONSHIP_TYPES}source"), part));
        if !src.name.is_empty() {
            parts.push((
                "source-metadata.xml".into(),
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<source xmlns=\"http://doclang.ai/ns/package/2026/source-metadata\" name={}/>\n",
                    quote_attr(&src.name)
                )
                .into_bytes(),
            ));
            overrides.push((
                "source-metadata.xml".into(),
                SOURCE_METADATA_CONTENT_TYPE.into(),
            ));
            relationships.push((
                format!("{RELATIONSHIP_TYPES}source-metadata"),
                "source-metadata.xml".into(),
            ));
        }
    }
    let mut rels = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n",
    );
    for (i, (ty, target)) in relationships.iter().enumerate() {
        rels.push_str(&format!(
            "  <Relationship Id=\"rId{}\"\n    Type={}\n    Target={}/>\n",
            i + 1,
            quote_attr(ty),
            quote_attr(target)
        ));
    }
    rels.push_str("</Relationships>\n");
    // The extensions of the parts without an override, `_rels/.rels` included.
    let used: std::collections::HashSet<String> = parts
        .iter()
        .map(|(p, _)| p.as_str())
        .chain(["_rels/.rels", "document.xml"])
        .filter(|p| !overrides.iter().any(|(o, _)| o == p))
        .filter_map(extension)
        .collect();
    let mut types = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\n",
    );
    for (ext, ct) in defaults.iter().filter(|(e, _)| used.contains(e)) {
        types.push_str(&format!(
            "  <Default Extension={} ContentType={}/>\n",
            quote_attr(ext),
            quote_attr(ct)
        ));
    }
    for (part, ct) in &overrides {
        types.push_str(&format!(
            "  <Override PartName={} ContentType={}/>\n",
            quote_attr(&format!("/{part}")),
            quote_attr(ct)
        ));
    }
    types.push_str("</Types>\n");
    parts.push(("[Content_Types].xml".into(), types.into_bytes()));
    parts.push(("_rels/.rels".into(), rels.into_bytes()));
    parts.push(("document.xml".into(), xml.into_bytes()));
    // `sorted(stage.rglob("*"))`: the staged tree in path order.
    parts.sort_by(|a, b| a.0.cmp(&b.0));
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (path, bytes) in &parts {
            zip.start_file(path.as_str(), opts).expect("zip start");
            zip.write_all(bytes).expect("zip write");
        }
        zip.finish().expect("zip finish");
    }
    buf.into_inner()
}

/// Write `doc` as a `.dclx` archive at `path`.
pub fn save_as_dclx(doc: &DoclingDocument, path: &std::path::Path) -> std::io::Result<()> {
    std::fs::write(path, to_dclx_bytes(doc))
}

/// Deflate arbitrary `(name, bytes)` entries into one zip archive — the
/// generic sibling of [`to_dclx_bytes`], for callers that batch rendered
/// outputs rather than OPC parts (docling-serve's `zip` output target, #303).
pub fn zip_bytes<'a>(entries: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in entries {
            zip.start_file(name, opts).expect("zip start");
            zip.write_all(bytes).expect("zip write");
        }
        zip.finish().expect("zip finish");
    }
    buf.into_inner()
}
