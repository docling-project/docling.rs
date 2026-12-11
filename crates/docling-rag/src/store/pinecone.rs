//! Pinecone as the vector index (feature `pinecone`, #1360), over its REST
//! data-plane API — no SDK, the `reqwest` client the crate already has.
//!
//! The index is yours to create (`dimension` = `RAG_EMBED_DIM`, metric
//! `cosine`); give its host and key: `PINECONE_INDEX_HOST` (the
//! `https://<index>-<project>.svc.<region>.pinecone.io` the console shows)
//! and `PINECONE_API_KEY`. Everything goes in one namespace
//! (`PINECONE_NAMESPACE`, default `docling-rag`), so several deployments can
//! share an index. A vector's id is `{document id}#{chunk id}`: serverless
//! indexes delete by id only, and the prefix lists a document's vectors
//! (pod indexes, which cannot list, delete by a metadata filter instead).
//! Each vector carries `doc_id` and `collection_id` metadata; collection
//! searches filter on it.

use super::{VectorHit, VectorIndex, VectorRecord};
use crate::{RagConfig, RagError, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

/// Vectors per upsert request (Pinecone's documented ceiling is 1000, and
/// 2 MB per request: 100 keeps a 3072-dimension batch under it).
const UPSERT_BATCH: usize = 100;
/// Ids per delete request (Pinecone's ceiling).
const DELETE_BATCH: usize = 1000;

/// A Pinecone index (one namespace of it).
pub struct PineconeIndex {
    client: reqwest::Client,
    host: String,
    api_key: String,
    namespace: String,
    dim: usize,
}

impl PineconeIndex {
    /// The index of `PINECONE_INDEX_HOST` / `PINECONE_API_KEY`.
    pub fn from_config(cfg: &RagConfig) -> Result<Self> {
        let host = cfg.pinecone_host.clone().ok_or_else(|| {
            RagError::config("RAG_VECTOR_BACKEND=pinecone needs PINECONE_INDEX_HOST")
        })?;
        let api_key = cfg.pinecone_api_key.clone().ok_or_else(|| {
            RagError::config("RAG_VECTOR_BACKEND=pinecone needs PINECONE_API_KEY")
        })?;
        let host = if host.starts_with("http://") || host.starts_with("https://") {
            host
        } else {
            format!("https://{host}")
        };
        Ok(PineconeIndex {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
            host: host.trim_end_matches('/').to_string(),
            api_key,
            namespace: cfg.pinecone_namespace.clone(),
            dim: cfg.embed_dim,
        })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.host))
            .header("Api-Key", &self.api_key)
            .header("X-Pinecone-API-Version", "2025-04")
    }

    async fn send(&self, req: reqwest::RequestBuilder, what: &str) -> Result<Value> {
        let resp = req.send().await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let snippet: String = body.chars().take(400).collect();
            return Err(RagError::Store(format!(
                "pinecone {what}: HTTP {status}: {}",
                snippet.trim()
            )));
        }
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_str(&body)?)
    }

    async fn post(&self, path: &str, body: Value, what: &str) -> Result<Value> {
        self.send(self.request(reqwest::Method::POST, path).json(&body), what)
            .await
    }

    /// Every vector id of a document, by its id prefix.
    async fn list_ids(&self, doc_id: &str) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut req = self.request(reqwest::Method::GET, "/vectors/list").query(&[
                ("prefix", format!("{doc_id}#")),
                ("namespace", self.namespace.clone()),
                ("limit", "100".into()),
            ]);
            if let Some(t) = &token {
                req = req.query(&[("paginationToken", t)]);
            }
            let page = self.send(req, "list").await?;
            ids.extend(
                page["vectors"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v["id"].as_str().map(str::to_string)),
            );
            token = page["pagination"]["next"].as_str().map(str::to_string);
            if token.is_none() {
                return Ok(ids);
            }
        }
    }
}

#[async_trait]
impl VectorIndex for PineconeIndex {
    async fn migrate(&self) -> Result<()> {
        let stats = self
            .post("/describe_index_stats", json!({}), "describe_index_stats")
            .await?;
        if let Some(d) = stats["dimension"].as_u64() {
            if d as usize != self.dim {
                return Err(RagError::config(format!(
                    "the Pinecone index holds {d}-dimensional vectors but RAG_EMBED_DIM is {}",
                    self.dim
                )));
            }
        }
        Ok(())
    }

    async fn upsert(&self, records: &[VectorRecord]) -> Result<()> {
        for batch in records.chunks(UPSERT_BATCH) {
            let vectors: Vec<Value> = batch
                .iter()
                .map(|r| {
                    json!({
                        "id": format!("{}#{}", r.doc_id, r.chunk_id),
                        "values": r.embedding,
                        // Metadata values cannot be null: no collection is "".
                        "metadata": {
                            "doc_id": r.doc_id,
                            "collection_id": r.collection_id.as_deref().unwrap_or(""),
                        },
                    })
                })
                .collect();
            self.post(
                "/vectors/upsert",
                json!({ "vectors": vectors, "namespace": self.namespace }),
                "upsert",
            )
            .await?;
        }
        Ok(())
    }

    async fn search(
        &self,
        query: &[f32],
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Vec<VectorHit>> {
        if k == 0 || collections.is_some_and(|c| c.is_empty()) {
            return Ok(Vec::new());
        }
        let mut body = json!({
            "vector": query,
            "topK": k,
            "namespace": self.namespace,
            "includeValues": false,
            "includeMetadata": false,
        });
        if let Some(c) = collections {
            body["filter"] = json!({ "collection_id": { "$in": c } });
        }
        let resp = self.post("/query", body, "query").await?;
        Ok(resp["matches"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let id = m["id"].as_str()?;
                Some(VectorHit {
                    chunk_id: id.split_once('#').map_or(id, |(_, c)| c).to_string(),
                    score: m["score"].as_f64()? as f32,
                })
            })
            .collect())
    }

    async fn delete_documents(&self, doc_ids: &[String]) -> Result<()> {
        for doc_id in doc_ids {
            match self.list_ids(doc_id).await {
                Ok(ids) => {
                    for batch in ids.chunks(DELETE_BATCH) {
                        self.post(
                            "/vectors/delete",
                            json!({ "ids": batch, "namespace": self.namespace }),
                            "delete",
                        )
                        .await?;
                    }
                }
                // A pod-based index cannot list ids, but deletes by filter.
                Err(_) => {
                    self.post(
                        "/vectors/delete",
                        json!({
                            "filter": { "doc_id": { "$eq": doc_id } },
                            "namespace": self.namespace,
                        }),
                        "delete",
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn count(&self) -> Result<usize> {
        let stats = self
            .post("/describe_index_stats", json!({}), "describe_index_stats")
            .await?;
        Ok(stats["namespaces"][&self.namespace]["vectorCount"]
            .as_u64()
            .unwrap_or(0) as usize)
    }

    async fn clear(&self) -> Result<()> {
        // Deleting everything from a namespace that does not exist yet is
        // a 404; nothing to clear then.
        match self
            .post(
                "/vectors/delete",
                json!({ "deleteAll": true, "namespace": self.namespace }),
                "delete",
            )
            .await
        {
            Err(RagError::Store(m)) if m.contains("404") => Ok(()),
            other => other.map(|_| ()),
        }
    }

    fn name(&self) -> &'static str {
        "pinecone"
    }
}
