//! Storage, split in two (#1360):
//!
//! - a **document store** ([`DocStore`]) — documents, their chunks (text and
//!   metadata), keyword search over the chunks, and the server's own table
//!   ([`crate::meta::MetaStore`]): SQLite, PostgreSQL, MongoDB or memory;
//! - a **vector index** ([`VectorIndex`]) — one embedding per chunk, with
//!   the document and collection it belongs to for filtering: sqlite-vec,
//!   pgvector, Pinecone, MongoDB Atlas Vector Search or memory.
//!
//! [`SplitStore`] puts a pair together behind [`VectorStore`], the one
//! interface the pipeline, the retriever and the API use. The pairs:
//! SQLite + sqlite-vec and Postgres + pgvector share their database (and
//! connection pool); Pinecone and Atlas Vector Search sit beside any
//! document store. A vector delete that fails leaves a tombstone that later
//! syncs retry, so a crash or an outage never leaves orphan vectors behind
//! for long.

pub mod memory;

#[cfg(feature = "mongodb")]
pub mod mongodb;
#[cfg(feature = "pinecone")]
pub mod pinecone;
#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "sqlite")]
pub mod sqlite;

use crate::config::{DbBackend, VectorBackend};
use crate::meta::MetaStore;
use crate::model::{Chunk, Document, Scored};
use crate::{RagConfig, RagError, Result};
use async_trait::async_trait;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

/// Which documents a page lists (#1362: the UI's document browser). Every
/// field narrows; none = every document.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DocFilter {
    /// Of this collection.
    #[serde(default)]
    pub collection: Option<String>,
    /// Under this folder of its collection (`metadata.path` starts with
    /// `folder/`).
    #[serde(default)]
    pub folder: Option<String>,
    /// With this file extension (`pdf`), any case.
    #[serde(default)]
    pub ext: Option<String>,
    /// Indexed at or after this RFC 3339 time or date (`2026-12-01`).
    #[serde(default)]
    pub since: Option<String>,
    /// Indexed before this RFC 3339 time or date.
    #[serde(default)]
    pub until: Option<String>,
    /// Title or path contains this, any case.
    #[serde(default)]
    pub q: Option<String>,
}

impl DocFilter {
    /// Only a collection (or nothing).
    pub fn collection(c: Option<&str>) -> Self {
        DocFilter {
            collection: c.map(str::to_string),
            ..Default::default()
        }
    }

    fn clean(v: &Option<String>) -> Option<String> {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// The collection, when one is asked for.
    pub fn collection_id(&self) -> Option<String> {
        Self::clean(&self.collection)
    }

    /// The folder as a path prefix: `a/b/`.
    pub fn folder_prefix(&self) -> Option<String> {
        Self::clean(&self.folder).map(|f| format!("{}/", f.trim_matches('/')))
    }

    /// The extension as a lower-case suffix: `.pdf`.
    pub fn ext_suffix(&self) -> Option<String> {
        Self::clean(&self.ext).map(|e| format!(".{}", e.trim_start_matches('.').to_lowercase()))
    }

    pub fn since(&self) -> Option<String> {
        Self::clean(&self.since)
    }

    pub fn until(&self) -> Option<String> {
        Self::clean(&self.until)
    }

    /// The text search, lower-cased.
    pub fn text(&self) -> Option<String> {
        Self::clean(&self.q).map(|q| q.to_lowercase())
    }

    /// Whether a document passes (the in-memory store's filter, and the
    /// reference the database ones follow).
    pub fn matches(&self, d: &Document) -> bool {
        let path = d.metadata["path"].as_str().unwrap_or_default();
        self.collection_id()
            .is_none_or(|c| d.collection_id.as_deref() == Some(c.as_str()))
            && self.folder_prefix().is_none_or(|f| path.starts_with(&f))
            && self
                .ext_suffix()
                .is_none_or(|e| path.to_lowercase().ends_with(&e))
            && self
                .since()
                .is_none_or(|s| d.created_at.as_str() >= s.as_str())
            && self
                .until()
                .is_none_or(|u| d.created_at.as_str() < u.as_str())
            && self.text().is_none_or(|q| {
                d.title.to_lowercase().contains(&q) || path.to_lowercase().contains(&q)
            })
    }
}

/// `s` as a LIKE pattern literal (`\` escapes `%`, `_` and itself).
pub(crate) fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// One embedding as a [`VectorIndex`] stores it.
#[derive(Debug, Clone)]
pub struct VectorRecord {
    pub chunk_id: String,
    pub doc_id: String,
    /// The collection of the chunk's document, for filtered search.
    pub collection_id: Option<String>,
    pub embedding: Vec<f32>,
}

/// A [`VectorIndex`] hit: the chunk and its cosine similarity.
#[derive(Debug, Clone)]
pub struct VectorHit {
    pub chunk_id: String,
    pub score: f32,
}

/// Where embeddings live.
#[async_trait]
pub trait VectorIndex: Send + Sync {
    /// Create the index if it does not exist; check its dimension if it
    /// does. Safe to call repeatedly.
    async fn migrate(&self) -> Result<()>;

    /// Insert or replace embeddings (keyed by chunk id).
    async fn upsert(&self, records: &[VectorRecord]) -> Result<()>;

    /// The `k` chunks most cosine-similar to `query`, best first — among the
    /// chunks of `collections` when given.
    async fn search(
        &self,
        query: &[f32],
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Vec<VectorHit>>;

    /// Remove every embedding of these documents.
    async fn delete_documents(&self, doc_ids: &[String]) -> Result<()>;

    /// Number of stored embeddings.
    async fn count(&self) -> Result<usize>;

    /// Remove every embedding.
    async fn clear(&self) -> Result<()>;

    /// The backend's name, for the settings view.
    fn name(&self) -> &'static str;
}

/// Where documents and chunk texts live.
#[async_trait]
pub trait DocStore: Send + Sync {
    /// Create tables / collections / indexes. Safe to call repeatedly.
    async fn migrate(&self) -> Result<()>;

    /// Insert or replace a document (keyed by id).
    async fn upsert_document(&self, doc: &Document) -> Result<()>;

    /// The id of a document with this content hash, if any.
    async fn find_document_by_hash(&self, hash: &str) -> Result<Option<String>>;

    /// One document, with its full metadata.
    async fn get_document(&self, id: &str) -> Result<Option<Document>>;

    /// Every document with its full metadata (parsed Markdown included).
    async fn list_documents(&self) -> Result<Vec<Document>>;

    /// A page of the documents `filter` matches, newest first, without
    /// their parsed Markdown (`metadata.markdown`); and their total.
    async fn list_documents_page(
        &self,
        offset: usize,
        limit: usize,
        filter: &DocFilter,
    ) -> Result<(Vec<Document>, usize)>;

    /// Number of documents.
    async fn count_documents(&self) -> Result<usize>;

    /// The ids of the documents of any of `collections`.
    async fn document_ids_in_collections(&self, collections: &[String]) -> Result<Vec<String>>;

    /// The ids of the documents read from `source_uri`.
    async fn document_ids_by_source(&self, source_uri: &str) -> Result<Vec<String>>;

    /// Delete documents and their chunks (not their vectors: see
    /// [`SplitStore`]).
    async fn delete_documents(&self, ids: &[String]) -> Result<()>;

    /// Remove every document and chunk.
    async fn clear(&self) -> Result<()>;

    /// Insert chunks (text and metadata; embeddings are ignored here).
    async fn insert_chunks(&self, chunks: &[Chunk]) -> Result<()>;

    /// Chunks by id, in any order; unknown ids are skipped.
    async fn get_chunks(&self, ids: &[String]) -> Result<Vec<Chunk>>;

    /// Every chunk — for the in-memory keyword index of small corpora.
    async fn all_chunks(&self) -> Result<Vec<Chunk>>;

    /// Number of chunks.
    async fn count_chunks(&self) -> Result<usize>;

    /// Number of chunks of one document.
    async fn count_chunks_for(&self, doc_id: &str) -> Result<usize>;

    /// The chunks at `ordinal - 1 ..= ordinal + 1` of one document.
    async fn chunk_neighborhood(&self, doc_id: &str, ordinal: i64) -> Result<Vec<Chunk>>;

    /// Keyword search in the database (FTS5, `tsvector`, a text index),
    /// best first, optionally within `collections`; `None` when this store
    /// has none (the retriever then keeps an in-memory BM25 index).
    async fn keyword_search(
        &self,
        query: &str,
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Option<Vec<Scored>>>;

    /// The backend's name, for the settings view.
    fn name(&self) -> &'static str;
}

/// The store the pipeline, retriever and API use.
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
    async fn vector_search(&self, query: &[f32], k: usize) -> Result<Vec<Scored>> {
        self.vector_search_in(query, k, None).await
    }

    /// [`Self::vector_search`] within some collections.
    async fn vector_search_in(
        &self,
        query: &[f32],
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Vec<Scored>>;

    /// Keyword search in the database, or `None` when it has none.
    async fn keyword_search(
        &self,
        query: &str,
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Option<Vec<Scored>>>;

    /// Every chunk (id, doc_id, ordinal, text, metadata) with `embedding == None`.
    /// Feeds the in-memory BM25 index; keep it for modest corpora.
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

    /// A page of documents without their parsed Markdown, and the total.
    async fn list_documents_page(
        &self,
        offset: usize,
        limit: usize,
        filter: &DocFilter,
    ) -> Result<(Vec<Document>, usize)>;

    /// Delete one document and all of its chunks and vectors. Deleting an
    /// unknown id is not an error.
    async fn delete_document(&self, doc_id: &str) -> Result<()>;

    /// Delete every document (and chunks) originating from `source_uri` — stale
    /// rows from interrupted runs or previous versions of a changed file.
    async fn delete_documents_by_source(&self, source_uri: &str) -> Result<()>;

    /// Remove all documents, chunks and vectors.
    async fn clear(&self) -> Result<()>;

    /// One document by id, if stored.
    async fn get_document(&self, id: &str) -> Result<Option<Document>>;

    /// The ids of the documents indexed from any of `collections`.
    async fn document_ids_in_collections(&self, collections: &[String]) -> Result<Vec<String>>;

    /// Whether keyword search runs in the database ([`DocStore::keyword_search`]).
    fn has_db_keyword_search(&self) -> bool;

    /// `(document store, vector index)` backend names.
    fn backends(&self) -> (&'static str, &'static str);

    /// Retry the vector deletes that failed (tombstones); the number done.
    async fn retry_tombstones(&self) -> Result<usize>;
}

/// Meta kind of the vector deletes still to do.
const TOMBSTONES: &str = "vector_tombstone";

/// A document store and a vector index behind [`VectorStore`].
pub struct SplitStore {
    pub docs: Arc<dyn DocStore>,
    pub vectors: Arc<dyn VectorIndex>,
    meta: Arc<dyn MetaStore>,
    db_keyword: bool,
}

impl SplitStore {
    /// Pair a document store and a vector index; `meta` keeps tombstones.
    /// `db_keyword` turns database keyword search on when the store has it.
    pub fn new(
        docs: Arc<dyn DocStore>,
        vectors: Arc<dyn VectorIndex>,
        meta: Arc<dyn MetaStore>,
        db_keyword: bool,
    ) -> Self {
        SplitStore {
            docs,
            vectors,
            meta,
            db_keyword,
        }
    }

    /// Delete the vectors of `ids`; a failure is recorded to retry later
    /// rather than failing the delete (the documents still go: a vector
    /// without its chunk is never returned by a search, see
    /// [`VectorStore::vector_search_in`]).
    async fn delete_vectors(&self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        if let Err(e) = self.vectors.delete_documents(ids).await {
            tracing::warn!(error = %e, documents = ids.len(), "vector delete failed; will retry");
            for id in ids {
                self.meta
                    .meta_put(
                        TOMBSTONES,
                        id,
                        &serde_json::json!({ "at": crate::model::now_rfc3339() }),
                    )
                    .await?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl VectorStore for SplitStore {
    async fn migrate(&self) -> Result<()> {
        self.docs.migrate().await?;
        self.vectors.migrate().await
    }

    async fn upsert_document(&self, doc: &Document) -> Result<()> {
        self.docs.upsert_document(doc).await
    }

    async fn find_document_by_hash(&self, hash: &str) -> Result<Option<String>> {
        self.docs.find_document_by_hash(hash).await
    }

    async fn insert_chunks(&self, chunks: &[Chunk]) -> Result<()> {
        if chunks.is_empty() {
            return Ok(());
        }
        // The collection of each document, for the index's filter.
        let mut collections: HashMap<&str, Option<String>> = HashMap::new();
        for c in chunks {
            if !collections.contains_key(c.doc_id.as_str()) {
                let cid = self
                    .docs
                    .get_document(&c.doc_id)
                    .await?
                    .and_then(|d| d.collection_id);
                collections.insert(&c.doc_id, cid);
            }
        }
        let mut records = Vec::with_capacity(chunks.len());
        for c in chunks {
            let embedding = c
                .embedding
                .clone()
                .ok_or_else(|| RagError::Store(format!("chunk {} has no embedding", c.id)))?;
            records.push(VectorRecord {
                chunk_id: c.id.clone(),
                doc_id: c.doc_id.clone(),
                collection_id: collections.get(c.doc_id.as_str()).cloned().flatten(),
                embedding,
            });
        }
        // Text first: a vector is only ever looked up through its chunk.
        self.docs.insert_chunks(chunks).await?;
        self.vectors.upsert(&records).await
    }

    async fn vector_search_in(
        &self,
        query: &[f32],
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Vec<Scored>> {
        if collections.is_some_and(|c| c.is_empty()) {
            return Ok(Vec::new());
        }
        let hits = self.vectors.search(query, k, collections).await?;
        let ids: Vec<String> = hits.iter().map(|h| h.chunk_id.clone()).collect();
        let mut by_id: HashMap<String, Chunk> = self
            .docs
            .get_chunks(&ids)
            .await?
            .into_iter()
            .map(|c| (c.id.clone(), c))
            .collect();
        // A vector whose chunk is gone (a tombstone not yet swept) is skipped.
        Ok(hits
            .into_iter()
            .filter_map(|h| by_id.remove(&h.chunk_id).map(|c| Scored::new(c, h.score)))
            .collect())
    }

    async fn keyword_search(
        &self,
        query: &str,
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Option<Vec<Scored>>> {
        if !self.db_keyword {
            return Ok(None);
        }
        self.docs.keyword_search(query, k, collections).await
    }

    async fn all_chunks(&self) -> Result<Vec<Chunk>> {
        self.docs.all_chunks().await
    }

    async fn count_chunks(&self) -> Result<usize> {
        self.docs.count_chunks().await
    }

    async fn count_chunks_for(&self, doc_id: &str) -> Result<usize> {
        self.docs.count_chunks_for(doc_id).await
    }

    async fn chunk_neighborhood(&self, doc_id: &str, ordinal: i64) -> Result<Vec<Chunk>> {
        self.docs.chunk_neighborhood(doc_id, ordinal).await
    }

    async fn count_documents(&self) -> Result<usize> {
        self.docs.count_documents().await
    }

    async fn list_documents(&self) -> Result<Vec<Document>> {
        self.docs.list_documents().await
    }

    async fn list_documents_page(
        &self,
        offset: usize,
        limit: usize,
        filter: &DocFilter,
    ) -> Result<(Vec<Document>, usize)> {
        self.docs.list_documents_page(offset, limit, filter).await
    }

    async fn delete_document(&self, doc_id: &str) -> Result<()> {
        let ids = [doc_id.to_string()];
        self.delete_vectors(&ids).await?;
        self.docs.delete_documents(&ids).await
    }

    async fn delete_documents_by_source(&self, source_uri: &str) -> Result<()> {
        let ids = self.docs.document_ids_by_source(source_uri).await?;
        self.delete_vectors(&ids).await?;
        self.docs.delete_documents(&ids).await
    }

    async fn clear(&self) -> Result<()> {
        self.vectors.clear().await?;
        self.docs.clear().await?;
        self.meta.meta_delete_kind(TOMBSTONES).await
    }

    async fn get_document(&self, id: &str) -> Result<Option<Document>> {
        self.docs.get_document(id).await
    }

    async fn document_ids_in_collections(&self, collections: &[String]) -> Result<Vec<String>> {
        self.docs.document_ids_in_collections(collections).await
    }

    fn has_db_keyword_search(&self) -> bool {
        self.db_keyword
    }

    fn backends(&self) -> (&'static str, &'static str) {
        (self.docs.name(), self.vectors.name())
    }

    async fn retry_tombstones(&self) -> Result<usize> {
        let pending = self.meta.meta_list(TOMBSTONES).await?;
        if pending.is_empty() {
            return Ok(0);
        }
        let ids: Vec<String> = pending.into_iter().map(|(id, _)| id).collect();
        self.vectors.delete_documents(&ids).await?;
        for id in &ids {
            self.meta.meta_delete(TOMBSTONES, id).await?;
        }
        Ok(ids.len())
    }
}

/// The opened storage: the store the pipeline uses and the server-state table.
#[derive(Clone)]
pub struct Backends {
    pub vectors: Arc<dyn VectorStore>,
    pub meta: Arc<dyn MetaStore>,
}

/// Open the configured document store and vector index, migrate both, and
/// pair them.
pub async fn open(cfg: &RagConfig) -> Result<Backends> {
    let vector_backend = cfg.vector_backend.resolve(cfg.db_backend)?;
    // The document store, and the server-state table it carries.
    let (docs, meta, shared): (Arc<dyn DocStore>, Arc<dyn MetaStore>, Shared) = match cfg.db_backend
    {
        DbBackend::Memory => {
            let s = Arc::new(memory::MemoryDocs::new());
            (s.clone(), s, Shared::None)
        }
        DbBackend::Sqlite => {
            #[cfg(feature = "sqlite")]
            {
                let s = Arc::new(sqlite::SqliteDocs::connect(&cfg.database_url).await?);
                let pool = s.pool().clone();
                (s.clone(), s, Shared::Sqlite(pool))
            }
            #[cfg(not(feature = "sqlite"))]
            return Err(RagError::FeatureDisabled("sqlite".into(), "sqlite".into()));
        }
        DbBackend::Postgres => {
            #[cfg(feature = "postgres")]
            {
                let s =
                    Arc::new(postgres::PgDocs::connect(&cfg.database_url, cfg.embed_dim).await?);
                let pool = s.pool().clone();
                (s.clone(), s, Shared::Postgres(pool))
            }
            #[cfg(not(feature = "postgres"))]
            return Err(RagError::FeatureDisabled(
                "postgres".into(),
                "postgres".into(),
            ));
        }
        DbBackend::Mongodb => {
            #[cfg(feature = "mongodb")]
            {
                let s = Arc::new(mongodb::MongoDocs::connect(cfg).await?);
                let db = s.database().clone();
                (s.clone(), s, Shared::Mongo(db))
            }
            #[cfg(not(feature = "mongodb"))]
            return Err(RagError::FeatureDisabled(
                "mongodb".into(),
                "mongodb".into(),
            ));
        }
    };
    docs.migrate().await?;
    meta.meta_migrate().await?;

    let vectors: Arc<dyn VectorIndex> = match (vector_backend, &shared) {
        (VectorBackend::Memory, _) => Arc::new(memory::MemoryVectors::new(cfg.embed_dim)),
        #[cfg(feature = "sqlite")]
        (VectorBackend::SqliteVec, Shared::Sqlite(pool)) => {
            Arc::new(sqlite::SqliteVec::new(pool.clone(), cfg.embed_dim))
        }
        #[cfg(feature = "postgres")]
        (VectorBackend::PgVector, Shared::Postgres(pool)) => {
            Arc::new(postgres::PgVector::new(pool.clone(), cfg.embed_dim))
        }
        #[cfg(feature = "mongodb")]
        (VectorBackend::MongoAtlas, Shared::Mongo(db)) => {
            Arc::new(mongodb::AtlasVectors::new(db.clone(), cfg))
        }
        #[cfg(feature = "pinecone")]
        (VectorBackend::Pinecone, _) => Arc::new(pinecone::PineconeIndex::from_config(cfg)?),
        #[cfg(not(feature = "pinecone"))]
        (VectorBackend::Pinecone, _) => {
            return Err(RagError::FeatureDisabled(
                "pinecone".into(),
                "pinecone".into(),
            ))
        }
        (other, _) => {
            return Err(RagError::config(format!(
                "RAG_VECTOR_BACKEND={} needs its own database as the document store \
                 (sqlite-vec: sqlite, pgvector: postgres, atlas: mongodb) or that \
                 cargo feature",
                other.name()
            )))
        }
    };
    vectors.migrate().await?;
    let db_keyword = match cfg.keyword_search {
        crate::config::KeywordSearch::Database => true,
        crate::config::KeywordSearch::Memory => false,
    };
    Ok(Backends {
        vectors: Arc::new(SplitStore::new(docs, vectors, meta.clone(), db_keyword)),
        meta,
    })
}

/// The connection a document store shares with a vector index of the same
/// database.
#[allow(dead_code)] // which variants are built depends on the features
enum Shared {
    None,
    #[cfg(feature = "sqlite")]
    Sqlite(sqlx::SqlitePool),
    #[cfg(feature = "postgres")]
    Postgres(sqlx::PgPool),
    #[cfg(feature = "mongodb")]
    Mongo(::mongodb::Database),
}

/// Build and connect the store selected by the configuration, running migrations.
pub async fn from_config(cfg: &RagConfig) -> Result<Arc<dyn VectorStore>> {
    Ok(open(cfg).await?.vectors)
}

/// Rank `(chunk id, embedding)` candidates against a query by cosine
/// similarity and keep the top `k`. Shared by the brute-force backends.
pub(crate) fn top_k_by_cosine<'a>(
    query: &[f32],
    candidates: impl IntoIterator<Item = (&'a str, &'a [f32])>,
    k: usize,
) -> Vec<VectorHit> {
    let mut scored: Vec<VectorHit> = candidates
        .into_iter()
        .map(|(id, emb)| VectorHit {
            chunk_id: id.to_string(),
            score: crate::math::cosine(query, emb),
        })
        .collect();
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored.truncate(k);
    scored
}

/// The terms of a keyword query, lowercase and unique, in order — what the
/// database full-text searches match (the same tokenizer as the in-memory
/// BM25 index).
pub(crate) fn query_terms(query: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    crate::retrieve::bm25::tokenize(query)
        .into_iter()
        .filter(|t| seen.insert(t.clone()))
        .take(64)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::{Embedder, HashEmbedder};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A vector index whose deletes fail while `down` is set.
    struct Flaky {
        inner: memory::MemoryVectors,
        down: AtomicBool,
    }

    #[async_trait]
    impl VectorIndex for Flaky {
        async fn migrate(&self) -> Result<()> {
            Ok(())
        }
        async fn upsert(&self, r: &[VectorRecord]) -> Result<()> {
            self.inner.upsert(r).await
        }
        async fn search(
            &self,
            q: &[f32],
            k: usize,
            c: Option<&[String]>,
        ) -> Result<Vec<VectorHit>> {
            self.inner.search(q, k, c).await
        }
        async fn delete_documents(&self, ids: &[String]) -> Result<()> {
            if self.down.load(Ordering::SeqCst) {
                return Err(RagError::Store("index unreachable".into()));
            }
            self.inner.delete_documents(ids).await
        }
        async fn count(&self) -> Result<usize> {
            self.inner.count().await
        }
        async fn clear(&self) -> Result<()> {
            self.inner.clear().await
        }
        fn name(&self) -> &'static str {
            "flaky"
        }
    }

    #[tokio::test]
    async fn a_failed_vector_delete_is_retried_from_its_tombstone() {
        let docs = Arc::new(memory::MemoryDocs::new());
        let index = Arc::new(Flaky {
            inner: memory::MemoryVectors::new(16),
            down: AtomicBool::new(true),
        });
        let store = SplitStore::new(docs.clone(), index.clone(), docs.clone(), false);
        let doc = Document::new("mem://x", "X", "h");
        store.upsert_document(&doc).await.unwrap();
        let mut c = Chunk::new(&doc.id, 0, "orphan candidate", 0);
        c.embedding = Some(
            HashEmbedder::new(16)
                .embed_one("orphan candidate")
                .await
                .unwrap(),
        );
        store.insert_chunks(&[c]).await.unwrap();

        // The index is down: the document goes, its vector stays behind a
        // tombstone and is never returned without its chunk.
        store.delete_document(&doc.id).await.unwrap();
        assert_eq!(store.count_documents().await.unwrap(), 0);
        assert_eq!(index.count().await.unwrap(), 1);
        let q = HashEmbedder::new(16)
            .embed_one("orphan candidate")
            .await
            .unwrap();
        assert!(store.vector_search(&q, 3).await.unwrap().is_empty());
        assert!(store.retry_tombstones().await.is_err());

        // Back up: the retry clears it.
        index.down.store(false, Ordering::SeqCst);
        assert_eq!(store.retry_tombstones().await.unwrap(), 1);
        assert_eq!(index.count().await.unwrap(), 0);
        assert_eq!(store.retry_tombstones().await.unwrap(), 0);
    }
}
