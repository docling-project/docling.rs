//! End-to-end orchestration: ingestion (source → convert → chunk → embed → store)
//! and querying (retrieve → optional LLM answer synthesis).

use crate::chunk::{Chunker, ChunkerState};
use crate::embed::{self, Embedder};
use crate::llm::{self, ChatModel, Message};
use crate::metrics::{self, ProcessingMetrics, Timings};
use crate::model::{content_hash, Document, RetrievalMode, Scored};
use crate::retrieve::Retriever;
use crate::source::{self, DocumentSource, SourceRef};
use crate::store::{self, VectorStore};
use crate::{RagConfig, RagError, Result};
use docling::{DocumentConverter, InputFormat, SourceDocument};
use std::collections::HashMap;
use std::sync::Arc;

/// A fully-wired RAG pipeline built from a [`RagConfig`].
#[derive(Clone)]
pub struct Pipeline {
    cfg: RagConfig,
    source: Arc<dyn DocumentSource>,
    embedder: Arc<dyn Embedder>,
    store: Arc<dyn VectorStore>,
    chat: Option<Arc<dyn ChatModel>>,
    chunker: Chunker,
    /// Keyword index shared by every retriever this pipeline hands out.
    bm25_cache: Arc<crate::retrieve::bm25::Bm25Cache>,
    /// The Markdown converted so far of the documents being ingested, by
    /// document id: what the web app shows of a document still converting
    /// (its stored Markdown is written when it is done).
    partial: Partial,
    /// The PDF/OCR models, loaded once and shared by every windowed PDF
    /// ingest (concurrent ones take turns per window).
    warm: docling::WarmPipeline,
}

/// Documents' Markdown so far, by id.
type Partial = Arc<std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<String>>>>>;

/// Removes a document's partial Markdown when its ingest ends, however it
/// ends.
struct PartialGuard {
    map: Partial,
    id: String,
    buf: Arc<std::sync::Mutex<String>>,
}

impl PartialGuard {
    fn new(map: &Partial, id: &str) -> Self {
        let buf = Arc::new(std::sync::Mutex::new(String::new()));
        map.lock().unwrap().insert(id.to_string(), buf.clone());
        PartialGuard {
            map: map.clone(),
            id: id.to_string(),
            buf,
        }
    }

    fn push(&self, piece: &str) {
        self.buf.lock().unwrap().push_str(piece);
    }

    /// The Markdown so far (a checkpoint stores it).
    fn text(&self) -> String {
        self.buf.lock().unwrap().clone()
    }

    /// Whether the Markdown so far ends a block (what the next window's
    /// Markdown needs in front of it).
    fn separator(&self) -> &'static str {
        let buf = self.buf.lock().unwrap();
        if buf.is_empty() || buf.ends_with("\n\n") {
            ""
        } else if buf.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        }
    }

    /// The whole Markdown, once converted.
    fn take(&self) -> String {
        std::mem::take(&mut *self.buf.lock().unwrap())
    }
}

impl Drop for PartialGuard {
    fn drop(&mut self) {
        self.map.lock().unwrap().remove(&self.id);
    }
}

/// Texts per embedding request while ingesting (see `spawn_embed_worker`).
const EMBED_STEP: usize = 16;

/// Version of the [`Checkpoint`] layout; another one is not resumed.
const CHECKPOINT_VERSION: u32 = 1;

/// How far a windowed PDF ingest got: stored on the pending document's row
/// (`metadata.checkpoint`, its Markdown so far beside it in
/// `metadata.markdown`) each time a window's chunks are all stored, so an
/// ingest a restart interrupted resumes after `pages_done` instead of at
/// page 1. Written only after the chunks it counts, so the stored chunks
/// of a checkpointed document are exactly its first `chunks` ordinals.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Checkpoint {
    v: u32,
    pages_done: usize,
    pages_total: usize,
    /// Chunks stored (the next ordinal).
    chunks: usize,
    /// The embedder and chunker the stored chunks came from: resuming under
    /// others would mix vector spaces or chunk boundaries.
    embedder: String,
    chunker: String,
    /// The conversion switches the pages so far were converted with.
    #[serde(default)]
    convert: String,
    chunker_state: ChunkerState,
    // The busy times and words so far, so the finished document's metrics
    // cover the whole conversion, not the last session's part of it.
    parse_secs: f64,
    chunk_secs: f64,
    embed_secs: f64,
    embedded_words: usize,
}

/// A checkpoint and the Markdown it covers, to resume from.
struct Resume {
    doc: Document,
    checkpoint: Checkpoint,
    markdown: String,
}

/// What the embed worker is handed.
enum Work {
    /// Chunks to embed and store.
    Chunks(Vec<crate::model::Chunk>),
    /// Every chunk sent so far is cut: store them, then the checkpoint.
    Checkpoint(Box<WindowDone>),
    /// The last chunk is sent: store whatever is held.
    Finish,
}

/// The chunking side of a checkpoint (the worker adds its own side).
struct WindowDone {
    pages_done: usize,
    chunker_state: ChunkerState,
    markdown: String,
    parse_secs: f64,
    chunk_secs: f64,
}

/// A worker that holds chunks until a checkpoint (or the finish) instead
/// of storing each batch: a crash between two checkpoints then leaves no
/// chunk the checkpoint does not count.
struct Hold {
    /// The pending document row the checkpoints are written to.
    doc: Document,
    base: Checkpoint,
}

/// What happened to one document during ingestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    /// Ingested; carries the number of chunks stored.
    Ingested(usize),
    /// Skipped because an identical document (same hash) was already stored.
    Skipped,
}

/// Aggregate ingestion result over a whole source.
#[derive(Debug, Clone, Default)]
pub struct IngestReport {
    pub documents_ingested: usize,
    pub documents_skipped: usize,
    pub documents_failed: usize,
    pub chunks_added: usize,
}

/// Where one document's ingest stands, for [`IngestContext::progress`].
///
/// The stages overlap (pages are chunked and embedded while later pages
/// convert), so `stage` names the one still holding the document up:
/// `parsing` until the converter is done, `chunking` until every chunk is
/// cut, `embedding` until every chunk is stored. `percent` weighs parsing
/// (by pages, for a PDF) and embedding (by chunks) half each, and stays
/// under 100: the document is indexed when its `document.indexed` event
/// says so.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Progress {
    pub stage: &'static str,
    /// The document being written (its row exists from the start).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<String>,
    /// Pages converted so far, and of how many (a PDF).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages_done: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages_total: Option<usize>,
    /// Chunks embedded and stored so far, and of how many (known once
    /// chunking is over).
    pub chunks: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunks_total: Option<usize>,
    pub percent: u8,
}

/// One ingest's progress as its stages advance; reported through the
/// context's callback on every change.
struct Tracker {
    ctx: IngestContext,
    state: std::sync::Mutex<Progress>,
    parsed: std::sync::atomic::AtomicBool,
}

impl Tracker {
    fn new(ctx: &IngestContext, doc_id: &str) -> Arc<Self> {
        Arc::new(Tracker {
            ctx: ctx.clone(),
            state: std::sync::Mutex::new(Progress {
                stage: "parsing",
                doc_id: Some(doc_id.to_string()),
                ..Default::default()
            }),
            parsed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn update(&self, f: impl FnOnce(&mut Progress, bool)) {
        if self.ctx.progress.is_none() {
            return;
        }
        let snapshot = {
            let mut p = self.state.lock().unwrap();
            let parsed = self.parsed.load(std::sync::atomic::Ordering::Relaxed);
            f(&mut p, parsed);
            p.stage = if !parsed {
                "parsing"
            } else if p.chunks_total.is_none() {
                "chunking"
            } else {
                "embedding"
            };
            let parse = if parsed {
                1.0
            } else {
                match (p.pages_done, p.pages_total) {
                    (Some(d), Some(t)) if t > 0 => d.min(t) as f64 / t as f64,
                    _ => 0.0,
                }
            };
            let embed = match p.chunks_total {
                Some(0) => 1.0,
                Some(t) => p.chunks.min(t) as f64 / t as f64,
                None => 0.0,
            };
            p.percent = ((parse * 50.0 + embed * 50.0) as u8).min(99);
            p.clone()
        };
        self.ctx.report_progress(snapshot);
    }

    fn pages(&self, total: Option<usize>) {
        self.update(|p, _| {
            p.pages_total = total;
            p.pages_done = total.map(|_| 0);
        });
    }

    fn page_done(&self) {
        self.update(|p, _| p.pages_done = p.pages_done.map(|d| d + 1));
    }

    fn set_pages_done(&self, done: usize) {
        self.update(|p, _| p.pages_done = Some(done));
    }

    fn parsed(&self) {
        self.parsed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.update(|p, _| p.pages_done = p.pages_total);
    }

    fn chunked(&self, total: usize) {
        self.update(|p, _| p.chunks_total = Some(total));
    }

    fn embedded(&self, chunks: usize) {
        self.update(|p, _| p.chunks = chunks);
    }
}

/// A progress callback (called from the ingest's tasks).
pub type ProgressFn = Arc<dyn Fn(Progress) + Send + Sync>;

/// What a document is ingested as, beyond its bytes (#1359).
#[derive(Clone, Default)]
pub struct IngestContext {
    /// The watched collection it belongs to.
    pub collection_id: Option<String>,
    /// A link that opens the original (a browser URL), when the source has one.
    pub source_url: Option<String>,
    /// Extra fields merged into the document's metadata (`path`, `size`, …).
    pub extra: serde_json::Map<String, serde_json::Value>,
    /// Index the document even when an identical one is already stored: a
    /// watched file is its own document, and deleting one copy must not take
    /// the other's index with it.
    pub keep_duplicates: bool,
    /// Called as the stages advance.
    pub progress: Option<ProgressFn>,
}

impl IngestContext {
    fn report_progress(&self, p: Progress) {
        if let Some(f) = &self.progress {
            f(p);
        }
    }
}

/// [`Pipeline::ingest_document`]'s result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ingested {
    pub outcome: IngestOutcome,
    /// The stored document: the new one, or the identical one a skip found.
    pub doc_id: Option<String>,
}

/// A synthesized answer plus the chunks it was grounded in.
#[derive(Debug, Clone)]
pub struct Answer {
    pub text: String,
    pub sources: Vec<Scored>,
}

/// Per-ingest conversion switches — docling's optional enrichment models
/// (each needs its model files on disk; see download_dependencies.sh) and a
/// collection's PDF/OCR choices. All off by default = the server's defaults
/// (full layout pipeline, TableFormer on, OCR only where there is no text
/// layer); enrichment multiplies conversion time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConvertOptions {
    /// Classify pictures (chart/logo/…) — `.models/picture_classifier.onnx`.
    pub enrich_pictures: bool,
    /// Transcribe code blocks with the CodeFormula VLM (`--enrich` download).
    pub enrich_code: bool,
    /// Transcribe formulas to LaTeX with the CodeFormula VLM.
    pub enrich_formulas: bool,
    /// The OCR recognizer for scanned pages.
    pub ocr: OcrLanguage,
    /// Skip TableFormer: tables keep the geometric reconstruction alone.
    pub no_table_former: bool,
    /// A PDF with a text layer is read from it alone, no layout model
    /// (flat paragraphs, fast); a scanned one still gets the full pipeline
    /// — docling's text-layer-only mode in its `auto` form.
    pub text_layer_auto: bool,
    /// OCR every PDF page from its image, ignoring the text layer —
    /// docling's `force_full_page_ocr` (layers that exist but lie).
    pub force_ocr: bool,
}

/// The OCR recognizer a conversion reads scanned pages with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OcrLanguage {
    /// The server's (`RAG_OCR_LANG`).
    #[default]
    Server,
    /// PP-OCR's English recognizer.
    En,
    /// PP-OCR's multilingual (Chinese + Latin) recognizer.
    Ch,
    /// Russian + English through Tesseract: the PP-OCR models read no
    /// Cyrillic. The docling-rag images bundle Tesseract with its language
    /// models; elsewhere `tesseract` must be on `PATH` (`DOCLING_TESSERACT`).
    Cyrillic,
    /// Tesseract's Cyrillic *script* model: every Cyrillic language, the
    /// pre-1918 Russian orthography's `і` included (Ukrainian, Belarusian,
    /// old books). No Tesseract model carries `ѣ`; it reads as `ћ`/`ъ`/`б`.
    CyrillicScript,
}

/// The languages `tesseract --list-langs` reports (`DOCLING_TESSERACT`,
/// `DOCLING_RS_TESSDATA_DIR` honored); `None` when it does not run.
/// Cached once it ran: installing language data needs a restart.
pub fn tesseract_langs() -> Option<Vec<String>> {
    static LANGS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    if let Some(l) = LANGS.get() {
        return Some(l.clone());
    }
    let bin = docling_core::env::nonempty("DOCLING_TESSERACT").unwrap_or("tesseract".into());
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("--list-langs");
    if let Some(dir) = docling_core::env::nonempty("DOCLING_RS_TESSDATA_DIR") {
        cmd.arg("--tessdata-dir").arg(dir);
    }
    let out = cmd.output().ok()?;
    // Listed on stdout (older releases: stderr), after a header line.
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let langs: Vec<String> = text
        .lines()
        .filter(|l| !l.contains(' ') && !l.trim().is_empty())
        .map(|l| l.trim().to_string())
        .collect();
    Some(LANGS.get_or_init(|| langs).clone())
}

/// The Cyrillic script model's name: `script/Cyrillic` in tessdata's own
/// layout (the docling-rag images), `Cyrillic` where a distribution
/// package put it beside the languages (Debian's tesseract-ocr-script-cyrl).
fn cyrillic_script_lang() -> String {
    tesseract_langs()
        .and_then(|l| {
            l.into_iter()
                .find(|l| l == "script/Cyrillic" || l == "Cyrillic")
        })
        .unwrap_or_else(|| "script/Cyrillic".into())
}

impl OcrLanguage {
    /// The spelling the collections API uses (`""` = the server's).
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "default" | "server" => Ok(Self::Server),
            "en" | "english" => Ok(Self::En),
            "ch" | "chinese" => Ok(Self::Ch),
            "cyrillic" | "ru" | "rus" => Ok(Self::Cyrillic),
            "cyrillic-old" | "cyrillic-script" | "script/cyrillic" => Ok(Self::CyrillicScript),
            other => Err(RagError::config(format!(
                "unknown OCR language '{other}' (en, ch, cyrillic, cyrillic-old, or empty for \
                 the server's)"
            ))),
        }
    }
}

impl ConvertOptions {
    /// A converter with these switches.
    fn converter(self) -> DocumentConverter {
        let mut c = DocumentConverter::new()
            .do_picture_classification(self.enrich_pictures)
            .do_code_enrichment(self.enrich_code)
            .do_formula_enrichment(self.enrich_formulas)
            .no_table_former(self.no_table_former);
        if self.force_ocr {
            c = c.force_full_page_ocr(true);
        } else if self.text_layer_auto {
            c = c.text_layer_only(docling::TextLayerOnly::Auto);
        }
        match self.ocr {
            OcrLanguage::Server => c,
            OcrLanguage::En => c.ocr_lang("en"),
            OcrLanguage::Ch => c.ocr_lang("ch"),
            OcrLanguage::Cyrillic => c.ocr_engine("tesseract").ocr_lang("rus+eng"),
            OcrLanguage::CyrillicScript => {
                c.ocr_engine("tesseract").ocr_lang(cyrillic_script_lang())
            }
        }
    }

    /// What a checkpoint taken under these options must match to resume.
    fn signature(self) -> String {
        format!("{self:?}")
    }
}

/// What the overlapped parse/chunk/embed stages produced for one document.
/// Phase seconds are busy time (the stages overlap on the wall clock).
struct StagedOutcome {
    pages: Option<usize>,
    parse_secs: f64,
    chunk_secs: f64,
    embed_secs: f64,
    embedded_words: usize,
    chunks: usize,
    markdown: String,
}

impl Pipeline {
    /// Build every component from config. The LLM client is created only if
    /// `OPENROUTER_API_KEY` is set (LLM-backed modes error otherwise).
    pub async fn from_config(cfg: &RagConfig) -> Result<Self> {
        let store = store::from_config(cfg).await?;
        Self::with_store(cfg, store)
    }

    /// Build every component but the store, which is given (already
    /// migrated) — how the server shares one database between the pipeline
    /// and its own state ([`crate::store::open`]).
    pub fn with_store(cfg: &RagConfig, store: Arc<dyn VectorStore>) -> Result<Self> {
        Self::build(cfg, store, None)
    }

    /// [`Self::with_store`] reusing `embedder` when given (one already
    /// built for the same embedding configuration).
    fn build(
        cfg: &RagConfig,
        store: Arc<dyn VectorStore>,
        embedder: Option<Arc<dyn Embedder>>,
    ) -> Result<Self> {
        // RAG_OCR_LANG maps onto docling-pdf's own language selector
        // (English is both defaults, so only `ch` needs forwarding) —
        // resolved once per process at first PDF use; explicit
        // DOCLING_RS_OCR_LANG / DOCLING_OCR_* env always wins.
        if cfg.ocr_lang == crate::config::OcrLang::Ch
            && docling_core::env::nonempty("DOCLING_RS_OCR_LANG").is_none()
        {
            std::env::set_var("DOCLING_RS_OCR_LANG", "ch");
        }
        apply_pdf_workers(cfg.pdf_workers);
        let source = source::from_config(cfg)?;
        let embedder = match embedder {
            Some(e) => e,
            None => {
                Arc::new(embed::CachedEmbedder::new(embed::from_config(cfg)?)) as Arc<dyn Embedder>
            }
        };
        let chat = if cfg.llm_configured() {
            Some(llm::from_config(cfg)?)
        } else {
            None
        };
        let chunker = Chunker::from_config(cfg);
        Ok(Pipeline {
            cfg: cfg.clone(),
            source,
            embedder,
            store,
            chat,
            chunker,
            bm25_cache: Arc::new(crate::retrieve::bm25::Bm25Cache::new()),
            partial: Arc::default(),
            warm: docling::WarmPipeline::new(),
        })
    }

    /// This pipeline under a changed configuration: the same store and
    /// keyword index, the embedder, LLM, chunker and source rebuilt — how
    /// settings changed at run time take effect (#1359). The store's
    /// backend, URL and embedding dimension cannot change this way.
    pub fn reconfigured(&self, cfg: &RagConfig) -> Result<Self> {
        // The same embedding configuration keeps its embedder: a local
        // model is not loaded again because the LLM's key changed.
        let keep =
            (embed::signature(cfg) == embed::signature(&self.cfg)).then(|| self.embedder.clone());
        let mut p = Self::build(cfg, self.store.clone(), keep)?;
        p.bm25_cache = self.bm25_cache.clone();
        p.partial = self.partial.clone();
        p.warm = self.warm.clone();
        Ok(p)
    }

    /// The Markdown converted so far of a document being ingested (a PDF
    /// streams it page by page); `None` once it is done or for one that is
    /// not being ingested.
    pub fn partial_markdown(&self, doc_id: &str) -> Option<String> {
        let buf = self.partial.lock().unwrap().get(doc_id).cloned()?;
        let text = buf.lock().unwrap().clone();
        Some(text)
    }

    /// The embedder in force (shared; a local model is loaded once).
    pub fn embedder(&self) -> &Arc<dyn Embedder> {
        &self.embedder
    }

    /// The embedder's identity (`ollama:bge-m3`, …): vectors of two
    /// identities must not share an index.
    pub fn embedder_id(&self) -> String {
        self.embedder.id().to_string()
    }

    /// The underlying store (for counts, admin, tests).
    pub fn store(&self) -> &Arc<dyn VectorStore> {
        &self.store
    }

    /// The resolved configuration this pipeline was built from.
    /// Whether answer synthesis (and the LLM-backed query rewrites) is
    /// available ([`RagConfig::llm_configured`]). The UI reads this
    /// from `/health` to explain a missing answer instead of offering a
    /// checkbox that can only fail.
    pub fn has_llm(&self) -> bool {
        self.chat.is_some()
    }

    pub fn config(&self) -> &RagConfig {
        &self.cfg
    }

    /// A retriever over this pipeline's store/embedder/LLM.
    ///
    /// Every retriever shares this pipeline's keyword index, so the BM25 corpus
    /// is tokenized once and reused across searches (and across API requests)
    /// until an ingest invalidates it.
    pub fn retriever(&self) -> Retriever {
        Retriever::new(self.store.clone(), self.embedder.clone(), self.chat.clone())
            .with_rrf_k(self.cfg.rrf_k)
            .with_multiquery_n(self.cfg.multiquery_n)
            .with_bm25_params(crate::retrieve::bm25::Bm25Params {
                k1: self.cfg.bm25_k1,
                b: self.cfg.bm25_b,
            })
            .with_bm25_cache(self.bm25_cache.clone())
    }

    /// Drop the cached BM25 index — the corpus changed under it.
    pub fn invalidate_keyword_index(&self) {
        self.bm25_cache.invalidate();
    }

    /// Ingest a single document reference. Deduplicates on content hash, and
    /// records per-phase processing metrics in the document's JSON metadata.
    ///
    /// Processing is **streaming**: `docling.rs`'s `convert_streaming` emits
    /// Markdown as it is produced (per page for PDF), and chunking + embedding
    /// run concurrently on the pieces — parsing of page N overlaps embedding of
    /// pages < N. Phase timings measure busy time, so throughput metrics stay
    /// meaningful even though the phases overlap on the wall clock.
    pub async fn ingest_ref(&self, r: &SourceRef) -> Result<IngestOutcome> {
        let bytes = self.source.fetch(r).await?;
        self.ingest_bytes(r, bytes).await
    }

    /// Ingest a document from in-memory bytes — the same staged pipeline as
    /// [`Self::ingest_ref`] minus the source fetch. Used by the REST API's
    /// upload endpoint, where the bytes arrive in the request body; `r.uri`
    /// still identifies the document (`upload:///<name>` by convention) for
    /// dedup and stale-row cleanup.
    pub async fn ingest_bytes(&self, r: &SourceRef, bytes: Vec<u8>) -> Result<IngestOutcome> {
        self.ingest_bytes_with(r, bytes, ConvertOptions::default())
            .await
    }

    /// [`Self::ingest_bytes`] with explicit conversion options (enrichments).
    pub async fn ingest_bytes_with(
        &self,
        r: &SourceRef,
        bytes: Vec<u8>,
        opts: ConvertOptions,
    ) -> Result<IngestOutcome> {
        Ok(self
            .ingest_document(r, bytes, opts, &IngestContext::default())
            .await?
            .outcome)
    }

    /// The full ingest of one document: conversion options, the context it
    /// is indexed in (collection, source link, extra metadata, progress), and
    /// the stored document's id in the result.
    pub async fn ingest_document(
        &self,
        r: &SourceRef,
        bytes: Vec<u8>,
        opts: ConvertOptions,
        ctx: &IngestContext,
    ) -> Result<Ingested> {
        let hash = content_hash(&bytes);
        if !ctx.keep_duplicates {
            if let Some(id) = self.store.find_document_by_hash(&hash).await? {
                tracing::debug!(uri = %r.uri, "skipping unchanged document");
                return Ok(Ingested {
                    outcome: IngestOutcome::Skipped,
                    doc_id: Some(id),
                });
            }
        }
        let file_bytes = bytes.len() as u64;
        tracing::info!(
            uri = %r.uri,
            name = %r.name,
            bytes = file_bytes,
            "processing document"
        );

        // A PDF converted in windows may resume where a restart cut an
        // earlier ingest of these same bytes off.
        let windowed = self.windowed_pages(r, &bytes);
        let resume = match windowed {
            Some(pages) => self.find_resume(r, &hash, pages, opts).await,
            None => None,
        };

        let (mut doc, resume) = match resume {
            Some(Resume {
                mut doc,
                checkpoint,
                markdown,
            }) => {
                tracing::info!(
                    uri = %r.uri,
                    pages_done = checkpoint.pages_done,
                    pages = checkpoint.pages_total,
                    chunks = checkpoint.chunks,
                    "resuming document from its checkpoint"
                );
                doc.collection_id = ctx.collection_id.clone();
                (doc, Some((checkpoint, markdown)))
            }
            None => {
                // Remove stale rows for this source first: leftovers from
                // interrupted runs, or previous versions of a file whose
                // content changed.
                self.store.delete_documents_by_source(&r.uri).await?;
                // The document row must exist before its chunks (FK). It is
                // inserted with a sentinel hash — the real hash is written
                // only on success, so an interrupted run can never satisfy
                // the dedup check above and the document is reprocessed (or
                // resumed) next time. Title is refined (first heading) and
                // metrics attached with the final upsert.
                let mut doc = Document::new(&r.uri, stem(&r.name), format!("pending:{hash}"))
                    .with_metadata(serde_json::json!({ "source": r.uri }));
                doc.collection_id = ctx.collection_id.clone();
                self.store.upsert_document(&doc).await?;
                (doc, None)
            }
        };
        // Everything below rewrites the corpus, so the keyword index built from
        // it is stale from here on — including the case where a re-ingested
        // document happens to produce exactly as many chunks as it replaced,
        // which the cache's count fingerprint alone would not notice.
        self.invalidate_keyword_index();
        let tracker = Tracker::new(ctx, &doc.id);
        tracker.update(|_, _| {});

        // Run the staged pipeline; on failure roll back the document row and any
        // partially-inserted chunks so a retry reprocesses from scratch instead
        // of being skipped by the hash dedup.
        let staged = match (self.cfg.chunker, windowed) {
            (crate::config::ChunkerKind::Window, Some(pages)) => {
                self.ingest_windowed(r, &doc, bytes, opts, &tracker, pages, resume)
                    .await
            }
            (crate::config::ChunkerKind::Window, None) => {
                self.ingest_streaming(r, &doc.id, bytes, opts, &tracker)
                    .await
            }
            // docling's chunkers walk the finished document tree, so conversion
            // is whole-document — but the chunks stream into embedding as the
            // chunkers produce them.
            _ => self.ingest_docling(r, &doc.id, bytes, opts, &tracker).await,
        };
        let out = match staged {
            Ok(out) => out,
            Err(e) => {
                // A checkpointed document whose embedder or store failed
                // (a server down, not the document) keeps its checkpoint:
                // the next attempt resumes. A document that does not
                // convert is rolled back — resuming it would fail again.
                if windowed.is_some() && !matches!(e, RagError::Conversion(_)) {
                    let checkpointed = self
                        .store
                        .get_document(&doc.id)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|d| d.metadata.get("checkpoint").is_some());
                    if checkpointed {
                        tracing::warn!(uri = %r.uri, error = %e, "ingest failed; its checkpoint is kept to resume");
                        return Err(e);
                    }
                }
                if let Err(del) = self.store.delete_document(&doc.id).await {
                    tracing::warn!(uri = %r.uri, error = %del, "rollback of failed ingest also failed");
                }
                return Err(e);
            }
        };
        let StagedOutcome {
            pages,
            parse_secs,
            chunk_secs,
            embed_secs,
            embedded_words,
            chunks: n,
            markdown,
        } = out;

        let words = markdown.split_whitespace().count();
        let title = first_heading(&markdown).unwrap_or_else(|| stem(&r.name));

        // Optional local FS mirror of the parsed documents (RAG_DOCUMENTS_OUTPUT):
        // same directory structure as the source, `.md` appended to every name
        // (also for original .md inputs — conversion may reformat them).
        // Best-effort: a failed write never fails ingest.
        if let Some(dir) = &self.cfg.documents_output {
            if let Err(e) = dump_markdown(dir, &r.rel_path, &markdown).await {
                tracing::warn!(uri = %r.uri, error = %e, "failed to write markdown dump");
            }
        }

        let m = ProcessingMetrics::compute(
            file_bytes,
            pages,
            words,
            n,
            embedded_words,
            Timings {
                parse_secs,
                chunk_secs,
                embed_secs,
            },
        );
        tracing::info!(
            uri = %r.uri,
            pages = ?m.pages,
            words = m.words,
            chunks = m.chunks,
            parse_wps = ?m.parsing.words_per_sec,
            embed_wps = ?m.embedding.words_per_sec,
            "ingested document"
        );
        doc.title = title;
        doc.hash = hash; // success: replace the sentinel with the real hash
                         // The parsed Markdown rides along in the metadata so the API can serve
                         // it back (GET /api/documents/{id}/markdown) without re-converting.
        let mut meta = serde_json::Map::new();
        meta.insert("source".into(), serde_json::json!(r.uri));
        meta.insert("path".into(), serde_json::json!(r.rel_path));
        if let Some(url) = &ctx.source_url {
            meta.insert("source_url".into(), serde_json::json!(url));
        }
        for (k, v) in &ctx.extra {
            meta.insert(k.clone(), v.clone());
        }
        meta.insert("metrics".into(), m.to_json());
        meta.insert("markdown".into(), serde_json::json!(markdown));
        doc.metadata = serde_json::Value::Object(meta);
        self.store.upsert_document(&doc).await?;
        Ok(Ingested {
            outcome: IngestOutcome::Ingested(n),
            doc_id: Some(doc.id),
        })
    }

    /// The docling-chunker variant of [`Self::ingest_streaming`]
    /// (`RAG_CHUNKER=hierarchical|hybrid`): the chunkers need the complete
    /// document tree, so conversion runs whole-document on a blocking thread —
    /// but the chunks *stream*: batches are handed to the embed/insert worker
    /// as the chunkers produce them, overlapping chunking with embedding.
    async fn ingest_docling(
        &self,
        r: &SourceRef,
        doc_id: &str,
        bytes: Vec<u8>,
        opts: ConvertOptions,
        tracker: &Arc<Tracker>,
    ) -> Result<StagedOutcome> {
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<Work>(4);
        let embed_worker = self.spawn_embed_worker(chunk_rx, tracker.clone(), None);

        let name = r.name.clone();
        let track = tracker.clone();
        let kind = self.cfg.chunker;
        let tokenizer = self.cfg.chunk_tokenizer.clone();
        let max_tokens = self.cfg.chunk_size;
        let doc_id_owned = doc_id.to_string();
        type Converted = (Option<usize>, f64, f64, String);
        let producer = tokio::task::spawn_blocking(move || -> Result<Converted> {
            let ext = name.rsplit('.').next().unwrap_or("");
            let fmt = InputFormat::from_extension(ext)
                .ok_or_else(|| RagError::Conversion(format!("unsupported extension '.{ext}'")))?;
            let pages = metrics::count_pages(fmt, &bytes);
            let src = SourceDocument::from_bytes(name, fmt, bytes);
            let t = std::time::Instant::now();
            let result = opts
                .converter()
                .convert(src)
                .map_err(|e| RagError::Conversion(e.to_string()))?;
            let parse_secs = t.elapsed().as_secs_f64();
            track.parsed();
            let mut cut = 0usize;
            let markdown = result.document.export_to_markdown();

            const BATCH: usize = 64;
            let mut backlog: Vec<crate::model::Chunk> = Vec::with_capacity(BATCH);
            let t = std::time::Instant::now();
            // chunk_secs counts chunker busy time only: time blocked handing a
            // full batch to the embed worker is subtracted (that would bill
            // embedding slowness to chunking).
            let mut send_secs = 0.0f64;
            let mut disconnected = false;
            crate::chunk::docling_chunks_with(
                &doc_id_owned,
                &result.document,
                kind,
                tokenizer.as_deref(),
                max_tokens,
                &mut |chunk| {
                    backlog.push(chunk);
                    cut += 1;
                    if backlog.len() < BATCH {
                        return true;
                    }
                    let ts = std::time::Instant::now();
                    // A send failure means the embed worker died; its error wins.
                    disconnected = chunk_tx
                        .blocking_send(Work::Chunks(std::mem::take(&mut backlog)))
                        .is_err();
                    send_secs += ts.elapsed().as_secs_f64();
                    !disconnected
                },
            )?;
            track.chunked(cut);
            if !disconnected && !backlog.is_empty() {
                let _ = chunk_tx.blocking_send(Work::Chunks(backlog));
            }
            let chunk_secs = (t.elapsed().as_secs_f64() - send_secs).max(0.0);
            Ok((pages, parse_secs, chunk_secs, markdown))
        });

        // Join stages; producer errors (bad document) take precedence.
        let (pages, parse_secs, chunk_secs, markdown) = producer
            .await
            .map_err(|e| RagError::Conversion(format!("convert join: {e}")))??;
        let (embed_secs, embedded_words, n) = embed_worker
            .await
            .map_err(|e| RagError::Embedding(format!("embed join: {e}")))??;

        Ok(StagedOutcome {
            pages,
            parse_secs,
            chunk_secs,
            embed_secs,
            embedded_words,
            chunks: n,
            markdown,
        })
    }

    /// Spawn the embed + insert worker: chunk batches from `rx` are embedded
    /// and stored concurrently with whatever stage produces them. Resolves to
    /// `(embed_secs, embedded_words, chunks_inserted)` once `rx` closes —
    /// totals, a resumed ingest's earlier sessions included.
    ///
    /// Without `hold` each batch is stored once embedded; with it the
    /// embedded chunks wait for the next [`Work::Checkpoint`] (stored, then
    /// the checkpoint) or [`Work::Finish`] — a channel closed without either
    /// is a failed ingest, and what it held is dropped.
    fn spawn_embed_worker(
        &self,
        mut rx: tokio::sync::mpsc::Receiver<Work>,
        tracker: Arc<Tracker>,
        hold: Option<Hold>,
    ) -> tokio::task::JoinHandle<Result<(f64, usize, usize)>> {
        let embedder = self.embedder.clone();
        let store = self.store.clone();
        tokio::spawn(async move {
            let (mut embed_secs, mut embedded_words, mut n_chunks) = match &hold {
                Some(h) => (h.base.embed_secs, h.base.embedded_words, h.base.chunks),
                None => (0.0f64, 0usize, 0usize),
            };
            let mut held: Vec<crate::model::Chunk> = Vec::new();
            while let Some(work) = rx.recv().await {
                let mut batch = match work {
                    Work::Chunks(batch) => batch,
                    Work::Finish => {
                        if !held.is_empty() {
                            store.insert_chunks(&held).await?;
                            held.clear();
                        }
                        continue;
                    }
                    Work::Checkpoint(done) => {
                        let Some(h) = &hold else { continue };
                        if !held.is_empty() {
                            store.insert_chunks(&held).await?;
                            held.clear();
                        }
                        if done.chunker_state.ordinal != n_chunks as i64 {
                            // Cannot happen (every chunk cut is sent before
                            // its checkpoint); a checkpoint that did not count
                            // the stored chunks exactly would resume wrong.
                            tracing::warn!(
                                doc = %h.doc.id,
                                cut = done.chunker_state.ordinal,
                                stored = n_chunks,
                                "checkpoint skipped: chunk count mismatch"
                            );
                            continue;
                        }
                        let cp = Checkpoint {
                            pages_done: done.pages_done,
                            chunks: n_chunks,
                            chunker_state: done.chunker_state,
                            parse_secs: done.parse_secs,
                            chunk_secs: done.chunk_secs,
                            embed_secs,
                            embedded_words,
                            ..h.base.clone()
                        };
                        let mut doc = h.doc.clone();
                        doc.metadata = serde_json::json!({
                            "source": doc.source_uri,
                            "checkpoint": cp,
                            "markdown": done.markdown,
                        });
                        store.upsert_document(&doc).await?;
                        tracing::debug!(
                            doc = %doc.id,
                            pages = cp.pages_done,
                            chunks = cp.chunks,
                            "ingest checkpoint"
                        );
                        continue;
                    }
                };
                let texts: Vec<String> = batch.iter().map(|c| c.text.clone()).collect();
                let t = std::time::Instant::now();
                // Embedded EMBED_STEP texts per request: a local model
                // serving one request at a time (Ollama) then interleaves a
                // search's query between two short requests instead of
                // queueing it behind a whole batch, and the progress moves
                // with each step.
                let mut embeddings = Vec::with_capacity(texts.len());
                for step in texts.chunks(EMBED_STEP) {
                    embeddings.extend(embedder.embed(step).await?);
                    tracker.embedded(n_chunks + embeddings.len());
                }
                embed_secs += t.elapsed().as_secs_f64();
                if embeddings.len() != batch.len() {
                    return Err(RagError::Embedding("embedding count mismatch".into()));
                }
                for (chunk, emb) in batch.iter_mut().zip(embeddings) {
                    chunk.embedding = Some(emb);
                }
                embedded_words += texts
                    .iter()
                    .map(|t| t.split_whitespace().count())
                    .sum::<usize>();
                n_chunks += batch.len();
                if hold.is_some() {
                    held.extend(batch);
                } else {
                    store.insert_chunks(&batch).await?;
                }
                tracker.embedded(n_chunks);
            }
            Ok((embed_secs, embedded_words, n_chunks))
        })
    }

    /// The overlapped parse → chunk → embed/insert stages for one document.
    async fn ingest_streaming(
        &self,
        r: &SourceRef,
        doc_id: &str,
        bytes: Vec<u8>,
        opts: ConvertOptions,
        tracker: &Arc<Tracker>,
    ) -> Result<StagedOutcome> {
        // --- Stage 1: parser thread. Streams Markdown pieces as converted.
        // Bounded channel: a slow consumer applies backpressure to the converter.
        let (md_tx, mut md_rx) = tokio::sync::mpsc::channel::<String>(16);
        let name = r.name.clone();
        let track = tracker.clone();
        let parser = tokio::task::spawn_blocking(move || -> Result<(Option<usize>, f64)> {
            let ext = name.rsplit('.').next().unwrap_or("");
            let fmt = InputFormat::from_extension(ext)
                .ok_or_else(|| RagError::Conversion(format!("unsupported extension '.{ext}'")))?;
            let pages = metrics::count_pages(fmt, &bytes);
            // A PDF streams one piece per page: progress by pages. Other
            // formats arrive in one piece.
            let per_page = fmt == InputFormat::Pdf;
            track.pages(pages.filter(|_| per_page));
            let doc_name = name.clone();
            let src = SourceDocument::from_bytes(name, fmt, bytes);
            let mut stream = opts
                .converter()
                .convert_streaming(src)
                .map_err(|e| RagError::Conversion(e.to_string()))?;
            // parse_secs counts time inside the converter only, not time blocked
            // on a full channel (that would bill consumer slowness to parsing).
            let mut parse_secs = 0.0;
            loop {
                let t = std::time::Instant::now();
                let item = stream.next();
                parse_secs += t.elapsed().as_secs_f64();
                match item {
                    Some(Ok(piece)) => {
                        if per_page {
                            track.page_done();
                        }
                        if md_tx.blocking_send(piece).is_err() {
                            break; // consumer failed; its error wins
                        }
                    }
                    Some(Err(e)) => return Err(RagError::Conversion(e.to_string())),
                    None => break,
                }
            }
            // What the conversion survived (#1591): the document is indexed
            // without it.
            for problem in stream.errors() {
                tracing::warn!(document = %doc_name, "partial document: {}", problem.describe());
            }
            track.parsed();
            Ok((pages, parse_secs))
        });

        // --- Stage 2: incremental chunking; completed chunks go to the embedder.
        // --- Stage 3: embed + insert worker, concurrent with stages 1 and 2.
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<Work>(4);
        let embed_worker = self.spawn_embed_worker(chunk_rx, tracker.clone(), None);
        let mut cut = 0usize;

        let mut streaming = self.chunker.streaming(doc_id);
        let partial = PartialGuard::new(&self.partial, doc_id);
        let mut chunk_secs = 0.0f64;
        let mut backlog: Vec<crate::model::Chunk> = Vec::new();
        const BATCH: usize = 64;
        let mut consume_failed = false;
        while let Some(piece) = md_rx.recv().await {
            let t = std::time::Instant::now();
            let ready = streaming.push(&piece);
            chunk_secs += t.elapsed().as_secs_f64();
            partial.push(&piece);
            cut += ready.len();
            backlog.extend(ready);
            while backlog.len() >= BATCH {
                let batch: Vec<_> = backlog.drain(..BATCH).collect();
                if chunk_tx.send(Work::Chunks(batch)).await.is_err() {
                    consume_failed = true; // embed worker died; surface its error
                    break;
                }
            }
            if consume_failed {
                break;
            }
        }
        // Drain: remaining markdown lands in a final section, then flush backlog.
        drop(md_rx);
        if !consume_failed {
            let t = std::time::Instant::now();
            let rest = streaming.finish();
            cut += rest.len();
            backlog.extend(rest);
            chunk_secs += t.elapsed().as_secs_f64();
            tracker.chunked(cut);
            for batch in backlog.chunks(BATCH) {
                if chunk_tx.send(Work::Chunks(batch.to_vec())).await.is_err() {
                    break;
                }
            }
        }
        drop(chunk_tx);

        // Join stages; parser errors (bad document) take precedence.
        let (pages, parse_secs) = parser
            .await
            .map_err(|e| RagError::Conversion(format!("convert join: {e}")))??;
        let (embed_secs, embedded_words, n) = embed_worker
            .await
            .map_err(|e| RagError::Embedding(format!("embed join: {e}")))??;

        Ok(StagedOutcome {
            pages,
            parse_secs,
            chunk_secs,
            embed_secs,
            embedded_words,
            chunks: n,
            markdown: partial.take(),
        })
    }

    /// The pages of a PDF this pipeline converts in windows, with
    /// checkpoints ([`Self::ingest_windowed`]); `None` for everything else
    /// (another format, the docling chunkers, windows off, no page count).
    fn windowed_pages(&self, r: &SourceRef, bytes: &[u8]) -> Option<usize> {
        if self.cfg.chunker != crate::config::ChunkerKind::Window || self.cfg.pdf_window_pages == 0
        {
            return None;
        }
        let ext = r.name.rsplit('.').next().unwrap_or("");
        if InputFormat::from_extension(ext) != Some(InputFormat::Pdf) {
            return None;
        }
        metrics::count_pages(InputFormat::Pdf, bytes).filter(|&n| n > 0)
    }

    /// The pending document a failed ingest of `uri` (content `hash`) left
    /// with a checkpoint to resume from — the watcher keeps it (and its id
    /// in the file's entry) instead of clearing the source.
    pub async fn checkpointed(&self, uri: &str, hash: &str) -> Option<String> {
        let id = self
            .store
            .find_document_by_hash(&format!("pending:{hash}"))
            .await
            .ok()??;
        let d = self.store.get_document(&id).await.ok()??;
        (d.source_uri == uri && d.metadata.get("checkpoint").is_some()).then_some(id)
    }

    /// The checkpoint an interrupted ingest of `r` (these bytes) left, when
    /// it can be resumed here: the same file and page count, the same
    /// embedder and chunker, and exactly the chunks it counts stored.
    /// Anything else starts over (the caller deletes the leftovers).
    async fn find_resume(
        &self,
        r: &SourceRef,
        hash: &str,
        pages: usize,
        opts: ConvertOptions,
    ) -> Option<Resume> {
        let id = self
            .store
            .find_document_by_hash(&format!("pending:{hash}"))
            .await
            .ok()??;
        let doc = self.store.get_document(&id).await.ok()??;
        if doc.source_uri != r.uri {
            return None;
        }
        let checkpoint: Checkpoint =
            serde_json::from_value(doc.metadata.get("checkpoint")?.clone()).ok()?;
        let markdown = doc.metadata.get("markdown")?.as_str()?.to_string();
        let usable = checkpoint.v == CHECKPOINT_VERSION
            && checkpoint.pages_total == pages
            && checkpoint.pages_done < pages
            && checkpoint.embedder == self.embedder_id()
            && checkpoint.chunker == self.chunker.signature()
            && checkpoint.convert == opts.signature()
            && checkpoint.chunker_state.ordinal == checkpoint.chunks as i64;
        if !usable {
            tracing::info!(uri = %r.uri, "checkpoint not resumable here; starting over");
            return None;
        }
        // A crash between storing a window's chunks and its checkpoint
        // leaves more chunks than counted; they cannot be told apart.
        let stored = self.store.count_chunks_for(&id).await.ok()?;
        if stored != checkpoint.chunks {
            tracing::info!(
                uri = %r.uri,
                stored,
                counted = checkpoint.chunks,
                "checkpoint does not match the stored chunks; starting over"
            );
            return None;
        }
        Some(Resume {
            doc,
            checkpoint,
            markdown,
        })
    }

    /// A PDF converted [`RagConfig::pdf_window_pages`] pages at a time on
    /// the shared warm pipeline: each window's Markdown is chunked and
    /// embedded, and once its chunks are stored a [`Checkpoint`] is written
    /// to the pending document, so a restart resumes at the next window.
    /// The page workers convert each window in parallel (`RAG_PDF_WORKERS`).
    ///
    /// Divergence from the one-pass stream: each window is its own
    /// conversion, so docling's cross-page passes (a paragraph or table
    /// continued over a page break) do not join across a window boundary —
    /// at most one seam per window, which retrieval does not notice.
    #[allow(clippy::too_many_arguments)]
    async fn ingest_windowed(
        &self,
        r: &SourceRef,
        doc: &Document,
        bytes: Vec<u8>,
        opts: ConvertOptions,
        tracker: &Arc<Tracker>,
        pages_total: usize,
        resume: Option<(Checkpoint, String)>,
    ) -> Result<StagedOutcome> {
        let window = self.cfg.pdf_window_pages.max(1);
        let base = match &resume {
            Some((cp, _)) => cp.clone(),
            None => Checkpoint {
                v: CHECKPOINT_VERSION,
                pages_done: 0,
                pages_total,
                chunks: 0,
                embedder: self.embedder_id(),
                chunker: self.chunker.signature(),
                convert: opts.signature(),
                chunker_state: ChunkerState::default(),
                parse_secs: 0.0,
                chunk_secs: 0.0,
                embed_secs: 0.0,
                embedded_words: 0,
            },
        };
        tracker.pages(Some(pages_total));
        tracker.set_pages_done(base.pages_done);
        tracker.embedded(base.chunks);

        // --- Stage 1: one conversion per window on a blocking thread.
        let (md_tx, mut md_rx) = tokio::sync::mpsc::channel::<(String, usize, f64)>(1);
        let name = r.name.clone();
        let track = tracker.clone();
        let warm = self.warm.clone();
        let first_page = base.pages_done + 1;
        let parser = tokio::task::spawn_blocking(move || -> Result<()> {
            let mut first = first_page;
            while first <= pages_total {
                let last = (first + window - 1).min(pages_total);
                let page_track = track.clone();
                let before = first - 1;
                let on_page: docling::ProgressCallback = Arc::new(move |e| {
                    if let docling::ProgressKind::PageCompleted {
                        completed_pages, ..
                    } = e.kind
                    {
                        page_track.set_pages_done(before + completed_pages);
                    }
                });
                let converter = opts
                    .converter()
                    .warm_pipeline(&warm)
                    .page_range(first, last)
                    .progress_callback(on_page);
                let src = SourceDocument::from_bytes(name.clone(), InputFormat::Pdf, bytes.clone());
                let t = std::time::Instant::now();
                let result = converter
                    .convert(src)
                    .map_err(|e| RagError::Conversion(e.to_string()))?;
                let secs = t.elapsed().as_secs_f64();
                let markdown = result.document.export_to_markdown();
                if md_tx.blocking_send((markdown, last, secs)).is_err() {
                    break; // consumer failed; its error wins
                }
                first = last + 1;
            }
            Ok(())
        });

        // --- Stages 2 + 3: chunk each window; the worker embeds, stores
        // and checkpoints.
        let (work_tx, work_rx) = tokio::sync::mpsc::channel::<Work>(4);
        let embed_worker = self.spawn_embed_worker(
            work_rx,
            tracker.clone(),
            Some(Hold {
                doc: doc.clone(),
                base: base.clone(),
            }),
        );
        let (mut streaming, prior) = match resume {
            Some((cp, markdown)) => (self.chunker.resume(&doc.id, cp.chunker_state), markdown),
            None => (self.chunker.streaming(&doc.id), String::new()),
        };
        let partial = PartialGuard::new(&self.partial, &doc.id);
        partial.push(&prior);
        let (mut parse_secs, mut chunk_secs) = (base.parse_secs, base.chunk_secs);
        let mut cut = base.chunks;
        const BATCH: usize = 64;
        let mut worker_gone = false;
        'windows: while let Some((markdown, last, secs)) = md_rx.recv().await {
            parse_secs += secs;
            let piece = format!("{}{markdown}", partial.separator());
            let t = std::time::Instant::now();
            let ready = streaming.push(&piece);
            chunk_secs += t.elapsed().as_secs_f64();
            partial.push(&piece);
            cut += ready.len();
            for batch in ready.chunks(BATCH) {
                if work_tx.send(Work::Chunks(batch.to_vec())).await.is_err() {
                    worker_gone = true;
                    break 'windows;
                }
            }
            if last < pages_total {
                let done = WindowDone {
                    pages_done: last,
                    chunker_state: streaming.state(),
                    markdown: partial.text(),
                    parse_secs,
                    chunk_secs,
                };
                if work_tx
                    .send(Work::Checkpoint(Box::new(done)))
                    .await
                    .is_err()
                {
                    worker_gone = true;
                    break;
                }
            }
        }
        drop(md_rx);
        // The parser's error (a bad page) wins; the worker then drops what
        // it holds, leaving the last checkpoint intact.
        let parsed = parser
            .await
            .map_err(|e| RagError::Conversion(format!("convert join: {e}")));
        if let Err(e) | Ok(Err(e)) = parsed {
            drop(work_tx);
            let _ = embed_worker.await;
            return Err(e);
        }
        tracker.parsed();
        if !worker_gone {
            let t = std::time::Instant::now();
            let rest = streaming.finish();
            chunk_secs += t.elapsed().as_secs_f64();
            cut += rest.len();
            tracker.chunked(cut);
            for batch in rest.chunks(BATCH) {
                if work_tx.send(Work::Chunks(batch.to_vec())).await.is_err() {
                    break;
                }
            }
            let _ = work_tx.send(Work::Finish).await;
        }
        drop(work_tx);
        let (embed_secs, embedded_words, n) = embed_worker
            .await
            .map_err(|e| RagError::Embedding(format!("embed join: {e}")))??;

        Ok(StagedOutcome {
            pages: Some(pages_total),
            parse_secs,
            chunk_secs,
            embed_secs,
            embedded_words,
            chunks: n,
            markdown: partial.take(),
        })
    }

    /// Ingest every document the configured source lists.
    pub async fn ingest_all(&self) -> Result<IngestReport> {
        let refs = self.source.list().await?;
        let mut report = IngestReport::default();
        for r in &refs {
            match self.ingest_ref(r).await {
                Ok(IngestOutcome::Ingested(n)) => {
                    report.documents_ingested += 1;
                    report.chunks_added += n;
                }
                Ok(IngestOutcome::Skipped) => report.documents_skipped += 1,
                Err(e) => {
                    report.documents_failed += 1;
                    tracing::warn!(uri = %r.uri, error = %e, "failed to ingest document");
                }
            }
        }
        Ok(report)
    }

    /// Retrieve the top `k` chunks for a query under `mode`.
    pub async fn query(&self, mode: RetrievalMode, query: &str, k: usize) -> Result<Vec<Scored>> {
        self.query_in(mode, query, k, None).await
    }

    /// [`Self::query`] over the documents of some collections only.
    pub async fn query_in(
        &self,
        mode: RetrievalMode,
        query: &str,
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Vec<Scored>> {
        self.retriever()
            .with_collections(collections.map(<[String]>::to_vec))
            .retrieve(mode, query, k)
            .await
    }

    /// Retrieve, then ask the LLM to answer grounded in the retrieved chunks.
    pub async fn answer(&self, query: &str, mode: RetrievalMode, k: usize) -> Result<Answer> {
        self.answer_in(query, mode, k, None).await
    }

    /// [`Self::answer`] over the documents of some collections only.
    pub async fn answer_in(
        &self,
        query: &str,
        mode: RetrievalMode,
        k: usize,
        collections: Option<&[String]>,
    ) -> Result<Answer> {
        let chat = self.chat.as_ref().ok_or_else(|| {
            RagError::Llm("answering needs an LLM; set RAG_LLM_API_KEY or RAG_LLM_BASE_URL".into())
        })?;
        let hits = self.query_in(mode, query, k, collections).await?;
        let context = hits
            .iter()
            .enumerate()
            .map(|(i, h)| format!("[{}] {}", i + 1, h.chunk.text))
            .collect::<Vec<_>>()
            .join("\n\n");
        let system = "Answer the user's question using only the provided context passages. \
                      Cite the passage numbers you used like [1]. If the context does not \
                      contain the answer, say so.";
        let user = format!("Context:\n{context}\n\nQuestion: {query}");
        let text = chat
            .complete(&[Message::system(system), Message::user(&user)])
            .await?;
        Ok(Answer {
            text,
            sources: hits,
        })
    }
}

impl Pipeline {
    /// Reorder `hits` by an LLM's judgement of their relevance to `query`
    /// and keep `k` (#1362's optional reranker). One completion lists the
    /// candidates (each cut to 600 characters) and asks for their numbers,
    /// best first; numbers it leaves out follow in retrieval order, so a
    /// sloppy answer degrades to the retrieval ranking, never loses a hit.
    pub async fn rerank(&self, query: &str, hits: Vec<Scored>, k: usize) -> Result<Vec<Scored>> {
        let chat = self.chat.as_ref().ok_or_else(|| {
            RagError::Llm("reranking needs an LLM; set llm.base_url / llm.api_key".into())
        })?;
        if hits.len() <= 1 {
            return Ok(hits.into_iter().take(k).collect());
        }
        let passages = hits
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let text: String = h.chunk.text.chars().take(600).collect();
                format!("[{}] {}", i + 1, text.replace('\n', " "))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let system = "You rank search results. Given a query and numbered passages, \
                      reply with the passage numbers ordered from most to least \
                      relevant, comma-separated, and nothing else.";
        let user = format!("Query: {query}\n\nPassages:\n{passages}");
        let reply = crate::timing::timed(
            crate::timing::Stage::Rerank,
            chat.complete(&[Message::system(system), Message::user(&user)]),
        )
        .await?;
        Ok(apply_ranking(hits, &reply, k))
    }

    /// Answer the last user message of a conversation (#1362's chat). With
    /// earlier turns and an LLM, the question is first rewritten as a
    /// standalone search query (\"and the second one?\" means nothing to a
    /// retriever); the answer sees the recent turns, the passages and the
    /// question, and cites passages as `[n]`. With `answer` off it only
    /// retrieves. Returns the query searched and the answer, if asked for.
    pub async fn chat_in(
        &self,
        history: &[Message],
        opts: ChatOptions<'_>,
    ) -> Result<(String, Option<String>, Vec<Scored>)> {
        let question = history
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.content.trim().to_string())
            .filter(|q| !q.is_empty())
            .ok_or_else(|| RagError::config("the conversation has no user message"))?;
        let earlier: Vec<&Message> = history
            .iter()
            .filter(|m| m.role == "user" || m.role == "assistant")
            .collect();
        let earlier = &earlier[..earlier.len().saturating_sub(1)];
        let query = match (&self.chat, earlier.is_empty()) {
            (Some(chat), false) => {
                let transcript = earlier
                    .iter()
                    .rev()
                    .take(6)
                    .rev()
                    .map(|m| format!("{}: {}", m.role, m.content))
                    .collect::<Vec<_>>()
                    .join("\n");
                let system = "Rewrite the user's last question as one standalone search \
                              query, resolving references to the conversation. Reply with \
                              the query only.";
                let user = format!("Conversation:\n{transcript}\n\nLast question: {question}");
                let q = crate::timing::timed(
                    crate::timing::Stage::LlmQuery,
                    chat.complete(&[Message::system(system), Message::user(&user)]),
                )
                .await?;
                let q = q.trim().trim_matches('"').trim();
                if q.is_empty() {
                    question.clone()
                } else {
                    q.to_string()
                }
            }
            _ => question.clone(),
        };
        let depth = if opts.rerank { opts.k * 3 } else { opts.k };
        let mut hits = self
            .query_in(opts.mode, &query, depth, opts.collections)
            .await?;
        if opts.rerank {
            hits = self.rerank(&query, hits, opts.k).await?;
        }
        if !opts.answer {
            return Ok((query, None, hits));
        }
        let chat = self.chat.as_ref().ok_or_else(|| {
            RagError::Llm("answering needs an LLM; set llm.base_url / llm.api_key".into())
        })?;
        let context = hits
            .iter()
            .enumerate()
            .map(|(i, h)| format!("[{}] {}", i + 1, h.chunk.text))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut messages = vec![Message::system(
            "You answer questions about the user's documents. Use only the numbered \
             passages of the latest turn; cite every claim with the passage numbers it \
             rests on, like [1] or [2][3]. If the passages do not hold the answer, say so \
             plainly. Answer in the language of the question.",
        )];
        for m in earlier.iter().rev().take(6).rev() {
            messages.push((*m).clone());
        }
        messages.push(Message::user(format!(
            "Passages:\n{context}\n\nQuestion: {question}"
        )));
        let text =
            crate::timing::timed(crate::timing::Stage::LlmAnswer, chat.complete(&messages)).await?;
        Ok((query, Some(text), hits))
    }
}

/// How [`Pipeline::chat_in`] retrieves and answers.
#[derive(Debug, Clone, Copy)]
pub struct ChatOptions<'a> {
    pub mode: RetrievalMode,
    pub k: usize,
    pub collections: Option<&'a [String]>,
    pub rerank: bool,
    pub answer: bool,
}

/// `hits` reordered by the numbers in an LLM's `reply` (1-based), unknown
/// and repeated numbers ignored, the rest appended in their order; `k` kept.
fn apply_ranking(hits: Vec<Scored>, reply: &str, k: usize) -> Vec<Scored> {
    let mut order: Vec<usize> = Vec::new();
    for n in reply
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|t| t.parse::<usize>().ok())
    {
        if (1..=hits.len()).contains(&n) && !order.contains(&(n - 1)) {
            order.push(n - 1);
        }
    }
    for i in 0..hits.len() {
        if !order.contains(&i) {
            order.push(i);
        }
    }
    let mut slots: Vec<Option<Scored>> = hits.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|i| slots[i].take())
        .take(k)
        .collect()
}

/// Mirror a parsed document into the output folder: `<dir>/<rel_path>.md`, with
/// the source's directory structure preserved and `.md` always appended
/// (`report.pdf` → `report.pdf.md`, `notes.md` → `notes.md.md`).
/// `RAG_PDF_WORKERS` / `ingest.pdf_workers` onto docling-pdf's own
/// `DOCLING_RS_PDF_WORKERS`, which every conversion reads as it starts its
/// page pool — so a changed setting reaches the next document. Unset puts
/// back what the process started with (docling's own sizing, or the
/// operator's explicit `DOCLING_RS_PDF_WORKERS`).
fn apply_pdf_workers(workers: Option<usize>) {
    const VAR: &str = "DOCLING_RS_PDF_WORKERS";
    static ORIGINAL: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let original = ORIGINAL.get_or_init(|| std::env::var(VAR).ok());
    match (workers, original) {
        (Some(n), _) => std::env::set_var(VAR, n.to_string()),
        (None, Some(v)) => std::env::set_var(VAR, v),
        (None, None) => std::env::remove_var(VAR),
    }
}

async fn dump_markdown(dir: &str, rel_path: &str, markdown: &str) -> Result<()> {
    // Never let a hostile rel_path escape the output root.
    let rel: std::path::PathBuf = std::path::Path::new(rel_path)
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .collect();
    let file_name = if rel.as_os_str().is_empty() {
        std::path::PathBuf::from("document")
    } else {
        rel
    };
    let path = std::path::Path::new(dir).join(format!("{}.md", file_name.display()));
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&path, markdown).await?;
    tracing::debug!(path = %path.display(), "wrote markdown dump");
    Ok(())
}

/// First `# `/`## ` heading text in a Markdown string.
fn first_heading(md: &str) -> Option<String> {
    for line in md.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix('#') {
            let heading = rest.trim_start_matches('#').trim();
            if !heading.is_empty() {
                return Some(heading.to_string());
            }
        }
    }
    None
}

/// File stem of a name (`report.md` → `report`).
fn stem(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    base.rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(base)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_llm_ranking_reorders_and_never_drops() {
        let hit = |t: &str| Scored::new(crate::model::Chunk::new("d", 0, t, 1), 0.5);
        let hits = vec![hit("a"), hit("b"), hit("c"), hit("d")];
        let texts = |v: Vec<Scored>| v.into_iter().map(|h| h.chunk.text).collect::<Vec<_>>();
        assert_eq!(
            texts(apply_ranking(hits.clone(), "3, 1, 9, 3", 4)),
            ["c", "a", "b", "d"]
        );
        assert_eq!(texts(apply_ranking(hits, "no idea", 2)), ["a", "b"]);
    }

    #[test]
    fn extracts_title_and_stem() {
        assert_eq!(
            first_heading("intro\n# Real Title\nbody"),
            Some("Real Title".into())
        );
        assert_eq!(first_heading("no headings here"), None);
        assert_eq!(stem("/a/b/report.md"), "report");
        assert_eq!(stem("noext"), "noext");
    }
}
