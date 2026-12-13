//! Keeping collections in step with their sources (#1359).
//!
//! A [`WatchedSource`] lists what a collection's source holds. Each sync
//! compares that listing with the collection's **file index** — one entry
//! per file seen, kept in the server's own table ([`crate::meta`]) with the
//! version, the content hash and the document it was indexed as — and:
//!
//! - indexes new files and files whose version changed (a version change
//!   with the same content only records the new version);
//! - reads a file that disappeared while a new one with its exact content
//!   appeared as a rename: the document keeps its id and chunks and takes
//!   the new path;
//! - deletes the document of every other file that disappeared — its
//!   chunks and vectors with it;
//! - records a file that fails to convert, and retries it only once its
//!   version changes.
//!
//! A file whose path changed while its id and version did not (a Drive
//! file renamed or moved) keeps its document, which takes the new path.
//!
//! Every step is published on the event bus ([`crate::events`]). The local
//! folder lists in full; Google Drive keeps a copy of its tree current from
//! its change feed and lists from it ([`gdrive`]).
//!
//! The [`Scheduler`] runs one task per enabled collection: a sync, then a
//! wait of the collection's poll interval or until a sync is requested.
//! Conversions across all collections share [`crate::app::App`]'s ingest
//! permits (`RAG_INGEST_CONCURRENCY`).

pub mod folder;
pub mod gdrive;

use crate::app::App;
use crate::collections::{self, Collection, CollectionStatus};
use crate::events::Event;
use crate::meta;
use crate::model::content_hash;
use crate::pipeline::{IngestContext, IngestOutcome};
use crate::source::SourceRef;
use crate::{RagError, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// One file as a source lists it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Unique within the source: `file:///…`, `gdrive://<id>`, …
    pub uri: String,
    /// The path under the collection root, `/`-separated (what the include
    /// and exclude globs match, and what the UI shows).
    pub rel_path: String,
    /// The file name.
    pub name: String,
    /// Changes whenever the content may have changed (size + mtime, an
    /// etag, a revision id).
    pub version: String,
    pub size: u64,
    /// Unix seconds of the last modification, when known.
    pub modified: Option<u64>,
    /// A link that opens the original, when the source has one.
    pub url: Option<String>,
    /// More facts to store on the document (Drive: owner, MIME type,
    /// modification time).
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// What a source returns from a listing.
pub enum Listing {
    /// Everything it holds now; the sync works out the changes.
    Full(Vec<Entry>),
}

/// A source a collection watches.
#[async_trait]
pub trait WatchedSource: Send + Sync {
    /// List the source.
    async fn list(&self) -> Result<Listing>;
    /// The bytes of one listed file.
    async fn fetch(&self, entry: &Entry) -> Result<Vec<u8>>;
}

/// The source of a collection.
pub async fn source_for(app: &Arc<App>, c: &Collection) -> Result<Arc<dyn WatchedSource>> {
    match c.kind.as_str() {
        "folder" => Ok(Arc::new(folder::FolderWatch::new(&c.root))),
        "gdrive" => Ok(Arc::new(gdrive::DriveWatch::new(app, c).await?)),
        other => Err(RagError::config(format!(
            "unknown collection kind '{other}'"
        ))),
    }
}

/// A file index entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileState {
    pub rel_path: String,
    pub version: String,
    /// The content hash, once the file was read.
    pub hash: Option<String>,
    /// The document it was indexed as.
    pub doc_id: Option<String>,
    /// `indexed` or `failed`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Meta kind of a collection's file index.
pub fn files_kind(collection_id: &str) -> String {
    format!("file:{collection_id}")
}

/// What one sync did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncReport {
    pub indexed: usize,
    pub renamed: usize,
    pub failed: usize,
    pub deleted: usize,
    pub unchanged: usize,
    pub seconds: f64,
}

/// Whether docling can convert a file, by its extension.
fn convertible(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| docling::InputFormat::from_extension(ext).is_some())
}

/// Sync one collection now, under its lock (a sync already running for it
/// is waited for, not doubled).
pub async fn sync(app: &Arc<App>, collection_id: &str, trigger: &str) -> Result<SyncReport> {
    let lock = app.sync_lock(collection_id);
    let _guard = lock.lock().await;
    let Some(c) = collections::get(app.meta.as_ref(), collection_id).await? else {
        return Err(RagError::config(format!("no collection '{collection_id}'")));
    };
    let started = std::time::Instant::now();
    let mut status = collections::status(app.meta.as_ref(), &c.id).await?;
    status.state = "syncing".into();
    status.last_sync_started = Some(crate::model::now_rfc3339());
    collections::put_status(app.meta.as_ref(), &c.id, &status).await?;
    app.bus.publish(
        Event::new("collection.sync_started", json!({ "trigger": trigger })).collection(&c.id),
    );

    app.live_begin(&c.id);
    let result = run(app, &c).await;
    app.live_end(&c.id);

    let mut status = collections::status(app.meta.as_ref(), &c.id).await?;
    status.last_sync_finished = Some(crate::model::now_rfc3339());
    let seconds = started.elapsed().as_secs_f64();
    let files: Vec<FileState> = meta::list_typed(app.meta.as_ref(), &files_kind(&c.id)).await?;
    status.files = files.len();
    status.indexed = files.iter().filter(|f| f.status == "indexed").count();
    status.failed = files.iter().filter(|f| f.status == "failed").count();
    match &result {
        Ok(_) => {
            status.state = if c.enabled { "idle" } else { "paused" }.into();
            status.last_error = None;
        }
        Err(e) => {
            status.state = "error".into();
            status.last_error = Some(e.to_string());
        }
    }
    collections::put_status(app.meta.as_ref(), &c.id, &status).await?;
    let data = match &result {
        Ok(r) => {
            let mut v = serde_json::to_value(r)?;
            v["seconds"] = json!(seconds);
            v
        }
        Err(e) => json!({ "error": e.to_string(), "seconds": seconds }),
    };
    app.bus
        .publish(Event::new("collection.sync_finished", data).collection(&c.id));
    result.map(|mut r| {
        r.seconds = seconds;
        r
    })
}

async fn run(app: &Arc<App>, c: &Collection) -> Result<SyncReport> {
    // Vector deletes that failed earlier (an index outage) go first.
    match app.pipeline().store().retry_tombstones().await {
        Ok(0) => {}
        Ok(n) => tracing::info!(documents = n, "retried pending vector deletes"),
        Err(e) => tracing::warn!(error = %e, "pending vector deletes still fail"),
    }
    let source = source_for(app, c).await?;
    let filter = c.filter()?;
    let kind = files_kind(&c.id);
    let Listing::Full(entries) = source.list().await?;
    let listed: BTreeMap<String, Entry> = entries
        .into_iter()
        .filter(|e| convertible(&e.name) && filter.accepts(&e.rel_path))
        .map(|e| (e.uri.clone(), e))
        .collect();
    let mut index: HashMap<String, FileState> = app
        .meta
        .meta_list(&kind)
        .await?
        .into_iter()
        .filter_map(|(uri, v)| serde_json::from_value(v).ok().map(|s| (uri, s)))
        .collect();
    // The counters as the file index has them now (an earlier sync may
    // have stopped before storing its own).
    {
        let mut status = collections::status(app.meta.as_ref(), &c.id).await?;
        status.files = index.len();
        status.indexed = index.values().filter(|f| f.status == "indexed").count();
        status.failed = index.values().filter(|f| f.status == "failed").count();
        collections::put_status(app.meta.as_ref(), &c.id, &status).await?;
    }

    let gone: Vec<String> = index
        .keys()
        .filter(|uri| !listed.contains_key(*uri))
        .cloned()
        .collect();
    let (mut added, mut changed, mut moved) = (Vec::new(), Vec::new(), Vec::new());
    for (uri, e) in &listed {
        match index.get(uri) {
            None => added.push(e.clone()),
            Some(s) if s.version != e.version => changed.push(e.clone()),
            // Failed with a document kept — a PDF's checkpoint after its
            // embedder or store failed, or a previous version a read
            // failure left in place: retried every sync, not only when the
            // file changes.
            Some(s) if s.status == "failed" && s.doc_id.is_some() => changed.push(e.clone()),
            Some(s) if s.rel_path != e.rel_path => moved.push(e.clone()),
            Some(_) => {}
        }
    }
    let mut report = SyncReport::default();
    if added.is_empty() && changed.is_empty() && gone.is_empty() && moved.is_empty() {
        return Ok(report);
    }
    // Renamed or moved, content as it was: the document takes the new path.
    for e in &moved {
        if let Some(previous) = index.get(&e.uri).cloned() {
            let s = relocate(app, c, e, &previous).await?;
            index.insert(e.uri.clone(), s);
            report.renamed += 1;
        }
    }
    app.live_update(&c.id, |l| l.queued = added.len() + changed.len());
    app.bus.publish(
        Event::new(
            "source.change_detected",
            json!({ "added": added.len(), "changed": changed.len(), "deleted": gone.len() }),
        )
        .collection(&c.id),
    );
    for e in added.iter().chain(&changed) {
        app.bus.publish(
            Event::new("document.queued", json!({ "path": e.rel_path }))
                .collection(&c.id)
                .uri(&e.uri),
        );
    }

    // A file that disappeared may reappear under another path: content
    // hash → the vanished entries that held it.
    let mut vanished: HashMap<String, Vec<(String, FileState)>> = HashMap::new();
    for uri in &gone {
        if let Some(s) = index.get(uri) {
            if let (Some(h), Some(_)) = (&s.hash, &s.doc_id) {
                vanished
                    .entry(h.clone())
                    .or_default()
                    .push((uri.clone(), s.clone()));
            }
        }
    }

    // Every file to (re)index runs as its own task, as many at once as the
    // ingest permits allow (shared with the other collections); the file
    // index and the rename candidates are shared behind locks. Each file's
    // entry is stored as soon as it is done, so a sync stopped half-way
    // (a crash, a restart) resumes with the files it did not reach.
    let job = Arc::new(Job {
        app: app.clone(),
        collection: c.clone(),
        source: source.clone(),
        kind: kind.clone(),
        index: tokio::sync::Mutex::new(std::mem::take(&mut index)),
        vanished: tokio::sync::Mutex::new(vanished),
    });
    let in_flight = app.ingest_concurrency() * 2;
    let mut tasks = tokio::task::JoinSet::new();
    let mut first_error: Option<RagError> = None;
    let mut tally = |outcome: std::result::Result<Result<Outcome>, tokio::task::JoinError>,
                     report: &mut SyncReport| match outcome {
        Ok(Ok(Outcome::Indexed)) => report.indexed += 1,
        Ok(Ok(Outcome::Unchanged)) => report.unchanged += 1,
        Ok(Ok(Outcome::Renamed)) => report.renamed += 1,
        Ok(Ok(Outcome::Failed)) => report.failed += 1,
        // A store error (not a bad document) fails the sync once it drains.
        Ok(Err(e)) => {
            first_error.get_or_insert(e);
        }
        Err(e) => {
            first_error.get_or_insert(RagError::Source(format!("ingest task: {e}")));
        }
    };
    for e in added.into_iter().chain(changed) {
        while tasks.len() >= in_flight {
            if let Some(done) = tasks.join_next().await {
                tally(done, &mut report);
            }
        }
        tasks.spawn(process_entry(job.clone(), e));
    }
    while let Some(done) = tasks.join_next().await {
        tally(done, &mut report);
    }
    if let Some(e) = first_error {
        return Err(e);
    }
    let pipeline = app.pipeline();
    let mut index = std::mem::take(&mut *job.index.lock().await);

    // Whatever vanished and was not renamed: delete it, chunks and all.
    for uri in gone {
        // A renamed file's entry already went with the rename.
        let Some(s) = index.remove(&uri) else {
            continue;
        };
        if let Some(id) = &s.doc_id {
            pipeline.store().delete_document(id).await?;
        }
        app.meta.meta_delete(&kind, &uri).await?;
        let mut ev = Event::new("document.deleted", json!({ "path": s.rel_path }))
            .collection(&c.id)
            .uri(&uri);
        if let Some(id) = &s.doc_id {
            ev = ev.document(id);
        }
        app.bus.publish(ev);
        report.deleted += 1;
    }
    if report.deleted > 0 || report.renamed > 0 {
        pipeline.invalidate_keyword_index();
    }
    Ok(report)
}

/// One sync's shared state for its file tasks.
struct Job {
    app: Arc<App>,
    collection: Collection,
    source: Arc<dyn WatchedSource>,
    kind: String,
    index: tokio::sync::Mutex<HashMap<String, FileState>>,
    /// Content hash → the vanished entries that held it (rename candidates).
    vanished: tokio::sync::Mutex<HashMap<String, Vec<(String, FileState)>>>,
}

/// What became of one file.
enum Outcome {
    Indexed,
    Unchanged,
    Renamed,
    Failed,
}

/// [`process_entry_inner`], counted in the collection's live sync state.
async fn process_entry(job: Arc<Job>, e: Entry) -> Result<Outcome> {
    let (app, cid, uri) = (job.app.clone(), job.collection.id.clone(), e.uri.clone());
    let before = job.index.lock().await.get(&uri).map(|s| s.status.clone());
    let out = process_entry_inner(job, e).await;
    app.live_update(&cid, |l| {
        l.files.remove(&uri);
        match &out {
            Ok(Outcome::Failed) | Err(_) => l.failed += 1,
            Ok(_) => l.done += 1,
        }
        // The counters as each file lands, until the sync stores them.
        let after = match &out {
            Ok(Outcome::Failed) => Some("failed"),
            Ok(Outcome::Indexed | Outcome::Unchanged) => Some("indexed"),
            // A rename moves an entry (the old one leaves); a store error
            // records nothing.
            Ok(Outcome::Renamed) | Err(_) => None,
        };
        if let Some(after) = after {
            if before.is_none() {
                l.files_delta += 1;
            }
            if before.as_deref() != Some(after) {
                match before.as_deref() {
                    Some("indexed") => l.indexed_delta -= 1,
                    Some("failed") => l.failed_delta -= 1,
                    _ => {}
                }
                match after {
                    "indexed" => l.indexed_delta += 1,
                    _ => l.failed_delta += 1,
                }
            }
        }
    });
    out
}

/// Read, then index / record / rename one new or changed file.
async fn process_entry_inner(job: Arc<Job>, e: Entry) -> Result<Outcome> {
    let (app, c) = (&job.app, &job.collection);
    let _permit = app.ingest_permit().await;
    let previous = job.index.lock().await.get(&e.uri).cloned();
    let bytes = match job.source.fetch(&e).await {
        Ok(b) => b,
        Err(err) => {
            // Unread, so the document indexed before (if any) stays — and
            // stays in the entry, so a later delete still finds it.
            let kept = previous.and_then(|p| p.doc_id);
            let s = fail(app, c, &e, None, kept, &err.to_string()).await?;
            job.index.lock().await.insert(e.uri.clone(), s);
            return Ok(Outcome::Failed);
        }
    };
    let hash = content_hash(&bytes);
    if let Some(p) = previous
        .clone()
        .filter(|p| p.status == "indexed" && p.hash.as_ref() == Some(&hash))
    {
        // Touched, not changed (perhaps renamed on the way).
        let s = relocate(app, c, &e, &p).await?;
        job.index.lock().await.insert(e.uri.clone(), s);
        return Ok(Outcome::Unchanged);
    }
    if previous.is_none() {
        let candidate = job.vanished.lock().await.get_mut(&hash).and_then(Vec::pop);
        if let Some((old_uri, old)) = candidate {
            let s = rename(app, c, &e, &old_uri, &old, &hash).await?;
            let mut index = job.index.lock().await;
            index.remove(&old_uri);
            index.insert(e.uri.clone(), s);
            return Ok(Outcome::Renamed);
        }
    }
    app.live_update(&c.id, |l| {
        l.files.insert(
            e.uri.clone(),
            crate::app::LiveFile {
                path: e.rel_path.clone(),
                started_at: crate::model::now_rfc3339(),
                progress: crate::pipeline::Progress {
                    stage: "parsing",
                    ..Default::default()
                },
            },
        );
    });
    app.bus.publish(
        Event::new("document.started", json!({ "path": e.rel_path }))
            .collection(&c.id)
            .uri(&e.uri),
    );
    let r = SourceRef {
        uri: e.uri.clone(),
        name: e.name.clone(),
        rel_path: e.rel_path.clone(),
    };
    let ctx = ingest_context(app, c, &e);
    let pipeline = app.pipeline();
    match pipeline
        .ingest_document(&r, bytes, c.conversion.options(), &ctx)
        .await
    {
        Ok(done) => {
            let chunks = match done.outcome {
                IngestOutcome::Ingested(n) => n,
                IngestOutcome::Skipped => 0,
            };
            let s = FileState {
                rel_path: e.rel_path.clone(),
                version: e.version.clone(),
                hash: Some(hash),
                doc_id: done.doc_id.clone(),
                status: "indexed".into(),
                error: None,
            };
            meta::put_typed(app.meta.as_ref(), &job.kind, &e.uri, &s).await?;
            job.index.lock().await.insert(e.uri.clone(), s);
            let mut ev = Event::new(
                "document.indexed",
                json!({ "path": e.rel_path, "chunks": chunks }),
            )
            .collection(&c.id)
            .uri(&e.uri);
            if let Some(id) = &done.doc_id {
                ev = ev.document(id);
            }
            app.bus.publish(ev);
            Ok(Outcome::Indexed)
        }
        Err(err) => {
            // An ingest replaces the rows of its source first and rolls its
            // own back on failure; drop whatever is left of the source
            // anyway, so no document outlives its file entry — except a
            // checkpointed PDF whose embedder or store failed: the next
            // sync resumes it.
            let kept = pipeline.checkpointed(&e.uri, &hash).await;
            if kept.is_none() {
                pipeline.store().delete_documents_by_source(&e.uri).await?;
            }
            let s = fail(app, c, &e, Some(hash), kept, &err.to_string()).await?;
            job.index.lock().await.insert(e.uri.clone(), s);
            Ok(Outcome::Failed)
        }
    }
}

fn ingest_context(app: &Arc<App>, c: &Collection, e: &Entry) -> IngestContext {
    let mut extra = e.extra.clone();
    extra.insert("size".into(), json!(e.size));
    if let Some(m) = e.modified {
        extra.insert("modified".into(), json!(m));
    }
    let (cid, uri) = (c.id.clone(), e.uri.clone());
    let app = app.clone();
    IngestContext {
        collection_id: Some(c.id.clone()),
        source_url: e.url.clone(),
        extra,
        keep_duplicates: true,
        progress: Some(Arc::new(move |p| {
            app.live_update(&cid, |l| {
                if let Some(f) = l.files.get_mut(&uri) {
                    f.progress = p.clone();
                }
            });
            app.bus.publish(
                Event::new("document.progress", json!(p))
                    .collection(&cid)
                    .uri(&uri),
            )
        })),
    }
}

async fn fail(
    app: &Arc<App>,
    c: &Collection,
    e: &Entry,
    hash: Option<String>,
    doc_id: Option<String>,
    error: &str,
) -> Result<FileState> {
    let s = FileState {
        rel_path: e.rel_path.clone(),
        version: e.version.clone(),
        hash,
        doc_id,
        status: "failed".into(),
        error: Some(error.to_string()),
    };
    meta::put_typed(app.meta.as_ref(), &files_kind(&c.id), &e.uri, &s).await?;
    tracing::warn!(uri = %e.uri, error, "failed to index document");
    app.bus.publish(
        Event::new(
            "document.failed",
            json!({ "path": e.rel_path, "error": error }),
        )
        .collection(&c.id)
        .uri(&e.uri),
    );
    Ok(s)
}

/// A file at a new path with its content unchanged (same uri): its
/// document takes the path (and link), and its entry the new version.
async fn relocate(
    app: &Arc<App>,
    c: &Collection,
    e: &Entry,
    previous: &FileState,
) -> Result<FileState> {
    let mut s = previous.clone();
    s.version = e.version.clone();
    let moved = previous.rel_path != e.rel_path;
    s.rel_path = e.rel_path.clone();
    if moved {
        if let Some(id) = &previous.doc_id {
            let store = app.pipeline().store().clone();
            if let Some(mut doc) = store.get_document(id).await? {
                // A title taken from the file name follows it; one from
                // the document's heading stays.
                let stem = |p: &str| {
                    Path::new(p)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                };
                if stem(&previous.rel_path).as_deref() == Some(doc.title.as_str()) {
                    if let Some(t) = stem(&e.rel_path) {
                        doc.title = t;
                    }
                }
                if let Some(m) = doc.metadata.as_object_mut() {
                    m.insert("path".into(), json!(e.rel_path));
                    if let Some(u) = &e.url {
                        m.insert("source_url".into(), json!(u));
                    }
                    for (k, v) in &e.extra {
                        m.insert(k.clone(), v.clone());
                    }
                }
                store.upsert_document(&doc).await?;
            }
        }
    }
    meta::put_typed(app.meta.as_ref(), &files_kind(&c.id), &e.uri, &s).await?;
    if moved {
        let mut ev = Event::new(
            "document.indexed",
            json!({ "path": e.rel_path, "moved_from": previous.rel_path }),
        )
        .collection(&c.id)
        .uri(&e.uri);
        if let Some(id) = &previous.doc_id {
            ev = ev.document(id);
        }
        app.bus.publish(ev);
    }
    Ok(s)
}

/// Move an indexed document to the path its content reappeared at.
async fn rename(
    app: &Arc<App>,
    c: &Collection,
    e: &Entry,
    old_uri: &str,
    old: &FileState,
    hash: &str,
) -> Result<FileState> {
    let store = app.pipeline().store().clone();
    let doc_id = old
        .doc_id
        .clone()
        .expect("only indexed entries are rename candidates");
    if let Some(mut doc) = store.get_document(&doc_id).await? {
        doc.source_uri = e.uri.clone();
        if let Some(m) = doc.metadata.as_object_mut() {
            m.insert("source".into(), json!(e.uri));
            m.insert("path".into(), json!(e.rel_path));
            match &e.url {
                Some(u) => m.insert("source_url".into(), json!(u)),
                None => m.remove("source_url"),
            };
        }
        store.upsert_document(&doc).await?;
    }
    let kind = files_kind(&c.id);
    app.meta.meta_delete(&kind, old_uri).await?;
    let s = FileState {
        rel_path: e.rel_path.clone(),
        version: e.version.clone(),
        hash: Some(hash.to_string()),
        doc_id: Some(doc_id.clone()),
        status: "indexed".into(),
        error: None,
    };
    meta::put_typed(app.meta.as_ref(), &kind, &e.uri, &s).await?;
    app.bus.publish(
        Event::new(
            "document.indexed",
            json!({ "path": e.rel_path, "renamed_from": old.rel_path }),
        )
        .collection(&c.id)
        .document(&doc_id)
        .uri(&e.uri),
    );
    Ok(s)
}

/// Remove everything a collection indexed: its documents (chunks and
/// vectors with them), its file index and its status.
/// Mark every file of a collection for re-indexing — after its conversion
/// settings changed: the next sync converts each file again, replacing its
/// document as it goes (the old one stays searchable until then). Waits
/// for a running sync, whose entries would otherwise overwrite these.
pub async fn mark_for_reindex(app: &Arc<App>, collection_id: &str) -> Result<usize> {
    let lock = app.sync_lock(collection_id);
    let _guard = lock.lock().await;
    let kind = files_kind(collection_id);
    let files: Vec<(String, FileState)> = app
        .meta
        .meta_list(&kind)
        .await?
        .into_iter()
        .filter_map(|(uri, v)| Some((uri, serde_json::from_value(v).ok()?)))
        .collect();
    for (uri, mut s) in files.iter().cloned() {
        // No version matches "", and no hash means the content is not
        // known to be indexed: the file is converted again.
        s.version = String::new();
        s.hash = None;
        meta::put_typed(app.meta.as_ref(), &kind, &uri, &s).await?;
    }
    Ok(files.len())
}

pub async fn purge(app: &Arc<App>, collection_id: &str) -> Result<usize> {
    let lock = app.sync_lock(collection_id);
    let _guard = lock.lock().await;
    let pipeline = app.pipeline();
    let ids = pipeline
        .store()
        .document_ids_in_collections(&[collection_id.to_string()])
        .await?;
    for id in &ids {
        pipeline.store().delete_document(id).await?;
    }
    app.meta
        .meta_delete_kind(&files_kind(collection_id))
        .await?;
    app.meta
        .meta_delete(collections::STATUS_KIND, collection_id)
        .await?;
    gdrive::forget(app.meta.as_ref(), collection_id).await?;
    pipeline.invalidate_keyword_index();
    Ok(ids.len())
}

/// A collection's watcher task and the signal that wakes it.
type WatchTask = (tokio::task::JoinHandle<()>, Arc<Notify>);

/// One background task per enabled collection.
#[derive(Default)]
pub struct Scheduler {
    tasks: Mutex<HashMap<String, WatchTask>>,
}

impl Scheduler {
    /// Start (or restart) the task of a collection; a paused one is stopped.
    pub fn start(&self, app: &Arc<App>, c: &Collection) {
        self.stop(&c.id);
        if !c.enabled {
            return;
        }
        let trigger = Arc::new(Notify::new());
        let (app, id, notify) = (app.clone(), c.id.clone(), trigger.clone());
        let handle = tokio::spawn(async move {
            let mut why = "start";
            loop {
                if let Err(e) = sync(&app, &id, why).await {
                    tracing::warn!(collection = %id, error = %e, "collection sync failed");
                }
                let poll = match collections::get(app.meta.as_ref(), &id).await {
                    Ok(Some(c)) if c.enabled => Duration::from_secs(c.poll_secs),
                    _ => break, // deleted or paused under us
                };
                tokio::select! {
                    _ = tokio::time::sleep(poll) => why = "poll",
                    _ = notify.notified() => why = "manual",
                }
            }
        });
        self.tasks
            .lock()
            .unwrap()
            .insert(c.id.clone(), (handle, trigger));
    }

    /// Stop a collection's task (a sync in progress is cancelled; the next
    /// one resumes from the file index).
    pub fn stop(&self, id: &str) {
        if let Some((h, _)) = self.tasks.lock().unwrap().remove(id) {
            h.abort();
        }
    }

    /// Ask a collection's task to sync now; `false` when it has none.
    pub fn trigger(&self, id: &str) -> bool {
        match self.tasks.lock().unwrap().get(id) {
            Some((_, n)) => {
                n.notify_one();
                true
            }
            None => false,
        }
    }

    /// Stop every task.
    pub fn stop_all(&self) {
        for (_, (h, _)) in self.tasks.lock().unwrap().drain() {
            h.abort();
        }
    }
}

/// Recount a collection's files / indexed / failed from its file index and
/// store them (the counters are otherwise written when a sync ends, so an
/// interrupted sync — a restart mid-way — left them behind the files it had
/// indexed). The running sync's deltas start again from this count.
pub async fn recount(app: &Arc<App>, collection_id: &str) -> Result<CollectionStatus> {
    let files: Vec<FileState> =
        meta::list_typed(app.meta.as_ref(), &files_kind(collection_id)).await?;
    let mut status = collections::status(app.meta.as_ref(), collection_id).await?;
    status.files = files.len();
    status.indexed = files.iter().filter(|f| f.status == "indexed").count();
    status.failed = files.iter().filter(|f| f.status == "failed").count();
    collections::put_status(app.meta.as_ref(), collection_id, &status).await?;
    app.live_update(collection_id, |l| {
        l.files_delta = 0;
        l.indexed_delta = 0;
        l.failed_delta = 0;
    });
    Ok(status)
}

/// A collection with its status, as the API shows it.
pub async fn with_status(app: &Arc<App>, c: &Collection) -> Result<serde_json::Value> {
    let mut status: CollectionStatus = collections::status(app.meta.as_ref(), &c.id).await?;
    let live = app.live(&c.id);
    if let Some(l) = &live {
        // Mid-sync: the stored counters (from the last sync's end) moved by
        // the files that landed since.
        let moved = |n: usize, d: i64| (n as i64 + d).max(0) as usize;
        status.files = moved(status.files, l.files_delta);
        status.indexed = moved(status.indexed, l.indexed_delta);
        status.failed = moved(status.failed, l.failed_delta);
    }
    let mut v = serde_json::to_value(c)?;
    v["status"] = serde_json::to_value(status)?;
    if let Some(live) = live {
        v["live"] = serde_json::to_value(live)?;
    }
    Ok(v)
}
