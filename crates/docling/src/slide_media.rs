//! The media a converted document plays (docling#4752's `_process_media`,
//! #1286): keep it in its track for a DocLang archive (`keep_media`),
//! transcribe it into its track (`convert_media`, docling's
//! `do_media_conversion`), and keep the input itself for the archive
//! (`keep_source`).
//!
//! A slide's video or audio object is a track whose `MediaRef` only says
//! where the file is (`backend/media.rs`): a part of the package, or a link.
//! Here it is loaded — a part from the input's own bytes; a link under the
//! image-source policy, as docling loads it under `enable_remote_fetch` /
//! `enable_local_fetch` — once per file, however many slides show it, and
//! converted once by the ASR pipeline (audio) or the video pipeline (video:
//! the transcript and the sampled frames). The transcript goes in the
//! track, in the flat nodes and in the item tree alike, each item with the
//! track's location and content layer. A file that cannot be loaded or
//! converted keeps its track (and cover) and is reported: the result is a
//! partial success (docling#5566). A file the policy does not allow, or a
//! video container the video pipeline cannot read, is skipped with a
//! warning, as upstream does.

use std::collections::HashMap;
use std::sync::Arc;

use docling_core::tree::TreeKind;
use docling_core::{ArchiveSource, DoclingDocument, MediaRef, Node};

use crate::backend::media::{media_file_name, MediaKind};
use crate::{ErrorItem, InputFormat, SourceDocument};

/// The largest linked media file fetched from a URL (docling's
/// `MAX_LINKED_MEDIA_BYTES`).
const MAX_LINKED_MEDIA_BYTES: u64 = 512 * 1024 * 1024;

/// The video containers the video pipeline reads (docling's
/// `FFMPEG_DEMUXER_BY_SUFFIX`): another one is kept but not converted.
const CONVERTIBLE_VIDEO: &[&str] = &["mp4", "mov", "mkv", "webm", "avi"];

/// What [`process`] does, from the converter's options.
pub(crate) struct MediaOptions<'a> {
    pub convert: bool,
    pub keep_media: bool,
    pub keep_source: bool,
    pub images: crate::ImagePolicy,
    pub asr_model: Option<&'a str>,
    pub asr_lang: Option<&'a str>,
    #[cfg(feature = "asr")]
    pub frames: crate::video::FrameOptions,
}

/// The input's media type for the archive's source part (docling's
/// `origin.mimetype`): a media file's, an office or PDF format's, a few
/// common text ones, else `application/octet-stream`.
fn source_mimetype(source: &SourceDocument) -> String {
    if let Some(m) = docling_core::media_type_of(&file_name(source)) {
        return m.to_string();
    }
    let ext = source.extension.as_deref().unwrap_or("");
    match ext {
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "doc" => "application/msword",
        "xls" => "application/vnd.ms-excel",
        "ppt" => "application/vnd.ms-powerpoint",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "html" | "htm" => "text/html",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "txt" => "text/plain",
        "vtt" => "text/vtt",
        "json" => "application/json",
        "xml" => "application/xml",
        "epub" => "application/epub+zip",
        "rtf" => "application/rtf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "tif" | "tiff" => "image/tiff",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// The input's file name with its extension (docling's `origin.filename`):
/// the path's, else the name, its extension added back when the name lost
/// it.
fn file_name(source: &SourceDocument) -> String {
    if let Some(name) = source.path.as_ref().and_then(|p| p.file_name()) {
        return name.to_string_lossy().into_owned();
    }
    match source.extension.as_deref() {
        Some(ext)
            if !source
                .name
                .to_ascii_lowercase()
                .ends_with(&format!(".{ext}")) =>
        {
            format!("{}.{ext}", source.name)
        }
        _ => source.name.clone(),
    }
}

/// Keep, convert and archive the media of `doc` per `opts`; problems that
/// leave the document standing go to `errors`.
pub(crate) fn process(
    doc: &mut DoclingDocument,
    source: &SourceDocument,
    opts: &MediaOptions,
    errors: &mut Vec<ErrorItem>,
) {
    let input = (opts.keep_source || opts.keep_media).then(|| Arc::new(source.bytes.clone()));
    if opts.keep_source {
        doc.archive_source = Some(ArchiveSource {
            name: file_name(source),
            mimetype: source_mimetype(source),
            data: input.clone().expect("kept"),
        });
    }
    match source.format {
        InputFormat::Audio | InputFormat::Video if opts.keep_media => {
            keep_input_media(doc, source, input.expect("kept"))
        }
        InputFormat::Audio | InputFormat::Video => {}
        _ if opts.keep_media || opts.convert => process_tracks(doc, source, opts, errors),
        _ => {}
    }
}

/// docling's `_keep_media` (ASR and video pipelines): the input itself is
/// the recording of the first track — a video's `video`, an audio file's
/// `audio`. docling references only a file input, by its path; any input
/// is held here (`uri` its path, else its name), so a server's upload is
/// archived too.
fn keep_input_media(doc: &mut DoclingDocument, source: &SourceDocument, data: Arc<Vec<u8>>) {
    let name = file_name(source);
    let Some(mimetype) = docling_core::media_type_of(&name) else {
        eprintln!("warning: media not kept: cannot tell the media type of {name:?}");
        return;
    };
    let uri = source
        .path
        .as_ref()
        .and_then(|p| p.canonicalize().ok())
        .map_or(name, |p| p.to_string_lossy().into_owned());
    let media = MediaRef {
        mimetype: mimetype.to_string(),
        uri,
        data: Some(data),
    };
    let video = mimetype.starts_with("video/");
    if let Some(Node::TrackItem {
        audio, video: v, ..
    }) = doc
        .nodes_mut()
        .iter_mut()
        .find(|n| matches!(n, Node::TrackItem { .. }))
    {
        if video {
            *v = Some(media);
        } else {
            *audio = Some(media);
        }
    }
}

/// The flat stream's tracks in document order (a slide's sits in its
/// location wrapper).
fn flat_tracks<'a>(nodes: &'a mut [Node], out: &mut Vec<&'a mut Node>) {
    for node in nodes {
        match node {
            Node::TrackItem { .. } => out.push(node),
            Node::Located { inner, .. }
            | Node::Prov { inner, .. }
            | Node::Furniture { inner, .. }
            | Node::Commented { inner, .. } => {
                flat_tracks(std::slice::from_mut(inner.as_mut()), out)
            }
            Node::Group { children, .. } => flat_tracks(children, out),
            _ => {}
        }
    }
}

/// `_process_media` over the item tree's tracks and, pairwise, the flat
/// stream's (both list a deck's tracks in slide order).
fn process_tracks(
    doc: &mut DoclingDocument,
    source: &SourceDocument,
    opts: &MediaOptions,
    errors: &mut Vec<ErrorItem>,
) {
    // The nodes while the document still holds its tree: nodes owed to it
    // (#1426) are lowered here, before the tree steps aside below.
    doc.nodes_mut();
    let Some(mut tree) = doc.tree.take() else {
        return;
    };
    let track_ids: Vec<usize> = (0..tree.items.len())
        .filter(|&i| !tree.items[i].deleted && matches!(tree.items[i].kind, TreeKind::Track { .. }))
        .collect();
    let mut flat = Vec::new();
    flat_tracks(doc.nodes_mut(), &mut flat);
    if flat.len() != track_ids.len() {
        docling_core::debug_log!(
            "media: {} tracks in the item tree, {} in the nodes; the Markdown keeps no transcript",
            track_ids.len(),
            flat.len()
        );
    }
    let mut flat = flat.into_iter().map(Some).collect::<Vec<_>>();
    let mut package = None;
    let mut loaded: HashMap<String, Option<Arc<Vec<u8>>>> = HashMap::new();
    let mut converted: HashMap<String, Option<Vec<Node>>> = HashMap::new();
    for (k, &id) in track_ids.iter().enumerate() {
        let TreeKind::Track { audio, video, .. } = &tree.items[id].kind else {
            continue;
        };
        let (kind, media) = match (video, audio) {
            (Some(v), _) => (MediaKind::Video, v.clone()),
            (None, Some(a)) => (MediaKind::Audio, a.clone()),
            (None, None) => continue,
        };
        let location = media.uri.clone();
        let convertible = opts.convert && is_convertible(kind, &location);
        if !(opts.keep_media || convertible) {
            continue;
        }
        let data = loaded
            .entry(location.clone())
            .or_insert_with(|| load(source, &location, &opts.images, &mut package, errors))
            .clone();
        let Some(data) = data else { continue };
        let flat_node = flat.get_mut(k).and_then(Option::take);
        if opts.keep_media {
            let held = MediaRef {
                data: Some(data.clone()),
                ..media.clone()
            };
            if let TreeKind::Track { audio, video, .. } = &mut tree.items[id].kind {
                match kind {
                    MediaKind::Video => *video = Some(held),
                    MediaKind::Audio => *audio = Some(held),
                }
            }
        }
        let cues = if convertible {
            converted
                .entry(location.clone())
                .or_insert_with(|| convert(kind, &location, &data, opts, errors))
                .clone()
        } else {
            None
        };
        if let Some(Node::TrackItem {
            audio,
            video,
            children,
            ..
        }) = flat_node
        {
            if opts.keep_media {
                let held = MediaRef {
                    data: Some(data.clone()),
                    ..media.clone()
                };
                match kind {
                    MediaKind::Video => *video = Some(held),
                    MediaKind::Audio => *audio = Some(held),
                }
            }
            if let Some(cues) = &cues {
                children.extend(cues.iter().cloned());
            }
        }
        if let Some(cues) = &cues {
            add_cues_to_tree(&mut tree, id, cues);
        }
    }
    doc.tree = Some(tree);
}

/// `_is_convertible`: a video in a container the video pipeline cannot read
/// is kept but not converted, with a warning.
fn is_convertible(kind: MediaKind, location: &str) -> bool {
    if kind == MediaKind::Audio {
        return true;
    }
    let name = media_file_name(location);
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if CONVERTIBLE_VIDEO.contains(&ext.as_str()) {
        true
    } else {
        eprintln!(
            "warning: media file {location} is not converted: unsupported video container \
             {:?}; expected one of {CONVERTIBLE_VIDEO:?}",
            format!(".{ext}")
        );
        false
    }
}

/// The error item of a media file the conversion could not use
/// (`_add_media_error`).
fn media_error(location: &str, message: &str) -> ErrorItem {
    eprintln!("warning: media file {location} {message}");
    ErrorItem {
        component_type: "pipeline".into(),
        module_name: "SimplePipeline".into(),
        error_message: format!("Media file {location} {message}"),
        page_no: None,
    }
}

/// `load_media` + `_load_media_file`: a part of the package (the input's
/// own bytes), or a link — a URL under `image_sources=remote` (the host
/// allow-list and the SSRF guard apply), a relative path under `local` from
/// a file input, inside its folder. A link the policy does not allow is
/// skipped with a warning; one that fails to load is an error.
fn load(
    source: &SourceDocument,
    location: &str,
    policy: &crate::ImagePolicy,
    package: &mut Option<Option<crate::backend::ooxml::Package>>,
    errors: &mut Vec<ErrorItem>,
) -> Option<Arc<Vec<u8>>> {
    use crate::ImageSources;
    let is_url = location.contains("://");
    if !is_url {
        let pkg = package
            .get_or_insert_with(|| crate::backend::ooxml::Package::open(&source.bytes))
            .as_mut();
        if let Some(bytes) = pkg.and_then(|p| p.read_bytes(location)) {
            return (!bytes.is_empty()).then(|| Arc::new(bytes));
        }
    }
    if is_url {
        if policy.sources != ImageSources::Remote {
            eprintln!(
                "warning: media file {location} is not loaded: fetching remote resources needs \
                 image_sources=remote"
            );
            return None;
        }
        return match fetch_remote(location, policy) {
            Ok(bytes) => Some(Arc::new(bytes)),
            Err(e) => {
                errors.push(media_error(location, &format!("cannot be loaded: {e}")));
                None
            }
        };
    }
    // A local link: only under `local`, from a file input, inside its folder.
    if !matches!(policy.sources, ImageSources::Local | ImageSources::Remote) {
        eprintln!(
            "warning: media file {location} is not loaded: fetching local resources needs \
             image_sources=local"
        );
        return None;
    }
    let Some(dir) = source.path.as_ref().and_then(|p| p.parent()) else {
        eprintln!(
            "warning: media file {location} is not loaded: the document was not read from a file"
        );
        return None;
    };
    let rel = percent_decode(location.strip_prefix("file:").unwrap_or(location));
    let result = (|| {
        if std::path::Path::new(&rel).is_absolute() {
            return Err("an absolute path is outside the folder of the document".to_string());
        }
        let base = dir.canonicalize().map_err(|e| e.to_string())?;
        let full = base.join(&rel).canonicalize().map_err(|e| e.to_string())?;
        if !full.starts_with(&base) {
            return Err("it is outside the folder of the document".to_string());
        }
        std::fs::read(&full).map_err(|e| e.to_string())
    })();
    match result {
        Ok(bytes) => Some(Arc::new(bytes)),
        Err(e) => {
            errors.push(media_error(location, &format!("cannot be loaded: {e}")));
            None
        }
    }
}

/// `%XX` escapes decoded: a link target is a URI reference, so a space in
/// a file name is `%20`.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if let Some(v) = crate::backend::images::hex_escape(b, i) {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(feature = "fetch-url")]
fn fetch_remote(url: &str, policy: &crate::ImagePolicy) -> Result<Vec<u8>, String> {
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .ok_or_else(|| "not a URL".to_string())?;
    if !policy.host_allowed(&host) {
        return Err(format!("host {host} is not in image_hosts"));
    }
    let fetch_policy = crate::fetch::FetchPolicy {
        max_bytes: MAX_LINKED_MEDIA_BYTES,
        max_redirects: 3,
        ..Default::default()
    };
    crate::fetch::fetch(url, &fetch_policy)
        .map(|f| f.bytes)
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "fetch-url"))]
fn fetch_remote(_url: &str, _policy: &crate::ImagePolicy) -> Result<Vec<u8>, String> {
    let _ = MAX_LINKED_MEDIA_BYTES;
    Err("URL fetching is not compiled in (the `fetch-url` feature)".into())
}

/// `_convert_media_file`: the media through the ASR pipeline (audio) or
/// the video pipeline (video), its transcript and frames — the cues of the
/// track it produced (`_unwrap_track`). `None`, with an error item, when it
/// cannot be converted.
#[cfg(feature = "asr")]
fn convert(
    kind: MediaKind,
    location: &str,
    data: &[u8],
    opts: &MediaOptions,
    errors: &mut Vec<ErrorItem>,
) -> Option<Vec<Node>> {
    let name = media_file_name(location);
    let converted = match kind {
        MediaKind::Audio => {
            docling_asr::convert_audio_with_options(data, &name, opts.asr_model, opts.asr_lang)
                .map_err(|e| e.to_string())
        }
        MediaKind::Video => crate::video::convert_video(
            data,
            &name,
            opts.asr_model,
            opts.asr_lang,
            &opts.frames,
            &mut |_| {},
        ),
    };
    match converted {
        Ok(media_doc) => Some(
            media_doc
                .into_nodes()
                .into_iter()
                .flat_map(|n| match n {
                    Node::TrackItem { children, .. } => children,
                    other => vec![other],
                })
                .collect(),
        ),
        Err(e) => {
            errors.push(media_error(location, &format!("cannot be converted: {e}")));
            None
        }
    }
}

#[cfg(not(feature = "asr"))]
fn convert(
    _kind: MediaKind,
    location: &str,
    _data: &[u8],
    opts: &MediaOptions,
    errors: &mut Vec<ErrorItem>,
) -> Option<Vec<Node>> {
    let _ = (opts.asr_model, opts.asr_lang);
    errors.push(media_error(
        location,
        "cannot be converted: audio and video conversion is not compiled in (the `asr` feature)",
    ));
    None
}

/// `_add_media_document`: the transcript and frames as the track's
/// children in the item tree — a segment a `text` item of its words with
/// its `TrackSource`, a frame a picture with its instant (its caption a
/// child) — each on the track's layer and with its location (the media
/// plays in the track's area: the track's box, the charspan over the item's
/// text). A blank segment, which carries no time, is left out, as docling's
/// ASR pipeline does.
fn add_cues_to_tree(tree: &mut docling_core::tree::ItemTree, track: usize, cues: &[Node]) {
    let layer = tree.items[track].layer;
    let prov = tree.items[track].prov.clone();
    let with_prov =
        |tree: &mut docling_core::tree::ItemTree, parent, kind, len: usize| match prov.clone() {
            Some(mut p) => {
                p.charspan = [0, len];
                tree.add_with_prov(Some(parent), layer, kind, p)
            }
            None => tree.add(Some(parent), layer, kind),
        };
    for cue in cues {
        let Node::Track {
            track: t,
            cue,
            inner,
        } = cue
        else {
            continue;
        };
        match inner.as_ref() {
            Node::Picture { caption, image, .. } => {
                let pic = with_prov(
                    tree,
                    track,
                    TreeKind::Picture {
                        captions: Vec::new(),
                        image: image.clone().map(Box::new),
                        classification: None,
                        extra_classes: Vec::new(),
                        description: None,
                        confidence: None,
                        chart: None,
                        dpi: None,
                    },
                    0,
                );
                tree.items[pic].source = Some(Box::new(t.clone()));
                if let Some(c) = caption.as_deref().filter(|c| !c.is_empty()) {
                    let cap = with_prov(tree, pic, text_kind("caption", c), c.chars().count());
                    if let TreeKind::Picture { captions, .. } = &mut tree.items[pic].kind {
                        captions.push(cap);
                    }
                }
            }
            _ => {
                let id = with_prov(tree, track, text_kind("text", cue), cue.chars().count());
                tree.items[id].source = Some(Box::new(t.clone()));
            }
        }
    }
}

fn text_kind(label: &str, text: &str) -> TreeKind {
    TreeKind::Text {
        label: label.into(),
        text: text.into(),
        orig: None,
        formatting: None,
        hyperlink: None,
        level: None,
        list: None,
    }
}
