//! PostgreSQL storage (feature `postgres`):
//!
//! - [`PgDocs`]: documents, chunks, keyword search over a generated
//!   `tsvector` column with a GIN index (the `simple` configuration — no
//!   language's stemming or stop words, so any corpus works; ranked by
//!   `ts_rank_cd`), and the server-state table;
//! - [`PgVector`]: embeddings in a `chunk_vectors` table (`vector(dim)`,
//!   pgvector's `<=>` cosine distance, an HNSW index), with the document and
//!   collection beside each one for filtering.
//!
//! A database written before #1360 — embeddings in a column of `chunks` —
//! is migrated in place on open: the column moves to `chunk_vectors`. Vectors
//! are passed as text literals and cast in SQL, so no extra crate is needed.

use super::{DocFilter, DocStore, VectorHit, VectorIndex, VectorRecord};
use crate::model::{Chunk, Document, Scored};
use crate::{RagError, Result};
use async_trait::async_trait;
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Row;

/// pgvector indexes (HNSW, IVFFlat) take at most this many dimensions.
const MAX_INDEXED_DIM: usize = 2000;

/// Documents, chunks, keyword search and the server-state table.
pub struct PgDocs {
    pool: PgPool,
    /// The embedding dimension, for migrating a pre-#1360 database.
    dim: usize,
}

impl PgDocs {
    /// Connect to Postgres at `url`.
    pub async fn connect(url: &str, dim: usize) -> Result<Self> {
        let pool = PgPoolOptions::new().max_connections(8).connect(url).await?;
        Ok(PgDocs { pool, dim })
    }

    /// The connection pool, shared with [`PgVector`].
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

/// Render a vector as a pgvector text literal: `[1,2,3]`.
fn vector_literal(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 8 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&x.to_string());
    }
    s.push(']');
    s
}

const DOC_COLUMNS: &str = "id, source_uri, title, hash, metadata, created_at, collection_id";
const CHUNK_COLUMNS: &str = "c.id, c.doc_id, c.ordinal, c.text, c.token_count, c.metadata";

fn row_to_document(row: &sqlx::postgres::PgRow) -> Result<Document> {
    Ok(Document {
        id: row.try_get("id")?,
        source_uri: row.try_get("source_uri")?,
        title: row.try_get("title")?,
        hash: row.try_get("hash")?,
        metadata: row.try_get("metadata")?,
        created_at: row.try_get("created_at")?,
        collection_id: row.try_get("collection_id")?,
    })
}

fn row_to_chunk(row: &sqlx::postgres::PgRow) -> Result<Chunk> {
    Ok(Chunk {
        id: row.try_get("id")?,
        doc_id: row.try_get("doc_id")?,
        ordinal: row.try_get("ordinal")?,
        text: row.try_get("text")?,
        token_count: row.try_get("token_count")?,
        metadata: row.try_get("metadata")?,
        embedding: None,
    })
}

async fn create_vector_table(pool: &PgPool, dim: usize) -> Result<()> {
    sqlx::query("CREATE EXTENSION IF NOT EXISTS vector")
        .execute(pool)
        .await?;
    sqlx::query(&format!(
        "CREATE TABLE IF NOT EXISTS chunk_vectors (
            chunk_id TEXT PRIMARY KEY,
            doc_id TEXT NOT NULL,
            collection_id TEXT,
            embedding vector({dim}) NOT NULL
        )"
    ))
    .execute(pool)
    .await?;
    Ok(())
}

async fn column_exists(pool: &PgPool, table: &str, column: &str) -> Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.columns
         WHERE table_schema = current_schema() AND table_name = $1 AND column_name = $2",
    )
    .bind(table)
    .bind(column)
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

/// The `to_tsquery` text for keyword `terms`: each quoted, any matching.
fn ts_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|t| format!("'{}'", t.replace('\'', "''").replace('\\', "")))
        .collect::<Vec<_>>()
        .join(" | ")
}

#[async_trait]
impl DocStore for PgDocs {
    async fn migrate(&self) -> Result<()> {
        for ddl in [
            "CREATE TABLE IF NOT EXISTS documents (
                id TEXT PRIMARY KEY,
                source_uri TEXT NOT NULL,
                title TEXT NOT NULL,
                hash TEXT NOT NULL,
                metadata JSONB NOT NULL DEFAULT 'null',
                created_at TEXT NOT NULL
            )",
            // #1359: the watched collection a document came from.
            "ALTER TABLE documents ADD COLUMN IF NOT EXISTS collection_id TEXT",
            "CREATE INDEX IF NOT EXISTS idx_documents_hash ON documents(hash)",
            "CREATE INDEX IF NOT EXISTS idx_documents_collection ON documents(collection_id)",
            "CREATE INDEX IF NOT EXISTS idx_documents_source ON documents(source_uri)",
            "CREATE INDEX IF NOT EXISTS idx_documents_created ON documents(created_at)",
            "CREATE TABLE IF NOT EXISTS chunks (
                id TEXT PRIMARY KEY,
                doc_id TEXT NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
                ordinal BIGINT NOT NULL,
                text TEXT NOT NULL,
                token_count BIGINT NOT NULL,
                metadata JSONB NOT NULL DEFAULT 'null'
            )",
            "CREATE INDEX IF NOT EXISTS idx_chunks_doc ON chunks(doc_id, ordinal)",
            // #1360: keyword search in the database.
            "ALTER TABLE chunks ADD COLUMN IF NOT EXISTS tsv tsvector
                GENERATED ALWAYS AS (to_tsvector('simple', text)) STORED",
            "CREATE INDEX IF NOT EXISTS idx_chunks_tsv ON chunks USING gin(tsv)",
        ] {
            sqlx::query(ddl).execute(&self.pool).await?;
        }
        // The chunk carries its document's collection (kept in step by
        // `upsert_document`), so a filtered keyword search checks a column
        // of the row it already reads instead of joining every match to
        // `documents` (345 → 112 ms at 100 000 chunks). Backfilled once.
        if !column_exists(&self.pool, "chunks", "collection_id").await? {
            let mut tx = self.pool.begin().await?;
            sqlx::query("ALTER TABLE chunks ADD COLUMN collection_id TEXT")
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "UPDATE chunks c SET collection_id = d.collection_id
                 FROM documents d WHERE d.id = c.doc_id AND d.collection_id IS NOT NULL",
            )
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        // Before #1360 the embeddings were a column of `chunks`: move them to
        // `chunk_vectors`, in one transaction, then drop the column (so a
        // document store paired with another index can insert chunks).
        if column_exists(&self.pool, "chunks", "embedding").await? {
            create_vector_table(&self.pool, self.dim).await?;
            let mut tx = self.pool.begin().await?;
            sqlx::query(
                "INSERT INTO chunk_vectors (chunk_id, doc_id, collection_id, embedding)
                 SELECT c.id, c.doc_id, d.collection_id, c.embedding
                 FROM chunks c JOIN documents d ON d.id = c.doc_id
                 ON CONFLICT (chunk_id) DO NOTHING",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query("ALTER TABLE chunks DROP COLUMN embedding")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        Ok(())
    }

    async fn upsert_document(&self, doc: &Document) -> Result<()> {
        sqlx::query(
            "INSERT INTO documents (id, source_uri, title, hash, metadata, created_at,
                                    collection_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT(id) DO UPDATE SET
                source_uri = EXCLUDED.source_uri,
                title = EXCLUDED.title,
                hash = EXCLUDED.hash,
                metadata = EXCLUDED.metadata,
                collection_id = EXCLUDED.collection_id",
        )
        .bind(&doc.id)
        .bind(&doc.source_uri)
        .bind(&doc.title)
        .bind(&doc.hash)
        .bind(&doc.metadata)
        .bind(&doc.created_at)
        .bind(&doc.collection_id)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "UPDATE chunks SET collection_id = $2
             WHERE doc_id = $1 AND collection_id IS DISTINCT FROM $2",
        )
        .bind(&doc.id)
        .bind(&doc.collection_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn find_document_by_hash(&self, hash: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT id FROM documents WHERE hash = $1 LIMIT 1")
            .bind(hash)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.get::<String, _>("id")))
    }

    async fn get_document(&self, id: &str) -> Result<Option<Document>> {
        let row = sqlx::query(&format!(
            "SELECT {DOC_COLUMNS} FROM documents WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_document).transpose()
    }

    async fn list_documents(&self) -> Result<Vec<Document>> {
        let rows = sqlx::query(&format!("SELECT {DOC_COLUMNS} FROM documents"))
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(row_to_document).collect()
    }

    async fn list_documents_page(
        &self,
        offset: usize,
        limit: usize,
        filter: &DocFilter,
    ) -> Result<(Vec<Document>, usize)> {
        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<String> = Vec::new();
        let mut push = |cond: &str, value: String| {
            binds.push(value);
            conds.push(cond.replace('#', &format!("${}", binds.len())));
        };
        let path = "COALESCE(metadata->>'path', '')";
        if let Some(c) = filter.collection_id() {
            push("collection_id = #", c);
        }
        if let Some(f) = filter.folder_prefix() {
            push(
                &format!("{path} LIKE #"),
                format!("{}%", super::like_escape(&f)),
            );
        }
        if let Some(e) = filter.ext_suffix() {
            push(
                &format!("lower({path}) LIKE #"),
                format!("%{}", super::like_escape(&e)),
            );
        }
        if let Some(since) = filter.since() {
            push("created_at >= #", since);
        }
        if let Some(until) = filter.until() {
            push("created_at < #", until);
        }
        if let Some(q) = filter.text() {
            push(
                &format!("(lower(title) LIKE # OR lower({path}) LIKE #)"),
                format!("%{}%", super::like_escape(&q)),
            );
        }
        let where_ = if conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conds.join(" AND "))
        };
        let count_sql = format!("SELECT COUNT(*) FROM documents {where_}");
        let mut count = sqlx::query_scalar::<_, i64>(&count_sql);
        for b in &binds {
            count = count.bind(b);
        }
        let total = count.fetch_one(&self.pool).await?;
        // The parsed Markdown stays in the database.
        let n = binds.len();
        let page_sql = format!(
            "SELECT id, source_uri, title, hash, created_at, collection_id,
                    metadata - 'markdown' AS metadata
             FROM documents {where_}
             ORDER BY created_at DESC, id DESC LIMIT ${} OFFSET ${}",
            n + 1,
            n + 2
        );
        let mut q = sqlx::query(&page_sql);
        for b in &binds {
            q = q.bind(b);
        }
        let rows = q
            .bind(limit as i64)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await?;
        Ok((
            rows.iter().map(row_to_document).collect::<Result<_>>()?,
            total as usize,
        ))
    }

    async fn count_documents(&self) -> Result<usize> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM documents")
            .fetch_one(&self.pool)
            .await?;
        Ok(n as usize)
    }

    async fn document_ids_in_collections(&self, collections: &[String]) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT id FROM documents WHERE collection_id = ANY($1)")
            .bind(collections)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(|r| r.get::<String, _>("id")).collect())
    }

    async fn document_ids_by_source(&self, source_uri: &str) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT id FROM documents WHERE source_uri = $1")
            .bind(source_uri)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(|r| r.get::<String, _>("id")).collect())
    }

    async fn delete_documents(&self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM chunks WHERE doc_id = ANY($1)")
            .bind(ids)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM documents WHERE id = ANY($1)")
            .bind(ids)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn clear(&self) -> Result<()> {
        sqlx::query("DELETE FROM chunks")
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM documents")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn insert_chunks(&self, chunks: &[Chunk]) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        for c in chunks {
            sqlx::query(
                "INSERT INTO chunks (id, doc_id, ordinal, text, token_count, metadata,
                                     collection_id)
                 VALUES ($1, $2, $3, $4, $5, $6,
                         (SELECT collection_id FROM documents WHERE id = $2))",
            )
            .bind(&c.id)
            .bind(&c.doc_id)
            .bind(c.ordinal)
            .bind(&c.text)
            .bind(c.token_count)
            .bind(&c.metadata)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn get_chunks(&self, ids: &[String]) -> Result<Vec<Chunk>> {
        let rows = sqlx::query(&format!(
            "SELECT {CHUNK_COLUMNS} FROM chunks c WHERE c.id = ANY($1)"
        ))
        .bind(ids)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_chunk).collect()
    }

    async fn all_chunks(&self) -> Result<Vec<Chunk>> {
        let rows = sqlx::query(&format!("SELECT {CHUNK_COLUMNS} FROM chunks c"))
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(row_to_chunk).collect()
    }

    async fn count_chunks(&self) -> Result<usize> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chunks")
            .fetch_one(&self.pool)
            .await?;
        Ok(n as usize)
    }

    async fn count_chunks_for(&self, doc_id: &str) -> Result<usize> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chunks WHERE doc_id = $1")
            .bind(doc_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(n as usize)
    }

    async fn chunk_neighborhood(&self, doc_id: &str, ordinal: i64) -> Result<Vec<Chunk>> {
        let rows = sqlx::query(&format!(
            "SELECT {CHUNK_COLUMNS} FROM chunks c
             WHERE c.doc_id = $1 AND c.ordinal BETWEEN $2 - 1 AND $2 + 1
             ORDER BY c.ordinal"
        ))
        .bind(doc_id)
        .bind(ordinal)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_chunk).collect()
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
        // Every match is ranked before the top k are known, so the ranking
        // pass stays lean: `ts_rank` (a third of `ts_rank_cd`'s cost — cover
        // density needs the positions walked; neither is BM25, so nothing is
        // lost), only ids and scores, the collection filter (the chunk's own
        // column) only when asked for; the k winners' rows are read after.
        // 670 → 112 ms at 100 000 chunks whose query words are in nearly
        // every chunk.
        let filter = if collections.is_some() {
            "AND c.collection_id = ANY($3)"
        } else {
            ""
        };
        let sql = format!(
            "WITH top AS (
                SELECT c.id, ts_rank(c.tsv, q)::float8 AS score
                FROM chunks c, to_tsquery('simple', $1) q
                WHERE c.tsv @@ q {filter}
                ORDER BY score DESC, c.id LIMIT $2
             )
             SELECT {CHUNK_COLUMNS}, top.score
             FROM top JOIN chunks c ON c.id = top.id
             ORDER BY top.score DESC, c.id"
        );
        let mut q = sqlx::query(&sql).bind(ts_query(&terms)).bind(k as i64);
        if let Some(c) = collections {
            q = q.bind(c);
        }
        let rows = q.fetch_all(&self.pool).await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let score: f64 = row.try_get("score")?;
            out.push(Scored::new(row_to_chunk(row)?, score as f32));
        }
        Ok(Some(out))
    }

    fn name(&self) -> &'static str {
        "postgres"
    }
}

/// Embeddings in a pgvector table of the same database.
pub struct PgVector {
    pool: PgPool,
    dim: usize,
    /// pgvector ≥ 0.8: an HNSW scan can go on past `ef_search` candidates
    /// until enough rows pass the filter (`hnsw.iterative_scan`).
    iterative: std::sync::atomic::AtomicBool,
}

impl PgVector {
    /// The index in `pool`'s database, for `dim`-dimensional embeddings.
    pub fn new(pool: PgPool, dim: usize) -> Self {
        PgVector {
            pool,
            dim,
            iterative: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// Whether pgvector `version` ("0.8.0") has iterative index scans.
fn has_iterative_scan(version: &str) -> bool {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    (major, minor) >= (0, 8)
}

#[async_trait]
impl VectorIndex for PgVector {
    async fn migrate(&self) -> Result<()> {
        create_vector_table(&self.pool, self.dim).await?;
        // The dimension the column was created with (atttypmod).
        let declared: Option<i32> = sqlx::query_scalar(
            "SELECT atttypmod FROM pg_attribute
             WHERE attrelid = 'chunk_vectors'::regclass AND attname = 'embedding'",
        )
        .fetch_optional(&self.pool)
        .await?;
        if let Some(d) = declared.filter(|&d| d > 0 && d as usize != self.dim) {
            return Err(RagError::config(format!(
                "RAG_EMBED_DIM is {} but the database holds {d}-dimensional embeddings: \
                 set it back, or clear the index and re-ingest",
                self.dim
            )));
        }
        for ddl in [
            "CREATE INDEX IF NOT EXISTS idx_chunk_vectors_doc ON chunk_vectors(doc_id)",
            "CREATE INDEX IF NOT EXISTS idx_chunk_vectors_collection ON chunk_vectors(collection_id)",
        ] {
            sqlx::query(ddl).execute(&self.pool).await?;
        }
        let version: Option<String> =
            sqlx::query_scalar("SELECT extversion FROM pg_extension WHERE extname = 'vector'")
                .fetch_optional(&self.pool)
                .await?;
        self.iterative.store(
            version.as_deref().is_some_and(has_iterative_scan),
            std::sync::atomic::Ordering::Relaxed,
        );
        if self.dim <= MAX_INDEXED_DIM {
            sqlx::query(
                "CREATE INDEX IF NOT EXISTS idx_chunk_vectors_hnsw ON chunk_vectors
                 USING hnsw (embedding vector_cosine_ops)",
            )
            .execute(&self.pool)
            .await?;
        } else {
            tracing::warn!(
                dim = self.dim,
                "pgvector indexes take at most {MAX_INDEXED_DIM} dimensions: \
                 vector search scans the table"
            );
        }
        Ok(())
    }

    async fn upsert(&self, records: &[VectorRecord]) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        for r in records {
            if r.embedding.len() != self.dim {
                return Err(RagError::Store(format!(
                    "chunk {} embedding has dim {}, store expects {}",
                    r.chunk_id,
                    r.embedding.len(),
                    self.dim
                )));
            }
            sqlx::query(
                "INSERT INTO chunk_vectors (chunk_id, doc_id, collection_id, embedding)
                 VALUES ($1, $2, $3, $4::vector)
                 ON CONFLICT (chunk_id) DO UPDATE SET
                    doc_id = EXCLUDED.doc_id,
                    collection_id = EXCLUDED.collection_id,
                    embedding = EXCLUDED.embedding",
            )
            .bind(&r.chunk_id)
            .bind(&r.doc_id)
            .bind(&r.collection_id)
            .bind(vector_literal(&r.embedding))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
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
        // An HNSW scan looks at `ef_search` candidates (pgvector's default
        // 40) and filters afterwards, so a deep or filtered query could come
        // back short: the candidate list is widened to k, and a filtered
        // query scans on until k rows pass (pgvector ≥ 0.8) or, on an older
        // pgvector that cannot, is answered exactly without the index when
        // the index's answer is short.
        let filtered = collections.is_some();
        let iterative = self.iterative.load(std::sync::atomic::Ordering::Relaxed);
        let mut exact = false;
        let rows = loop {
            let mut tx = self.pool.begin().await?;
            sqlx::query(&format!("SET LOCAL hnsw.ef_search = {}", k.clamp(40, 1000)))
                .execute(&mut *tx)
                .await?;
            if filtered && iterative {
                sqlx::query("SET LOCAL hnsw.iterative_scan = strict_order")
                    .execute(&mut *tx)
                    .await?;
            }
            if exact {
                sqlx::query("SET LOCAL enable_indexscan = off")
                    .execute(&mut *tx)
                    .await?;
            }
            // `<=>` is cosine distance in [0, 2]; similarity = 1 - distance.
            let rows = sqlx::query(
                "SELECT chunk_id, (embedding <=> $1::vector)::float8 AS distance
                 FROM chunk_vectors
                 WHERE $3::text[] IS NULL OR collection_id = ANY($3)
                 ORDER BY embedding <=> $1::vector
                 LIMIT $2",
            )
            .bind(vector_literal(query))
            .bind(k as i64)
            .bind(collections)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            if rows.len() >= k || exact || !filtered || iterative || self.dim > MAX_INDEXED_DIM {
                break rows;
            }
            exact = true;
        };
        rows.iter()
            .map(|r| {
                Ok(VectorHit {
                    chunk_id: r.try_get("chunk_id")?,
                    score: 1.0 - r.try_get::<f64, _>("distance")? as f32,
                })
            })
            .collect()
    }

    async fn delete_documents(&self, doc_ids: &[String]) -> Result<()> {
        sqlx::query("DELETE FROM chunk_vectors WHERE doc_id = ANY($1)")
            .bind(doc_ids)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn count(&self) -> Result<usize> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chunk_vectors")
            .fetch_one(&self.pool)
            .await?;
        Ok(n as usize)
    }

    async fn clear(&self) -> Result<()> {
        sqlx::query("DELETE FROM chunk_vectors")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    fn name(&self) -> &'static str {
        "pgvector"
    }
}

#[async_trait]
impl crate::meta::MetaStore for PgDocs {
    async fn meta_migrate(&self) -> Result<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rag_meta (
                kind TEXT NOT NULL,
                id TEXT NOT NULL,
                value JSONB NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (kind, id)
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn meta_put(&self, kind: &str, id: &str, value: &serde_json::Value) -> Result<()> {
        sqlx::query(
            "INSERT INTO rag_meta (kind, id, value, updated_at) VALUES ($1, $2, $3, $4)
             ON CONFLICT(kind, id) DO UPDATE SET
                value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
        )
        .bind(kind)
        .bind(id)
        .bind(value)
        .bind(crate::model::now_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn meta_get(&self, kind: &str, id: &str) -> Result<Option<serde_json::Value>> {
        let row = sqlx::query("SELECT value FROM rag_meta WHERE kind = $1 AND id = $2")
            .bind(kind)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.get::<serde_json::Value, _>("value")))
    }

    async fn meta_list(&self, kind: &str) -> Result<Vec<(String, serde_json::Value)>> {
        let rows = sqlx::query("SELECT id, value FROM rag_meta WHERE kind = $1 ORDER BY id")
            .bind(kind)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<String, _>("id"),
                    r.get::<serde_json::Value, _>("value"),
                )
            })
            .collect())
    }

    async fn meta_delete(&self, kind: &str, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM rag_meta WHERE kind = $1 AND id = $2")
            .bind(kind)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn meta_delete_kind(&self, kind: &str) -> Result<()> {
        sqlx::query("DELETE FROM rag_meta WHERE kind = $1")
            .bind(kind)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::has_iterative_scan;

    #[test]
    fn iterative_scans_need_pgvector_0_8() {
        assert!(!has_iterative_scan("0.6.0"));
        assert!(!has_iterative_scan("0.7.4"));
        assert!(has_iterative_scan("0.8.0"));
        assert!(has_iterative_scan("0.10.1"));
        assert!(has_iterative_scan("1.0"));
    }
}
