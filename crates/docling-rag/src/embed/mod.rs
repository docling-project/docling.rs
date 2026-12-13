//! Pluggable embedding providers.
//!
//! All providers implement [`Embedder`]. The default is [`ollama`] (`bge-m3`,
//! 1024-dim); [`gemini`] and the feature-gated `onnx` provider are alternatives,
//! and [`hash`] is a deterministic offline embedder for tests and evaluation.

mod hash;

#[cfg(feature = "onnx-embed")]
mod onnx;

pub mod gemini;
pub mod ollama;
pub mod openai;

pub use hash::HashEmbedder;

use crate::config::EmbedProvider;
use crate::{RagConfig, RagError, Result};
use async_trait::async_trait;
use std::sync::Arc;

/// A source of embedding vectors. Implementations must be cheap to `clone` via
/// `Arc` and safe to share across tasks.
#[async_trait]
pub trait Embedder: Send + Sync {
    /// Embed a batch of texts, returning one vector per input in order.
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;

    /// The dimensionality of every returned vector.
    fn dim(&self) -> usize;

    /// A short identifier (`"ollama:bge-m3"`, `"hash"`, …) for logs and eval reports.
    fn id(&self) -> &str;

    /// Convenience: embed a single text.
    async fn embed_one(&self, text: &str) -> Result<Vec<f32>> {
        let mut v = self.embed(std::slice::from_ref(&text.to_string())).await?;
        v.pop()
            .ok_or_else(|| RagError::Embedding("provider returned no vector".into()))
    }

    /// Embed a search query: someone is waiting for it. A local model
    /// shared with ingestion serves it ahead of the ingest's batches
    /// ([`onnx`]); [`CachedEmbedder`] answers repeated ones from memory.
    async fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        self.embed_one(text).await
    }
}

/// Everything that decides which embedder a configuration builds: two
/// configurations with the same signature can share one (a settings change
/// elsewhere must not reload a local model).
pub fn signature(cfg: &RagConfig) -> String {
    format!(
        "{:?}|{}|{}|{}|{}|{:?}|{:?}|{}|{}|{}|{}",
        cfg.embed_provider,
        cfg.embed_model,
        cfg.embed_dim,
        cfg.ollama_base_url,
        cfg.embed_base_url,
        cfg.embed_api_key,
        cfg.gemini_api_key,
        cfg.gemini_model,
        cfg.embed_onnx_path,
        cfg.embed_tokenizer_path,
        cfg.embed_batch
    )
}

/// The queries kept by [`CachedEmbedder`].
const QUERY_CACHE: usize = 2048;

/// An embedder that remembers the vectors of the last [`QUERY_CACHE`]
/// search queries (multi-query and HyDE variants included): a repeated
/// query, the UI's re-run, a chat's follow-up with the same rewrite, cost
/// no model call. Ingestion goes straight through — chunk texts rarely
/// repeat and would only push the queries out.
pub struct CachedEmbedder {
    inner: Arc<dyn Embedder>,
    cache: std::sync::Mutex<QueryCache>,
}

#[derive(Default)]
struct QueryCache {
    map: std::collections::HashMap<String, (Arc<Vec<f32>>, u64)>,
    clock: u64,
}

impl CachedEmbedder {
    pub fn new(inner: Arc<dyn Embedder>) -> Self {
        CachedEmbedder {
            inner,
            cache: std::sync::Mutex::new(QueryCache::default()),
        }
    }

    fn cached(&self, text: &str) -> Option<Vec<f32>> {
        let mut c = self.cache.lock().unwrap();
        c.clock += 1;
        let clock = c.clock;
        let (v, stamp) = c.map.get_mut(text)?;
        *stamp = clock;
        Some(v.as_ref().clone())
    }

    fn remember(&self, text: &str, v: &[f32]) {
        let mut c = self.cache.lock().unwrap();
        c.clock += 1;
        let clock = c.clock;
        c.map
            .insert(text.to_string(), (Arc::new(v.to_vec()), clock));
        if c.map.len() > QUERY_CACHE {
            // Least recently used out (a scan: the cache is small).
            if let Some(oldest) = c
                .map
                .iter()
                .min_by_key(|(_, (_, s))| *s)
                .map(|(k, _)| k.clone())
            {
                c.map.remove(&oldest);
            }
        }
    }
}

#[async_trait]
impl Embedder for CachedEmbedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.inner.embed(texts).await
    }

    fn dim(&self) -> usize {
        self.inner.dim()
    }

    fn id(&self) -> &str {
        self.inner.id()
    }

    async fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        if let Some(v) = self.cached(text) {
            crate::timing::cached_embedding();
            return Ok(v);
        }
        let v =
            crate::timing::timed(crate::timing::Stage::Embed, self.inner.embed_query(text)).await?;
        self.remember(text, &v);
        Ok(v)
    }
}

/// Build the embedder selected by `cfg.embed_provider`.
pub fn from_config(cfg: &RagConfig) -> Result<Arc<dyn Embedder>> {
    match cfg.embed_provider {
        EmbedProvider::Ollama => Ok(Arc::new(ollama::OllamaEmbedder::from_config(cfg))),
        EmbedProvider::Gemini => Ok(Arc::new(gemini::GeminiEmbedder::from_config(cfg)?)),
        EmbedProvider::Hash => Ok(Arc::new(HashEmbedder::new(cfg.embed_dim))),
        EmbedProvider::OpenAi => Ok(Arc::new(openai::OpenAiEmbedder::from_config(cfg))),
        EmbedProvider::Onnx => {
            #[cfg(feature = "onnx-embed")]
            {
                Ok(Arc::new(onnx::OnnxEmbedder::from_config(cfg)?))
            }
            #[cfg(not(feature = "onnx-embed"))]
            {
                Err(RagError::FeatureDisabled(
                    "onnx".into(),
                    "onnx-embed".into(),
                ))
            }
        }
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Counts the texts it is asked to embed.
    struct Counting(AtomicUsize);

    #[async_trait]
    impl Embedder for Counting {
        async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            self.0.fetch_add(texts.len(), Ordering::SeqCst);
            Ok(texts.iter().map(|t| vec![t.len() as f32]).collect())
        }
        fn dim(&self) -> usize {
            1
        }
        fn id(&self) -> &str {
            "counting"
        }
    }

    #[tokio::test]
    async fn repeated_queries_cost_one_model_call_and_ingest_is_not_cached() {
        let inner = Arc::new(Counting(AtomicUsize::new(0)));
        let e = CachedEmbedder::new(inner.clone());
        let a = e.embed_query("what is DDD?").await.unwrap();
        let b = e.embed_query("what is DDD?").await.unwrap();
        assert_eq!(a, b);
        assert_eq!(
            inner.0.load(Ordering::SeqCst),
            1,
            "the second came from the cache"
        );
        e.embed(&["chunk".into(), "chunk".into()]).await.unwrap();
        e.embed(&["chunk".into()]).await.unwrap();
        assert_eq!(
            inner.0.load(Ordering::SeqCst),
            4,
            "ingestion goes straight through"
        );
        // The least recently used query leaves first.
        for i in 0..QUERY_CACHE {
            e.embed_query(&format!("q{i}")).await.unwrap();
        }
        let before = inner.0.load(Ordering::SeqCst);
        e.embed_query(&format!("q{}", QUERY_CACHE - 1))
            .await
            .unwrap();
        assert_eq!(inner.0.load(Ordering::SeqCst), before, "recent: cached");
        e.embed_query("what is DDD?").await.unwrap();
        assert_eq!(
            inner.0.load(Ordering::SeqCst),
            before + 1,
            "oldest: evicted"
        );
    }
}
