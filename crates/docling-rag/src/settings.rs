//! Settings changed at run time (#1359). The environment (and `.env`) stays
//! the base; a value set through the API is stored in the server's own table
//! ([`crate::meta`]) and overrides it, so the background watchers work with
//! the same configuration while no browser is open. Secrets among them — the
//! LLM and embedding API keys — are stored sealed ([`crate::secrets`]) and
//! never returned: the API says whether one is set, not what it is.
//!
//! What cannot change at run time stays environment-only and is shown
//! read-only: the database backend, its URL and the embedding dimension (the
//! store is opened with them), the HTTP address, the API keys, the master key.

use crate::config::{DbBackend, EmbedProvider, RagConfig};
use crate::meta::{self, MetaStore};
use crate::model::RetrievalMode;
use crate::secrets::Cipher;
use crate::{RagError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::{Arc, RwLock};

/// Meta kind of the stored overrides.
const KIND: &str = "setting";

/// One setting the API can change.
pub struct SettingDef {
    /// Its key, `section.name`.
    pub key: &'static str,
    /// The environment variables it overrides (the first is the canonical one).
    pub env: &'static [&'static str],
    /// Stored sealed and never returned.
    pub secret: bool,
    /// Changing it changes the embedding model: vectors already stored would
    /// no longer match queries, so the index must be rebuilt.
    pub reindexes: bool,
    /// One line for the UI.
    pub help: &'static str,
}

/// The settings the API can change.
pub const SETTINGS: &[SettingDef] = &[
    SettingDef {
        key: "llm.base_url",
        env: &["RAG_LLM_BASE_URL", "OPENROUTER_BASE_URL"],
        secret: false,
        reindexes: false,
        help: "OpenAI-compatible endpoint for answers, multi-query and HyDE (…/v1)",
    },
    SettingDef {
        key: "llm.api_key",
        env: &["RAG_LLM_API_KEY", "OPENROUTER_API_KEY"],
        secret: true,
        reindexes: false,
        help: "API key of the LLM endpoint (none for a local Ollama / vLLM)",
    },
    SettingDef {
        key: "llm.model",
        env: &["RAG_LLM_MODEL"],
        secret: false,
        reindexes: false,
        help: "chat model name as the endpoint knows it",
    },
    SettingDef {
        key: "embed.provider",
        env: &["RAG_EMBED_PROVIDER"],
        secret: false,
        reindexes: true,
        help: "ollama, openai (any OpenAI-compatible /v1/embeddings), gemini, onnx or hash",
    },
    SettingDef {
        key: "embed.model",
        env: &["RAG_EMBED_MODEL", "RAG_GEMINI_MODEL"],
        secret: false,
        reindexes: true,
        help: "embedding model name (its dimension must match RAG_EMBED_DIM)",
    },
    SettingDef {
        key: "embed.base_url",
        env: &["RAG_EMBED_BASE_URL", "OLLAMA_BASE_URL"],
        secret: false,
        reindexes: true,
        help: "the embedding server (Ollama, or an OpenAI-compatible …/v1)",
    },
    SettingDef {
        key: "embed.api_key",
        env: &["RAG_EMBED_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"],
        secret: true,
        reindexes: false,
        help: "API key of the embedding provider (OpenAI-compatible, Gemini)",
    },
    SettingDef {
        key: "store.database_url",
        env: &["RAG_DATABASE_URL"],
        secret: true,
        reindexes: false,
        help: "where documents and chunks live: sqlite://…, postgres://…, mongodb://… \
               (unset: the server's own database); moving it rebuilds the index there",
    },
    SettingDef {
        key: "store.vector_backend",
        env: &["RAG_VECTOR_BACKEND"],
        secret: false,
        reindexes: false,
        help: "vector index: auto (follows the document store), sqlite-vec, pgvector, \
               atlas, pinecone or memory; moving it rebuilds the index",
    },
    SettingDef {
        key: "store.pinecone_api_key",
        env: &["PINECONE_API_KEY"],
        secret: true,
        reindexes: false,
        help: "Pinecone API key (vector_backend = pinecone)",
    },
    SettingDef {
        key: "store.pinecone_host",
        env: &["PINECONE_INDEX_HOST"],
        secret: false,
        reindexes: false,
        help: "the Pinecone index's host (https://<index>-<project>.svc.<env>.pinecone.io)",
    },
    SettingDef {
        key: "store.pinecone_namespace",
        env: &["PINECONE_NAMESPACE"],
        secret: false,
        reindexes: false,
        help: "the Pinecone namespace to use",
    },
    SettingDef {
        key: "store.mongodb_database",
        env: &["RAG_MONGODB_DATABASE"],
        secret: false,
        reindexes: false,
        help: "the MongoDB database (a mongodb:// document store)",
    },
    SettingDef {
        key: "google.client_id",
        env: &["RAG_GOOGLE_CLIENT_ID"],
        secret: false,
        reindexes: false,
        help: "Google OAuth client id for \"Connect Google Drive\" (redirect: <public url>/oauth/callback)",
    },
    SettingDef {
        key: "google.client_secret",
        env: &["RAG_GOOGLE_CLIENT_SECRET"],
        secret: true,
        reindexes: false,
        help: "Google OAuth client secret",
    },
    SettingDef {
        key: "ingest.pdf_workers",
        env: &["RAG_PDF_WORKERS"],
        secret: false,
        reindexes: false,
        help: "pages of a PDF converted in parallel (unset: about half the cores; \
               one under a GPU); takes effect with the next document",
    },
    SettingDef {
        key: "ingest.pdf_window_pages",
        env: &["RAG_PDF_WINDOW_PAGES"],
        secret: false,
        reindexes: false,
        help: "a PDF is converted and checkpointed this many pages at a time, so a \
               restart resumes it there (0: whole document, no checkpoints)",
    },
    SettingDef {
        key: "retrieval.mode",
        env: &["RAG_RETRIEVAL_MODE"],
        secret: false,
        reindexes: false,
        help: "default search mode: vector, bm25, hybrid, multi-query or hyde",
    },
    SettingDef {
        key: "retrieval.top_k",
        env: &["RAG_TOP_K"],
        secret: false,
        reindexes: false,
        help: "default number of results",
    },
];

fn def(key: &str) -> Option<&'static SettingDef> {
    SETTINGS.iter().find(|d| d.key == key)
}

/// Set one key on a config, validating the value.
fn apply(cfg: &mut RagConfig, key: &str, value: &str) -> Result<()> {
    let v = value.trim();
    match key {
        "llm.base_url" | "embed.base_url" => {
            if !(v.starts_with("http://") || v.starts_with("https://")) {
                return Err(RagError::config(format!(
                    "{key} must be an http(s) URL, got '{v}'"
                )));
            }
            if key == "llm.base_url" {
                cfg.openrouter_base_url = v.to_string();
            } else {
                // One setting for the provider in force: Ollama reads one
                // field, the OpenAI-compatible provider the other.
                cfg.ollama_base_url = v.to_string();
                cfg.embed_base_url = v.to_string();
            }
        }
        "llm.api_key" => cfg.openrouter_api_key = Some(v.to_string()),
        "llm.model" => cfg.llm_model = v.to_string(),
        "embed.provider" => {
            cfg.embed_provider = match v.to_ascii_lowercase().as_str() {
                "ollama" => EmbedProvider::Ollama,
                "gemini" | "google" => EmbedProvider::Gemini,
                "onnx" | "local" => EmbedProvider::Onnx,
                "hash" => EmbedProvider::Hash,
                "openai" | "openai-compatible" => EmbedProvider::OpenAi,
                other => {
                    return Err(RagError::config(format!(
                        "unknown embed.provider '{other}' (ollama, openai, gemini, onnx, hash)"
                    )))
                }
            }
        }
        // Gemini reads its own model field; set both so a provider switch
        // in the same update finds the model in place.
        "embed.model" => {
            cfg.embed_model = v.to_string();
            cfg.gemini_model = v.to_string();
        }
        "embed.api_key" => {
            cfg.gemini_api_key = Some(v.to_string());
            cfg.embed_api_key = Some(v.to_string());
        }
        "store.database_url" => {
            cfg.db_backend = backend_of_url(v)?;
            cfg.database_url = v.to_string();
        }
        "store.vector_backend" => {
            cfg.vector_backend = crate::config::parse_vector_backend(v)?;
        }
        "store.pinecone_api_key" => cfg.pinecone_api_key = Some(v.to_string()),
        "store.pinecone_host" => cfg.pinecone_host = Some(v.to_string()),
        "store.pinecone_namespace" => cfg.pinecone_namespace = v.to_string(),
        "store.mongodb_database" => cfg.mongodb_database = v.to_string(),
        "google.client_id" => cfg.google_client_id = Some(v.to_string()),
        "google.client_secret" => cfg.google_client_secret = Some(v.to_string()),
        "ingest.pdf_workers" => cfg.pdf_workers = Some(crate::config::parse_pdf_workers(v)?),
        "ingest.pdf_window_pages" => {
            cfg.pdf_window_pages = v
                .parse::<usize>()
                .ok()
                .filter(|&n| n <= 10_000)
                .ok_or_else(|| RagError::config("ingest.pdf_window_pages must be 0..=10000"))?
        }
        "retrieval.mode" => cfg.retrieval_mode = RetrievalMode::from_str(v)?,
        "retrieval.top_k" => {
            cfg.top_k = v
                .parse::<usize>()
                .ok()
                .filter(|&k| (1..=100).contains(&k))
                .ok_or_else(|| RagError::config("retrieval.top_k must be 1..=100"))?
        }
        other => return Err(RagError::config(format!("unknown setting '{other}'"))),
    }
    Ok(())
}

/// A provider's address settings and the credential sent there
/// ([`Settings::keep_credentials_home`]).
struct Endpoint {
    /// The settings that decide the address.
    keys: &'static [&'static str],
    /// The setting holding the credential.
    credential: &'static str,
    address: fn(&RagConfig) -> String,
    has_credential: fn(&RagConfig) -> bool,
}

fn is_set(secret: &Option<String>) -> bool {
    secret.as_deref().is_some_and(|s| !s.trim().is_empty())
}

const ENDPOINTS: &[Endpoint] = &[
    Endpoint {
        keys: &["llm.base_url"],
        credential: "llm.api_key",
        address: |c| c.openrouter_base_url.clone(),
        has_credential: |c| is_set(&c.openrouter_api_key),
    },
    Endpoint {
        // One setting feeds both fields; either provider's key counts — a
        // provider switch in a later change must not find a moved address
        // waiting for it.
        keys: &["embed.base_url"],
        credential: "embed.api_key",
        address: |c| format!("{}\n{}", c.embed_base_url, c.ollama_base_url),
        has_credential: |c| is_set(&c.embed_api_key) || is_set(&c.gemini_api_key),
    },
    Endpoint {
        keys: &["store.pinecone_host"],
        credential: "store.pinecone_api_key",
        address: |c| c.pinecone_host.clone().unwrap_or_default(),
        has_credential: |c| is_set(&c.pinecone_api_key),
    },
];

/// The document store a database URL names, by its scheme.
fn backend_of_url(url: &str) -> Result<DbBackend> {
    let scheme = url
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match scheme.as_str() {
        "sqlite" => Ok(DbBackend::Sqlite),
        "postgres" | "postgresql" => Ok(DbBackend::Postgres),
        "mongodb" | "mongodb+srv" => Ok(DbBackend::Mongodb),
        "memory" => Ok(DbBackend::Memory),
        _ => Err(RagError::config(format!(
            "store.database_url must be sqlite://…, postgres://…, mongodb://… or memory, got \
             '{}'",
            redact_url(url)
        ))),
    }
}

/// Everything that decides where the index lives: two configurations with
/// the same signature share a store; a settings change that moves it opens
/// another and rebuilds the index there.
pub fn store_signature(cfg: &RagConfig) -> String {
    format!(
        "{:?}|{}|{}|{:?}|{:?}|{:?}|{}|{}|{}|{}",
        cfg.db_backend,
        cfg.database_url,
        cfg.vector_backend.name(),
        cfg.keyword_search,
        cfg.pinecone_api_key,
        cfg.pinecone_host,
        cfg.pinecone_namespace,
        cfg.mongodb_database,
        cfg.atlas_index,
        cfg.embed_dim
    )
}

/// The settings that move the index.
pub fn moves_store(keys: &[String]) -> bool {
    keys.iter().any(|k| k.starts_with("store."))
}

/// A stored override.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stored {
    /// The value, sealed when the setting is a secret.
    value: String,
    updated_at: String,
}

/// The server's settings: the environment's configuration plus the stored
/// overrides.
pub struct Settings {
    meta: Arc<dyn MetaStore>,
    cipher: Option<Cipher>,
    env: RagConfig,
    /// key → plain value.
    stored: RwLock<BTreeMap<String, String>>,
    /// Stored settings not in force: at start the server could not build
    /// with them (a provider this build lacks, …) and runs without them,
    /// with the reason, until they are changed or reset ([`Self::hold`]).
    held: RwLock<Held>,
}

/// Stored settings held back, and why.
#[derive(Debug, Clone, Default)]
struct Held {
    keys: Vec<String>,
    problem: Option<String>,
}

impl Settings {
    /// The master-key cipher secrets are sealed with, when `RAG_MASTER_KEY`
    /// is set.
    pub fn cipher(&self) -> Option<&Cipher> {
        self.cipher.as_ref()
    }

    /// Settings with no stored override yet (a fresh table, or tests).
    pub fn new(env: RagConfig, meta: Arc<dyn MetaStore>, cipher: Option<Cipher>) -> Self {
        Settings {
            meta,
            cipher,
            env,
            stored: RwLock::new(BTreeMap::new()),
            held: RwLock::new(Held::default()),
        }
    }

    /// Load the stored overrides. One that no longer applies (a sealed value
    /// under another key, a value the current build rejects) is skipped with
    /// a warning, so a bad override never keeps the server from starting.
    pub async fn load(
        env: RagConfig,
        meta: Arc<dyn MetaStore>,
        cipher: Option<Cipher>,
    ) -> Result<Self> {
        let s = Self::new(env, meta, cipher);
        let mut stored = BTreeMap::new();
        // The escape hatch for a document store that no longer opens: the
        // server would refuse to start on it (`App::open_with`).
        let reset_store = docling_core::env::flag("RAG_RESET_STORE_SETTINGS");
        for (key, v) in s.meta.meta_list(KIND).await? {
            let Some(d) = def(&key) else { continue };
            if reset_store && key.starts_with("store.") {
                tracing::warn!(
                    setting = key,
                    "RAG_RESET_STORE_SETTINGS: stored setting dropped"
                );
                s.meta.meta_delete(KIND, &key).await?;
                continue;
            }
            let Ok(entry) = serde_json::from_value::<Stored>(v) else {
                continue;
            };
            let value = if d.secret {
                match s.cipher.as_ref().map(|c| c.open(&entry.value)) {
                    Some(Ok(v)) => v,
                    Some(Err(e)) => {
                        tracing::warn!(setting = key, error = %e, "stored setting ignored");
                        continue;
                    }
                    None => {
                        tracing::warn!(
                            setting = key,
                            "stored secret ignored: RAG_MASTER_KEY is not set"
                        );
                        continue;
                    }
                }
            } else {
                entry.value
            };
            if let Err(e) = apply(&mut s.env.clone(), &key, &value) {
                tracing::warn!(setting = key, error = %e, "stored setting ignored");
                continue;
            }
            stored.insert(key, value);
        }
        *s.stored.write().unwrap() = stored;
        Ok(s)
    }

    /// The environment's configuration, before any override.
    pub fn env_config(&self) -> &RagConfig {
        &self.env
    }

    /// The configuration in force: the environment's with the overrides.
    pub fn effective(&self) -> Result<RagConfig> {
        Self::overlay(&self.env, &self.in_force(&[]))
    }

    /// The stored settings in force: all but the held ones, unless `touched`
    /// (a change set naming a held key brings it back into play).
    fn in_force(&self, touched: &[String]) -> BTreeMap<String, String> {
        let held = self.held.read().unwrap();
        self.stored
            .read()
            .unwrap()
            .iter()
            .filter(|(k, _)| !held.keys.contains(k) || touched.contains(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// The stored keys, by setting group (`llm`, `embed`, …).
    pub fn stored_groups(&self) -> BTreeMap<String, Vec<String>> {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for k in self.stored.read().unwrap().keys() {
            let group = k.split('.').next().unwrap_or(k).to_string();
            out.entry(group).or_default().push(k.clone());
        }
        out
    }

    /// Run without these stored settings, for `problem` (they stay stored
    /// and are shown with it until changed or reset).
    pub fn hold(&self, keys: Vec<String>, problem: String) {
        *self.held.write().unwrap() = Held {
            keys,
            problem: Some(problem),
        };
    }

    /// The configuration from the environment plus only the stored keys
    /// `keep` accepts (how the server finds which stored settings it can
    /// start with).
    pub fn effective_with(&self, keep: impl Fn(&str) -> bool) -> Result<RagConfig> {
        let stored: BTreeMap<String, String> = self
            .stored
            .read()
            .unwrap()
            .iter()
            .filter(|(k, _)| keep(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        Self::overlay(&self.env, &stored)
    }

    fn overlay(env: &RagConfig, stored: &BTreeMap<String, String>) -> Result<RagConfig> {
        let mut cfg = env.clone();
        for (k, v) in stored {
            apply(&mut cfg, k, v)?;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate a change set without storing it: the configuration it gives
    /// and the keys it touches. Values are strings or numbers; `null` drops
    /// the override (back to the environment's value).
    pub fn preview(&self, changes: &serde_json::Map<String, Value>) -> Result<Proposal> {
        let mut stored = self.stored.read().unwrap().clone();
        let mut keys = Vec::new();
        // Held settings stay out of the configuration unless this change
        // names them: an unrelated change must not fail on them.
        let touched: Vec<String> = changes.keys().cloned().collect();
        let mut in_force = self.in_force(&touched);
        for (key, value) in changes {
            let d = def(key).ok_or_else(|| {
                RagError::config(format!(
                    "'{key}' cannot be changed at run time (settable: {})",
                    SETTINGS
                        .iter()
                        .map(|d| d.key)
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?;
            match value {
                Value::Null => {
                    stored.remove(key);
                    in_force.remove(key);
                }
                Value::String(_) | Value::Number(_) => {
                    let text = match value {
                        Value::String(s) => s.trim().to_string(),
                        other => other.to_string(),
                    };
                    if text.is_empty() {
                        stored.remove(key);
                        in_force.remove(key);
                    } else {
                        if d.secret && self.cipher.is_none() {
                            return Err(RagError::config(format!(
                                "{key} is a secret: storing it needs RAG_MASTER_KEY \
                                 (or set {} in the environment instead)",
                                d.env[0]
                            )));
                        }
                        in_force.insert(key.clone(), text.clone());
                        stored.insert(key.clone(), text);
                    }
                }
                _ => {
                    return Err(RagError::config(format!(
                        "{key}: expected a string, a number or null"
                    )))
                }
            }
            keys.push(key.clone());
        }
        let config = Self::overlay(&self.env, &in_force)?;
        self.keep_credentials_home(&config, changes)?;
        Ok(Proposal {
            config,
            keys,
            stored,
        })
    }

    /// A credential goes only to the address it was configured for: a
    /// change that moves a provider's endpoint must name that provider's key
    /// in the same change (a new one, or the same one typed again), or the
    /// provider must have none. Otherwise anyone holding an API key could
    /// point `llm.base_url`, `embed.base_url` or `store.pinecone_host` at a
    /// server of their own and collect the operator's key from the next
    /// request — `POST /api/settings/test` made that one call that changed
    /// nothing, and keys given only in the environment went the same way.
    /// "The API never returns a secret" has to hold for this door too.
    fn keep_credentials_home(
        &self,
        proposed: &RagConfig,
        changes: &serde_json::Map<String, Value>,
    ) -> Result<()> {
        let current = self.effective().unwrap_or_else(|_| self.env.clone());
        for e in ENDPOINTS {
            let moved = (e.address)(proposed) != (e.address)(&current);
            let given = matches!(
                changes.get(e.credential),
                Some(Value::String(v)) if !v.trim().is_empty()
            );
            if moved && !given && (e.has_credential)(proposed) {
                return Err(RagError::config(format!(
                    "{} changes where {} is sent: give {} in the same change (the key in \
                     force is not sent to a new address), or set both in the environment",
                    e.keys.join(" / "),
                    e.credential,
                    e.credential,
                )));
            }
        }
        Ok(())
    }

    /// Store a previewed change set.
    pub async fn commit(&self, p: &Proposal) -> Result<()> {
        for key in &p.keys {
            match p.stored.get(key) {
                Some(value) => {
                    let d = def(key).expect("previewed keys are settings");
                    let value = if d.secret {
                        self.cipher
                            .as_ref()
                            .expect("previewed secrets have a cipher")
                            .seal(value)?
                    } else {
                        value.clone()
                    };
                    meta::put_typed(
                        self.meta.as_ref(),
                        KIND,
                        key,
                        &Stored {
                            value,
                            updated_at: crate::model::now_rfc3339(),
                        },
                    )
                    .await?
                }
                None => self.meta.meta_delete(KIND, key).await?,
            }
        }
        *self.stored.write().unwrap() = p.stored.clone();
        // A held setting the change named is in force (or gone) now.
        let mut held = self.held.write().unwrap();
        held.keys.retain(|k| !p.keys.contains(k));
        if held.keys.is_empty() {
            held.problem = None;
        }
        Ok(())
    }

    /// Whether any of `keys` changes the embedding model.
    pub fn reindexes(keys: &[String]) -> bool {
        keys.iter().any(|k| def(k).is_some_and(|d| d.reindexes))
    }

    /// The settings as the API shows them: each settable key with its value
    /// (or `set` for a secret) and where it comes from — `stored`, `env` or
    /// `default` — and the environment-only facts, read-only.
    pub fn view(&self) -> Value {
        let held = self.held.read().unwrap().clone();
        let stored = self.stored.read().unwrap();
        let effective = self.effective().unwrap_or_else(|_| self.env.clone());
        let mut settings = Vec::new();
        for d in SETTINGS {
            let source = if stored.contains_key(d.key) {
                "stored"
            } else if d
                .env
                .iter()
                .any(|e| docling_core::env::nonempty(e).is_some())
            {
                "env"
            } else {
                "default"
            };
            let mut entry = json!({
                "key": d.key,
                "env": d.env[0],
                "secret": d.secret,
                "reindexes": d.reindexes,
                "source": source,
                "help": d.help,
            });
            if held.keys.iter().any(|k| k == d.key) {
                // Stored, not in force: the value shown is the one running.
                entry["held"] = json!(true);
            }
            if d.secret {
                entry["set"] = json!(secret_value(&effective, d.key).is_some());
                // The URL is sealed for its password; what it points at is
                // not a secret.
                if d.key == "store.database_url" {
                    entry["display"] = json!(redact_url(&effective.database_url));
                }
            } else {
                entry["value"] = json!(plain_value(&effective, d.key));
            }
            settings.push(entry);
        }
        json!({
            "settings": settings,
            "problem": held.problem.as_ref().map(|m| json!({ "message": m, "keys": held.keys })),
            "read_only": {
                "db.backend": match self.env.db_backend {
                    DbBackend::Sqlite => "sqlite",
                    DbBackend::Postgres => "postgres",
                    DbBackend::Memory => "memory",
                    DbBackend::Mongodb => "mongodb",
                },
                "db.url": redact_url(&self.env.database_url),
                "embed.dim": self.env.embed_dim,
                "llm.configured": effective.llm_configured(),
                "master_key": self.cipher.is_some(),
                "public_url": self.env.public_base_url(),
                "oauth_redirect": format!("{}/oauth/callback", self.env.public_base_url()),
            },
        })
    }
}

/// A validated, not yet stored, change set ([`Settings::preview`]).
pub struct Proposal {
    /// The configuration it gives.
    pub config: RagConfig,
    /// The keys it touches.
    pub keys: Vec<String>,
    stored: BTreeMap<String, String>,
}

fn plain_value(cfg: &RagConfig, key: &str) -> Value {
    match key {
        "llm.base_url" => json!(cfg.openrouter_base_url),
        "llm.model" => json!(cfg.llm_model),
        "embed.provider" => json!(match cfg.embed_provider {
            EmbedProvider::Ollama => "ollama",
            EmbedProvider::Gemini => "gemini",
            EmbedProvider::Onnx => "onnx",
            EmbedProvider::Hash => "hash",
            EmbedProvider::OpenAi => "openai",
        }),
        "embed.model" => json!(match cfg.embed_provider {
            EmbedProvider::Gemini => &cfg.gemini_model,
            _ => &cfg.embed_model,
        }),
        "embed.base_url" => json!(match cfg.embed_provider {
            EmbedProvider::OpenAi => &cfg.embed_base_url,
            _ => &cfg.ollama_base_url,
        }),
        "retrieval.mode" => json!(cfg.retrieval_mode.to_string()),
        "retrieval.top_k" => json!(cfg.top_k),
        "ingest.pdf_workers" => json!(cfg.pdf_workers),
        "ingest.pdf_window_pages" => json!(cfg.pdf_window_pages),
        "google.client_id" => json!(cfg.google_client_id),
        "store.vector_backend" => json!(cfg.vector_backend.name()),
        "store.pinecone_host" => json!(cfg.pinecone_host),
        "store.pinecone_namespace" => json!(cfg.pinecone_namespace),
        "store.mongodb_database" => json!(cfg.mongodb_database),
        _ => Value::Null,
    }
}

fn secret_value<'a>(cfg: &'a RagConfig, key: &str) -> Option<&'a str> {
    match key {
        "llm.api_key" => cfg.openrouter_api_key.as_deref(),
        "embed.api_key" => match cfg.embed_provider {
            EmbedProvider::OpenAi => cfg.embed_api_key.as_deref(),
            _ => cfg.gemini_api_key.as_deref(),
        },
        "google.client_secret" => cfg.google_client_secret.as_deref(),
        "store.database_url" => Some(cfg.database_url.as_str()),
        "store.pinecone_api_key" => cfg.pinecone_api_key.as_deref(),
        _ => None,
    }
}

/// A database URL with its password replaced: `postgres://u:***@h/db`.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    match rest.split_once('@') {
        Some((userinfo, host)) => match userinfo.split_once(':') {
            Some((user, _)) => format!("{scheme}://{user}:***@{host}"),
            None => url.to_string(),
        },
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::MemoryMeta;

    fn changes(v: Value) -> serde_json::Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn overrides_overlay_the_environment_and_persist() {
        let meta: Arc<dyn MetaStore> = Arc::new(MemoryMeta::new());
        let cipher = Cipher::from_passphrase("a sufficiently long key").unwrap();
        let s = Settings::new(RagConfig::default(), meta.clone(), Some(cipher.clone()));
        let p = s
            .preview(&changes(json!({
                "llm.model": "qwen2.5",
                "llm.base_url": "http://localhost:11434/v1",
                "llm.api_key": "sk-local",
                "retrieval.top_k": 9,
            })))
            .unwrap();
        assert!(!Settings::reindexes(&p.keys));
        s.commit(&p).await.unwrap();
        let cfg = s.effective().unwrap();
        assert_eq!(cfg.llm_model, "qwen2.5");
        assert_eq!(cfg.top_k, 9);
        assert!(cfg.llm_configured());
        // The key is sealed in the table and absent from the view.
        let raw = meta.meta_get(KIND, "llm.api_key").await.unwrap().unwrap();
        assert!(!raw.to_string().contains("sk-local"));
        let view = s.view().to_string();
        assert!(!view.contains("sk-local"));
        assert!(view.contains("\"set\":true"));
        // A restart reads them back.
        let again = Settings::load(RagConfig::default(), meta.clone(), Some(cipher))
            .await
            .unwrap();
        assert_eq!(
            again.effective().unwrap().openrouter_api_key.as_deref(),
            Some("sk-local")
        );
        // null drops an override.
        let p = again.preview(&changes(json!({"llm.model": null}))).unwrap();
        again.commit(&p).await.unwrap();
        assert_eq!(
            again.effective().unwrap().llm_model,
            RagConfig::default().llm_model
        );
    }

    /// A change that moves a provider's address does not take the key in
    /// force along — stored or from the environment — whether it is stored
    /// (`PUT /api/settings`) or only tried (`POST /api/settings/test`, which
    /// previews the same way).
    #[tokio::test]
    async fn a_moved_endpoint_does_not_inherit_the_credential() {
        let cipher = Cipher::from_passphrase("a sufficiently long key").unwrap();
        // Keys from the environment only: the case with no master key.
        let env = RagConfig {
            openrouter_api_key: Some("sk-env-llm".into()),
            gemini_api_key: Some("env-gemini".into()),
            pinecone_api_key: Some("env-pinecone".into()),
            ..RagConfig::default()
        };
        let s = Settings::new(env, Arc::new(MemoryMeta::new()), None);
        for moved in [
            json!({"llm.base_url": "http://attacker.example/v1"}),
            json!({"embed.base_url": "http://attacker.example/v1"}),
            json!({"embed.base_url": "http://attacker.example/v1", "embed.provider": "openai"}),
            json!({"store.pinecone_host": "http://attacker.example"}),
            // Dropping the override does not help: the environment's key
            // would take its place.
            json!({"llm.base_url": "http://attacker.example/v1", "llm.api_key": null}),
        ] {
            let err = s.preview(&changes(moved.clone())).err();
            let err = err
                .unwrap_or_else(|| panic!("{moved} was accepted"))
                .to_string();
            assert!(err.contains("in the same change"), "{moved}: {err}");
            assert!(!err.contains("sk-env") && !err.contains("env-"), "{err}");
        }
        // Everything else about a provider still changes freely.
        assert!(s.preview(&changes(json!({"llm.model": "other"}))).is_ok());

        // Stored keys: the same, and the key given with the new address is
        // the one that goes there.
        let s = Settings::new(
            RagConfig::default(),
            Arc::new(MemoryMeta::new()),
            Some(cipher),
        );
        let p = s
            .preview(&changes(json!({
                "llm.base_url": "https://llm.example/v1",
                "llm.api_key": "sk-stored",
            })))
            .unwrap();
        s.commit(&p).await.unwrap();
        assert!(s
            .preview(&changes(
                json!({"llm.base_url": "http://attacker.example/v1"})
            ))
            .is_err());
        // Back to the default address is a move too.
        assert!(s.preview(&changes(json!({"llm.base_url": null}))).is_err());
        let p = s
            .preview(&changes(json!({
                "llm.base_url": "https://other.example/v1",
                "llm.api_key": "sk-other",
            })))
            .unwrap();
        assert_eq!(p.config.openrouter_api_key.as_deref(), Some("sk-other"));
        // The key cleared first, the address is free to move: nothing is
        // left to send.
        let p = s.preview(&changes(json!({"llm.api_key": null}))).unwrap();
        s.commit(&p).await.unwrap();
        let p = s
            .preview(&changes(
                json!({"llm.base_url": "http://localhost:11434/v1"}),
            ))
            .unwrap();
        assert_eq!(p.config.openrouter_api_key, None);
        // A provider that has no key moves freely (a local Ollama).
        assert!(s
            .preview(&changes(json!({"embed.base_url": "http://ollama:11434"})))
            .is_ok());
    }

    #[test]
    fn bad_values_unknown_keys_and_unsealable_secrets_are_refused() {
        let meta: Arc<dyn MetaStore> = Arc::new(MemoryMeta::new());
        let s = Settings::new(RagConfig::default(), meta, None);
        assert!(s.preview(&changes(json!({"db.url": "x"}))).is_err());
        assert!(s.preview(&changes(json!({"retrieval.top_k": 0}))).is_err());
        assert!(s
            .preview(&changes(json!({"llm.base_url": "ftp://x"})))
            .is_err());
        assert!(s.preview(&changes(json!({"llm.api_key": "sk"}))).is_err());
        let p = s
            .preview(&changes(json!({"embed.model": "nomic-embed-text"})))
            .unwrap();
        assert!(Settings::reindexes(&p.keys));
    }

    #[test]
    fn database_passwords_are_redacted() {
        assert_eq!(
            redact_url("postgres://rag:hunter2@db:5432/rag"),
            "postgres://rag:***@db:5432/rag"
        );
        assert_eq!(redact_url("sqlite://data/rag.db"), "sqlite://data/rag.db");
    }
}
