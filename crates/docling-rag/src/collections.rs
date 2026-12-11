//! Collections (#1359): one watched source each — a connector, the folder it
//! is rooted at, which files to take, how often to look — and the documents
//! indexed from it ([`crate::model::Document::collection_id`]). The scheduler
//! in [`crate::watch`] keeps each enabled collection in step with its source.
//!
//! Connectors: `folder` (a directory on the server, or any mount). Google
//! Drive, S3, OneDrive and Dropbox follow on the same model (#1358).

use crate::meta::{self, MetaStore};
use crate::{RagError, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Meta kind of the collection entries.
pub const KIND: &str = "collection";
/// Meta kind of the collection status entries.
pub const STATUS_KIND: &str = "collection_status";

/// The shortest poll interval accepted, in seconds.
pub const MIN_POLL_SECS: u64 = 10;
/// The poll interval when none is given, in seconds.
pub const DEFAULT_POLL_SECS: u64 = 300;

/// A watched source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Collection {
    pub id: String,
    pub name: String,
    /// The connector: `folder`.
    pub kind: String,
    /// Where the collection is rooted: a directory for `folder`.
    pub root: String,
    /// Globs over the path relative to `root` a file must match (any);
    /// empty = every file.
    #[serde(default)]
    pub include: Vec<String>,
    /// Globs that exclude a file even when included.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Seconds between polls.
    pub poll_secs: u64,
    /// A paused collection is not polled; its documents stay searchable.
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// Create / update fields; absent ones keep their value.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CollectionInput {
    pub name: Option<String>,
    pub kind: Option<String>,
    pub root: Option<String>,
    pub include: Option<Vec<String>>,
    pub exclude: Option<Vec<String>>,
    pub poll_secs: Option<u64>,
    pub enabled: Option<bool>,
}

/// Where a collection's sync stands.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CollectionStatus {
    /// `idle`, `syncing`, `paused` or `error`.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_started: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_finished: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Files the source lists (after include / exclude).
    pub files: usize,
    /// Of them, indexed.
    pub indexed: usize,
    /// Of them, failed (they are retried when they change).
    pub failed: usize,
}

/// The connectors a collection may use.
pub const KINDS: &[&str] = &["folder"];

/// `RAG_FOLDER_ROOTS`: when set, `folder` collections must be rooted inside
/// one of these comma-separated directories.
fn allowed_roots() -> Option<Vec<std::path::PathBuf>> {
    docling_core::env::nonempty("RAG_FOLDER_ROOTS").map(|v| {
        v.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| s.into()))
            .collect()
    })
}

fn validate_root(kind: &str, root: &str) -> Result<String> {
    let root = root.trim();
    if root.is_empty() {
        return Err(RagError::config("collection root must not be empty"));
    }
    match kind {
        "folder" => {
            let path = Path::new(root);
            if !path.is_dir() {
                return Err(RagError::config(format!(
                    "collection root '{root}' is not a directory on the server"
                )));
            }
            let canonical = std::fs::canonicalize(path)?;
            if let Some(allowed) = allowed_roots() {
                if !allowed.iter().any(|a| canonical.starts_with(a)) {
                    return Err(RagError::config(format!(
                        "collection root '{root}' is outside RAG_FOLDER_ROOTS"
                    )));
                }
            }
            Ok(canonical.to_string_lossy().into_owned())
        }
        other => Err(RagError::config(format!(
            "unknown collection kind '{other}' (expected one of: {})",
            KINDS.join(", ")
        ))),
    }
}

fn validate_globs(globs: Vec<String>) -> Result<Vec<String>> {
    let globs: Vec<String> = globs
        .into_iter()
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
        .collect();
    for g in &globs {
        Glob::new(g).map_err(|e| RagError::config(format!("invalid glob '{g}': {e}")))?;
    }
    Ok(globs)
}

impl Collection {
    /// A new collection from create input.
    pub fn create(input: CollectionInput) -> Result<Self> {
        let kind = input.kind.unwrap_or_else(|| "folder".into());
        let root = validate_root(&kind, input.root.as_deref().unwrap_or_default())?;
        let name = input
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| {
                Path::new(&root)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| root.clone())
            });
        let now = crate::model::now_rfc3339();
        Ok(Collection {
            id: crate::model::new_id(),
            name,
            kind,
            root,
            include: validate_globs(input.include.unwrap_or_default())?,
            exclude: validate_globs(input.exclude.unwrap_or_default())?,
            poll_secs: input
                .poll_secs
                .unwrap_or(DEFAULT_POLL_SECS)
                .max(MIN_POLL_SECS),
            enabled: input.enabled.unwrap_or(true),
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Apply update input. Changing the root or the filters keeps the
    /// documents; the next sync drops those no longer in scope.
    pub fn update(&mut self, input: CollectionInput) -> Result<()> {
        if let Some(kind) = input.kind {
            if kind != self.kind {
                return Err(RagError::config(
                    "a collection's kind cannot change; create a new collection",
                ));
            }
        }
        if let Some(root) = input.root {
            self.root = validate_root(&self.kind, &root)?;
        }
        if let Some(name) = input.name.map(|n| n.trim().to_string()) {
            if name.is_empty() {
                return Err(RagError::config("collection name must not be empty"));
            }
            self.name = name;
        }
        if let Some(include) = input.include {
            self.include = validate_globs(include)?;
        }
        if let Some(exclude) = input.exclude {
            self.exclude = validate_globs(exclude)?;
        }
        if let Some(p) = input.poll_secs {
            self.poll_secs = p.max(MIN_POLL_SECS);
        }
        if let Some(e) = input.enabled {
            self.enabled = e;
        }
        self.updated_at = crate::model::now_rfc3339();
        Ok(())
    }

    /// The include / exclude filter over relative paths.
    pub fn filter(&self) -> Result<PathFilter> {
        PathFilter::new(&self.include, &self.exclude)
    }
}

/// Include / exclude globs over paths relative to a collection's root.
pub struct PathFilter {
    include: Option<GlobSet>,
    exclude: GlobSet,
}

impl PathFilter {
    /// Build from glob lists (an empty include list takes every file).
    pub fn new(include: &[String], exclude: &[String]) -> Result<Self> {
        let build = |globs: &[String]| -> Result<GlobSet> {
            let mut b = GlobSetBuilder::new();
            for g in globs {
                b.add(Glob::new(g).map_err(|e| RagError::config(format!("glob '{g}': {e}")))?);
            }
            b.build()
                .map_err(|e| RagError::config(format!("globs: {e}")))
        };
        Ok(PathFilter {
            include: (!include.is_empty()).then(|| build(include)).transpose()?,
            exclude: build(exclude)?,
        })
    }

    /// Whether a relative path is in scope. Paths use `/` separators.
    pub fn accepts(&self, rel_path: &str) -> bool {
        self.include.as_ref().is_none_or(|g| g.is_match(rel_path))
            && !self.exclude.is_match(rel_path)
    }
}

/// Every stored collection.
pub async fn list(meta: &dyn MetaStore) -> Result<Vec<Collection>> {
    meta::list_typed(meta, KIND).await
}

/// One collection.
pub async fn get(meta: &dyn MetaStore, id: &str) -> Result<Option<Collection>> {
    meta::get_typed(meta, KIND, id).await
}

/// Store a collection.
pub async fn put(meta: &dyn MetaStore, c: &Collection) -> Result<()> {
    meta::put_typed(meta, KIND, &c.id, c).await
}

/// A collection's status (default when it has never synced).
pub async fn status(meta: &dyn MetaStore, id: &str) -> Result<CollectionStatus> {
    Ok(meta::get_typed(meta, STATUS_KIND, id)
        .await?
        .unwrap_or_default())
}

/// Store a collection's status.
pub async fn put_status(meta: &dyn MetaStore, id: &str, s: &CollectionStatus) -> Result<()> {
    meta::put_typed(meta, STATUS_KIND, id, s).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_includes_and_excludes() {
        let f = PathFilter::new(
            &["**/*.pdf".into(), "**/*.md".into()],
            &["drafts/**".into()],
        )
        .unwrap();
        assert!(f.accepts("a.pdf"));
        assert!(f.accepts("x/y/b.md"));
        assert!(!f.accepts("c.docx"));
        assert!(!f.accepts("drafts/d.pdf"));
        let all = PathFilter::new(&[], &["*.tmp".into()]).unwrap();
        assert!(all.accepts("anything.docx"));
        assert!(!all.accepts("x.tmp"));
    }

    #[test]
    fn create_validates_root_and_globs() {
        let dir = std::env::temp_dir().join(format!("rag-coll-{}", crate::model::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = Collection::create(CollectionInput {
            root: Some(dir.display().to_string()),
            poll_secs: Some(1),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(c.kind, "folder");
        assert_eq!(c.poll_secs, MIN_POLL_SECS);
        assert!(!c.name.is_empty());
        assert!(Collection::create(CollectionInput {
            root: Some(dir.join("missing").display().to_string()),
            ..Default::default()
        })
        .is_err());
        assert!(Collection::create(CollectionInput {
            root: Some(dir.display().to_string()),
            include: Some(vec!["[".into()]),
            ..Default::default()
        })
        .is_err());
        assert!(Collection::create(CollectionInput {
            kind: Some("gopher".into()),
            root: Some(dir.display().to_string()),
            ..Default::default()
        })
        .is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
