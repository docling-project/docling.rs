//! MongoDB storage (feature `mongodb`, #1360):
//!
//! - [`MongoDocs`]: documents, chunks and the server-state table as
//!   collections of the database `RAG_MONGODB_DATABASE` (default
//!   `docling_rag`), keyword search through a text index (`$text`, ranked by
//!   `textScore`) — plain MongoDB, no Atlas needed;
//! - [`AtlasVectors`]: embeddings in a `chunk_vectors` collection searched
//!   with `$vectorSearch` — MongoDB Atlas, or a deployment with the search
//!   process (`mongot`). The vector search index (`RAG_ATLAS_INDEX`, default
//!   `chunk_vectors`) is created on open: cosine similarity, filters on
//!   `collection_id` and `doc_id`. Plain MongoDB has no vector search; pair
//!   it with Pinecone (`RAG_VECTOR_BACKEND=pinecone`) or the memory index.
//!
//! `RAG_DATABASE_URL` is the connection string (`mongodb://…`,
//! `mongodb+srv://…`). A document with its parsed Markdown is one BSON
//! document, so MongoDB's 16 MB document limit bounds a single document's
//! Markdown.

use super::{DocFilter, DocStore, VectorHit, VectorIndex, VectorRecord};
use crate::meta::MetaStore;
use crate::model::{Chunk, Document, Scored};
use crate::{RagConfig, RagError, Result};
use async_trait::async_trait;
use futures_util::TryStreamExt;
use mongodb::bson::{doc, Bson, Document as BsonDoc};
use mongodb::options::IndexOptions;
use mongodb::{Collection, Database, IndexModel, SearchIndexModel, SearchIndexType};
use std::collections::HashMap;

fn store_err(e: mongodb::error::Error) -> RagError {
    RagError::Store(format!("mongodb: {e}"))
}

fn to_bson(v: &serde_json::Value) -> Result<Bson> {
    mongodb::bson::to_bson(v).map_err(|e| RagError::Store(format!("bson: {e}")))
}

fn from_bson(b: Option<&Bson>) -> serde_json::Value {
    b.cloned()
        .and_then(|b| mongodb::bson::from_bson(b).ok())
        .unwrap_or(serde_json::Value::Null)
}

fn get_str(d: &BsonDoc, key: &str) -> String {
    d.get_str(key).unwrap_or_default().to_string()
}

fn get_int(d: &BsonDoc, key: &str) -> i64 {
    match d.get(key) {
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Int32(n)) => *n as i64,
        Some(Bson::Double(n)) => *n as i64,
        _ => 0,
    }
}

/// Documents, chunks, keyword search and the server-state table.
pub struct MongoDocs {
    db: Database,
}

impl MongoDocs {
    /// Connect with `RAG_DATABASE_URL` to `RAG_MONGODB_DATABASE`.
    pub async fn connect(cfg: &RagConfig) -> Result<Self> {
        let client = mongodb::Client::with_uri_str(&cfg.database_url)
            .await
            .map_err(|e| RagError::config(format!("invalid MongoDB RAG_DATABASE_URL: {e}")))?;
        Ok(MongoDocs {
            db: client.database(&cfg.mongodb_database),
        })
    }

    /// The database, shared with [`AtlasVectors`].
    pub fn database(&self) -> &Database {
        &self.db
    }

    fn documents(&self) -> Collection<BsonDoc> {
        self.db.collection("documents")
    }

    fn chunks(&self) -> Collection<BsonDoc> {
        self.db.collection("chunks")
    }

    fn meta(&self) -> Collection<BsonDoc> {
        self.db.collection("rag_meta")
    }
}

fn doc_to_bson(d: &Document) -> Result<BsonDoc> {
    Ok(doc! {
        "_id": &d.id,
        "source_uri": &d.source_uri,
        "title": &d.title,
        "hash": &d.hash,
        "metadata": to_bson(&d.metadata)?,
        "created_at": &d.created_at,
        "collection_id": d.collection_id.clone().map(Bson::String).unwrap_or(Bson::Null),
    })
}

fn bson_to_doc(b: &BsonDoc) -> Document {
    Document {
        id: get_str(b, "_id"),
        source_uri: get_str(b, "source_uri"),
        title: get_str(b, "title"),
        hash: get_str(b, "hash"),
        metadata: from_bson(b.get("metadata")),
        created_at: get_str(b, "created_at"),
        collection_id: b.get_str("collection_id").ok().map(str::to_string),
    }
}

fn bson_to_chunk(b: &BsonDoc) -> Chunk {
    Chunk {
        id: get_str(b, "_id"),
        doc_id: get_str(b, "doc_id"),
        ordinal: get_int(b, "ordinal"),
        text: get_str(b, "text"),
        token_count: get_int(b, "token_count"),
        metadata: from_bson(b.get("metadata")),
        embedding: None,
    }
}

async fn collect(cursor: mongodb::Cursor<BsonDoc>) -> Result<Vec<BsonDoc>> {
    cursor.try_collect().await.map_err(store_err)
}

#[async_trait]
impl DocStore for MongoDocs {
    async fn migrate(&self) -> Result<()> {
        let idx = |keys: BsonDoc| IndexModel::builder().keys(keys).build();
        self.documents()
            .create_indexes([
                idx(doc! {"hash": 1}),
                idx(doc! {"collection_id": 1}),
                idx(doc! {"source_uri": 1}),
                idx(doc! {"created_at": -1}),
            ])
            .await
            .map_err(store_err)?;
        self.chunks()
            .create_indexes([
                idx(doc! {"doc_id": 1, "ordinal": 1}),
                idx(doc! {"collection_id": 1}),
                // Keyword search. No language: no stemming or stop words, so
                // any corpus is searchable (MongoDB's "none").
                IndexModel::builder()
                    .keys(doc! {"text": "text"})
                    .options(
                        IndexOptions::builder()
                            .default_language("none".to_string())
                            .build(),
                    )
                    .build(),
            ])
            .await
            .map_err(store_err)?;
        self.meta()
            .create_index(idx(doc! {"kind": 1, "id": 1}))
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn upsert_document(&self, doc: &Document) -> Result<()> {
        self.documents()
            .replace_one(doc! {"_id": &doc.id}, doc_to_bson(doc)?)
            .upsert(true)
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn find_document_by_hash(&self, hash: &str) -> Result<Option<String>> {
        Ok(self
            .documents()
            .find_one(doc! {"hash": hash})
            .projection(doc! {"_id": 1})
            .await
            .map_err(store_err)?
            .map(|d| get_str(&d, "_id")))
    }

    async fn get_document(&self, id: &str) -> Result<Option<Document>> {
        Ok(self
            .documents()
            .find_one(doc! {"_id": id})
            .await
            .map_err(store_err)?
            .as_ref()
            .map(bson_to_doc))
    }

    async fn list_documents(&self) -> Result<Vec<Document>> {
        let docs = collect(self.documents().find(doc! {}).await.map_err(store_err)?).await?;
        Ok(docs.iter().map(bson_to_doc).collect())
    }

    async fn list_documents_page(
        &self,
        offset: usize,
        limit: usize,
        f: &DocFilter,
    ) -> Result<(Vec<Document>, usize)> {
        let re = |s: &str| regex_escape(s);
        let mut filter = doc! {};
        if let Some(c) = f.collection_id() {
            filter.insert("collection_id", c);
        }
        let mut path = Vec::new();
        if let Some(p) = f.folder_prefix() {
            path.push(doc! {"metadata.path": {"$regex": format!("^{}", re(&p))}});
        }
        if let Some(e) = f.ext_suffix() {
            path.push(doc! {"metadata.path": {"$regex": format!("{}$", re(&e)), "$options": "i"}});
        }
        if let Some(q) = f.text() {
            let q = re(&q);
            path.push(doc! {"$or": [
                {"title": {"$regex": &q, "$options": "i"}},
                {"metadata.path": {"$regex": &q, "$options": "i"}},
            ]});
        }
        let mut created = doc! {};
        if let Some(s) = f.since() {
            created.insert("$gte", s);
        }
        if let Some(u) = f.until() {
            created.insert("$lt", u);
        }
        if !created.is_empty() {
            filter.insert("created_at", created);
        }
        if !path.is_empty() {
            filter.insert("$and", path);
        }
        let total = self
            .documents()
            .count_documents(filter.clone())
            .await
            .map_err(store_err)?;
        let cursor = self
            .documents()
            .find(filter)
            .projection(doc! {"metadata.markdown": 0})
            .sort(doc! {"created_at": -1, "_id": -1})
            .skip(offset as u64)
            .limit(limit as i64)
            .await
            .map_err(store_err)?;
        let docs = collect(cursor).await?;
        Ok((docs.iter().map(bson_to_doc).collect(), total as usize))
    }

    async fn count_documents(&self) -> Result<usize> {
        Ok(self
            .documents()
            .count_documents(doc! {})
            .await
            .map_err(store_err)? as usize)
    }

    async fn document_ids_in_collections(&self, collections: &[String]) -> Result<Vec<String>> {
        let cursor = self
            .documents()
            .find(doc! {"collection_id": {"$in": collections}})
            .projection(doc! {"_id": 1})
            .await
            .map_err(store_err)?;
        Ok(collect(cursor)
            .await?
            .iter()
            .map(|d| get_str(d, "_id"))
            .collect())
    }

    async fn document_ids_by_source(&self, source_uri: &str) -> Result<Vec<String>> {
        let cursor = self
            .documents()
            .find(doc! {"source_uri": source_uri})
            .projection(doc! {"_id": 1})
            .await
            .map_err(store_err)?;
        Ok(collect(cursor)
            .await?
            .iter()
            .map(|d| get_str(d, "_id"))
            .collect())
    }

    async fn delete_documents(&self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.chunks()
            .delete_many(doc! {"doc_id": {"$in": ids}})
            .await
            .map_err(store_err)?;
        self.documents()
            .delete_many(doc! {"_id": {"$in": ids}})
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn clear(&self) -> Result<()> {
        self.chunks()
            .delete_many(doc! {})
            .await
            .map_err(store_err)?;
        self.documents()
            .delete_many(doc! {})
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn insert_chunks(&self, chunks: &[Chunk]) -> Result<()> {
        if chunks.is_empty() {
            return Ok(());
        }
        // The collection rides on each chunk: a text search cannot join.
        let mut collections: HashMap<&str, Bson> = HashMap::new();
        for c in chunks {
            if !collections.contains_key(c.doc_id.as_str()) {
                let cid = self
                    .get_document(&c.doc_id)
                    .await?
                    .and_then(|d| d.collection_id)
                    .map(Bson::String)
                    .unwrap_or(Bson::Null);
                collections.insert(&c.doc_id, cid);
            }
        }
        let docs: Vec<BsonDoc> = chunks
            .iter()
            .map(|c| {
                Ok(doc! {
                    "_id": &c.id,
                    "doc_id": &c.doc_id,
                    "collection_id": collections[c.doc_id.as_str()].clone(),
                    "ordinal": c.ordinal,
                    "text": &c.text,
                    "token_count": c.token_count,
                    "metadata": to_bson(&c.metadata)?,
                })
            })
            .collect::<Result<_>>()?;
        self.chunks().insert_many(docs).await.map_err(store_err)?;
        Ok(())
    }

    async fn get_chunks(&self, ids: &[String]) -> Result<Vec<Chunk>> {
        let cursor = self
            .chunks()
            .find(doc! {"_id": {"$in": ids}})
            .await
            .map_err(store_err)?;
        Ok(collect(cursor).await?.iter().map(bson_to_chunk).collect())
    }

    async fn all_chunks(&self) -> Result<Vec<Chunk>> {
        let cursor = self.chunks().find(doc! {}).await.map_err(store_err)?;
        Ok(collect(cursor).await?.iter().map(bson_to_chunk).collect())
    }

    async fn count_chunks(&self) -> Result<usize> {
        Ok(self
            .chunks()
            .count_documents(doc! {})
            .await
            .map_err(store_err)? as usize)
    }

    async fn count_chunks_for(&self, doc_id: &str) -> Result<usize> {
        Ok(self
            .chunks()
            .count_documents(doc! {"doc_id": doc_id})
            .await
            .map_err(store_err)? as usize)
    }

    async fn chunk_neighborhood(&self, doc_id: &str, ordinal: i64) -> Result<Vec<Chunk>> {
        let cursor = self
            .chunks()
            .find(doc! {"doc_id": doc_id, "ordinal": {"$gte": ordinal - 1, "$lte": ordinal + 1}})
            .sort(doc! {"ordinal": 1})
            .await
            .map_err(store_err)?;
        Ok(collect(cursor).await?.iter().map(bson_to_chunk).collect())
    }

    async fn keyword_search(
        &self,
        query: &str,
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Option<Vec<Scored>>> {
        let terms = super::query_terms(query);
        if terms.is_empty() || k == 0 || collections.is_some_and(|c| c.is_empty()) {
            return Ok(Some(Vec::new()));
        }
        // `$search` ORs space-separated terms; quotes would make a phrase,
        // so the terms go bare (they are alphanumeric already).
        let mut filter = doc! {"$text": {"$search": terms.join(" ")}};
        if let Some(c) = collections {
            filter.insert("collection_id", doc! {"$in": c});
        }
        let cursor = self
            .chunks()
            .find(filter)
            .projection(doc! {
                "doc_id": 1, "ordinal": 1, "text": 1, "token_count": 1, "metadata": 1,
                "score": {"$meta": "textScore"},
            })
            .sort(doc! {"score": {"$meta": "textScore"}})
            .limit(k as i64)
            .await
            .map_err(store_err)?;
        Ok(Some(
            collect(cursor)
                .await?
                .iter()
                .map(|d| {
                    let score = d.get_f64("score").unwrap_or_default() as f32;
                    Scored::new(bson_to_chunk(d), score)
                })
                .collect(),
        ))
    }

    fn name(&self) -> &'static str {
        "mongodb"
    }
}

fn meta_key(kind: &str, id: &str) -> String {
    format!("{kind}\u{1f}{id}")
}

#[async_trait]
impl MetaStore for MongoDocs {
    async fn meta_migrate(&self) -> Result<()> {
        Ok(()) // its index is made with the documents' (migrate)
    }

    async fn meta_put(&self, kind: &str, id: &str, value: &serde_json::Value) -> Result<()> {
        // The value is kept as JSON text: its keys are free-form (paths,
        // URIs), and MongoDB field names cannot hold every string.
        self.meta()
            .replace_one(
                doc! {"_id": meta_key(kind, id)},
                doc! {
                    "_id": meta_key(kind, id),
                    "kind": kind,
                    "id": id,
                    "value": serde_json::to_string(value)?,
                    "updated_at": crate::model::now_rfc3339(),
                },
            )
            .upsert(true)
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn meta_get(&self, kind: &str, id: &str) -> Result<Option<serde_json::Value>> {
        match self
            .meta()
            .find_one(doc! {"_id": meta_key(kind, id)})
            .await
            .map_err(store_err)?
        {
            Some(d) => Ok(Some(serde_json::from_str(
                d.get_str("value").unwrap_or("null"),
            )?)),
            None => Ok(None),
        }
    }

    async fn meta_list(&self, kind: &str) -> Result<Vec<(String, serde_json::Value)>> {
        let cursor = self
            .meta()
            .find(doc! {"kind": kind})
            .sort(doc! {"id": 1})
            .await
            .map_err(store_err)?;
        collect(cursor)
            .await?
            .iter()
            .map(|d| {
                Ok((
                    get_str(d, "id"),
                    serde_json::from_str(d.get_str("value").unwrap_or("null"))?,
                ))
            })
            .collect()
    }

    async fn meta_delete(&self, kind: &str, id: &str) -> Result<()> {
        self.meta()
            .delete_one(doc! {"_id": meta_key(kind, id)})
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn meta_delete_kind(&self, kind: &str) -> Result<()> {
        self.meta()
            .delete_many(doc! {"kind": kind})
            .await
            .map_err(store_err)?;
        Ok(())
    }
}

/// Embeddings searched with Atlas Vector Search.
pub struct AtlasVectors {
    db: Database,
    index: String,
    dim: usize,
}

impl AtlasVectors {
    /// The index of `RAG_ATLAS_INDEX` over `chunk_vectors` in `db`.
    pub fn new(db: Database, cfg: &RagConfig) -> Self {
        AtlasVectors {
            db,
            index: cfg.atlas_index.clone(),
            dim: cfg.embed_dim,
        }
    }

    fn vectors(&self) -> Collection<BsonDoc> {
        self.db.collection("chunk_vectors")
    }
}

#[async_trait]
impl VectorIndex for AtlasVectors {
    async fn migrate(&self) -> Result<()> {
        // The collection must exist before a search index can be made on it.
        let names = self.db.list_collection_names().await.map_err(store_err)?;
        if !names.iter().any(|n| n == "chunk_vectors") {
            self.db
                .create_collection("chunk_vectors")
                .await
                .map_err(store_err)?;
        }
        self.vectors()
            .create_index(IndexModel::builder().keys(doc! {"doc_id": 1}).build())
            .await
            .map_err(store_err)?;
        let existing = collect_search_indexes(&self.vectors()).await.map_err(|e| {
            RagError::config(format!(
                "RAG_VECTOR_BACKEND=atlas needs MongoDB Atlas or a deployment with \
                 the search process (mongot): {e}"
            ))
        })?;
        if let Some(def) = existing
            .iter()
            .find(|d| d.get_str("name") == Ok(&self.index))
        {
            let dims = def
                .get_document("latestDefinition")
                .ok()
                .and_then(|l| l.get_array("fields").ok())
                .and_then(|f| {
                    f.iter().find_map(|x| {
                        x.as_document()
                            .filter(|d| d.get_str("type") == Ok("vector"))
                            .map(|d| get_int(d, "numDimensions"))
                    })
                });
            if let Some(d) = dims.filter(|&d| d > 0 && d as usize != self.dim) {
                return Err(RagError::config(format!(
                    "Atlas index '{}' holds {d}-dimensional vectors but RAG_EMBED_DIM is {}",
                    self.index, self.dim
                )));
            }
            return Ok(());
        }
        let model = SearchIndexModel::builder()
            .name(self.index.clone())
            .index_type(SearchIndexType::VectorSearch)
            .definition(doc! {
                "fields": [
                    {"type": "vector", "path": "embedding",
                     "numDimensions": self.dim as i64, "similarity": "cosine"},
                    {"type": "filter", "path": "collection_id"},
                    {"type": "filter", "path": "doc_id"},
                ]
            })
            .build();
        self.vectors()
            .create_search_index(model)
            .await
            .map_err(store_err)?;
        tracing::info!(
            index = %self.index,
            "created the Atlas vector search index; it serves queries once Atlas has built it"
        );
        Ok(())
    }

    async fn upsert(&self, records: &[VectorRecord]) -> Result<()> {
        for r in records {
            if r.embedding.len() != self.dim {
                return Err(RagError::Store(format!(
                    "chunk {} embedding has dim {}, store expects {}",
                    r.chunk_id,
                    r.embedding.len(),
                    self.dim
                )));
            }
            let embedding: Vec<Bson> = r
                .embedding
                .iter()
                .map(|&x| Bson::Double(x as f64))
                .collect();
            self.vectors()
                .replace_one(
                    doc! {"_id": &r.chunk_id},
                    doc! {
                        "_id": &r.chunk_id,
                        "doc_id": &r.doc_id,
                        "collection_id": r.collection_id.clone().map(Bson::String).unwrap_or(Bson::Null),
                        "embedding": embedding,
                    },
                )
                .upsert(true)
                .await
                .map_err(store_err)?;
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
        let vector: Vec<Bson> = query.iter().map(|&x| Bson::Double(x as f64)).collect();
        let mut stage = doc! {
            "index": &self.index,
            "path": "embedding",
            "queryVector": vector,
            // Atlas's guidance: 10–20× the limit for recall.
            "numCandidates": (k * 20).min(10_000) as i64,
            "limit": k as i64,
        };
        if let Some(c) = collections {
            stage.insert("filter", doc! {"collection_id": {"$in": c}});
        }
        let cursor = self
            .vectors()
            .aggregate([
                doc! {"$vectorSearch": stage},
                doc! {"$project": {"_id": 1, "score": {"$meta": "vectorSearchScore"}}},
            ])
            .await
            .map_err(store_err)?;
        Ok(collect(cursor)
            .await?
            .iter()
            .map(|d| VectorHit {
                chunk_id: get_str(d, "_id"),
                // Atlas reports cosine as (1 + cos) / 2; back to cos.
                score: (2.0 * d.get_f64("score").unwrap_or_default() - 1.0) as f32,
            })
            .collect())
    }

    async fn delete_documents(&self, doc_ids: &[String]) -> Result<()> {
        self.vectors()
            .delete_many(doc! {"doc_id": {"$in": doc_ids}})
            .await
            .map_err(store_err)?;
        Ok(())
    }

    async fn count(&self) -> Result<usize> {
        Ok(self
            .vectors()
            .count_documents(doc! {})
            .await
            .map_err(store_err)? as usize)
    }

    async fn clear(&self) -> Result<()> {
        self.vectors()
            .delete_many(doc! {})
            .await
            .map_err(store_err)?;
        Ok(())
    }

    fn name(&self) -> &'static str {
        "atlas"
    }
}

async fn collect_search_indexes(
    c: &Collection<BsonDoc>,
) -> std::result::Result<Vec<BsonDoc>, mongodb::error::Error> {
    c.list_search_indexes().await?.try_collect().await
}

/// `s` as a literal inside a MongoDB `$regex`.
fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\.^$|?*+()[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}
