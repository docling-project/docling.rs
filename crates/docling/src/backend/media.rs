//! A presentation's video and audio objects (docling#4752,
//! `docling/backend/utils/media.py`): a slide shows one as a picture — a
//! poster frame, a speaker icon — which the PPTX and ODP backends turn into
//! a track with that picture as its cover and a [`MediaRef`] recording where
//! the file is: its path inside the package, or the link the document gives.
//! The file itself is never read here.

use docling_core::MediaRef;

/// Whether a media object plays video or audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaKind {
    Video,
    Audio,
}

/// The extensions docling's video and audio input formats accept, then the
/// containers older decks embed — recorded though the video pipeline cannot
/// read every one (`_LEGACY_*_EXTENSIONS`).
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "avi", "mov", "mkv", "webm", "asf", "flv", "m4v", "mpeg", "mpg", "wmv",
];
const AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "mp3", "m4a", "aac", "ogg", "flac", "aif", "aiff", "wma",
];

/// `media_kind`: video or audio by the media type's major part, or else by
/// the file extension of `location`.
pub(crate) fn media_kind(mimetype: Option<&str>, location: &str) -> Option<MediaKind> {
    match mimetype.unwrap_or("").split('/').next() {
        Some("video") => return Some(MediaKind::Video),
        Some("audio") => return Some(MediaKind::Audio),
        _ => {}
    }
    let name = media_file_name(location);
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        Some(MediaKind::Video)
    } else if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
        Some(MediaKind::Audio)
    } else {
        None
    }
}

/// `media_file_name`: the file name in a package path, a URL or a Windows
/// path (`PurePosixPath(urlparse(location).path.replace("\\", "/")).name`).
pub(crate) fn media_file_name(location: &str) -> String {
    let path = match location.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map_or("", |(_, p)| p),
        None => location,
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    path.replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

/// `media_ref`: the media file as a track may reference it — its media type
/// from the file name (`media_type_of`; an MP4 a slide plays as audio is
/// `audio/mp4`) — or `None` when that is no media type of the kind (a
/// `.3gp` video: the object stays a picture).
pub(crate) fn media_ref(kind: MediaKind, location: &str) -> Option<MediaRef> {
    let mut mimetype = docling_core::media_type_of(&media_file_name(location))?;
    if kind == MediaKind::Audio && mimetype == "video/mp4" {
        mimetype = "audio/mp4";
    }
    let major = match kind {
        MediaKind::Audio => "audio/",
        MediaKind::Video => "video/",
    };
    mimetype.starts_with(major).then(|| MediaRef {
        mimetype: mimetype.to_string(),
        uri: location.to_string(),
        data: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// docling's `test_backend_pptx_media.py` / `test_backend_odp_media.py`
    /// cases: a package path, a link, a legacy container, an MP4 played as
    /// audio, an unsupported container.
    #[test]
    fn media_refs_follow_docling() {
        let r = |kind, at| media_ref(kind, at).map(|m| (m.mimetype, m.uri));
        assert_eq!(
            r(MediaKind::Video, "ppt/media/media1.mp4"),
            Some(("video/mp4".into(), "ppt/media/media1.mp4".into()))
        );
        assert_eq!(
            r(MediaKind::Video, "https://example.com/talk.mp4?t=1"),
            Some((
                "video/mp4".into(),
                "https://example.com/talk.mp4?t=1".into()
            ))
        );
        assert_eq!(
            r(MediaKind::Video, "ppt/media/media1.wmv").map(|m| m.0),
            Some("video/x-ms-wmv".into())
        );
        assert_eq!(
            r(MediaKind::Audio, "ppt/media/media1.mp4").map(|m| m.0),
            Some("audio/mp4".into())
        );
        assert_eq!(r(MediaKind::Video, "ppt/media/media1.3gp"), None);
        assert_eq!(r(MediaKind::Audio, "Media/clip.mkv"), None);
        assert_eq!(media_file_name("C:\\talks\\clip.MP4"), "clip.MP4");
        assert_eq!(
            media_kind(Some("application/vnd.sun.star.media"), "Media/x.wma"),
            Some(MediaKind::Audio)
        );
        assert_eq!(
            media_kind(Some("video/ogg"), "x.bin"),
            Some(MediaKind::Video)
        );
        assert_eq!(media_kind(None, "x.bin"), None);
    }
}
