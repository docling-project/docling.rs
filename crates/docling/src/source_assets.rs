//! In-memory sibling assets of an in-memory source (#1276).
//!
//! A document built with [`SourceDocument::from_bytes`](crate::SourceDocument::from_bytes)
//! has no directory and no page URL, so a Markdown `![diagram](media/diagram.png)`
//! (or an HTML `<img src>`, an AsciiDoc `image::…[]`) has nothing to resolve
//! against — the picture stays a placeholder. A caller that holds the image
//! bytes next to the text (WASM, a sandbox, an upload service receiving a
//! Markdown file and its `media/` folder) hands them over as a
//! [`SourceAssets`] map instead of writing a temp directory and reaching for
//! `image_sources=local`.
//!
//! **The logical base.** The document sits at the root of a virtual
//! directory: a key `media/diagram.png` is the file a relative reference
//! `media/diagram.png` or `./media/diagram.png` names from the document. Keys
//! are normalized once, on insertion, to `/`-separated segments with `.`
//! segments dropped; a key that could mean something else on another host or
//! leave the root is refused ([`AssetPathError`]): empty, absolute
//! (`/x.png`), a `..` segment, a backslash, a scheme or drive letter
//! (`file:x`, `C:x`), an empty segment (`a//b.png`, a trailing `/`), a
//! control character — and a second key that normalizes to one already
//! present (`./a.png` after `a.png`), since which of the two a reference
//! means would depend on insertion order. Matching is exact and
//! case-sensitive, on every host.
//!
//! **References.** A reference is read as the existing local resolver reads
//! a relative `src` (#1180): its `?query` / `#fragment` are dropped, it is
//! percent-decoded once (`figure%20one.png` → `figure one.png`), and the
//! name as written is the fallback. A reference that does not normalize —
//! `../x.png`, `/x.png`, `http://…`, `data:…` — never matches the map and
//! goes on to the ordinary resolution under `image_sources`, unchanged.
//!
//! **Policy.** The map is consulted first, before any filesystem or network
//! resolution, and it never itself touches either. Supplied assets resolve
//! under every `image_sources` tier, `none` included — handing the bytes
//! over is the caller's opt-in, as a container's own parts are under
//! `embedded` — but every hit is charged to the conversion's per-document
//! image budget ([`ImageLimits`](crate::ImageLimits): `max_image_bytes`,
//! `max_images`, `max_image_total_mb`, `min_image_bytes`) *before* its bytes
//! are copied or decoded; a refused one stays a placeholder with the usual
//! single warning, never a failed conversion. A miss is a placeholder too.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

/// Caller-supplied assets of an in-memory document, keyed by their path
/// relative to the document (see the [module docs](self)). Cloning is cheap:
/// the map is shared, and each payload is held once.
#[derive(Clone, Default, PartialEq)]
pub struct SourceAssets {
    map: Arc<BTreeMap<String, Arc<Vec<u8>>>>,
}

impl fmt::Debug for SourceAssets {
    /// The paths and sizes, never the payloads (a debug print of a source
    /// with a few megabytes of images is otherwise unreadable).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.map.iter().map(|(k, v)| (k, v.len())))
            .finish()
    }
}

impl SourceAssets {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add `bytes` as the asset at `path` (relative to the document). The
    /// bytes are moved in, not copied, and are not inspected here: the
    /// conversion's image limits are applied when a reference resolves to
    /// them.
    ///
    /// # Errors
    /// [`AssetPathError`] when `path` does not normalize (see the
    /// [module docs](self)) or names an asset already present.
    pub fn insert(&mut self, path: &str, bytes: Vec<u8>) -> Result<(), AssetPathError> {
        let key = normalize_asset_path(path).map_err(|reason| AssetPathError {
            path: path.to_string(),
            reason,
        })?;
        let map = Arc::make_mut(&mut self.map);
        if map.contains_key(&key) {
            return Err(AssetPathError {
                path: path.to_string(),
                reason: "another asset already has this path (ambiguous)",
            });
        }
        map.insert(key, Arc::new(bytes));
        Ok(())
    }

    /// The bytes stored under `path`, normalized as on insertion; `None`
    /// when `path` does not normalize or is not present.
    pub fn get(&self, path: &str) -> Option<&[u8]> {
        let key = normalize_asset_path(path).ok()?;
        self.map.get(&key).map(|b| b.as_slice())
    }

    /// How many assets the map holds.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the map holds no asset.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// The normalized paths, in sorted order.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.map.keys().map(String::as_str)
    }

    /// The asset a document reference names — its normalized key and bytes —
    /// read as the local resolver reads a relative `src`: query and fragment
    /// dropped, percent-decoded once, the name as written as the fallback.
    pub(crate) fn lookup(&self, src: &str) -> Option<(&str, &[u8])> {
        if self.map.is_empty() {
            return None;
        }
        let src = src.trim();
        let path = src.split(['?', '#']).next().unwrap_or("");
        let decoded = String::from_utf8(crate::backend::images::percent_decode(path)).ok();
        decoded
            .as_deref()
            .into_iter()
            .chain((decoded.as_deref() != Some(src)).then_some(src))
            .find_map(|candidate| {
                let key = normalize_asset_path(candidate).ok()?;
                self.map
                    .get_key_value(&key)
                    .map(|(k, v)| (k.as_str(), v.as_slice()))
            })
    }
}

/// A path [`SourceAssets::insert`] refused: what was given and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPathError {
    /// The path as the caller gave it.
    pub path: String,
    /// Why it was refused.
    pub reason: &'static str,
}

impl fmt::Display for AssetPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid asset path {:?}: {}", self.path, self.reason)
    }
}

impl std::error::Error for AssetPathError {}

impl From<AssetPathError> for crate::ConversionError {
    /// Kept on the source chain, so a caller can downcast to it.
    fn from(e: AssetPathError) -> Self {
        crate::ConversionError::with_source("source asset", e)
    }
}

/// The canonical key of an asset path relative to the document root, or why
/// it has none (see the [module docs](self)).
fn normalize_asset_path(path: &str) -> Result<String, &'static str> {
    if path.is_empty() {
        return Err("empty path");
    }
    if path.chars().any(char::is_control) {
        return Err("control character in path");
    }
    if path.contains('\\') {
        // A separator on Windows, a name character elsewhere: refused so a
        // key means the same thing on every host.
        return Err("backslash in path (use '/')");
    }
    if path.starts_with('/') {
        return Err("absolute path");
    }
    if crate::backend::images::has_scheme(path) {
        // `file:x`, `http://…`, and a `C:` drive prefix alike.
        return Err("URL scheme or drive letter in path");
    }
    let mut segments = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" => return Err("empty path segment ('//' or a trailing '/')"),
            "." => {}
            ".." => return Err("'..' segment (paths may not leave the document root)"),
            s => segments.push(s),
        }
    }
    if segments.is_empty() {
        return Err("path names the document root, not a file");
    }
    Ok(segments.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_normalize_and_unsafe_ones_are_refused() {
        assert_eq!(normalize_asset_path("media/a.png").unwrap(), "media/a.png");
        assert_eq!(
            normalize_asset_path("./media/./a.png").unwrap(),
            "media/a.png"
        );
        for bad in [
            "",
            ".",
            "/etc/hosts",
            "../a.png",
            "media/../../a.png",
            "media/../a.png",
            "media\\a.png",
            "C:a.png",
            "c:/a.png",
            "file:a.png",
            "http://h/a.png",
            "media//a.png",
            "media/",
            "a\u{0}.png",
        ] {
            assert!(normalize_asset_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn duplicates_after_normalization_are_ambiguous() {
        let mut assets = SourceAssets::new();
        assets.insert("a.png", vec![1]).unwrap();
        let err = assets.insert("./a.png", vec![2]).unwrap_err();
        assert!(err.reason.contains("ambiguous"), "{err}");
        assert_eq!(assets.get("a.png"), Some(&[1u8][..]));
    }

    #[test]
    fn lookup_reads_references_like_the_local_resolver() {
        let mut assets = SourceAssets::new();
        assets.insert("media/figure one.png", vec![7]).unwrap();
        assets.insert("100%.png", vec![8]).unwrap();
        for href in [
            "media/figure one.png",
            "./media/figure%20one.png",
            "media/figure%20one.png?v=1#x",
        ] {
            assert_eq!(
                assets.lookup(href).map(|(k, _)| k),
                Some("media/figure one.png"),
                "{href}"
            );
        }
        // A literal `%` falls back to the name as written.
        assert_eq!(assets.lookup("100%.png").map(|(k, _)| k), Some("100%.png"));
        for miss in [
            "../media/figure one.png",
            "/media/figure one.png",
            "http://h/media/figure one.png",
            "Media/figure one.png",
            "media/other.png",
        ] {
            assert!(assets.lookup(miss).is_none(), "{miss}");
        }
    }

    #[test]
    fn clones_share_and_diverge_on_write() {
        let mut a = SourceAssets::new();
        a.insert("x.png", vec![1, 2, 3]).unwrap();
        let mut b = a.clone();
        b.insert("y.png", vec![4]).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(b.paths().collect::<Vec<_>>(), ["x.png", "y.png"]);
        assert!(format!("{b:?}").contains("\"x.png\": 3"));
    }
}
