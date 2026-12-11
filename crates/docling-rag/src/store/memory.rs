//! In-memory document store and vector index. Never persisted; used by
//! tests, quick evaluations, and as the vector index beside a document
//! store when vectors need not survive a restart.

use super::{top_k_by_cosine, DocStore, VectorHit, VectorIndex, VectorRecord};
use crate::meta::{MemoryMeta, MetaStore};
use crate::model::{Chunk, Document, Scored};
use crate::{RagError, Result};
use async_trait::async_trait;
use std::sync::RwLock;

/// Documents, chunk texts and the server-state table in process memory.
#[derive(Default)]
pub struct MemoryDocs {
    docs: RwLock<Vec<Document>>,
    chunks: RwLock<Vec<Chunk>>,
    meta: MemoryMeta,
}

impl MemoryDocs {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }
}

fn bare(c: &Chunk) -> Chunk {
    let mut c = c.clone();
    c.embedding = None;
    c
}

#[async_trait]
impl DocStore for MemoryDocs {
    async fn migrate(&self) -> Result<()> {
        Ok(())
    }

    async fn upsert_document(&self, doc: &Document) -> Result<()> {
        let mut docs = self.docs.write().unwrap();
        if let Some(existing) = docs.iter_mut().find(|d| d.id == doc.id) {
            *existing = doc.clone();
        } else {
            docs.push(doc.clone());
        }
        Ok(())
    }

    async fn find_document_by_hash(&self, hash: &str) -> Result<Option<String>> {
        Ok(self
            .docs
            .read()
            .unwrap()
            .iter()
            .find(|d| d.hash == hash)
            .map(|d| d.id.clone()))
    }

    async fn get_document(&self, id: &str) -> Result<Option<Document>> {
        Ok(self
            .docs
            .read()
            .unwrap()
            .iter()
            .find(|d| d.id == id)
            .cloned())
    }

    async fn list_documents(&self) -> Result<Vec<Document>> {
        Ok(self.docs.read().unwrap().clone())
    }

    async fn list_documents_page(
        &self,
        offset: usize,
        limit: usize,
        collection: Option<&str>,
    ) -> Result<(Vec<Document>, usize)> {
        let docs = self.docs.read().unwrap();
        let matching: Vec<&Document> = docs
            .iter()
            .rev()
            .filter(|d| collection.is_none_or(|c| d.collection_id.as_deref() == Some(c)))
            .collect();
        let total = matching.len();
        let page = matching
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|d| {
                let mut d = d.clone();
                if let Some(m) = d.metadata.as_object_mut() {
                    m.remove("markdown");
                }
                d
            })
            .collect();
        Ok((page, total))
    }

    async fn count_documents(&self) -> Result<usize> {
        Ok(self.docs.read().unwrap().len())
    }

    async fn document_ids_in_collections(&self, collections: &[String]) -> Result<Vec<String>> {
        Ok(self
            .docs
            .read()
            .unwrap()
            .iter()
            .filter(|d| {
                d.collection_id
                    .as_ref()
                    .is_some_and(|c| collections.contains(c))
            })
            .map(|d| d.id.clone())
            .collect())
    }

    async fn document_ids_by_source(&self, source_uri: &str) -> Result<Vec<String>> {
        Ok(self
            .docs
            .read()
            .unwrap()
            .iter()
            .filter(|d| d.source_uri == source_uri)
            .map(|d| d.id.clone())
            .collect())
    }

    async fn delete_documents(&self, ids: &[String]) -> Result<()> {
        self.docs.write().unwrap().retain(|d| !ids.contains(&d.id));
        self.chunks
            .write()
            .unwrap()
            .retain(|c| !ids.contains(&c.doc_id));
        Ok(())
    }

    async fn clear(&self) -> Result<()> {
        self.docs.write().unwrap().clear();
        self.chunks.write().unwrap().clear();
        Ok(())
    }

    async fn insert_chunks(&self, chunks: &[Chunk]) -> Result<()> {
        self.chunks.write().unwrap().extend(chunks.iter().map(bare));
        Ok(())
    }

    async fn get_chunks(&self, ids: &[String]) -> Result<Vec<Chunk>> {
        let wanted: std::collections::HashSet<&String> = ids.iter().collect();
        Ok(self
            .chunks
            .read()
            .unwrap()
            .iter()
            .filter(|c| wanted.contains(&c.id))
            .cloned()
            .collect())
    }

    async fn all_chunks(&self) -> Result<Vec<Chunk>> {
        Ok(self.chunks.read().unwrap().clone())
    }

    async fn count_chunks(&self) -> Result<usize> {
        Ok(self.chunks.read().unwrap().len())
    }

    async fn count_chunks_for(&self, doc_id: &str) -> Result<usize> {
        Ok(self
            .chunks
            .read()
            .unwrap()
            .iter()
            .filter(|c| c.doc_id == doc_id)
            .count())
    }

    async fn chunk_neighborhood(&self, doc_id: &str, ordinal: i64) -> Result<Vec<Chunk>> {
        let mut out: Vec<Chunk> = self
            .chunks
            .read()
            .unwrap()
            .iter()
            .filter(|c| c.doc_id == doc_id && (c.ordinal - ordinal).abs() <= 1)
            .cloned()
            .collect();
        out.sort_by_key(|c| c.ordinal);
        Ok(out)
    }

    async fn keyword_search(
        &self,
        _query: &str,
        _k: usize,
        _collections: Option<&[String]>,
    ) -> Result<Option<Vec<Scored>>> {
        Ok(None)
    }

    fn name(&self) -> &'static str {
        "memory"
    }
}

#[async_trait]
impl MetaStore for MemoryDocs {
    async fn meta_migrate(&self) -> Result<()> {
        Ok(())
    }
    async fn meta_put(&self, kind: &str, id: &str, value: &serde_json::Value) -> Result<()> {
        self.meta.meta_put(kind, id, value).await
    }
    async fn meta_get(&self, kind: &str, id: &str) -> Result<Option<serde_json::Value>> {
        self.meta.meta_get(kind, id).await
    }
    async fn meta_list(&self, kind: &str) -> Result<Vec<(String, serde_json::Value)>> {
        self.meta.meta_list(kind).await
    }
    async fn meta_delete(&self, kind: &str, id: &str) -> Result<()> {
        self.meta.meta_delete(kind, id).await
    }
    async fn meta_delete_kind(&self, kind: &str) -> Result<()> {
        self.meta.meta_delete_kind(kind).await
    }
}

/// Embeddings in process memory, searched by brute force.
pub struct MemoryVectors {
    dim: usize,
    records: RwLock<Vec<VectorRecord>>,
}

impl MemoryVectors {
    /// An empty index of `dim`-dimensional embeddings.
    pub fn new(dim: usize) -> Self {
        MemoryVectors {
            dim,
            records: RwLock::new(Vec::new()),
        }
    }
}

#[async_trait]
impl VectorIndex for MemoryVectors {
    async fn migrate(&self) -> Result<()> {
        Ok(())
    }

    async fn upsert(&self, records: &[VectorRecord]) -> Result<()> {
        if let Some(r) = records.iter().find(|r| r.embedding.len() != self.dim) {
            return Err(RagError::Store(format!(
                "chunk {} embedding has dim {}, the index expects {}",
                r.chunk_id,
                r.embedding.len(),
                self.dim
            )));
        }
        let mut all = self.records.write().unwrap();
        let ids: std::collections::HashSet<&str> =
            records.iter().map(|r| r.chunk_id.as_str()).collect();
        all.retain(|r| !ids.contains(r.chunk_id.as_str()));
        all.extend_from_slice(records);
        Ok(())
    }

    async fn search(
        &self,
        query: &[f32],
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Vec<VectorHit>> {
        let all = self.records.read().unwrap();
        let candidates = all
            .iter()
            .filter(|r| {
                collections
                    .is_none_or(|c| r.collection_id.as_ref().is_some_and(|id| c.contains(id)))
            })
            .map(|r| (r.chunk_id.as_str(), r.embedding.as_slice()));
        Ok(top_k_by_cosine(query, candidates, k))
    }

    async fn delete_documents(&self, doc_ids: &[String]) -> Result<()> {
        self.records
            .write()
            .unwrap()
            .retain(|r| !doc_ids.contains(&r.doc_id));
        Ok(())
    }

    async fn count(&self) -> Result<usize> {
        Ok(self.records.read().unwrap().len())
    }

    async fn clear(&self) -> Result<()> {
        self.records.write().unwrap().clear();
        Ok(())
    }

    fn name(&self) -> &'static str {
        "memory"
    }
}

/// A memory document store and vector index behind [`super::VectorStore`],
/// sharing one server-state table — what tests and evaluations construct.
pub fn store(dim: usize) -> std::sync::Arc<super::SplitStore> {
    let docs = std::sync::Arc::new(MemoryDocs::new());
    std::sync::Arc::new(super::SplitStore::new(
        docs.clone(),
        std::sync::Arc::new(MemoryVectors::new(dim)),
        docs,
        false,
    ))
}
