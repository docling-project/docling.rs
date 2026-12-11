//! A Google Drive folder as a collection's source (#1361).
//!
//! The first sync lists the folder tree (subfolders included) and takes the
//! change feed's cursor *before* it starts, so nothing changed during the
//! listing is missed. Every later sync reads only `changes.list` from the
//! stored cursor and applies it to a copy of the tree kept in the server's
//! table — one entry per folder and file, its name and parents — so a poll
//! costs a request or two however large the folder. Changes to files outside
//! the tree are dropped; a folder moved in is listed once; a file moved out,
//! trashed or deleted drops out of the tree and so out of the index.
//!
//! The sync itself ([`super::run`]) still diffs a full listing against the
//! collection's file index — built here from the tree, not from Drive — so
//! renames and moves (same file id, new path) update the document in place,
//! and an edited file (new checksum or modification time) is re-indexed.

use super::{Entry, Listing, WatchedSource};
use crate::app::App;
use crate::collections::Collection;
use crate::gdrive::{export_format, DriveClient, DriveFile};
use crate::meta;
use crate::{RagError, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Meta kind of the cursors (one per collection).
const CURSOR_KIND: &str = "gdrive_cursor";

/// Meta kind of a collection's copy of its Drive tree.
fn items_kind(collection_id: &str) -> String {
    format!("gdrive_item:{collection_id}")
}

/// Where a collection's change feed stands.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cursor {
    /// The feed's page token to read from next.
    token: String,
    /// The collection root it was taken for (as configured).
    root: String,
    /// The connection it was read through (another account sees another
    /// feed).
    #[serde(default)]
    connection: String,
    /// That root's file id (`root` resolved).
    root_id: String,
    /// The shared drive the root is on, if any (its own change feed).
    #[serde(default)]
    drive_id: Option<String>,
}

/// One folder or file of the tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Item {
    name: String,
    mime: String,
    #[serde(default)]
    parents: Vec<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    md5: Option<String>,
    #[serde(default)]
    modified: Option<String>,
    #[serde(default)]
    link: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    folder: bool,
    /// A folder whose children have been listed.
    #[serde(default)]
    scanned: bool,
}

impl Item {
    fn from_file(f: &DriveFile, scanned: bool) -> Self {
        Item {
            name: f.name.clone(),
            mime: f.mime_type.clone(),
            parents: f.parents.clone(),
            size: f.size_bytes(),
            md5: f.md5_checksum.clone(),
            modified: f.modified_time.clone(),
            link: f.web_view_link.clone(),
            owner: f
                .owners
                .first()
                .and_then(|o| o.email_address.clone().or_else(|| o.display_name.clone())),
            folder: f.is_folder(),
            scanned,
        }
    }
}

/// A Drive collection's source.
pub struct DriveWatch {
    app: Arc<App>,
    collection: Collection,
    connection: String,
    client: DriveClient,
    max_bytes: u64,
}

impl DriveWatch {
    pub async fn new(app: &Arc<App>, c: &Collection) -> Result<Self> {
        let connection = c
            .connection
            .clone()
            .ok_or_else(|| RagError::config("a gdrive collection needs a connection"))?;
        let client = crate::connections::drive_client(app, &connection).await?;
        let max_bytes = app.pipeline().config().gdrive_max_file_mb * 1024 * 1024;
        Ok(DriveWatch {
            app: app.clone(),
            collection: c.clone(),
            connection,
            client,
            max_bytes,
        })
    }

    async fn store(&self, kind: &str, id: &str, item: &Item) -> Result<()> {
        meta::put_typed(self.app.meta.as_ref(), kind, id, item).await
    }

    /// List every reachable folder not listed yet (the root on a first
    /// sync, a folder moved into the tree later), breadth first.
    async fn scan_new_folders(
        &self,
        items: &mut HashMap<String, Item>,
        cursor: &Cursor,
    ) -> Result<()> {
        let kind = items_kind(&self.collection.id);
        let mut queue: VecDeque<String> = items
            .iter()
            .filter(|(id, i)| {
                i.folder && !i.scanned && path_of(items, id, &cursor.root_id).is_some()
            })
            .map(|(id, _)| id.clone())
            .collect();
        while let Some(folder) = queue.pop_front() {
            let children = self
                .client
                .children(&folder, cursor.drive_id.as_deref(), false)
                .await?;
            for f in &children {
                let known = items.get(&f.id).is_some_and(|i| i.scanned);
                let item = Item::from_file(f, known);
                if item.folder && !known {
                    queue.push_back(f.id.clone());
                }
                self.store(&kind, &f.id, &item).await?;
                items.insert(f.id.clone(), item);
            }
            if let Some(i) = items.get_mut(&folder) {
                i.scanned = true;
                let i = i.clone();
                self.store(&kind, &folder, &i).await?;
            }
        }
        Ok(())
    }

    /// Bring the tree up to date; the cursor to store afterwards.
    async fn refresh(&self, items: &mut HashMap<String, Item>) -> Result<Cursor> {
        let c = &self.collection;
        let kind = items_kind(&c.id);
        let stored: Option<Cursor> =
            meta::get_typed(self.app.meta.as_ref(), CURSOR_KIND, &c.id).await?;
        match stored.filter(|s| s.root == c.root && s.connection == self.connection) {
            None => {
                // First sync (or a new root): the cursor first, then the tree.
                let root = self.client.file(&c.root).await?;
                if !root.is_folder() && root.drive_id.as_deref() != Some(root.id.as_str()) {
                    return Err(RagError::config(format!(
                        "'{}' ({}) is not a folder",
                        root.name, c.root
                    )));
                }
                let drive_id = root.drive_id.clone();
                let token = self.client.start_page_token(drive_id.as_deref()).await?;
                self.app.meta.meta_delete_kind(&kind).await?;
                items.clear();
                let mut item = Item::from_file(&root, false);
                item.folder = true; // a shared drive's root reads as one
                self.store(&kind, &root.id, &item).await?;
                items.insert(root.id.clone(), item);
                let cursor = Cursor {
                    token,
                    root: c.root.clone(),
                    connection: self.connection.clone(),
                    root_id: root.id,
                    drive_id,
                };
                self.scan_new_folders(items, &cursor).await?;
                Ok(cursor)
            }
            Some(mut cursor) => {
                let mut token = cursor.token.clone();
                loop {
                    let page = self
                        .client
                        .changes(&token, cursor.drive_id.as_deref())
                        .await?;
                    for ch in page.changes {
                        self.apply(items, &kind, ch).await?;
                    }
                    match (page.next_page, page.new_start) {
                        (Some(next), _) => token = next,
                        (None, Some(start)) => {
                            token = start;
                            break;
                        }
                        (None, None) => break,
                    }
                }
                cursor.token = token;
                self.scan_new_folders(items, &cursor).await?;
                Ok(cursor)
            }
        }
    }

    /// Apply one change to the tree.
    async fn apply(
        &self,
        items: &mut HashMap<String, Item>,
        kind: &str,
        ch: crate::gdrive::Change,
    ) -> Result<()> {
        let Some(id) = ch
            .file_id
            .clone()
            .or_else(|| ch.file.as_ref().map(|f| f.id.clone()))
        else {
            return Ok(());
        };
        match ch.file {
            Some(f) if !ch.removed && !f.trashed => {
                // Only what is, or now hangs, inside the tree: a file moved
                // in has a known folder as parent; one moved out is known.
                let relevant = items.contains_key(&id)
                    || f.parents
                        .iter()
                        .any(|p| items.get(p).is_some_and(|i| i.folder));
                if relevant {
                    let scanned = items.get(&id).is_some_and(|i| i.scanned);
                    let item = Item::from_file(&f, scanned);
                    self.store(kind, &id, &item).await?;
                    items.insert(id, item);
                }
            }
            // Trashed or deleted. A folder's descendants stay in the copy,
            // unreachable (out of the index), until it is restored.
            _ => {
                if items.remove(&id).is_some() {
                    self.app.meta.meta_delete(kind, &id).await?;
                }
            }
        }
        Ok(())
    }

    async fn list_inner(&self) -> Result<Listing> {
        let c = &self.collection;
        let mut items: HashMap<String, Item> = self
            .app
            .meta
            .meta_list(&items_kind(&c.id))
            .await?
            .into_iter()
            .filter_map(|(id, v)| serde_json::from_value(v).ok().map(|i| (id, i)))
            .collect();
        let cursor = self.refresh(&mut items).await?;
        let entries = entries(&items, &cursor.root_id, &c.mime_types);
        // Stored last: a sync that failed half-way reads the same changes
        // again (applying a change twice is harmless).
        meta::put_typed(self.app.meta.as_ref(), CURSOR_KIND, &c.id, &cursor).await?;
        Ok(Listing::Full(entries))
    }
}

/// Forget a collection's copy of its tree and its cursor (the collection
/// is deleted; the next collection starts from a full listing).
pub async fn forget(meta: &dyn crate::meta::MetaStore, collection_id: &str) -> Result<()> {
    meta.meta_delete_kind(&items_kind(collection_id)).await?;
    meta.meta_delete(CURSOR_KIND, collection_id).await
}

/// A file's path under the root (`a/b/name`), `None` when the root is not
/// among its ancestors (it lies outside the tree, or a folder on the way
/// was trashed). Of several parents, the first that leads to the root.
fn path_of(items: &HashMap<String, Item>, id: &str, root: &str) -> Option<String> {
    if id == root {
        return Some(String::new());
    }
    let mut parts = vec![items.get(id)?.name.clone()];
    let mut cur = id.to_string();
    for _ in 0..128 {
        let item = items.get(&cur)?;
        let parent = item
            .parents
            .iter()
            .find(|p| p.as_str() == root || items.get(*p).is_some_and(|i| i.folder))?;
        if parent == root {
            parts.reverse();
            return Some(parts.join("/"));
        }
        parts.push(items.get(parent)?.name.clone());
        cur = parent.clone();
    }
    None // a cycle, or absurdly deep
}

/// The listing of the files under the root.
fn entries(items: &HashMap<String, Item>, root: &str, mime_types: &[String]) -> Vec<Entry> {
    let mut out = Vec::new();
    for (id, item) in items {
        if item.folder || !crate::collections::mime_accepted(mime_types, &item.mime) {
            continue;
        }
        // Google's own formats are exported; other Google types (Forms,
        // shortcuts…) hold no document.
        let name = match export_format(&item.mime) {
            Some((_, ext)) if item.name.to_ascii_lowercase().ends_with(&format!(".{ext}")) => {
                item.name.clone()
            }
            Some((_, ext)) => format!("{}.{ext}", item.name),
            None if item.mime.starts_with("application/vnd.google-apps.") => continue,
            None => item.name.clone(),
        };
        let Some(path) = path_of(items, id, root) else {
            continue;
        };
        let rel_path = match path.rsplit_once('/') {
            Some((dir, _)) => format!("{dir}/{}", sanitize(&name)),
            None => sanitize(&name),
        };
        // Content first (Drive's checksum of a stored file); a Google
        // format has none, its modification time changes with its content.
        let version = match (&item.md5, &item.modified) {
            (Some(md5), _) => format!("md5:{md5}"),
            (None, Some(m)) => format!("mtime:{m}"),
            (None, None) => "unknown".into(),
        };
        let mut extra = serde_json::Map::new();
        extra.insert("mime_type".into(), json!(item.mime));
        extra.insert("drive_file_id".into(), json!(id));
        if let Some(o) = &item.owner {
            extra.insert("owner".into(), json!(o));
        }
        if let Some(m) = &item.modified {
            extra.insert("modified_time".into(), json!(m));
        }
        out.push(Entry {
            uri: format!("gdrive://{id}"),
            rel_path,
            name,
            version,
            size: item.size.unwrap_or(0),
            modified: None,
            url: item.link.clone(),
            extra,
        });
    }
    out
}

/// A Drive name as one path segment (Drive allows `/` in names).
fn sanitize(name: &str) -> String {
    name.replace('/', "∕")
}

#[async_trait]
impl WatchedSource for DriveWatch {
    async fn list(&self) -> Result<Listing> {
        let r = self.list_inner().await;
        crate::connections::record(&self.app, &self.connection, &r).await;
        r
    }

    async fn fetch(&self, entry: &Entry) -> Result<Vec<u8>> {
        let id = entry
            .uri
            .strip_prefix("gdrive://")
            .ok_or_else(|| RagError::Source(format!("not a Drive file: {}", entry.uri)))?;
        let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
        if entry.size > self.max_bytes {
            return Err(RagError::Source(format!(
                "skipped: {:.1} MB is over the {:.0} MB limit (RAG_GDRIVE_MAX_FILE_MB)",
                mb(entry.size),
                mb(self.max_bytes)
            )));
        }
        let mime = entry
            .extra
            .get("mime_type")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let r = self.client.download(id, mime).await;
        crate::connections::record(&self.app, &self.connection, &r).await;
        let bytes = r?;
        if bytes.len() as u64 > self.max_bytes {
            return Err(RagError::Source(format!(
                "skipped: the export is {:.1} MB, over the {:.0} MB limit (RAG_GDRIVE_MAX_FILE_MB)",
                mb(bytes.len() as u64),
                mb(self.max_bytes)
            )));
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, parents: &[&str], folder: bool, mime: &str) -> Item {
        Item {
            name: name.into(),
            mime: mime.into(),
            parents: parents.iter().map(|p| p.to_string()).collect(),
            size: Some(10),
            // Drive has no checksum for folders and Google's own formats.
            md5: (!folder && !mime.starts_with("application/vnd.google-apps."))
                .then(|| format!("md5-{name}")),
            modified: Some("2026-12-01T00:00:00Z".into()),
            link: Some(format!("https://drive.example/{name}")),
            owner: None,
            folder,
            scanned: folder,
        }
    }

    #[test]
    fn paths_follow_parents_to_the_root_only() {
        let mut items = HashMap::new();
        items.insert("R".into(), item("Root", &[], true, crate::gdrive::FOLDER));
        items.insert("A".into(), item("a", &["R"], true, crate::gdrive::FOLDER));
        items.insert("f1".into(), item("x.pdf", &["A"], false, "application/pdf"));
        items.insert(
            "f2".into(),
            item("y.pdf", &["OUT"], false, "application/pdf"),
        );
        items.insert(
            "d".into(),
            item(
                "Notes",
                &["R"],
                false,
                "application/vnd.google-apps.document",
            ),
        );
        items.insert(
            "form".into(),
            item("Poll", &["R"], false, "application/vnd.google-apps.form"),
        );
        assert_eq!(path_of(&items, "f1", "R").as_deref(), Some("a/x.pdf"));
        assert_eq!(path_of(&items, "f2", "R"), None);
        let mut e = entries(&items, "R", &[]);
        e.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        let paths: Vec<_> = e.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(paths, ["Notes.docx", "a/x.pdf"]);
        assert_eq!(e[0].uri, "gdrive://d");
        assert!(e[0].version.starts_with("mtime:"));
        assert!(e[1].version.starts_with("md5:"));
        // A MIME filter keeps PDFs only.
        let pdfs = entries(&items, "R", &["application/pdf".into()]);
        assert_eq!(pdfs.len(), 1);
    }

    #[test]
    fn a_cycle_does_not_hang() {
        let mut items = HashMap::new();
        items.insert("A".into(), item("a", &["B"], true, crate::gdrive::FOLDER));
        items.insert("B".into(), item("b", &["A"], true, crate::gdrive::FOLDER));
        items.insert("f".into(), item("f.pdf", &["A"], false, "application/pdf"));
        assert_eq!(path_of(&items, "f", "R"), None);
    }
}
