//! OpenAI-compatible embeddings (#1360): `POST {base}/embeddings` with
//! `{model, input: [...]}` — OpenAI itself, Ollama's `/v1`, vLLM, Hugging
//! Face Text Embeddings Inference, LM Studio, LiteLLM, … A key is sent as
//! `Authorization: Bearer` when set; a local server needs none.
//!
//! Inputs go in requests of [`RagConfig::embed_batch`] texts, and every
//! returned vector must have the configured dimension (`RAG_EMBED_DIM`): a
//! model of another dimension fails loudly here instead of corrupting the
//! index.

use super::Embedder;
use crate::{RagConfig, RagError, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// An OpenAI-compatible embeddings endpoint.
#[derive(Debug, Clone)]
pub struct OpenAiEmbedder {
    client: reqwest::Client,
    url: String,
    api_key: Option<String>,
    model: String,
    dim: usize,
    batch: usize,
    id: String,
}

#[derive(Serialize)]
struct EmbedReq<'a> {
    model: &'a str,
    input: &'a [String],
    encoding_format: &'static str,
}

#[derive(Deserialize)]
struct EmbedResp {
    #[serde(default)]
    data: Vec<Datum>,
}

#[derive(Deserialize)]
struct Datum {
    #[serde(default)]
    index: usize,
    embedding: Vec<f32>,
}

impl OpenAiEmbedder {
    /// Build from config (`RAG_EMBED_BASE_URL`, `RAG_EMBED_API_KEY`,
    /// `RAG_EMBED_MODEL`, `RAG_EMBED_DIM`, `RAG_EMBED_BATCH`).
    pub fn from_config(cfg: &RagConfig) -> Self {
        let base = cfg.embed_base_url.trim_end_matches('/');
        let url = if base.ends_with("/embeddings") {
            base.to_string()
        } else {
            format!("{base}/embeddings")
        };
        OpenAiEmbedder {
            client: reqwest::Client::new(),
            url,
            api_key: cfg.embed_api_key.clone(),
            model: cfg.embed_model.clone(),
            dim: cfg.embed_dim,
            batch: cfg.embed_batch.max(1),
            id: format!("openai:{}@{}", cfg.embed_model, base),
        }
    }

    async fn request(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut req = self.client.post(&self.url).json(&EmbedReq {
            model: &self.model,
            input: texts,
            encoding_format: "float",
        });
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(400).collect();
            return Err(RagError::Embedding(format!(
                "{} returned {status}: {}",
                self.url,
                snippet.trim()
            )));
        }
        let mut body: EmbedResp = resp.json().await?;
        if body.data.len() != texts.len() {
            return Err(RagError::Embedding(format!(
                "{} returned {} embeddings for {} inputs",
                self.url,
                body.data.len(),
                texts.len()
            )));
        }
        // The spec orders `data` by `index`; not every server does.
        body.data.sort_by_key(|d| d.index);
        let vectors: Vec<Vec<f32>> = body.data.into_iter().map(|d| d.embedding).collect();
        if let Some(v) = vectors.iter().find(|v| v.len() != self.dim) {
            return Err(RagError::Embedding(format!(
                "model '{}' returned {}-dimensional embeddings but RAG_EMBED_DIM is {}",
                self.model,
                v.len(),
                self.dim
            )));
        }
        Ok(vectors)
    }
}

#[async_trait]
impl Embedder for OpenAiEmbedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(self.batch) {
            out.extend(self.request(batch).await?);
        }
        Ok(out)
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn id(&self) -> &str {
        &self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use axum::Json;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    /// A stand-in endpoint answering out of index order, recording requests.
    async fn mock(dim: usize) -> (String, Arc<Mutex<Vec<Value>>>) {
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let log = seen.clone();
        let app = axum::Router::new().route(
            "/v1/embeddings",
            post(
                move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                    let log = log.clone();
                    async move {
                        let mut entry = body.clone();
                        entry["auth"] =
                            json!(headers.get("authorization").and_then(|h| h.to_str().ok()));
                        log.lock().unwrap().push(entry);
                        let inputs = body["input"].as_array().unwrap().len();
                        let data: Vec<Value> = (0..inputs)
                            .rev()
                            .map(|i| json!({"index": i, "embedding": vec![i as f32; dim]}))
                            .collect();
                        Json(json!({"data": data}))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/v1"), seen)
    }

    #[tokio::test]
    async fn batches_orders_by_index_and_checks_the_dimension() {
        let (base, seen) = mock(4).await;
        let cfg = RagConfig {
            embed_base_url: base.clone(),
            embed_api_key: Some("sk-x".into()),
            embed_model: "m".into(),
            embed_dim: 4,
            embed_batch: 2,
            ..RagConfig::default()
        };
        let e = OpenAiEmbedder::from_config(&cfg);
        let texts: Vec<String> = (0..5).map(|i| format!("t{i}")).collect();
        let v = e.embed(&texts).await.unwrap();
        assert_eq!(v.len(), 5);
        // Each batch's vectors come back in input order.
        assert_eq!(v[0][0], 0.0);
        assert_eq!(v[1][0], 1.0);
        assert_eq!(v[2][0], 0.0);
        {
            let log = seen.lock().unwrap();
            assert_eq!(log.len(), 3, "5 texts in batches of 2");
            assert_eq!(log[0]["model"], "m");
            assert_eq!(log[0]["auth"], "Bearer sk-x");
        }

        let wrong = OpenAiEmbedder::from_config(&RagConfig {
            embed_base_url: base,
            embed_dim: 8,
            ..RagConfig::default()
        });
        assert!(wrong.embed(&texts).await.is_err());
    }
}
