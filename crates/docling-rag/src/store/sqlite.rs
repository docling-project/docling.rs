//! SQLite storage (feature `sqlite`, on by default) — the bundled SQLite
//! that ships with `sqlx`:
//!
//! - [`SqliteDocs`]: documents, chunks, keyword search over an FTS5 table
//!   (`chunks_fts`, rowids shared with `chunks`; ranked by FTS5's BM25), and
//!   the server-state table;
//! - [`SqliteVec`]: embeddings in a [`sqlite-vec`](https://github.com/asg017/sqlite-vec)
//!   `vec0` table (`chunk_vectors`, cosine), keyed by the `chunks` rowid,
//!   with the collection as a metadata column, so a collection-filtered
//!   search is one KNN query. The extension is registered process-wide with
//!   `sqlite3_auto_extension` before the first connection.
//!
//! A database written before #1360 (embeddings in `chunks_vec`, no FTS
//! table) is migrated in place on open.

use super::{DocFilter, DocStore, VectorHit, VectorIndex, VectorRecord};
use crate::math;
use crate::model::{Chunk, Document, Scored};
use crate::{RagError, Result};
use async_trait::async_trait;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::Row;
use std::str::FromStr;
use std::sync::Once;

/// Register sqlite-vec for every SQLite connection opened by this process.
/// Safe to call repeatedly; the registration itself happens once.
fn register_sqlite_vec() {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| unsafe {
        // sqlite3_auto_extension expects `fn()`; sqlite3_vec_init's real signature
        // (db, err, api) is what SQLite actually calls it with.
        #[allow(clippy::missing_transmute_annotations)]
        libsqlite3_sys::sqlite3_auto_extension(Some(std::mem::transmute(
            sqlite_vec::sqlite3_vec_init as *const (),
        )));
    });
}

/// SQLite's limit on bound parameters is 32766 nowadays; keep `IN` lists
/// well under any build's.
const IN_BATCH: usize = 500;

/// `?1, ?2, …` for `n` parameters. Numbered, never bare `?`: a bare `?`
/// after a numbered one is numbered by SQLite, not by its position, and the
/// binds land on the wrong parameters.
fn placeholders(n: usize) -> String {
    placeholders_from(1, n)
}

/// `?start, ?start+1, …` for `n` parameters.
fn placeholders_from(start: usize, n: usize) -> String {
    (start..start + n)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Documents, chunks, keyword search and the server-state table.
pub struct SqliteDocs {
    pool: SqlitePool,
}

impl SqliteDocs {
    /// Connect to (creating if missing) the SQLite database at `url`
    /// (e.g. `sqlite://data/rag.db` or `sqlite::memory:`).
    pub async fn connect(url: &str) -> Result<Self> {
        register_sqlite_vec();
        let opts = SqliteConnectOptions::from_str(url)
            .map_err(|e| RagError::config(format!("invalid RAG_DATABASE_URL '{url}': {e}")))?
            .create_if_missing(true)
            // Watchers write while the API reads: WAL lets them.
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(30));
        // SQLite won't create parent directories for the DB file; do it ourselves.
        let filename = opts.get_filename();
        if let Some(parent) = filename.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).ok();
            }
        }
        // An in-memory database exists per connection: one connection keeps
        // every query on the same one.
        let max = if url.contains(":memory:") { 1 } else { 4 };
        // Each connection switches the file to WAL as it opens, which takes
        // an exclusive lock SQLite does not wait for (the busy timeout does
        // not cover a journal-mode change): two processes opening a new
        // database at once — or two connections of a test — get
        // "database is locked" from the second. The switch is made once per
        // file, so a short retry finds it done.
        let mut attempt = 0u32;
        let pool = loop {
            match SqlitePoolOptions::new()
                .max_connections(max)
                .connect_with(opts.clone())
                .await
            {
                Err(e) if is_busy(&e) && attempt < 20 => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(25 * u64::from(attempt)))
                        .await;
                }
                other => break other?,
            }
        };
        Ok(SqliteDocs { pool })
    }

    /// The connection pool, shared with [`SqliteVec`].
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

const DOC_COLUMNS: &str = "id, source_uri, title, hash, metadata, created_at, collection_id";
const CHUNK_COLUMNS: &str = "c.id, c.doc_id, c.ordinal, c.text, c.token_count, c.metadata";

fn row_to_document(row: &sqlx::sqlite::SqliteRow) -> Result<Document> {
    let metadata: String = row.try_get("metadata")?;
    Ok(Document {
        id: row.try_get("id")?,
        source_uri: row.try_get("source_uri")?,
        title: row.try_get("title")?,
        hash: row.try_get("hash")?,
        metadata: serde_json::from_str(&metadata).unwrap_or(serde_json::Value::Null),
        created_at: row.try_get("created_at")?,
        collection_id: row.try_get("collection_id")?,
    })
}

fn row_to_chunk(row: &sqlx::sqlite::SqliteRow) -> Result<Chunk> {
    let metadata: String = row.try_get("metadata")?;
    Ok(Chunk {
        id: row.try_get("id")?,
        doc_id: row.try_get("doc_id")?,
        ordinal: row.try_get("ordinal")?,
        text: row.try_get("text")?,
        token_count: row.try_get("token_count")?,
        metadata: serde_json::from_str(&metadata).unwrap_or(serde_json::Value::Null),
        embedding: None,
    })
}

/// SQLite's `SQLITE_BUSY` (5) / `SQLITE_LOCKED` (6): another connection
/// holds the lock.
fn is_busy(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db) if matches!(db.code().as_deref(), Some("5" | "6")))
}

/// The FTS5 query for keyword `terms`: each quoted (so no term reads as an
/// operator), any of them matching.
fn fts_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

#[async_trait]
impl DocStore for SqliteDocs {
    /// The schema, created or brought up to date in one write transaction
    /// (`BEGIN IMMEDIATE`): SQLite's DDL is transactional, so a second
    /// migration of the same database at once — two processes opening it
    /// first, two tests sharing a file — waits for this one (the busy
    /// timeout) and finds the schema done. Migrated statement by statement,
    /// its checks and their `ALTER` / `CREATE` raced: "duplicate column
    /// name: collection_id", "table chunks_fts already exists".
    async fn migrate(&self) -> Result<()> {
        let mut tx = write_tx(&self.pool).await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS documents (
                id TEXT PRIMARY KEY,
                source_uri TEXT NOT NULL,
                title TEXT NOT NULL,
                hash TEXT NOT NULL,
                metadata TEXT NOT NULL DEFAULT 'null',
                created_at TEXT NOT NULL,
                collection_id TEXT
            )",
        )
        .execute(&mut *tx)
        .await?;
        // #1359: the watched collection a document came from. Added in place
        // to databases created before it (SQLite has no `ADD COLUMN IF NOT
        // EXISTS`).
        let has_collection: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('documents') WHERE name = 'collection_id'",
        )
        .fetch_one(&mut *tx)
        .await?;
        if has_collection == 0 {
            sqlx::query("ALTER TABLE documents ADD COLUMN collection_id TEXT")
                .execute(&mut *tx)
                .await?;
        }
        for ddl in [
            "CREATE INDEX IF NOT EXISTS idx_documents_hash ON documents(hash)",
            "CREATE INDEX IF NOT EXISTS idx_documents_collection ON documents(collection_id)",
            "CREATE INDEX IF NOT EXISTS idx_documents_source ON documents(source_uri)",
            // Newest-first pages of the document list.
            "CREATE INDEX IF NOT EXISTS idx_documents_created ON documents(created_at)",
            "CREATE TABLE IF NOT EXISTS chunks (
                id TEXT PRIMARY KEY,
                doc_id TEXT NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
                ordinal INTEGER NOT NULL,
                text TEXT NOT NULL,
                token_count INTEGER NOT NULL,
                metadata TEXT NOT NULL DEFAULT 'null'
            )",
            "CREATE INDEX IF NOT EXISTS idx_chunks_doc ON chunks(doc_id, ordinal)",
        ] {
            sqlx::query(ddl).execute(&mut *tx).await?;
        }
        // #1360: keyword search in the database. The FTS rows share the
        // chunks' rowids; a database from before gets its chunks indexed once.
        let has_fts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table', 'view') \
             AND name = 'chunks_fts'",
        )
        .fetch_one(&mut *tx)
        .await?;
        if has_fts == 0 {
            sqlx::query(
                "CREATE VIRTUAL TABLE chunks_fts USING fts5(
                    text, tokenize = 'unicode61 remove_diacritics 2'
                )",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO chunks_fts (rowid, text) SELECT rowid, text FROM chunks")
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn upsert_document(&self, doc: &Document) -> Result<()> {
        sqlx::query(
            "INSERT INTO documents (id, source_uri, title, hash, metadata, created_at,
                                    collection_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                source_uri = excluded.source_uri,
                title = excluded.title,
                hash = excluded.hash,
                metadata = excluded.metadata,
                collection_id = excluded.collection_id",
        )
        .bind(&doc.id)
        .bind(&doc.source_uri)
        .bind(&doc.title)
        .bind(&doc.hash)
        .bind(serde_json::to_string(&doc.metadata)?)
        .bind(&doc.created_at)
        .bind(&doc.collection_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn find_document_by_hash(&self, hash: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT id FROM documents WHERE hash = ?1 LIMIT 1")
            .bind(hash)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.get::<String, _>("id")))
    }

    async fn get_document(&self, id: &str) -> Result<Option<Document>> {
        let row = sqlx::query(&format!(
            "SELECT {DOC_COLUMNS} FROM documents WHERE id = ?1"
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
        // The conditions, numbered from ?1; the binds in that order.
        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<String> = Vec::new();
        let mut push = |cond: &str, value: String| {
            binds.push(value);
            conds.push(cond.replace('#', &format!("?{}", binds.len())));
        };
        let path = "COALESCE(json_extract(metadata, '$.path'), '')";
        if let Some(c) = filter.collection_id() {
            push("collection_id = #", c);
        }
        if let Some(f) = filter.folder_prefix() {
            push(
                &format!("{path} LIKE # ESCAPE '\\'"),
                format!("{}%", super::like_escape(&f)),
            );
        }
        if let Some(e) = filter.ext_suffix() {
            push(
                &format!("lower({path}) LIKE # ESCAPE '\\'"),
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
                &format!("(lower(title) LIKE # ESCAPE '\\' OR lower({path}) LIKE # ESCAPE '\\')"),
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
        // The parsed Markdown stays in the database: a page of a large
        // corpus would otherwise carry megabytes per document.
        let n = binds.len();
        let page_sql = format!(
            "SELECT id, source_uri, title, hash, created_at, collection_id,
                    json_remove(metadata, '$.markdown') AS metadata
             FROM documents {where_}
             ORDER BY created_at DESC, rowid DESC LIMIT ?{} OFFSET ?{}",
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
        let mut ids = Vec::new();
        for batch in collections.chunks(IN_BATCH) {
            let sql = format!(
                "SELECT id FROM documents WHERE collection_id IN ({})",
                placeholders(batch.len())
            );
            let mut q = sqlx::query(&sql);
            for c in batch {
                q = q.bind(c);
            }
            ids.extend(
                q.fetch_all(&self.pool)
                    .await?
                    .iter()
                    .map(|r| r.get::<String, _>("id")),
            );
        }
        Ok(ids)
    }

    async fn document_ids_by_source(&self, source_uri: &str) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT id FROM documents WHERE source_uri = ?1")
            .bind(source_uri)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(|r| r.get::<String, _>("id")).collect())
    }

    async fn delete_documents(&self, ids: &[String]) -> Result<()> {
        for batch in ids.chunks(IN_BATCH) {
            let list = placeholders(batch.len());
            let mut tx = write_tx(&self.pool).await?;
            for sql in [
                format!(
                    "DELETE FROM chunks_fts WHERE rowid IN \
                     (SELECT rowid FROM chunks WHERE doc_id IN ({list}))"
                ),
                format!("DELETE FROM chunks WHERE doc_id IN ({list})"),
                format!("DELETE FROM documents WHERE id IN ({list})"),
            ] {
                let mut q = sqlx::query(&sql);
                for id in batch {
                    q = q.bind(id);
                }
                q.execute(&mut *tx).await?;
            }
            tx.commit().await?;
        }
        Ok(())
    }

    async fn clear(&self) -> Result<()> {
        let mut tx = write_tx(&self.pool).await?;
        for sql in [
            "DELETE FROM chunks_fts",
            "DELETE FROM chunks",
            "DELETE FROM documents",
        ] {
            sqlx::query(sql).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn insert_chunks(&self, chunks: &[Chunk]) -> Result<()> {
        let mut tx = write_tx(&self.pool).await?;
        for c in chunks {
            let rowid: i64 = sqlx::query_scalar(
                "INSERT INTO chunks (id, doc_id, ordinal, text, token_count, metadata)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING rowid",
            )
            .bind(&c.id)
            .bind(&c.doc_id)
            .bind(c.ordinal)
            .bind(&c.text)
            .bind(c.token_count)
            .bind(serde_json::to_string(&c.metadata)?)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO chunks_fts (rowid, text) VALUES (?1, ?2)")
                .bind(rowid)
                .bind(&c.text)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn get_chunks(&self, ids: &[String]) -> Result<Vec<Chunk>> {
        let mut out = Vec::with_capacity(ids.len());
        for batch in ids.chunks(IN_BATCH) {
            let sql = format!(
                "SELECT {CHUNK_COLUMNS} FROM chunks c WHERE c.id IN ({})",
                placeholders(batch.len())
            );
            let mut q = sqlx::query(&sql);
            for id in batch {
                q = q.bind(id);
            }
            for row in q.fetch_all(&self.pool).await? {
                out.push(row_to_chunk(&row)?);
            }
        }
        Ok(out)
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
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chunks WHERE doc_id = ?1")
            .bind(doc_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(n as usize)
    }

    async fn chunk_neighborhood(&self, doc_id: &str, ordinal: i64) -> Result<Vec<Chunk>> {
        let rows = sqlx::query(&format!(
            "SELECT {CHUNK_COLUMNS} FROM chunks c
             WHERE c.doc_id = ?1 AND c.ordinal BETWEEN ?2 - 1 AND ?2 + 1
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
        if terms.is_empty() || k == 0 {
            return Ok(Some(Vec::new()));
        }
        let (join, filter) = match collections {
            Some([]) => return Ok(Some(Vec::new())),
            Some(c) => (
                "CROSS JOIN documents d ON d.id = c.doc_id",
                format!(
                    "AND d.collection_id IN ({})",
                    placeholders_from(2, c.len().min(IN_BATCH))
                ),
            ),
            None => ("", String::new()),
        };
        // `rank` is bm25(), lower-is-better (negative); the score reported
        // is its negation, higher-is-better like every other mode. Ordering
        // by `rank` lets FTS5 hand the matches over sorted, and the CROSS
        // JOINs keep it the outer loop, so a collection filter is checked
        // in rank order and the scan stops at the k-th match that passes
        // — instead of SQLite joining and sorting every match.
        let sql = format!(
            "SELECT {CHUNK_COLUMNS}, -chunks_fts.rank AS score
             FROM chunks_fts CROSS JOIN chunks c ON c.rowid = chunks_fts.rowid {join}
             WHERE chunks_fts MATCH ?1 {filter}
             ORDER BY chunks_fts.rank LIMIT {k}"
        );
        let mut q = sqlx::query(&sql).bind(fts_query(&terms));
        if let Some(c) = collections {
            for id in c.iter().take(IN_BATCH) {
                q = q.bind(id);
            }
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
        "sqlite"
    }
}

/// Embeddings in a sqlite-vec `vec0` table of the same database.
pub struct SqliteVec {
    pool: SqlitePool,
    dim: usize,
}

impl SqliteVec {
    /// The index in `pool`'s database, for `dim`-dimensional embeddings.
    pub fn new(pool: SqlitePool, dim: usize) -> Self {
        SqliteVec { pool, dim }
    }
}

/// A write transaction holding the write lock from its first statement.
///
/// A deferred `BEGIN` takes the lock at the first write, and a statement on
/// a virtual table (FTS5, vec0) writes only through the module's nested
/// statements, after its own read: if another connection commits in
/// between (the event log, a meta write), SQLite refuses the write at once
/// with `SQLITE_BUSY_SNAPSHOT` instead of waiting out the busy timeout. CI
/// lost a re-indexed file to it (a `DELETE FROM chunks_fts …` opening the
/// delete). `BEGIN IMMEDIATE` waits for the lock up front.
async fn write_tx(pool: &SqlitePool) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
    Ok(pool.begin_with("BEGIN IMMEDIATE").await?)
}

/// The dimension a `vec0` table was created with, from its schema.
fn declared_dim(sql: &str) -> Option<usize> {
    let start = sql.find("float[")? + "float[".len();
    let end = sql[start..].find(']')? + start;
    sql[start..end].trim().parse().ok()
}

#[async_trait]
impl VectorIndex for SqliteVec {
    /// In one write transaction, as [`SqliteDocs`]' migration is: a second
    /// migration of the same database waits and finds `chunk_vectors` made
    /// (and a pre-#1360 `chunks_vec` moved) instead of racing to make it.
    async fn migrate(&self) -> Result<()> {
        let mut tx = write_tx(&self.pool).await?;
        // Collection id ↔ the integer key the vectors carry ('' = none).
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS vector_collections (
                key INTEGER PRIMARY KEY,
                id TEXT NOT NULL UNIQUE
            )",
        )
        .execute(&mut *tx)
        .await?;
        let existing: Option<String> =
            sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'chunk_vectors'")
                .fetch_optional(&mut *tx)
                .await?;
        match existing {
            Some(sql) => {
                if let Some(dim) = declared_dim(&sql).filter(|&d| d != self.dim) {
                    return Err(RagError::config(format!(
                        "RAG_EMBED_DIM is {} but the database holds {dim}-dimensional \
                         embeddings: set it back, or clear the index and re-ingest",
                        self.dim
                    )));
                }
            }
            None => {
                // The collection is a metadata column KNN filters on — an
                // integer key, not the id: vec0 keeps text over 12 bytes
                // (a collection id is a 36-byte UUID) out of line, one
                // lookup per row compared, which made a filtered search
                // 5× slower than an unfiltered one at 20 000 chunks.
                sqlx::query(&format!(
                    "CREATE VIRTUAL TABLE chunk_vectors USING vec0(
                        embedding float[{}] distance_metric=cosine,
                        collection_key integer
                    )",
                    self.dim
                ))
                .execute(&mut *tx)
                .await?;
                // A database from before #1360 kept embeddings in
                // `chunks_vec` (same rowids, no collection): move them.
                let has_legacy: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table', 'view') \
                     AND name = 'chunks_vec'",
                )
                .fetch_one(&mut *tx)
                .await?;
                if has_legacy > 0 {
                    sqlx::query(
                        "INSERT OR IGNORE INTO vector_collections (id)
                         SELECT DISTINCT COALESCE(collection_id, '') FROM documents",
                    )
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "INSERT INTO chunk_vectors (rowid, embedding, collection_key)
                         SELECT v.rowid, v.embedding, k.key
                         FROM chunks_vec v
                         JOIN chunks c ON c.rowid = v.rowid
                         JOIN documents d ON d.id = c.doc_id
                         JOIN vector_collections k ON k.id = COALESCE(d.collection_id, '')",
                    )
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query("DROP TABLE chunks_vec")
                        .execute(&mut *tx)
                        .await?;
                }
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn upsert(&self, records: &[VectorRecord]) -> Result<()> {
        let mut tx = write_tx(&self.pool).await?;
        for r in records {
            if r.embedding.len() != self.dim {
                return Err(RagError::Store(format!(
                    "chunk {} embedding has dim {}, store expects {}",
                    r.chunk_id,
                    r.embedding.len(),
                    self.dim
                )));
            }
            // The transaction holds the write lock (`write_tx`): one that
            // read first and wrote later could not wait for another writer
            // in WAL mode, and parallel ingests lost documents to it.
            let collection = r.collection_id.as_deref().unwrap_or("");
            sqlx::query("INSERT OR IGNORE INTO vector_collections (id) VALUES (?1)")
                .bind(collection)
                .execute(&mut *tx)
                .await?;
            // `rowid = (scalar)`, never `rowid IN (…)`: vec0 serves only
            // the former as a point lookup; outside a KNN query the latter
            // is a full scan, which made every upsert O(corpus) (ingest
            // fell from 216 to 75 docs/s between 20k and 100k documents).
            sqlx::query(
                "DELETE FROM chunk_vectors WHERE rowid = (SELECT rowid FROM chunks WHERE id = ?1)",
            )
            .bind(&r.chunk_id)
            .execute(&mut *tx)
            .await?;
            // vec0 takes a raw little-endian f32 blob as the vector value.
            let inserted = sqlx::query(
                "INSERT INTO chunk_vectors (rowid, embedding, collection_key)
                 SELECT rowid, ?2, (SELECT key FROM vector_collections WHERE id = ?3)
                 FROM chunks WHERE id = ?1",
            )
            .bind(&r.chunk_id)
            .bind(math::to_bytes(&r.embedding))
            .bind(collection)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if inserted == 0 {
                return Err(RagError::Store(format!(
                    "chunk {} is not stored",
                    r.chunk_id
                )));
            }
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
        if query.len() != self.dim {
            return Err(RagError::Store(format!(
                "query embedding has dim {}, store expects {}",
                query.len(),
                self.dim
            )));
        }
        if k == 0 || collections.is_some_and(|c| c.is_empty()) {
            return Ok(Vec::new());
        }
        let keys: Option<Vec<i64>> = match collections {
            Some(c) => {
                let sql = format!(
                    "SELECT key FROM vector_collections WHERE id IN ({})",
                    placeholders(c.len().min(IN_BATCH))
                );
                let mut q = sqlx::query_scalar(&sql);
                for id in c.iter().take(IN_BATCH) {
                    q = q.bind(id);
                }
                let keys: Vec<i64> = q.fetch_all(&self.pool).await?;
                if keys.is_empty() {
                    // None of them holds a vector.
                    return Ok(Vec::new());
                }
                Some(keys)
            }
            None => None,
        };
        let filter = match &keys {
            Some(k) => format!("AND collection_key IN ({})", placeholders_from(3, k.len())),
            None => String::new(),
        };
        // KNN via MATCH; distance is cosine distance in [0, 2], so
        // similarity = 1 - distance.
        let sql = format!(
            "SELECT c.id AS chunk_id, v.distance
             FROM (SELECT rowid, distance FROM chunk_vectors
                   WHERE embedding MATCH ?1 AND k = ?2 {filter}) v
             JOIN chunks c ON c.rowid = v.rowid
             ORDER BY v.distance"
        );
        let mut q = sqlx::query(&sql).bind(math::to_bytes(query)).bind(k as i64);
        for key in keys.iter().flatten() {
            q = q.bind(key);
        }
        let rows = q.fetch_all(&self.pool).await?;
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
        // The rowids first, then one point delete each: vec0 scans the
        // whole table for `rowid IN (…)` (see `upsert`).
        for batch in doc_ids.chunks(IN_BATCH) {
            let sql = format!(
                "SELECT rowid FROM chunks WHERE doc_id IN ({})",
                placeholders(batch.len())
            );
            let mut q = sqlx::query_scalar(&sql);
            for id in batch {
                q = q.bind(id);
            }
            let rowids: Vec<i64> = q.fetch_all(&self.pool).await?;
            let mut tx = write_tx(&self.pool).await?;
            for rowid in rowids {
                sqlx::query("DELETE FROM chunk_vectors WHERE rowid = ?1")
                    .bind(rowid)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        }
        Ok(())
    }

    async fn count(&self) -> Result<usize> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chunk_vectors")
            .fetch_one(&self.pool)
            .await?;
        Ok(n as usize)
    }

    async fn clear(&self) -> Result<()> {
        let mut tx = write_tx(&self.pool).await?;
        sqlx::query("DELETE FROM chunk_vectors")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM vector_collections")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    fn name(&self) -> &'static str {
        "sqlite-vec"
    }
}

#[async_trait]
impl crate::meta::MetaStore for SqliteDocs {
    async fn meta_migrate(&self) -> Result<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rag_meta (
                kind TEXT NOT NULL,
                id TEXT NOT NULL,
                value TEXT NOT NULL,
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
            "INSERT INTO rag_meta (kind, id, value, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(kind, id) DO UPDATE SET
                value = excluded.value, updated_at = excluded.updated_at",
        )
        .bind(kind)
        .bind(id)
        .bind(serde_json::to_string(value)?)
        .bind(crate::model::now_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn meta_get(&self, kind: &str, id: &str) -> Result<Option<serde_json::Value>> {
        let row = sqlx::query("SELECT value FROM rag_meta WHERE kind = ?1 AND id = ?2")
            .bind(kind)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(r) => Ok(Some(serde_json::from_str(&r.get::<String, _>("value"))?)),
            None => Ok(None),
        }
    }

    async fn meta_list(&self, kind: &str) -> Result<Vec<(String, serde_json::Value)>> {
        let rows = sqlx::query("SELECT id, value FROM rag_meta WHERE kind = ?1 ORDER BY id")
            .bind(kind)
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|r| {
                Ok((
                    r.get::<String, _>("id"),
                    serde_json::from_str(&r.get::<String, _>("value"))?,
                ))
            })
            .collect()
    }

    async fn meta_delete(&self, kind: &str, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM rag_meta WHERE kind = ?1 AND id = ?2")
            .bind(kind)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn meta_delete_kind(&self, kind: &str) -> Result<()> {
        sqlx::query("DELETE FROM rag_meta WHERE kind = ?1")
            .bind(kind)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RagConfig;
    use crate::embed::{Embedder, HashEmbedder};
    use crate::store::VectorStore;

    async fn store(url: &str, dim: usize) -> std::sync::Arc<dyn VectorStore> {
        let cfg = RagConfig {
            database_url: url.into(),
            embed_dim: dim,
            ..RagConfig::default()
        };
        crate::store::open(&cfg).await.unwrap().vectors
    }

    async fn seed(store: &dyn VectorStore, collection: Option<&str>, texts: &[&str]) -> String {
        let embedder = HashEmbedder::new(64);
        let mut doc = Document::new(format!("mem://{}", crate::model::new_id()), "T", "h");
        doc.collection_id = collection.map(str::to_string);
        store.upsert_document(&doc).await.unwrap();
        let mut chunks = Vec::new();
        for (i, t) in texts.iter().enumerate() {
            let mut c = Chunk::new(&doc.id, i as i64, *t, 0);
            c.embedding = Some(embedder.embed_one(t).await.unwrap());
            chunks.push(c);
        }
        store.insert_chunks(&chunks).await.unwrap();
        doc.id
    }

    /// A document re-ingested right after its delete gets the deleted
    /// chunks' rowids back (SQLite hands out max(rowid) + 1), and the
    /// vectors must take them again (#1360: CI's watch test re-indexed a
    /// changed file that happened to hold the highest rowids).
    #[tokio::test]
    async fn a_re_ingested_document_reuses_its_rowids() {
        let store = store("sqlite::memory:", 64).await;
        seed(store.as_ref(), Some("a"), &["kept document"]).await;
        for round in 0..3 {
            let id = seed(
                store.as_ref(),
                Some("a"),
                &["first chunk of the latest", "second chunk of the latest"],
            )
            .await;
            assert_eq!(store.count_chunks().await.unwrap(), 3, "round {round}");
            store.delete_document(&id).await.unwrap();
            assert_eq!(store.count_chunks().await.unwrap(), 1, "round {round}");
        }
    }

    /// Connections opening a new file at once — two processes starting, a
    /// pool's connections — all succeed: each switches the file to WAL,
    /// and SQLite answers the losers of that lock "database is locked" at
    /// once (no busy wait while both hold a shared lock), which
    /// `SqliteDocs::connect` retries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_connects_to_a_new_file_all_succeed() {
        for _ in 0..30 {
            let dir =
                std::env::temp_dir().join(format!("rag-sqlite-busy-{}", crate::model::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            let url = format!("sqlite://{}", dir.join("busy.db").display());
            let opens = (0..8).map(|_| {
                let url = url.clone();
                tokio::spawn(async move { SqliteDocs::connect(&url).await.map(|_| ()) })
            });
            for open in opens.collect::<Vec<_>>() {
                open.await.unwrap().expect("connected");
            }
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[tokio::test]
    async fn knn_keyword_and_collection_filters_in_the_database() {
        let store = store("sqlite::memory:", 64).await;
        let a = seed(
            store.as_ref(),
            Some("a"),
            &["vector database semantic search", "banana smoothie recipe"],
        )
        .await;
        seed(
            store.as_ref(),
            Some("b"),
            &["vector database for collection b"],
        )
        .await;
        seed(store.as_ref(), None, &["tokio async runtime"]).await;
        assert_eq!(store.count_chunks().await.unwrap(), 4);

        let embedder = HashEmbedder::new(64);
        let q = embedder
            .embed_one("semantic search in a vector database")
            .await
            .unwrap();
        let hits = store.vector_search(&q, 2).await.unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits[0].chunk.text.contains("vector database"));
        let in_a = store
            .vector_search_in(&q, 5, Some(&["a".to_string()]))
            .await
            .unwrap();
        assert!(in_a.iter().all(|h| h.chunk.doc_id == a), "{in_a:?}");
        assert_eq!(in_a.len(), 2);

        let kw = store
            .keyword_search("Vector DATABASE", 5, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kw.len(), 2);
        assert!(kw[0].score > 0.0);
        let kw_b = store
            .keyword_search("vector database", 5, Some(&["b".to_string()]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kw_b.len(), 1);
        assert!(kw_b[0].chunk.text.contains("collection b"));
        // Quotes and operators in a query are only terms.
        let odd = store
            .keyword_search("\"vector\" OR NOT( database*", 5, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(odd.len(), 2);

        // Deleting a document takes its chunks, FTS rows and vectors.
        store.delete_document(&a).await.unwrap();
        assert_eq!(store.count_chunks().await.unwrap(), 2);
        assert!(store
            .vector_search_in(&q, 5, Some(&["a".to_string()]))
            .await
            .unwrap()
            .is_empty());
        assert!(store
            .keyword_search("smoothie", 5, None)
            .await
            .unwrap()
            .unwrap()
            .is_empty());
        store.clear().await.unwrap();
        assert!(store.vector_search(&q, 2).await.unwrap().is_empty());
    }

    /// Two migrations of one database at once — two processes opening it
    /// first, two tests sharing a file — both succeed: each runs in one
    /// write transaction, so the second finds the schema the first made. A database from before `collection_id` takes
    /// the `ALTER` path, a new one creates the column with the table.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_migrations_of_one_database_both_succeed() {
        for round in 0..20 {
            let dir =
                std::env::temp_dir().join(format!("rag-sqlite-race-{}", crate::model::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            let url = format!("sqlite://{}", dir.join("race.db").display());
            if round % 2 == 0 {
                let old = SqliteDocs::connect(&url).await.unwrap();
                sqlx::query(
                    "CREATE TABLE documents (id TEXT PRIMARY KEY, source_uri TEXT NOT NULL,
                        title TEXT NOT NULL, hash TEXT NOT NULL,
                        metadata TEXT NOT NULL DEFAULT 'null', created_at TEXT NOT NULL)",
                )
                .execute(old.pool())
                .await
                .unwrap();
                old.pool().close().await;
            }
            let (a, b) = tokio::join!(SqliteDocs::connect(&url), SqliteDocs::connect(&url));
            let (a, b) = (a.unwrap(), b.unwrap());
            let (ra, rb) = tokio::join!(a.migrate(), b.migrate());
            ra.unwrap();
            rb.unwrap();
            // The vector index's migration races the same way.
            let (va, vb) = (
                SqliteVec::new(a.pool().clone(), 8),
                SqliteVec::new(b.pool().clone(), 8),
            );
            let (ra, rb) = tokio::join!(va.migrate(), vb.migrate());
            ra.unwrap();
            rb.unwrap();
            let columns: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pragma_table_info('documents') WHERE name = 'collection_id'",
            )
            .fetch_one(a.pool())
            .await
            .unwrap();
            assert_eq!(columns, 1);
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[tokio::test]
    async fn a_database_from_before_the_split_is_migrated() {
        let dir = std::env::temp_dir().join(format!("rag-sqlite-mig-{}", crate::model::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite://{}", dir.join("old.db").display());
        // The pre-#1360 layout: chunks_vec keyed by the chunks rowid.
        {
            register_sqlite_vec();
            let pool = SqlitePool::connect_with(
                SqliteConnectOptions::from_str(&url)
                    .unwrap()
                    .create_if_missing(true),
            )
            .await
            .unwrap();
            for ddl in [
                "CREATE TABLE documents (id TEXT PRIMARY KEY, source_uri TEXT NOT NULL,
                    title TEXT NOT NULL, hash TEXT NOT NULL,
                    metadata TEXT NOT NULL DEFAULT 'null', created_at TEXT NOT NULL)",
                "CREATE TABLE chunks (id TEXT PRIMARY KEY, doc_id TEXT NOT NULL,
                    ordinal INTEGER NOT NULL, text TEXT NOT NULL,
                    token_count INTEGER NOT NULL, metadata TEXT NOT NULL DEFAULT 'null')",
                "CREATE VIRTUAL TABLE chunks_vec USING vec0(embedding float[64] distance_metric=cosine)",
                "INSERT INTO documents VALUES ('d1', 'mem://x', 'X', 'h', 'null', 't')",
                "INSERT INTO chunks VALUES ('c1', 'd1', 0, 'legacy vector database text', 0, 'null')",
            ] {
                sqlx::query(ddl).execute(&pool).await.unwrap();
            }
            let emb = HashEmbedder::new(64)
                .embed_one("legacy vector database text")
                .await
                .unwrap();
            sqlx::query("INSERT INTO chunks_vec (rowid, embedding) VALUES (1, ?1)")
                .bind(math::to_bytes(&emb))
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }
        let store = store(&url, 64).await;
        let q = HashEmbedder::new(64)
            .embed_one("legacy vector database")
            .await
            .unwrap();
        let hits = store.vector_search(&q, 1).await.unwrap();
        assert_eq!(hits[0].chunk.id, "c1");
        let kw = store
            .keyword_search("legacy", 3, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kw.len(), 1);
        // Another dimension is refused, not silently mixed.
        let other = RagConfig {
            database_url: url.clone(),
            embed_dim: 32,
            ..RagConfig::default()
        };
        assert!(crate::store::open(&other).await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
