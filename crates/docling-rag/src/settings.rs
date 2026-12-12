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
        "google.client_id" => cfg.google_client_id = Some(v.to_string()),
        "google.client_secret" => cfg.google_client_secret = Some(v.to_string()),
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
        for (key, v) in s.meta.meta_list(KIND).await? {
            let Some(d) = def(&key) else { continue };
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
        Self::overlay(&self.env, &self.stored.read().unwrap())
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
                }
                Value::String(_) | Value::Number(_) => {
                    let text = match value {
                        Value::String(s) => s.trim().to_string(),
                        other => other.to_string(),
                    };
                    if text.is_empty() {
                        stored.remove(key);
                    } else {
                        if d.secret && self.cipher.is_none() {
                            return Err(RagError::config(format!(
                                "{key} is a secret: storing it needs RAG_MASTER_KEY \
                                 (or set {} in the environment instead)",
                                d.env[0]
                            )));
                        }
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
        let config = Self::overlay(&self.env, &stored)?;
        Ok(Proposal {
            config,
            keys,
            stored,
        })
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
            if d.secret {
                entry["set"] = json!(secret_value(&effective, d.key).is_some());
            } else {
                entry["value"] = json!(plain_value(&effective, d.key));
            }
            settings.push(entry);
        }
        json!({
            "settings": settings,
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
        "google.client_id" => json!(cfg.google_client_id),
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
