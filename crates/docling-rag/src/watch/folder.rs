//! A directory on the server as a watched source: every regular file under
//! the root, its version the size and modification time.

use super::{Entry, Listing, WatchedSource};
use crate::{RagError, Result};
use async_trait::async_trait;
use std::path::{Path, PathBuf};

/// A watched directory tree.
pub struct FolderWatch {
    root: PathBuf,
}

impl FolderWatch {
    /// Watch the tree under `root`.
    pub fn new(root: impl AsRef<Path>) -> Self {
        FolderWatch {
            root: root.as_ref().to_path_buf(),
        }
    }
}

/// Collect the regular files under `dir`, skipping unreadable directories
/// and every symlink: a link back up the tree would loop, and a link out of
/// it would read files outside the collection.
fn walk(root: &Path, dir: &Path, out: &mut Vec<Entry>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let path = e.path();
        if ft.is_dir() {
            walk(root, &path, out);
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let Ok(md) = std::fs::metadata(&path) else {
            continue;
        };
        let modified = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        let rel_path = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        out.push(Entry {
            uri: format!("file://{}", path.display()),
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            rel_path,
            version: format!(
                "{}:{}",
                md.len(),
                modified.map(|d| d.as_nanos()).unwrap_or_default()
            ),
            size: md.len(),
            modified: modified.map(|d| d.as_secs()),
            url: None,
            extra: Default::default(),
        });
    }
}

#[async_trait]
impl WatchedSource for FolderWatch {
    async fn list(&self) -> Result<Listing> {
        let root = self.root.clone();
        if !root.is_dir() {
            return Err(RagError::Source(format!(
                "collection root '{}' is not a directory (unmounted or removed?)",
                root.display()
            )));
        }
        let entries = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            walk(&root, &root, &mut out);
            out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
            out
        })
        .await
        .map_err(|e| RagError::Source(format!("walk join: {e}")))?;
        Ok(Listing::Full(entries))
    }

    async fn fetch(&self, entry: &Entry) -> Result<Vec<u8>> {
        let path = entry.uri.strip_prefix("file://").unwrap_or(&entry.uri);
        // Only files under the root: the URI comes from our own listing, but
        // the file index is stored state, and stored state is not trusted.
        let canonical = std::fs::canonicalize(path)?;
        if !canonical.starts_with(std::fs::canonicalize(&self.root)?) {
            return Err(RagError::Source(format!(
                "'{path}' is outside the collection root"
            )));
        }
        Ok(tokio::fs::read(canonical).await?)
    }
}
