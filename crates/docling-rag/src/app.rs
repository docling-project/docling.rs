//! The server: one [`App`] shared by the REST API, the WebSocket stream and
//! the background tasks (#1359) — the pipeline in force, the settings, the
//! server's own table, the event bus, the webhooks and the collection
//! scheduler.

use crate::collections;
use crate::events::{Event, EventBus};
use crate::meta::MetaStore;
use crate::pipeline::Pipeline;
use crate::secrets::Cipher;
use crate::settings::{Proposal, Settings};
use crate::watch::{self, Scheduler};
use crate::webhooks::Webhooks;
use crate::{RagConfig, RagError, Result};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Conversions running at once across every collection, when
/// `RAG_INGEST_CONCURRENCY` is not set.
const DEFAULT_INGEST_CONCURRENCY: usize = 2;

/// The shared server state.
pub struct App {
    pipeline: RwLock<Pipeline>,
    pub settings: Settings,
    pub meta: Arc<dyn MetaStore>,
    pub bus: EventBus,
    pub webhooks: Arc<Webhooks>,
    pub scheduler: Scheduler,
    /// Google authorizations started and awaiting their callback (#1361).
    pub oauth: crate::gdrive::auth::PendingAuths,
    ingest_permits: Arc<Semaphore>,
    concurrency: usize,
    sync_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The syncs running now, by collection: what the API and the web app
    /// show while files are converted (their entries are stored only when
    /// each finishes).
    live: Mutex<HashMap<String, LiveSync>>,
}

/// A collection's sync in progress.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LiveSync {
    pub started_at: String,
    /// Files this sync (re)indexes: new and changed ones.
    pub queued: usize,
    /// Of them, finished (indexed, unchanged or renamed) and failed.
    pub done: usize,
    pub failed: usize,
    /// How the collection's counters moved since the sync started (they
    /// are stored when it ends): new files, and files turned indexed or
    /// failed — what the status shows meanwhile.
    pub files_delta: i64,
    pub indexed_delta: i64,
    pub failed_delta: i64,
    /// The files being converted now, by uri.
    pub files: std::collections::BTreeMap<String, LiveFile>,
}

/// One file of a sync in progress.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LiveFile {
    pub path: String,
    pub started_at: String,
    pub progress: crate::pipeline::Progress,
}

/// The pipeline when the stored settings do not build (a provider this
/// build lacks, a model file gone, …): rather than refusing to start — the
/// settings could then not be fixed from the browser — run on the
/// environment's configuration plus every stored group that still builds,
/// hold the rest back, and say so (`settings.problem` in the API and the
/// web app, a warning in the log). The `store.*` settings already opened the
/// index, so they stay; the groups are tried in order, each kept only if the
/// pipeline still builds with it.
fn start_without_broken_settings(
    settings: &Settings,
    index: &Arc<dyn crate::store::VectorStore>,
    err: RagError,
) -> Result<Pipeline> {
    let groups = settings.stored_groups();
    let mut kept: Vec<String> = groups.get("store").cloned().unwrap_or_default();
    let mut held: Vec<String> = Vec::new();
    let mut last: Option<Pipeline> = None;
    let try_build = |keys: &[String]| -> Result<Pipeline> {
        let cfg = settings.effective_with(|k| keys.iter().any(|x| x == k))?;
        Pipeline::with_store(&cfg, index.clone())
    };
    for (group, keys) in &groups {
        if group == "store" {
            continue;
        }
        let mut candidate = kept.clone();
        candidate.extend(keys.iter().cloned());
        match try_build(&candidate) {
            Ok(p) => {
                kept = candidate;
                last = Some(p);
            }
            Err(_) => held.extend(keys.iter().cloned()),
        }
    }
    let pipeline = match last {
        Some(p) => p,
        None => try_build(&kept).map_err(|e| {
            RagError::config(format!(
                "the server cannot start: {e} (stored settings: {err}). Fix the environment"
            ))
        })?,
    };
    if held.is_empty() {
        // Every group builds once tried one by one: nothing to hold back.
        return Ok(pipeline);
    }
    let message = format!(
        "stored settings not applied: {err}. The server runs without {}; change or reset them under Settings",
        held.join(", ")
    );
    tracing::warn!("{message}");
    settings.hold(held, message);
    Ok(pipeline)
}

/// Open the index a configuration names (documents, chunks, vectors),
/// migrated; its errors say which store failed.
pub async fn open_index(cfg: &RagConfig) -> Result<Arc<dyn crate::store::VectorStore>> {
    crate::store::open(cfg)
        .await
        .map(|b| b.vectors)
        .map_err(|e| {
            RagError::config(format!(
                "the document store {} cannot be opened: {e}",
                crate::settings::redact_url(&cfg.database_url)
            ))
        })
}

/// What a settings update did.
pub enum SettingsUpdate {
    /// Stored and in force; the keys changed.
    Applied { keys: Vec<String>, reindexed: bool },
    /// Refused: it changes the embedding model of a non-empty index, which
    /// needs `reindex=true` (the stored vectors would no longer match).
    NeedsReindex { keys: Vec<String>, chunks: usize },
}

impl App {
    /// Open the configured database and build the server from the
    /// environment's configuration (`.env` included) and the stored settings.
    pub async fn open(env: RagConfig) -> Result<Arc<App>> {
        Self::open_with(env, Cipher::from_env()?).await
    }

    /// [`Self::open`] with the master key given instead of read from
    /// `RAG_MASTER_KEY`.
    pub async fn open_with(env: RagConfig, cipher: Option<Cipher>) -> Result<Arc<App>> {
        let backends = crate::store::open(&env).await?;
        let settings = Settings::load(env.clone(), backends.meta.clone(), cipher.clone()).await?;
        let cfg = settings.effective()?;
        // The server's own state stays in the environment's database; the
        // index may live elsewhere (the `store.*` settings, #1362).
        let index =
            if crate::settings::store_signature(&cfg) == crate::settings::store_signature(&env) {
                backends.vectors.clone()
            } else {
                open_index(&cfg).await.map_err(|e| {
                    RagError::config(format!(
                        "{e}. Fix the store.* settings, or start once with \
                     RAG_RESET_STORE_SETTINGS=1 to drop them"
                    ))
                })?
            };
        let pipeline = match Pipeline::with_store(&cfg, index.clone()) {
            Ok(p) => p,
            Err(e) => start_without_broken_settings(&settings, &index, e)?,
        };
        let webhooks = Webhooks::load(backends.meta.clone(), cipher).await?;
        Ok(Self::assemble(pipeline, settings, backends.meta, webhooks))
    }

    /// A server around an existing pipeline, with its state in memory and no
    /// master key — what [`crate::api::router`] builds for callers that
    /// bring their own pipeline (tests, embedders of the API).
    pub fn from_pipeline(pipeline: Pipeline) -> Arc<App> {
        let meta: Arc<dyn MetaStore> = Arc::new(crate::meta::MemoryMeta::new());
        let settings = Settings::new(pipeline.config().clone(), meta.clone(), None);
        let webhooks = Webhooks::empty(meta.clone(), None);
        Self::assemble(pipeline, settings, meta, webhooks)
    }

    fn assemble(
        pipeline: Pipeline,
        settings: Settings,
        meta: Arc<dyn MetaStore>,
        webhooks: Webhooks,
    ) -> Arc<App> {
        let permits = docling_core::env::parse::<usize>("RAG_INGEST_CONCURRENCY")
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_INGEST_CONCURRENCY);
        Arc::new(App {
            pipeline: RwLock::new(pipeline),
            settings,
            meta,
            bus: EventBus::new(),
            webhooks: Arc::new(webhooks),
            scheduler: Scheduler::default(),
            oauth: Default::default(),
            ingest_permits: Arc::new(Semaphore::new(permits)),
            concurrency: permits,
            sync_locks: Mutex::new(HashMap::new()),
            live: Mutex::new(HashMap::new()),
        })
    }

    /// Start the background work: the webhook dispatcher and one watcher per
    /// enabled collection.
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        self.webhooks.spawn_dispatcher(&self.bus);
        for c in collections::list(self.meta.as_ref()).await? {
            self.scheduler.start(self, &c);
        }
        Ok(())
    }

    /// The pipeline in force (cheap: its parts are shared).
    pub fn pipeline(&self) -> Pipeline {
        self.pipeline.read().unwrap().clone()
    }

    /// Conversions allowed at once (`RAG_INGEST_CONCURRENCY`).
    pub fn ingest_concurrency(&self) -> usize {
        self.concurrency
    }

    /// Wait for a conversion slot.
    pub async fn ingest_permit(&self) -> OwnedSemaphorePermit {
        self.ingest_permits
            .clone()
            .acquire_owned()
            .await
            .expect("the semaphore is never closed")
    }

    /// A collection's sync starts.
    pub fn live_begin(&self, collection_id: &str) {
        self.live.lock().unwrap().insert(
            collection_id.to_string(),
            LiveSync {
                started_at: crate::model::now_rfc3339(),
                ..Default::default()
            },
        );
    }

    /// Run `f` on a running sync's state.
    pub fn live_update(&self, collection_id: &str, f: impl FnOnce(&mut LiveSync)) {
        if let Some(l) = self.live.lock().unwrap().get_mut(collection_id) {
            f(l);
        }
    }

    /// A collection's sync is over.
    pub fn live_end(&self, collection_id: &str) {
        self.live.lock().unwrap().remove(collection_id);
    }

    /// The sync running for a collection, if any.
    pub fn live(&self, collection_id: &str) -> Option<LiveSync> {
        self.live.lock().unwrap().get(collection_id).cloned()
    }

    /// The lock that serializes one collection's syncs.
    pub fn sync_lock(&self, collection_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.sync_locks
            .lock()
            .unwrap()
            .entry(collection_id.to_string())
            .or_default()
            .clone()
    }

    /// Apply a settings change set: validate, check the embedding model,
    /// store, rebuild the pipeline. With `reindex`, a change of embedding
    /// model clears the index and resyncs every collection.
    pub async fn update_settings(
        self: &Arc<Self>,
        changes: &serde_json::Map<String, serde_json::Value>,
        reindex: bool,
    ) -> Result<SettingsUpdate> {
        let proposal: Proposal = self.settings.preview(changes)?;
        let current = self.pipeline();
        // A change of store opens (and so checks) the new one before
        // anything is stored; the index is then rebuilt there.
        let moved = crate::settings::moves_store(&proposal.keys)
            && crate::settings::store_signature(&proposal.config)
                != crate::settings::store_signature(current.config());
        let next = if moved {
            Pipeline::with_store(&proposal.config, open_index(&proposal.config).await?)?
        } else {
            current.reconfigured(&proposal.config)?
        };
        let model_changed = moved
            || (Settings::reindexes(&proposal.keys) && next.embedder_id() != current.embedder_id());
        if model_changed && !reindex {
            let chunks = current.store().count_chunks().await?;
            if chunks > 0 {
                return Ok(SettingsUpdate::NeedsReindex {
                    keys: proposal.keys,
                    chunks,
                });
            }
        }
        self.settings.commit(&proposal).await?;
        *self.pipeline.write().unwrap() = next;
        // A moved index starts empty: every collection syncs into it, even
        // when the old one held nothing to confirm away.
        let reindexed = (model_changed && reindex) || moved;
        if reindexed {
            self.reindex().await?;
        }
        self.bus.publish(Event::new(
            "settings.changed",
            json!({ "keys": proposal.keys, "reindexed": reindexed }),
        ));
        Ok(SettingsUpdate::Applied {
            keys: proposal.keys,
            reindexed,
        })
    }

    /// Drop the whole index and let every collection rebuild it.
    async fn reindex(self: &Arc<Self>) -> Result<()> {
        let pipeline = self.pipeline();
        let all = collections::list(self.meta.as_ref()).await?;
        for c in &all {
            self.scheduler.stop(&c.id);
        }
        pipeline.store().clear().await?;
        pipeline.invalidate_keyword_index();
        for c in &all {
            self.meta
                .meta_delete_kind(&watch::files_kind(&c.id))
                .await?;
            self.scheduler.start(self, c);
        }
        Ok(())
    }

    /// Delete a collection and everything indexed from it.
    pub async fn delete_collection(self: &Arc<Self>, id: &str) -> Result<Option<usize>> {
        if collections::get(self.meta.as_ref(), id).await?.is_none() {
            return Ok(None);
        }
        self.scheduler.stop(id);
        let removed = watch::purge(self, id).await?;
        self.meta.meta_delete(collections::KIND, id).await?;
        Ok(Some(removed))
    }

    /// Fail unless an LLM is configured.
    pub fn require_llm(&self) -> Result<()> {
        if self.pipeline().has_llm() {
            Ok(())
        } else {
            Err(RagError::Llm(
                "no LLM configured: set llm.base_url / llm.api_key".into(),
            ))
        }
    }
}
