//! Chunk-record JSON export shared by the CLI (`--to chunks`) and the HTTP
//! server (`to=chunks`): the hierarchical chunker's records always, plus the
//! hybrid chunker's when a tokenizer is available — `DOCLING_CHUNK_TOKENIZER`,
//! or `.models/chunk/tokenizer.json` as populated by
//! `scripts/install/download_dependencies.sh` (requires the `chunking` build
//! feature; `DOCLING_CHUNK_MAX_TOKENS` overrides the default budget —
//! the model's 256 less its special tokens, 254 for MiniLM).
//!
//! Per-call [`ChunkOptions`] (#256, mirroring the fields of docling's
//! service-datamodel `HybridChunkerOptions`) select a single chunker and
//! override the environment-derived tokenizer/budget; the env knobs stay the
//! operator-side defaults.

use docling_core::chunker::{contextualize, DocChunk, HierarchicalChunker, TableFormat};
use docling_core::DoclingDocument;

/// Which chunker's records `to=chunks` returns (docling's service-datamodel
/// `ChunkerType`, #256). `None` on [`ChunkOptions`] keeps the legacy "both"
/// shape: hierarchical always, hybrid best-effort.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChunkerKind {
    Hierarchical,
    Hybrid,
}

impl ChunkerKind {
    /// Parse the wire value (`"hierarchical"` / `"hybrid"`, as in docling's
    /// `ChunkerType` enum).
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "hierarchical" => Ok(Self::Hierarchical),
            "hybrid" => Ok(Self::Hybrid),
            other => Err(format!(
                "unknown chunker {other:?} (expected: hierarchical, hybrid)"
            )),
        }
    }
}

/// Per-call chunking configuration (#256). Every field falls back to the
/// environment-derived behavior [`chunk_records`] always had, so
/// `ChunkOptions::default()` is exactly the legacy export.
#[derive(Default, Clone, Debug)]
pub struct ChunkOptions {
    /// `Some` returns only that chunker's records (an explicit hybrid request
    /// *fails* when no tokenizer is available instead of silently degrading);
    /// `None` keeps the legacy both-chunkers shape.
    pub chunker: Option<ChunkerKind>,
    /// Explicit HuggingFace `tokenizer.json` path for the hybrid chunker —
    /// overrides `DOCLING_CHUNK_TOKENIZER` and the `.models/chunk/` default.
    pub tokenizer: Option<String>,
    /// Hybrid chunk budget — overrides `DOCLING_CHUNK_MAX_TOKENS` (default
    /// 254: MiniLM's 256 less its two special tokens, docling's auto budget).
    pub max_tokens: Option<usize>,
    /// Hybrid peer-merging (docling's `merge_peers`, default true); `None`
    /// keeps the chunker default.
    pub merge_peers: Option<bool>,
    /// Print the tables as Markdown tables instead of docling's triplets
    /// (docling's `use_markdown_tables`, default false, #1269) — both
    /// chunkers; the hybrid one repeats the header row atop every piece of
    /// a table it splits.
    pub markdown_tables: Option<bool>,
}

impl ChunkOptions {
    /// The table format [`Self::markdown_tables`] selects.
    pub fn table_format(&self) -> TableFormat {
        TableFormat::from_markdown_flag(self.markdown_tables.unwrap_or(false))
    }
}

fn record_value(c: &DocChunk) -> serde_json::Value {
    serde_json::json!({
        "text": c.text,
        "headings": c.headings,
        "doc_items": c.doc_items.iter().map(|i| i.self_ref.clone()).collect::<Vec<_>>(),
        "contextualize": contextualize(c),
    })
}

/// The chunk records for `document` as a JSON object
/// (`{"hierarchical": [...], "hybrid": [...]?}`). Tokenizer problems don't
/// fail the export — the hybrid records are skipped and the problem is
/// reported through `warn`. Equivalent to [`chunk_records_with`] under
/// `ChunkOptions::default()`.
pub fn chunk_records(
    document: &DoclingDocument,
    warn: &mut dyn FnMut(String),
) -> serde_json::Value {
    chunk_records_with(document, &ChunkOptions::default(), warn)
        .expect("default options never error")
}

/// [`chunk_records`] with per-call [`ChunkOptions`] (#256). Errors only on an
/// *explicitly requested* configuration that cannot be honored: `chunker:
/// hybrid` without a usable tokenizer (or in a build without the `chunking`
/// feature). The legacy both-chunkers mode still degrades through `warn`.
pub fn chunk_records_with(
    document: &DoclingDocument,
    options: &ChunkOptions,
    warn: &mut dyn FnMut(String),
) -> Result<serde_json::Value, String> {
    let mut out = serde_json::json!({});
    if options.chunker != Some(ChunkerKind::Hybrid) {
        let mut items = Vec::new();
        HierarchicalChunker.chunk_with_format(document, options.table_format(), &mut |c| {
            items.push(record_value(&c));
            true
        });
        out["hierarchical"] = serde_json::Value::Array(items);
    }
    if options.chunker == Some(ChunkerKind::Hierarchical) {
        return Ok(out);
    }

    #[cfg(feature = "chunking")]
    {
        let explicit = options.chunker == Some(ChunkerKind::Hybrid);
        let tok_path = match options
            .tokenizer
            .clone()
            .or_else(|| docling_core::env::nonempty("DOCLING_CHUNK_TOKENIZER"))
        {
            Some(p) => Some(p),
            // In legacy mode a missing default tokenizer just skips the
            // hybrid records (no warning — it was never configured); an
            // explicit hybrid request surfaces the resolution error.
            None => match docling_core::chunker::resolve_tokenizer_path(None) {
                Ok(p) => Some(p),
                Err(e) if explicit => return Err(e),
                Err(_) => None,
            },
        };
        if let Some(tok_path) = tok_path {
            match hybrid_chunker(&tok_path, options) {
                Ok(chunker) => {
                    let mut items = Vec::new();
                    chunker.chunk_with(document, &mut |c| {
                        items.push(record_value(&c));
                        true
                    });
                    out["hybrid"] = serde_json::Value::Array(items);
                }
                Err(e) if explicit => return Err(e),
                Err(e) => warn(e),
            }
        }
    }
    #[cfg(not(feature = "chunking"))]
    {
        let _ = warn;
        if options.chunker == Some(ChunkerKind::Hybrid) {
            return Err(
                "the hybrid chunker needs the `chunking` build feature (not enabled)".into(),
            );
        }
    }
    Ok(out)
}

/// The hybrid chunker over the `tokenizer.json` at `tok_path`, budgeted and
/// peer-merged as `options` say.
#[cfg(feature = "chunking")]
fn hybrid_chunker(
    tok_path: &str,
    options: &ChunkOptions,
) -> Result<docling_core::chunker::HybridChunker<docling_core::chunker::HuggingFaceTokenizer>, String>
{
    // An explicit budget is used as given; the default is docling's
    // auto-detected one, the model's 256 less its special tokens (254 for
    // MiniLM, docling-core#1084).
    let tok = match options
        .max_tokens
        .or_else(|| docling_core::env::parse("DOCLING_CHUNK_MAX_TOKENS"))
    {
        Some(n) => docling_core::chunker::HuggingFaceTokenizer::from_file(tok_path, n)?,
        None => docling_core::chunker::HuggingFaceTokenizer::from_file_auto(tok_path)?,
    };
    let mut chunker =
        docling_core::chunker::HybridChunker::new(tok).with_table_format(options.table_format());
    if let Some(mp) = options.merge_peers {
        chunker = chunker.with_merge_peers(mp);
    }
    Ok(chunker)
}

/// One chunk of [`chunk_list`]: the chunk, its contextualized text (the
/// heading path, then the body — what an embedder reads) and, from the
/// hybrid chunker, that text's token count.
#[derive(Debug, Clone)]
pub struct ChunkRecord {
    pub chunk: DocChunk,
    pub contextualized: String,
    /// `None` for the hierarchical chunker, which has no tokenizer —
    /// docling-serve's `num_tokens` is `null` there too.
    pub num_tokens: Option<usize>,
}

/// The `tokenizer.json` the hybrid chunker reads when none is passed:
/// `DOCLING_CHUNK_TOKENIZER`, else `.models/chunk/tokenizer.json` where the
/// asset lookup finds it — the plain relative path when it is nowhere.
pub fn default_tokenizer_path() -> String {
    docling_core::env::nonempty("DOCLING_CHUNK_TOKENIZER")
        .unwrap_or_else(|| docling_core::assets::resolve(".models/chunk/tokenizer.json"))
}

/// The chunks of one chunker, in order — docling-serve's chunk routes
/// (`/v1/chunk/{hybrid,hierarchical}/…`, #1259) as typed records rather
/// than [`chunk_records_with`]'s JSON. The hybrid chunker resolves its
/// tokenizer as [`chunk_records_with`] does for an explicit
/// `chunker: hybrid` (`options.tokenizer`, `DOCLING_CHUNK_TOKENIZER`,
/// `.models/chunk/tokenizer.json`) and errors when none is usable, or in a
/// build without the `chunking` feature.
pub fn chunk_list(
    document: &DoclingDocument,
    kind: ChunkerKind,
    options: &ChunkOptions,
) -> Result<Vec<ChunkRecord>, String> {
    match kind {
        ChunkerKind::Hierarchical => {
            let mut records = Vec::new();
            HierarchicalChunker.chunk_with_format(document, options.table_format(), &mut |chunk| {
                records.push(ChunkRecord {
                    contextualized: contextualize(&chunk),
                    chunk,
                    num_tokens: None,
                });
                true
            });
            Ok(records)
        }
        #[cfg(feature = "chunking")]
        ChunkerKind::Hybrid => {
            use docling_core::chunker::ChunkTokenizer;
            let tok_path = match options
                .tokenizer
                .clone()
                .or_else(|| docling_core::env::nonempty("DOCLING_CHUNK_TOKENIZER"))
            {
                Some(p) => p,
                None => docling_core::chunker::resolve_tokenizer_path(None)?,
            };
            let chunker = hybrid_chunker(&tok_path, options)?;
            let mut records = Vec::new();
            chunker.chunk_with(document, &mut |chunk| {
                let contextualized = contextualize(&chunk);
                // docling-serve: `chunker.tokenizer.count_tokens(text)`
                // over the contextualized text.
                let num_tokens = Some(chunker.tokenizer().count_tokens(&contextualized));
                records.push(ChunkRecord {
                    chunk,
                    contextualized,
                    num_tokens,
                });
                true
            });
            Ok(records)
        }
        #[cfg(not(feature = "chunking"))]
        ChunkerKind::Hybrid => {
            let _ = options;
            Err("the hybrid chunker needs the `chunking` build feature (not enabled)".into())
        }
    }
}
