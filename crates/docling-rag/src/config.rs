//! Configuration, loaded from the process environment (and a `.env` file).
//!
//! Every knob has a documented default so the crate runs out of the box with the
//! offline-friendly stack (bundled SQLite + Ollama). See `.env.example` at the
//! repo root for the full list.

use crate::model::RetrievalMode;
use crate::{RagError, Result};
use std::str::FromStr;

/// The LLM endpoint when none is configured: OpenRouter, which needs a key.
pub const DEFAULT_LLM_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Which database backend backs the [`crate::store::VectorStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbBackend {
    /// Bundled SQLite (default, zero external services).
    Sqlite,
    /// PostgreSQL (+ pgvector). Requires the `postgres` cargo feature.
    Postgres,
    /// Pure in-memory store — never persisted; used by tests and quick evals.
    Memory,
    /// MongoDB (documents, chunks, server state; a text index for keyword
    /// search). Requires the `mongodb` cargo feature.
    Mongodb,
}

/// Where embeddings live (`RAG_VECTOR_BACKEND`, #1360).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorBackend {
    /// The document store's own: sqlite-vec for SQLite, pgvector for
    /// Postgres, Atlas Vector Search for MongoDB, memory for memory.
    Auto,
    /// sqlite-vec, in the SQLite database.
    SqliteVec,
    /// pgvector, in the Postgres database.
    PgVector,
    /// MongoDB Atlas Vector Search, in the MongoDB database.
    MongoAtlas,
    /// Pinecone (`PINECONE_API_KEY`, `PINECONE_INDEX_HOST`). Requires the
    /// `pinecone` cargo feature.
    Pinecone,
    /// In process memory, never persisted.
    Memory,
}

impl VectorBackend {
    /// The concrete backend for a document store.
    pub fn resolve(self, db: DbBackend) -> Result<VectorBackend> {
        Ok(match self {
            VectorBackend::Auto => match db {
                DbBackend::Sqlite => VectorBackend::SqliteVec,
                DbBackend::Postgres => VectorBackend::PgVector,
                DbBackend::Mongodb => VectorBackend::MongoAtlas,
                DbBackend::Memory => VectorBackend::Memory,
            },
            other => other,
        })
    }

    /// The `RAG_VECTOR_BACKEND` spelling.
    pub fn name(self) -> &'static str {
        match self {
            VectorBackend::Auto => "auto",
            VectorBackend::SqliteVec => "sqlite-vec",
            VectorBackend::PgVector => "pgvector",
            VectorBackend::MongoAtlas => "atlas",
            VectorBackend::Pinecone => "pinecone",
            VectorBackend::Memory => "memory",
        }
    }
}

/// Where keyword search runs (`RAG_KEYWORD_SEARCH`, #1360).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeywordSearch {
    /// In the document store (SQLite FTS5, Postgres `tsvector`, a MongoDB
    /// text index): nothing held in memory, scales with the database.
    /// The default; the memory store falls back to the in-memory index.
    Database,
    /// Okapi BM25 over an index of every chunk held in memory — identical
    /// scores on every backend, for small corpora and evaluation.
    Memory,
}

/// Which embedding provider produces vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedProvider {
    /// Ollama HTTP API (default; e.g. `bge-m3`, 1024-dim).
    Ollama,
    /// Google Gemini embeddings (`gemini-embedding-001`, truncated to `dim`).
    Gemini,
    /// Local ONNX model. Requires the `onnx-embed` cargo feature.
    Onnx,
    /// Any OpenAI-compatible `/v1/embeddings` endpoint: OpenAI, Ollama's
    /// `/v1`, vLLM, Text Embeddings Inference, LM Studio, … (#1360).
    OpenAi,
    /// Deterministic hashing embedder — no network, used for offline tests/eval.
    Hash,
}

/// Which document source feeds the ingestion pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// A local directory (works over any FUSE / network mount).
    Folder,
    /// FTP. Requires the `remote-sources` cargo feature.
    Ftp,
    /// SFTP. Requires the `remote-sources` cargo feature.
    Sftp,
}

/// Which message queue drives async ingestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueKind {
    /// In-process tokio channel (default).
    Memory,
    /// RabbitMQ (AMQP). Requires the `rabbitmq` cargo feature.
    RabbitMq,
    /// Redis pub/sub. Requires the `redis` cargo feature.
    Redis,
}

/// The fully-resolved configuration for a RAG session.
#[derive(Debug, Clone)]
pub struct RagConfig {
    // --- database ---
    pub db_backend: DbBackend,
    pub database_url: String,
    /// Where embeddings live (`RAG_VECTOR_BACKEND`, default the database's own).
    pub vector_backend: VectorBackend,
    /// Where keyword search runs (`RAG_KEYWORD_SEARCH`, default the database).
    pub keyword_search: KeywordSearch,
    /// MongoDB database name (`RAG_MONGODB_DATABASE`, default `docling_rag`).
    pub mongodb_database: String,
    /// Atlas Vector Search index name (`RAG_ATLAS_INDEX`, default `chunk_vectors`).
    pub atlas_index: String,
    /// `PINECONE_API_KEY`.
    pub pinecone_api_key: Option<String>,
    /// `PINECONE_INDEX_HOST`: the index's data-plane host
    /// (`https://<index>-<project>.svc.<region>.pinecone.io`).
    pub pinecone_host: Option<String>,
    /// `PINECONE_NAMESPACE` (default `docling-rag`).
    pub pinecone_namespace: String,

    // --- embedding ---
    pub embed_provider: EmbedProvider,
    pub embed_model: String,
    pub embed_dim: usize,
    pub ollama_base_url: String,
    pub gemini_api_key: Option<String>,
    pub gemini_model: String,
    pub embed_onnx_path: String,
    pub embed_tokenizer_path: String,
    /// The OpenAI-compatible embeddings endpoint (`RAG_EMBED_BASE_URL`,
    /// default `https://api.openai.com/v1`).
    pub embed_base_url: String,
    /// Its key (`RAG_EMBED_API_KEY`, or `OPENAI_API_KEY`); none for a local
    /// server.
    pub embed_api_key: Option<String>,
    /// Texts per embeddings request (`RAG_EMBED_BATCH`, default 64).
    pub embed_batch: usize,

    // --- Google Drive collections (#1361) ---
    /// The address browsers reach this server at (`RAG_PUBLIC_URL`): the
    /// Google OAuth redirect is `{public_url}/oauth/callback`. Unset, it is
    /// `http://{http_addr}`.
    pub public_url: Option<String>,
    /// The Google OAuth client (`RAG_GOOGLE_CLIENT_ID`,
    /// `RAG_GOOGLE_CLIENT_SECRET`) the "Connect Google Drive" flow uses.
    pub google_client_id: Option<String>,
    pub google_client_secret: Option<String>,
    /// Drive files larger than this are skipped and reported
    /// (`RAG_GDRIVE_MAX_FILE_MB`, default 100).
    pub gdrive_max_file_mb: u64,
    /// Google's endpoints (`RAG_GOOGLE_API_URL` = `https://www.googleapis.com`,
    /// `RAG_GOOGLE_TOKEN_URL`, `RAG_GOOGLE_AUTH_URL`): overridable for a
    /// proxy or a test double.
    pub google_api_url: String,
    pub google_token_url: String,
    pub google_auth_url: String,

    // --- llm (any OpenAI-compatible `/chat/completions`) ---
    /// `RAG_LLM_API_KEY` (or `OPENROUTER_API_KEY`). A local server (Ollama,
    /// vLLM) needs none — see [`RagConfig::llm_configured`].
    pub openrouter_api_key: Option<String>,
    /// `RAG_LLM_BASE_URL` (or `OPENROUTER_BASE_URL`), default OpenRouter.
    pub openrouter_base_url: String,
    pub llm_model: String,

    // --- OCR ---
    /// OCR recognition language (`RAG_OCR_LANG`): `en` (default — English
    /// PP-OCRv3, docling-pdf's own default) or `ch` (the multilingual
    /// conformance-validated model; weak Latin word spacing). Maps onto
    /// docling-pdf's `DOCLING_RS_OCR_LANG` — explicit `DOCLING_OCR_*` env
    /// overrides always win.
    pub ocr_lang: OcrLang,

    // --- PDF conversion ---
    /// Pages a PDF is converted in at a time (`RAG_PDF_WINDOW_PAGES`,
    /// default 25; `0` = the whole document in one streaming pass). After
    /// each window the document's chunks are stored with a checkpoint, so
    /// an ingest interrupted by a restart resumes at the next window
    /// instead of page 1.
    pub pdf_window_pages: usize,
    /// Page workers converting a PDF in parallel (`RAG_PDF_WORKERS`);
    /// unset = docling's own sizing (about half the cores on the CPU, one
    /// under a CUDA-class GPU). Forwarded as `DOCLING_RS_PDF_WORKERS`.
    pub pdf_workers: Option<usize>,

    // --- chunking ---
    pub chunker: ChunkerKind,
    pub chunk_size: usize,
    pub chunk_overlap: f32,
    pub chunk_unit: ChunkUnit,
    /// Path to a HuggingFace `tokenizer.json` for the `hybrid` chunker's token
    /// counts (`RAG_CHUNK_TOKENIZER`). Required when `chunker = hybrid`.
    pub chunk_tokenizer: Option<String>,

    // --- retrieval ---
    pub retrieval_mode: RetrievalMode,
    pub top_k: usize,
    pub rrf_k: f32,
    pub multiquery_n: usize,
    /// BM25 term-frequency saturation (`RAG_BM25_K1`, default 1.2).
    pub bm25_k1: f32,
    /// BM25 length normalization (`RAG_BM25_B`, default 0.75).
    pub bm25_b: f32,

    // --- sources ---
    pub source: SourceKind,
    pub source_path: String,
    pub source_url: Option<String>,
    pub source_user: Option<String>,
    pub source_password: Option<String>,
    /// Optional folder to dump each ingested document's converted Markdown into
    /// (for debugging / re-ingestion). `None` disables the dump.
    pub documents_output: Option<String>,

    // --- queue ---
    pub queue: QueueKind,
    pub rabbitmq_url: Option<String>,
    pub redis_url: Option<String>,

    // --- REST API ---
    /// Bind address for `serve` (default `127.0.0.1:8080`).
    pub http_addr: String,
    /// Accepted API keys (comma-separated in `RAG_API_KEYS`). The server refuses
    /// to start with an empty list — auth is fail-closed.
    pub api_keys: Vec<String>,
}

/// OCR recognition language (`RAG_OCR_LANG`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OcrLang {
    /// ch_PP-OCRv3 — multilingual; what docling conformance is measured with.
    Ch,
    /// en_PP-OCRv3 (default) — English-only, proper Latin word spacing.
    En,
}

/// `RAG_PDF_WORKERS` / `ingest.pdf_workers`: 1..=64.
pub(crate) fn parse_pdf_workers(s: &str) -> Result<usize> {
    s.trim()
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=64).contains(n))
        .ok_or_else(|| RagError::config(format!("RAG_PDF_WORKERS={s:?} must be 1..=64")))
}

fn parse_ocr_lang(s: &str) -> Result<OcrLang> {
    // The engine's own spellings (#388): `en`/`ch` plus BCP-47 tags for
    // either language (`en-US`, `zh-Hans`, `iso:zh-CN`).
    if s.trim().is_empty() {
        return Ok(OcrLang::En);
    }
    match docling::OcrLang::parse(s) {
        Some(docling::OcrLang::Ch) => Ok(OcrLang::Ch),
        Some(docling::OcrLang::En) => Ok(OcrLang::En),
        None => Err(RagError::config(format!(
            "RAG_OCR_LANG={:?} is not supported ({})",
            s.trim(),
            docling::OcrLang::ACCEPTED
        ))),
    }
}

/// Which chunker ingestion runs (`RAG_CHUNKER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkerKind {
    /// The Markdown sliding-window chunker (`chunk_size`/`chunk_overlap`/
    /// `chunk_unit`), streaming — chunks pages while later pages still convert.
    /// Default.
    Window,
    /// docling's structure-driven `HierarchicalChunker`: one chunk per document
    /// item with its heading path (buffered — needs the whole document).
    Hierarchical,
    /// docling's `HybridChunker`: hierarchical chunks refined against a real
    /// tokenizer budget (`chunk_size` tokens, `chunk_tokenizer` counts them).
    Hybrid,
}

/// The unit used to measure chunk size / overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkUnit {
    /// Whitespace-delimited words (fast, no tokenizer). Default.
    Word,
    /// Approximate subword tokens (`chars/4` heuristic — no tokenizer dependency).
    Token,
}

impl RagConfig {
    /// The address browsers reach the server at ([`Self::public_url`], else
    /// `http://{http_addr}`), without a trailing slash.
    pub fn public_base_url(&self) -> String {
        match &self.public_url {
            Some(u) => u.clone(),
            None => format!("http://{}", self.http_addr),
        }
    }
}

impl Default for RagConfig {
    fn default() -> Self {
        RagConfig {
            db_backend: DbBackend::Sqlite,
            database_url: "sqlite://data/rag.db".to_string(),
            vector_backend: VectorBackend::Auto,
            keyword_search: KeywordSearch::Database,
            mongodb_database: "docling_rag".to_string(),
            atlas_index: "chunk_vectors".to_string(),
            pinecone_api_key: None,
            pinecone_host: None,
            pinecone_namespace: "docling-rag".to_string(),
            embed_provider: EmbedProvider::Ollama,
            embed_model: "bge-m3".to_string(),
            embed_dim: 1024,
            ollama_base_url: "http://localhost:11434".to_string(),
            gemini_api_key: None,
            gemini_model: "gemini-embedding-001".to_string(),
            embed_onnx_path: ".models/embed/bge-m3.onnx".to_string(),
            embed_tokenizer_path: ".models/embed/tokenizer.json".to_string(),
            embed_base_url: "https://api.openai.com/v1".to_string(),
            embed_api_key: None,
            embed_batch: 64,
            public_url: None,
            google_client_id: None,
            google_client_secret: None,
            gdrive_max_file_mb: 100,
            google_api_url: "https://www.googleapis.com".to_string(),
            google_token_url: "https://oauth2.googleapis.com/token".to_string(),
            google_auth_url: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
            openrouter_api_key: None,
            openrouter_base_url: DEFAULT_LLM_BASE_URL.to_string(),
            llm_model: "deepseek/deepseek-chat".to_string(),
            ocr_lang: OcrLang::En,
            pdf_window_pages: 25,
            pdf_workers: None,
            chunker: ChunkerKind::Window,
            chunk_size: 300,
            chunk_overlap: 0.05,
            chunk_unit: ChunkUnit::Word,
            chunk_tokenizer: None,
            retrieval_mode: RetrievalMode::Hybrid,
            top_k: 5,
            rrf_k: 60.0,
            multiquery_n: 4,
            bm25_k1: 1.2,
            bm25_b: 0.75,
            source: SourceKind::Folder,
            source_path: "./input".to_string(),
            source_url: None,
            source_user: None,
            source_password: None,
            documents_output: None,
            queue: QueueKind::Memory,
            rabbitmq_url: None,
            redis_url: None,
            http_addr: "127.0.0.1:8080".to_string(),
            api_keys: Vec::new(),
        }
    }
}

impl RagConfig {
    /// Load a `.env` file (if present) then resolve config from the environment.
    ///
    /// Missing keys fall back to the [`Default`] values, so this never fails on an
    /// empty environment; it only errors on an *invalid* value (bad number, unknown
    /// backend name).
    pub fn from_env() -> Result<Self> {
        // Best-effort: a missing .env is not an error.
        let _ = dotenvy::dotenv();
        Self::from_env_inner()
    }

    fn from_env_inner() -> Result<Self> {
        let d = RagConfig::default();
        let cfg = RagConfig {
            db_backend: match env_str("RAG_DB_BACKEND") {
                Some(s) => parse_db_backend(&s)?,
                None => d.db_backend,
            },
            database_url: env_str("RAG_DATABASE_URL").unwrap_or(d.database_url),
            vector_backend: match env_str("RAG_VECTOR_BACKEND") {
                Some(s) => parse_vector_backend(&s)?,
                None => d.vector_backend,
            },
            keyword_search: match env_str("RAG_KEYWORD_SEARCH") {
                Some(s) => parse_keyword_search(&s)?,
                None => d.keyword_search,
            },
            mongodb_database: env_str("RAG_MONGODB_DATABASE").unwrap_or(d.mongodb_database),
            atlas_index: env_str("RAG_ATLAS_INDEX").unwrap_or(d.atlas_index),
            pinecone_api_key: env_str("PINECONE_API_KEY"),
            pinecone_host: env_str("PINECONE_INDEX_HOST"),
            pinecone_namespace: env_str("PINECONE_NAMESPACE").unwrap_or(d.pinecone_namespace),
            embed_provider: match env_str("RAG_EMBED_PROVIDER") {
                Some(s) => parse_embed_provider(&s)?,
                None => d.embed_provider,
            },
            embed_model: env_str("RAG_EMBED_MODEL").unwrap_or(d.embed_model),
            embed_dim: env_parse("RAG_EMBED_DIM", d.embed_dim)?,
            ollama_base_url: env_str("OLLAMA_BASE_URL").unwrap_or(d.ollama_base_url),
            gemini_api_key: env_str("GEMINI_API_KEY"),
            gemini_model: env_str("RAG_GEMINI_MODEL").unwrap_or(d.gemini_model),
            embed_onnx_path: env_str("RAG_EMBED_ONNX_PATH").unwrap_or(d.embed_onnx_path),
            embed_tokenizer_path: env_str("RAG_EMBED_TOKENIZER").unwrap_or(d.embed_tokenizer_path),
            embed_base_url: env_str("RAG_EMBED_BASE_URL").unwrap_or(d.embed_base_url),
            embed_api_key: env_str("RAG_EMBED_API_KEY").or_else(|| env_str("OPENAI_API_KEY")),
            embed_batch: env_parse("RAG_EMBED_BATCH", d.embed_batch)?,
            public_url: env_str("RAG_PUBLIC_URL").map(|u| u.trim_end_matches('/').to_string()),
            google_client_id: env_str("RAG_GOOGLE_CLIENT_ID"),
            google_client_secret: env_str("RAG_GOOGLE_CLIENT_SECRET"),
            gdrive_max_file_mb: env_parse("RAG_GDRIVE_MAX_FILE_MB", d.gdrive_max_file_mb)?,
            google_api_url: env_str("RAG_GOOGLE_API_URL")
                .map(|u| u.trim_end_matches('/').to_string())
                .unwrap_or(d.google_api_url),
            google_token_url: env_str("RAG_GOOGLE_TOKEN_URL").unwrap_or(d.google_token_url),
            google_auth_url: env_str("RAG_GOOGLE_AUTH_URL").unwrap_or(d.google_auth_url),
            openrouter_api_key: env_str("RAG_LLM_API_KEY")
                .or_else(|| env_str("OPENROUTER_API_KEY")),
            openrouter_base_url: env_str("RAG_LLM_BASE_URL")
                .or_else(|| env_str("OPENROUTER_BASE_URL"))
                .unwrap_or(d.openrouter_base_url),
            llm_model: env_str("RAG_LLM_MODEL").unwrap_or(d.llm_model),
            ocr_lang: match env_str("RAG_OCR_LANG") {
                Some(s) => parse_ocr_lang(&s)?,
                None => d.ocr_lang,
            },
            pdf_window_pages: env_parse("RAG_PDF_WINDOW_PAGES", d.pdf_window_pages)?,
            pdf_workers: match env_str("RAG_PDF_WORKERS") {
                Some(s) => Some(parse_pdf_workers(&s)?),
                None => d.pdf_workers,
            },
            chunker: match env_str("RAG_CHUNKER") {
                Some(s) => parse_chunker_kind(&s)?,
                None => d.chunker,
            },
            chunk_size: env_parse("RAG_CHUNK_SIZE", d.chunk_size)?,
            chunk_overlap: env_parse("RAG_CHUNK_OVERLAP", d.chunk_overlap)?,
            chunk_unit: match env_str("RAG_CHUNK_UNIT") {
                Some(s) => parse_chunk_unit(&s)?,
                None => d.chunk_unit,
            },
            chunk_tokenizer: env_str("RAG_CHUNK_TOKENIZER"),
            retrieval_mode: match env_str("RAG_RETRIEVAL_MODE") {
                Some(s) => RetrievalMode::from_str(&s)?,
                None => d.retrieval_mode,
            },
            top_k: env_parse("RAG_TOP_K", d.top_k)?,
            rrf_k: env_parse("RAG_RRF_K", d.rrf_k)?,
            multiquery_n: env_parse("RAG_MULTIQUERY_N", d.multiquery_n)?,
            bm25_k1: env_parse("RAG_BM25_K1", d.bm25_k1)?,
            bm25_b: env_parse("RAG_BM25_B", d.bm25_b)?,
            source: match env_str("RAG_SOURCE") {
                Some(s) => parse_source_kind(&s)?,
                None => d.source,
            },
            source_path: env_str("RAG_SOURCE_PATH").unwrap_or(d.source_path),
            source_url: env_str("RAG_SOURCE_URL"),
            source_user: env_str("RAG_SOURCE_USER"),
            source_password: env_str("RAG_SOURCE_PASSWORD"),
            documents_output: env_str("RAG_DOCUMENTS_OUTPUT"),
            queue: match env_str("RAG_QUEUE") {
                Some(s) => parse_queue_kind(&s)?,
                None => d.queue,
            },
            rabbitmq_url: env_str("RABBITMQ_URL"),
            redis_url: env_str("REDIS_URL"),
            http_addr: env_str("RAG_HTTP_ADDR").unwrap_or(d.http_addr),
            api_keys: env_str("RAG_API_KEYS")
                .map(|s| {
                    s.split(',')
                        .map(|k| k.trim().to_string())
                        .filter(|k| !k.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Whether answers and the LLM-backed retrieval modes are available: a
    /// key is set, or the base URL points somewhere other than OpenRouter (a
    /// local Ollama / vLLM `…/v1` answers without one).
    pub fn llm_configured(&self) -> bool {
        self.openrouter_api_key.is_some()
            || self.openrouter_base_url.trim_end_matches('/') != DEFAULT_LLM_BASE_URL
    }

    /// Sanity-check numeric ranges. Returns the first violation.
    pub fn validate(&self) -> Result<()> {
        if self.embed_dim == 0 {
            return Err(RagError::config("RAG_EMBED_DIM must be > 0"));
        }
        if self.chunk_size == 0 {
            return Err(RagError::config("RAG_CHUNK_SIZE must be > 0"));
        }
        if !(0.0..0.95).contains(&self.chunk_overlap) {
            return Err(RagError::config("RAG_CHUNK_OVERLAP must be in [0.0, 0.95)"));
        }
        if self.chunker == ChunkerKind::Hybrid
            && self.chunk_tokenizer.is_none()
            && !std::path::Path::new(docling::chunker::DEFAULT_TOKENIZER_PATH).exists()
        {
            return Err(RagError::config(format!(
                "RAG_CHUNKER=hybrid needs a HuggingFace tokenizer.json: set RAG_CHUNK_TOKENIZER \
                 or run scripts/install/download_dependencies.sh (populates {})",
                docling::chunker::DEFAULT_TOKENIZER_PATH
            )));
        }
        if self.top_k == 0 {
            return Err(RagError::config("RAG_TOP_K must be > 0"));
        }
        if self.embed_batch == 0 {
            return Err(RagError::config("RAG_EMBED_BATCH must be > 0"));
        }
        Ok(())
    }
}

use docling_core::env::nonempty as env_str;

fn env_parse<T>(key: &str, default: T) -> Result<T>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    match env_str(key) {
        Some(s) => s
            .parse::<T>()
            .map_err(|e| RagError::config(format!("{key}: invalid value '{s}': {e}"))),
        None => Ok(default),
    }
}

pub(crate) fn parse_db_backend(s: &str) -> Result<DbBackend> {
    match s.to_ascii_lowercase().as_str() {
        "sqlite" => Ok(DbBackend::Sqlite),
        "postgres" | "postgresql" | "pg" => Ok(DbBackend::Postgres),
        "memory" | "mem" | "inmemory" => Ok(DbBackend::Memory),
        "mongodb" | "mongo" => Ok(DbBackend::Mongodb),
        other => Err(RagError::config(format!(
            "unknown RAG_DB_BACKEND '{other}'"
        ))),
    }
}

fn parse_embed_provider(s: &str) -> Result<EmbedProvider> {
    match s.to_ascii_lowercase().as_str() {
        "ollama" => Ok(EmbedProvider::Ollama),
        "gemini" | "google" => Ok(EmbedProvider::Gemini),
        "onnx" | "local" => Ok(EmbedProvider::Onnx),
        "hash" | "test" | "fake" => Ok(EmbedProvider::Hash),
        "openai" | "openai-compatible" | "oai" => Ok(EmbedProvider::OpenAi),
        other => Err(RagError::config(format!(
            "unknown RAG_EMBED_PROVIDER '{other}'"
        ))),
    }
}

pub(crate) fn parse_vector_backend(s: &str) -> Result<VectorBackend> {
    match s.to_ascii_lowercase().as_str() {
        "auto" | "" => Ok(VectorBackend::Auto),
        "sqlite-vec" | "sqlite_vec" | "sqlite" => Ok(VectorBackend::SqliteVec),
        "pgvector" | "postgres" | "pg" => Ok(VectorBackend::PgVector),
        "atlas" | "mongodb" | "mongo" | "mongodb-atlas" => Ok(VectorBackend::MongoAtlas),
        "pinecone" => Ok(VectorBackend::Pinecone),
        "memory" | "mem" => Ok(VectorBackend::Memory),
        other => Err(RagError::config(format!(
            "unknown RAG_VECTOR_BACKEND '{other}' (auto, sqlite-vec, pgvector, atlas, pinecone, memory)"
        ))),
    }
}

fn parse_keyword_search(s: &str) -> Result<KeywordSearch> {
    match s.to_ascii_lowercase().as_str() {
        "database" | "db" | "auto" => Ok(KeywordSearch::Database),
        "memory" | "bm25" | "mem" => Ok(KeywordSearch::Memory),
        other => Err(RagError::config(format!(
            "unknown RAG_KEYWORD_SEARCH '{other}' (database, memory)"
        ))),
    }
}

fn parse_chunker_kind(s: &str) -> Result<ChunkerKind> {
    match s.to_ascii_lowercase().as_str() {
        "window" => Ok(ChunkerKind::Window),
        "hierarchical" => Ok(ChunkerKind::Hierarchical),
        "hybrid" => Ok(ChunkerKind::Hybrid),
        other => Err(RagError::config(format!(
            "unknown RAG_CHUNKER '{other}' (expected: window, hierarchical, hybrid)"
        ))),
    }
}

fn parse_chunk_unit(s: &str) -> Result<ChunkUnit> {
    match s.to_ascii_lowercase().as_str() {
        "word" | "words" => Ok(ChunkUnit::Word),
        "token" | "tokens" => Ok(ChunkUnit::Token),
        other => Err(RagError::config(format!(
            "unknown RAG_CHUNK_UNIT '{other}'"
        ))),
    }
}

fn parse_source_kind(s: &str) -> Result<SourceKind> {
    match s.to_ascii_lowercase().as_str() {
        "folder" | "dir" | "directory" | "local" => Ok(SourceKind::Folder),
        "ftp" => Ok(SourceKind::Ftp),
        "sftp" => Ok(SourceKind::Sftp),
        other => Err(RagError::config(format!("unknown RAG_SOURCE '{other}'"))),
    }
}

fn parse_queue_kind(s: &str) -> Result<QueueKind> {
    match s.to_ascii_lowercase().as_str() {
        "memory" | "mem" | "inproc" => Ok(QueueKind::Memory),
        "rabbitmq" | "amqp" | "rabbit" => Ok(QueueKind::RabbitMq),
        "redis" => Ok(QueueKind::Redis),
        other => Err(RagError::config(format!("unknown RAG_QUEUE '{other}'"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_lang_parses_and_rejects_unknown() {
        assert_eq!(parse_ocr_lang("").unwrap(), OcrLang::En);
        assert_eq!(parse_ocr_lang("ch").unwrap(), OcrLang::Ch);
        assert_eq!(parse_ocr_lang(" EN ").unwrap(), OcrLang::En);
        assert_eq!(parse_ocr_lang("zh-Hans").unwrap(), OcrLang::Ch);
        assert_eq!(parse_ocr_lang("en-US").unwrap(), OcrLang::En);
        assert!(parse_ocr_lang("de").is_err());
    }

    #[test]
    fn defaults_are_valid_and_match_spec() {
        let c = RagConfig::default();
        c.validate().unwrap();
        assert_eq!(c.chunk_size, 300);
        assert!((c.chunk_overlap - 0.05).abs() < 1e-6);
        assert_eq!(c.embed_dim, 1024);
        assert_eq!(c.embed_model, "bge-m3");
        assert_eq!(c.llm_model, "deepseek/deepseek-chat");
        assert_eq!(c.retrieval_mode, RetrievalMode::Hybrid);
    }

    #[test]
    fn validate_rejects_bad_overlap() {
        let c = RagConfig {
            chunk_overlap: 0.99,
            ..Default::default()
        };
        assert!(c.validate().is_err());
        let c = RagConfig {
            chunk_size: 0,
            ..Default::default()
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn backend_parsers() {
        assert_eq!(parse_db_backend("Postgres").unwrap(), DbBackend::Postgres);
        assert_eq!(parse_embed_provider("HASH").unwrap(), EmbedProvider::Hash);
        assert_eq!(parse_queue_kind("amqp").unwrap(), QueueKind::RabbitMq);
        assert!(parse_source_kind("carrier-pigeon").is_err());
    }
}
