//! Pluggable vector store.
//!
//! A store persists [`Document`]s (metadata) and their [`Chunk`]s (text +
//! embedding) in two tables, and answers dense vector search. Keyword (BM25)
//! search is layered on top in [`crate::retrieve`] using [`VectorStore::all_chunks`],
//! so it works identically across every backend.

pub mod memory;

#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "sqlite")]
pub mod sqlite;

use crate::config::DbBackend;
use crate::model::{Chunk, Document, Scored};
use crate::{RagConfig, Result};
use async_trait::async_trait;
use std::sync::Arc;

/// A document + chunk store with dense vector search.
#[async_trait]
pub trait VectorStore: Send + Sync {
    /// Create tables/indexes if they do not exist. Safe to call repeatedly.
    async fn migrate(&self) -> Result<()>;

    /// Insert or replace a document row (keyed by `id`).
    async fn upsert_document(&self, doc: &Document) -> Result<()>;

    /// Return the id of an existing document with this content hash, if any.
    /// Used to skip re-ingesting unchanged documents.
    async fn find_document_by_hash(&self, hash: &str) -> Result<Option<String>>;

    /// Bulk-insert chunks (each must carry a populated `embedding`).
    async fn insert_chunks(&self, chunks: &[Chunk]) -> Result<()>;

    /// Dense search: the `k` chunks whose embeddings are most cosine-similar to
    /// `query`. Returned chunks omit their embedding vector to keep payloads small.
    async fn vector_search(&self, query: &[f32], k: usize) -> Result<Vec<Scored>>;

    /// Every chunk (id, doc_id, ordinal, text, metadata) with `embedding == None`.
    /// Feeds the BM25 keyword index; keep it modest for large corpora.
    async fn all_chunks(&self) -> Result<Vec<Chunk>>;

    /// Total number of stored chunks.
    async fn count_chunks(&self) -> Result<usize>;

    /// Number of chunks stored for one document — cheap enough to poll (the
    /// API's ingest-progress endpoint hits it every couple of seconds).
    async fn count_chunks_for(&self, doc_id: &str) -> Result<usize>;

    /// The chunks at `ordinal - 1 ..= ordinal + 1` of one document, in
    /// ordinal order — the search API's "extend context" neighborhood.
    async fn chunk_neighborhood(&self, doc_id: &str, ordinal: i64) -> Result<Vec<Chunk>>;

    /// Total number of stored documents.
    async fn count_documents(&self) -> Result<usize>;

    /// Every stored document with its metadata (including processing metrics).
    async fn list_documents(&self) -> Result<Vec<Document>>;

    /// Delete one document and all of its chunks (used to roll back a failed
    /// streaming ingest). Deleting an unknown id is not an error.
    async fn delete_document(&self, doc_id: &str) -> Result<()>;

    /// Delete every document (and chunks) originating from `source_uri` — stale
    /// rows from interrupted runs or previous versions of a changed file.
    async fn delete_documents_by_source(&self, source_uri: &str) -> Result<()>;

    /// Remove all documents and chunks.
    async fn clear(&self) -> Result<()>;

    /// One document by id, if stored.
    async fn get_document(&self, id: &str) -> Result<Option<Document>> {
        Ok(self
            .list_documents()
            .await?
            .into_iter()
            .find(|d| d.id == id))
    }

    /// The ids of the documents indexed from any of `collections` — the
    /// search API's collection filter (#1359).
    async fn document_ids_in_collections(&self, collections: &[String]) -> Result<Vec<String>> {
        Ok(self
            .list_documents()
            .await?
            .into_iter()
            .filter(|d| {
                d.collection_id
                    .as_ref()
                    .is_some_and(|c| collections.contains(c))
            })
            .map(|d| d.id)
            .collect())
    }
}

/// The opened database: the document/vector store and the server-state table
/// ([`crate::meta::MetaStore`]), on one connection pool.
#[derive(Clone)]
pub struct Backends {
    pub vectors: Arc<dyn VectorStore>,
    pub meta: Arc<dyn crate::meta::MetaStore>,
}

/// Open the database selected by `cfg.db_backend` and migrate both the
/// document tables and the server-state table.
pub async fn open(cfg: &RagConfig) -> Result<Backends> {
    let backends = match cfg.db_backend {
        DbBackend::Memory => {
            let s = Arc::new(memory::MemoryStore::new());
            Backends {
                vectors: s.clone(),
                meta: s,
            }
        }
        DbBackend::Sqlite => {
            #[cfg(feature = "sqlite")]
            {
                let s =
                    Arc::new(sqlite::SqliteStore::connect(&cfg.database_url, cfg.embed_dim).await?);
                Backends {
                    vectors: s.clone(),
                    meta: s,
                }
            }
            #[cfg(not(feature = "sqlite"))]
            {
                return Err(crate::RagError::FeatureDisabled(
                    "sqlite".into(),
                    "sqlite".into(),
                ));
            }
        }
        DbBackend::Postgres => {
            #[cfg(feature = "postgres")]
            {
                let s = Arc::new(
                    postgres::PostgresStore::connect(&cfg.database_url, cfg.embed_dim).await?,
                );
                Backends {
                    vectors: s.clone(),
                    meta: s,
                }
            }
            #[cfg(not(feature = "postgres"))]
            {
                return Err(crate::RagError::FeatureDisabled(
                    "postgres".into(),
                    "postgres".into(),
                ));
            }
        }
    };
    backends.vectors.migrate().await?;
    backends.meta.meta_migrate().await?;
    Ok(backends)
}

/// Build and connect the store selected by `cfg.db_backend`, running migrations.
pub async fn from_config(cfg: &RagConfig) -> Result<Arc<dyn VectorStore>> {
    Ok(open(cfg).await?.vectors)
}

/// Rank `(chunk, embedding)` candidates against a query by cosine similarity and
/// keep the top `k`. Shared by the memory and SQLite brute-force backends.
pub(crate) fn top_k_by_cosine(
    query: &[f32],
    candidates: impl IntoIterator<Item = (Chunk, Vec<f32>)>,
    k: usize,
) -> Vec<Scored> {
    let mut scored: Vec<Scored> = candidates
        .into_iter()
        .map(|(chunk, emb)| Scored::new(chunk, crate::math::cosine(query, &emb)))
        .collect();
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored.truncate(k);
    scored
}
