//! PDF backend for docling.rs.
//!
//! A port of docling's standard PDF pipeline: pdfium extracts the text layer
//! (cells with bounding boxes) and renders page images; a discriminative ONNX
//! stack (layout detection, table structure, OCR) classifies regions; the cells
//! are assembled in reading order into a [`DoclingDocument`].
//!
//! Current stages: pdfium text-cell extraction + page rendering ([`pdfium_backend`])
//! and the deterministic text/reading-order assembly ([`assemble`]). The layout,
//! table-structure and OCR ONNX stages land behind [`Pipeline`] next.

// Without `ml` only the text-layer path runs; the shared assembly/label
// helpers it doesn't exercise stay compiled for API stability (the full
// build still flags genuinely dead code).
#![cfg_attr(not(feature = "ml"), allow(dead_code))]

// Not used directly: `Cargo.toml`'s floor past RUSTSEC-2026-0385 for the
// `ctutils` lopdf's digest pulls in. Named here so cargo's
// `unused_dependencies` lint knows it is meant.
use ctutils as _;

mod adobe_glyph_list;
// Reading-order assembly. Public under `ocr-prep` so the browser pipeline can
// reuse the geometric table reconstruction and its reliability gate (#157).
#[cfg(feature = "ocr-prep")]
#[doc(hidden)]
pub mod assemble;
#[cfg(not(feature = "ocr-prep"))]
mod assemble;
// Vector checkbox squares from the text parser's path walk (#609).
pub mod checkbox;
mod cmap;
mod dp_lines;
#[cfg(feature = "ml")]
pub mod enrich;
// Public so sibling crates (e.g. docling-rag's ONNX embedder) can route their
// own `ort` sessions through the same `DOCLING_RS_EP` selection. Kept as a
// re-export after the logic moved to the shared `docling-onnx` crate —
// `docling_pdf::ep::…` remains the stable path downstream crates code against.
#[cfg(feature = "ml")]
pub use docling_onnx as ep;
// Heading-hierarchy stage (#302): PDF font-name style parsing, outline
// extraction (pure lopdf), and the level-assignment pass. No feature gate on
// the logic itself — only the glyph style pass needs pdfium (`ml`).
#[cfg(feature = "render")]
pub mod dparse_render;
mod font_style;
mod heading_hierarchy;
pub mod layout;
#[cfg(feature = "ml")]
mod mets;
#[cfg(feature = "ner")]
pub mod ner;
mod numbering_lexicon;
#[cfg(feature = "ml")]
mod ocr;
#[cfg(feature = "ml")]
mod ocr_cls;
#[cfg(any(feature = "ml", feature = "ocr-prep"))]
pub mod ocr_det;
#[cfg(feature = "ocr-prep")]
pub mod ocr_prep;
// HEIC/HEIF decoding (#211, #1249): heifer, pure Rust — the native image
// pipeline and the browser OCR build share it.
#[cfg(feature = "heif")]
pub mod heif;
#[cfg(feature = "ml")]
mod orient;
pub mod outline;
pub mod pdfium_backend;
#[cfg(feature = "ml")]
pub mod picture;
#[cfg(feature = "ml")]
pub mod quality;
mod reading_order;
#[cfg(feature = "ml")]
mod redact_ocr;
// Pure-Rust region resampling (page→1024px box-average, crop→448 bilinear) —
// available to the browser TableFormer path (#157 stage 3), not just `ml`.
#[cfg(feature = "ocr-prep")]
pub mod resample;
#[cfg(feature = "ocr-prep")]
pub mod scanned;
// Built-in standard-14 font metrics for the pure-Rust text parser (#187) —
// no feature gate: the wasm/pdf-text path needs them like the native one.
pub mod info;
pub mod pdf_meta;
// What the reader repaired to read a file (#934) — typed provenance, on
// demand; pure Rust like `pdf_meta`.
pub mod repairs;
pub use repairs::{pdf_repairs, try_pdf_repairs, PdfRepair, RepairInspectError};
// Embedded images as picture images (#1007, `use_embedded_picture_images`).
#[cfg(feature = "render")]
pub mod embedded;
mod encodings;
mod glyph_names;
mod limits;
#[cfg(feature = "render")]
pub mod raster;
#[cfg(feature = "render")]
pub mod render;
mod script_position;
mod std14;
mod symbol_fonts;
#[cfg(feature = "ml")]
mod table_tokens;
#[cfg(feature = "ml")]
pub mod tableformer;
#[cfg(feature = "ml")]
mod tesseract;
pub mod textparse;
#[cfg(feature = "ocr-prep")]
pub mod tf_core;
// docling's TableFormer cell matcher — pure Rust, shared with the browser
// TableFormer path (#157 stage 3).
#[cfg(feature = "ocr-prep")]
pub mod tf_match;
pub mod timing;
mod tounicode;

#[cfg(feature = "ml")]
use std::collections::BTreeMap;
use std::fmt;
#[cfg(feature = "ml")]
use std::sync::mpsc::{sync_channel, Receiver};
#[cfg(feature = "ml")]
use std::sync::{Arc, Mutex};

// An execution provider only exists on its OS, and ort's prebuilt ONNX
// Runtime binaries follow suit — requesting an impossible pairing otherwise
// surfaces as a cryptic ort-sys linker error ("no builds available that
// satisfy the requested feature set"). Catch it at type-check time with an
// actionable message instead.
#[cfg(all(feature = "coreml", not(target_vendor = "apple")))]
compile_error!(
    "the `coreml` execution provider exists only on Apple targets (macOS/iOS). \
     On Linux use `--features cuda` or `--features tensorrt` (NVIDIA), on \
     Windows also `--features directml`, or build without EP features for CPU."
);
#[cfg(all(feature = "directml", not(target_os = "windows")))]
compile_error!(
    "the `directml` execution provider exists only on Windows. On Linux use \
     `--features cuda` or `--features tensorrt` (NVIDIA), on macOS \
     `--features coreml`, or build without EP features for CPU."
);
#[cfg(all(any(feature = "cuda", feature = "tensorrt"), target_vendor = "apple"))]
compile_error!(
    "the `cuda`/`tensorrt` execution providers have no Apple builds (no NVIDIA \
     support on macOS). Use `--features coreml` there, or build without EP \
     features for CPU."
);

use docling_core::DoclingDocument;
pub use docling_core::EncryptionError;
// The env-knob helpers only gate ML-pipeline diagnostics and tuning; the
// pure text-layer (wasm) build has no call sites.
#[cfg(feature = "ml")]
use docling_core::Node;
#[cfg(feature = "ml")]
use docling_core::{debug_log, env};
#[cfg(feature = "ml")]
use pdfium_backend::TextLayer;

pub use dp_lines::WordGap;
pub use heading_hierarchy::HeadingHierarchyOptions;
#[cfg(feature = "ml")]
pub use mets::{convert_mets_gbs, convert_mets_gbs_with_options, convert_mets_gbs_with_pipeline};
#[cfg(feature = "ml")]
pub use ocr::{OcrEngine, OcrLang, OcrMode, OcrModel, RecognizedLine};
#[cfg(feature = "render")]
pub use pdfium_backend::PdfDocument;
pub use pdfium_backend::TextOptions;
pub use pdfium_backend::{PdfPage, TextCell};
#[cfg(feature = "ml")]
pub use tesseract::{
    installed_languages as tesseract_languages, lang_arg as tesseract_lang_arg, TesseractOptions,
};
// Plain page rasterization (#243) — pdfium only, no models.
#[cfg(feature = "render")]
pub use pdfium_backend::{render_pages, RenderedPage};
#[cfg(feature = "ml")]
pub use render::Omission;

/// Errors from the PDF backend. Detailed and surfaced (never silently skipped).
#[derive(Debug)]
pub enum PdfError {
    /// pdfium failed to bind, open, or read the document (and, historically,
    /// any pipeline error outside the models).
    Pdfium(String),
    /// The document itself: an object model lopdf cannot read, a page no
    /// renderer can draw, a page range outside it.
    Document(String),
    /// The layout ONNX model failed to load or run.
    Layout(String),
    /// The OCR ONNX model failed to load or run.
    Ocr(String),
    /// The document budget ([`Pipeline::document_timeout`]) ran out between
    /// two pages. Internally the sentinel that stops the page walk; a caller
    /// never sees it from [`Pipeline::convert`] — the conversion returns the
    /// pages it finished and reports the cut through [`Completion`].
    Timeout(String),
    /// The document is encrypted and the password given (or none) does not
    /// open it (#636) — the typed value a caller prompts for a password on,
    /// reachable through [`std::error::Error::source`] too. Its text is the
    /// one docling raises.
    Encrypted(EncryptionError),
    /// The conversion was cancelled through its [`CancelToken`]
    /// ([`Pipeline::set_cancel`], #1260) before it finished.
    Cancelled,
}

impl fmt::Display for PdfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PdfError::Pdfium(m) => write!(f, "pdf: pdfium error: {m}"),
            PdfError::Document(m) => write!(f, "pdf: {m}"),
            PdfError::Layout(m) => write!(f, "pdf: {m}"),
            PdfError::Ocr(m) => write!(f, "pdf: {m}"),
            PdfError::Timeout(m) => write!(f, "pdf: {m}"),
            PdfError::Encrypted(EncryptionError::WrongPassword) => {
                f.write_str("pdf: the PDF is encrypted and the password is wrong")
            }
            PdfError::Encrypted(EncryptionError::NeedPassword) => {
                f.write_str("pdf: the PDF is encrypted: a password is required")
            }
            PdfError::Encrypted(e) => write!(f, "pdf: the PDF is encrypted: {e}"),
            PdfError::Cancelled => f.write_str("pdf: the conversion was cancelled"),
        }
    }
}

/// How a conversion ended: every selected page, or the pages that fit the
/// document budget (docling's `document_timeout`, `PARTIAL_SUCCESS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completion {
    /// Every selected page was processed.
    Complete,
    /// The budget ran out: `pages_done` of `pages_selected` pages are in the
    /// document, the rest were never rendered (or never processed).
    TimedOut {
        pages_done: usize,
        pages_selected: usize,
        budget: std::time::Duration,
    },
}

/// One finished page, as the per-page progress hook
/// ([`Pipeline::set_progress`]) reports it — docling's `PageCompletedProgress`
/// minus the document fields the caller adds (#783).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageProgress {
    /// The page's 1-based number in the document: a page window keeps the
    /// source numbering, so a `2-3` window reports pages 2 and 3.
    pub page_no: usize,
    /// Pages finished so far in this conversion, this one included. On the
    /// parallel walks pages finish out of order, so this — not `page_no` —
    /// drives a progress bar.
    pub pages_done: usize,
    /// Pages the conversion selected: the window's size, else the whole
    /// document.
    pub pages_selected: usize,
}

/// The per-page progress hook: shared with the parallel workers, so it must
/// be cheap and thread-safe.
pub type PageProgressHook = std::sync::Arc<dyn Fn(PageProgress) + Send + Sync>;

impl Completion {
    pub fn timed_out(&self) -> bool {
        matches!(self, Completion::TimedOut { .. })
    }

    /// docling's `ErrorItem.error_message` for the cut, `None` when complete.
    pub fn message(&self) -> Option<String> {
        match self {
            Completion::Complete => None,
            Completion::TimedOut {
                pages_done,
                pages_selected,
                budget,
            } => Some(format!(
                "document timeout of {:.3}s exceeded after {pages_done} of {pages_selected} \
                 pages; the output holds the pages processed",
                budget.as_secs_f64()
            )),
        }
    }
}

/// A converted document and how its conversion ended ([`Completion`]).
#[derive(Debug, Clone)]
pub struct Converted {
    pub document: DoclingDocument,
    pub completion: Completion,
}

/// A cooperative cancellation flag for a running conversion (#1260): a
/// clone handed to [`Pipeline::set_cancel`] and one kept by the caller, who
/// [`cancel`](Self::cancel)s from any thread. It is checked where the
/// [`document_timeout`](Pipeline::document_timeout) is — between pages, on
/// the renderer and every worker — so a page in flight finishes and the walk
/// stops before the next; the conversion then fails with
/// [`PdfError::Cancelled`] instead of assembling a document nobody waits
/// for. docling-serve cancels when the HTTP client goes away, which is what
/// frees its one shared warm pipeline for the requests queued behind it.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the conversion to stop at its next page boundary. Idempotent.
    pub fn cancel(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// What ends a page walk early: the document budget's deadline (#497) and
/// the caller's cancellation (#1260), checked together at the same page
/// boundaries.
#[derive(Debug, Clone, Default)]
struct Budget {
    deadline: Option<std::time::Instant>,
    cancel: Option<CancelToken>,
}

impl Budget {
    fn cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(CancelToken::is_cancelled)
    }
}

/// Has the document budget run out, or the conversion been cancelled?
/// Either stops the walk through the same sentinel; the caller tells them
/// apart afterwards with [`Budget::cancelled`].
fn expired(budget: &Budget) -> bool {
    budget.cancelled()
        || budget
            .deadline
            .is_some_and(|d| std::time::Instant::now() >= d)
}

/// The sentinel the page walks stop on once the budget is gone.
fn timeout_sentinel() -> PdfError {
    PdfError::Timeout("document timeout exceeded".into())
}

impl std::error::Error for PdfError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PdfError::Encrypted(e) => Some(e),
            _ => None,
        }
    }
}

#[cfg(feature = "pdfium")]
impl From<pdfium_render::prelude::PdfiumError> for PdfError {
    fn from(e: pdfium_render::prelude::PdfiumError) -> Self {
        // A failed dlopen means the library this build was asked to use
        // (`pdfium` feature) is not there. Say what to do instead of leaking
        // the raw loader error.
        if matches!(e, pdfium_render::prelude::PdfiumError::LoadLibraryError(_)) {
            // The loader error pretty-prints over several lines; compact it.
            let detail = e
                .to_string()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            return PdfError::Pdfium(format!(
                "the pdfium library is not installed. This build's `pdfium` feature \
                 was asked for it (DOCLING_RS_RENDERER=pdfium, or a file the pure-Rust \
                 object model cannot read): point PDFIUM_DYNAMIC_LIB_PATH at a directory \
                 containing the pdfium library, or unset DOCLING_RS_RENDERER — the \
                 default renderer needs no library. Declarative formats (DOCX, HTML, \
                 Markdown, …) never need it. [{detail}]"
            ));
        }
        PdfError::Pdfium(e.to_string())
    }
}

/// Convert a PDF's **embedded text layer only** — no ONNX, no
/// threads: the pure-Rust content-stream parser ([`textparse`]) feeds the same
/// orphan-region assembly the `no_ocr` pipeline flag uses, so text-layer PDFs
/// come out identical to `--text-layer-only` (flat, line-grouped paragraphs in reading
/// order; no headings/lists/tables/pictures, and no hyperlink recovery).
///
/// This is the only conversion entry compiled without the `ml` feature (it is
/// what a wasm32 build runs). A scanned/image-only PDF (no embedded text
/// layer) yields an empty document rather than an error, same as `no_ocr` —
/// callers can detect that and fall back to an OCR-capable build.
pub fn convert_text_layer(bytes: &[u8], name: &str) -> Result<DoclingDocument, PdfError> {
    convert_text_layer_pages(bytes, name, None)
}

/// The error for bytes no reader here can parse as a PDF — not a PDF at
/// all, or one damaged past the parser's repairs. Said about the file, not
/// about a missing renderer or text layer: no library would read it either.
pub(crate) const UNREADABLE: &str =
    "not a readable PDF: the file is damaged or not a PDF (its structure could not be parsed)";

/// [`convert_text_layer`] restricted to a **1-based inclusive** page window
/// (issue #80's `--pages`); `None` converts everything. The window is
/// validated the same way as [`Pipeline::pages`]: `first <= last`, 1-based,
/// and it must select at least one existing page.
pub fn convert_text_layer_pages(
    bytes: &[u8],
    name: &str,
    pages: Option<(usize, usize)>,
) -> Result<DoclingDocument, PdfError> {
    convert_text_layer_pages_with(bytes, name, pages, None)
}

/// [`convert_text_layer_pages`] with the word-gap rule of the text layer's
/// line and word contraction (#921, [`WordGap`]); `None` = the process
/// default (`DOCLING_RS_PDF_WORD_GAP`, else [`WordGap::Adaptive`]).
pub fn convert_text_layer_pages_with(
    bytes: &[u8],
    name: &str,
    pages: Option<(usize, usize)>,
    word_gap: Option<WordGap>,
) -> Result<DoclingDocument, PdfError> {
    convert_text_layer_pages_opts(
        bytes,
        name,
        pages,
        TextOptions {
            word_gap,
            ..TextOptions::from_env()
        },
    )
}

/// [`convert_text_layer_pages`] with every text-layer setting (#921): the
/// word-gap rule and whether typographic punctuation is kept as drawn.
pub fn convert_text_layer_pages_opts(
    bytes: &[u8],
    name: &str,
    pages: Option<(usize, usize)>,
    text: TextOptions,
) -> Result<DoclingDocument, PdfError> {
    convert_text_layer_pages_impl(bytes, name, pages, text, false)
}

/// [`convert_text_layer_pages_opts`] without the vestigial-text-layer drop:
/// sparse or short embedded text (a one-line PDF, a few words per page) is
/// returned as extracted instead of being emptied so an OCR-capable caller
/// can fall back. For callers that already know OCR is off the table (an
/// explicit `text_layer_only` request in a text-layer-only build); `Auto` /
/// OCR-fallback callers should keep using [`convert_text_layer_pages_opts`].
pub fn convert_text_layer_pages_unfiltered(
    bytes: &[u8],
    name: &str,
    pages: Option<(usize, usize)>,
    text: TextOptions,
) -> Result<DoclingDocument, PdfError> {
    convert_text_layer_pages_impl(bytes, name, pages, text, true)
}

fn convert_text_layer_pages_impl(
    bytes: &[u8],
    name: &str,
    pages: Option<(usize, usize)>,
    text: TextOptions,
    keep_sparse: bool,
) -> Result<DoclingDocument, PdfError> {
    if let Some((first, last)) = pages {
        if first == 0 || last < first {
            return Err(PdfError::Pdfium(format!(
                "invalid page range {first}-{last} (pages are 1-based, first <= last)"
            )));
        }
    }
    let mut doc = DoclingDocument::new(name);
    // A file nothing can open is an error, not a PDF that merely has no
    // text layer (the caller's "scanned? needs OCR" hint).
    let Some(mut parser) = textparse::PageTextParser::open(bytes) else {
        return Err(PdfError::Document(UNREADABLE.into()));
    };
    parser.set_word_gap(text.word_gap);
    parser.set_keep_typography(Some(text.keep_typography));
    // Pages are parsed, assembled and dropped one at a time: holding every
    // page's cells until the end made the peak scale with the whole file —
    // and a page window still paid for every page outside it.
    let total = parser.page_count();
    let mut tally = textparse::TextLayerTally::default();
    for i in 0..total {
        let selected = pages.is_none_or(|(first, last)| (first..=last).contains(&(i + 1)));
        // A page outside the window only feeds the vestigial verdict below,
        // so it is parsed only until that verdict is settled (on any real
        // text layer, by the first page or two).
        if !selected && tally.proves_text(total) {
            continue;
        }
        let page = parser.text_page(i);
        tally.add(&page);
        if !selected {
            continue;
        }
        let mut regions = Vec::new();
        assemble::add_orphan_regions(&mut regions, &page.cells);
        let table_rows = vec![None; regions.len()];
        let enrich_out = vec![None; regions.len()];
        let (mut nodes, links) =
            assemble::assemble_text_layer_page(&page, regions, &table_rows, &enrich_out, None);
        assemble::float_running_head(&mut nodes, &page.cells);
        assemble::stamp_page_no(&mut nodes, i + 1);
        doc.nodes_mut().extend(nodes);
        doc.links.extend(links);
    }
    // A vestigial layer (a few typed-in form fields over scanned pages) is not
    // the document's text: return the empty document, which callers already
    // report as "no text layer" — so an OCR-capable caller falls back to OCR
    // instead of proudly extracting thirteen characters. An explicit
    // unfiltered text-layer request keeps it.
    if !keep_sparse && tally.is_vestigial() {
        return Ok(DoclingDocument::new(name));
    }
    if let Some((first, last)) = pages {
        if first > total {
            return Err(PdfError::Pdfium(format!(
                "page range {first}-{last} is outside the document ({total} page(s))"
            )));
        }
    }
    assemble::merge_continuations(doc.nodes_mut(), assemble::Continuations::Lines);
    // Grown a page at a time, the node vector can be up to half spare
    // capacity — hundreds of MB on a long document, held for its lifetime.
    doc.nodes_mut().shrink_to_fit();
    Ok(doc)
}

/// Whether a PDF's embedded text layer is the document's text — the verdict
/// behind [`Pipeline::text_layer_auto`]: `true` when the pages carry real
/// text, `false` for a scanned / image-only file or a vestigial layer (a few
/// typed-in form fields over scans; [`textparse::TextLayerTally`]'s rule,
/// the one [`convert_text_layer`] answers with an empty document). Pure
/// Rust, no render, no model: the pages are parsed only until the verdict
/// is settled — on a digital document, by the first page or two; a scanned
/// one is walked to the end, which is cheap (its content streams hold no
/// text). Every page counts, not just a page window: the window is the
/// caller's output selection, the document's nature is the whole file's.
/// An unreadable file is an error, as on every other path.
pub fn text_layer_has_text(bytes: &[u8], password: Option<&str>) -> Result<bool, PdfError> {
    let Some(mut parser) = textparse::PageTextParser::open_with_password(bytes, password) else {
        return Err(PdfError::Document(UNREADABLE.into()));
    };
    let total = parser.page_count();
    let mut tally = textparse::TextLayerTally::default();
    for i in 0..total {
        if tally.proves_text(total) {
            return Ok(true);
        }
        tally.add(&parser.text_page(i));
    }
    Ok(!tally.is_vestigial())
}

/// Threads ONNX inference may use, capped by `DOCLING_RS_PDF_THREADS` if set.
/// Defaults to the available parallelism (ort otherwise picks a low number).
#[cfg(feature = "ml")]
pub(crate) fn intra_threads() -> usize {
    if let Some(n) = env::parse::<usize>("DOCLING_RS_PDF_THREADS").filter(|&n| n > 0) {
        return n;
    }
    env::cpu_budget()
}

#[cfg(feature = "ml")]
/// TableFormer's intra-op width (#262): `DOCLING_RS_TF_INTRA` explicitly,
/// else the shared [`intra_threads`] budget. The shared TF session used to
/// take the raw host width on top of the already-sized worker pools —
/// under a cgroup CPU limit that oversubscription showed up as constant
/// throttling and ~66% higher peak memory (each intra thread carries its own
/// arena slab); the reporter's 4-CPU/8-core case dropped from 2.2 GB to
/// 1.3 GB peak by capping this pool.
pub(crate) fn tf_intra() -> usize {
    if let Some(n) = env::parse::<usize>("DOCLING_RS_TF_INTRA").filter(|&n| n > 0) {
        return n;
    }
    intra_threads()
}

#[cfg(feature = "ml")]
/// True when `DOCLING_RS_FP32` forces the full-precision models even where
/// an INT8 variant sits next to the fp32 default.
pub(crate) fn fp32_forced() -> bool {
    env::flag("DOCLING_RS_FP32")
}

#[cfg(feature = "ml")]
/// Should the int8 model defaults be skipped in favor of fp32? Either the
/// user said so (`DOCLING_RS_FP32`), or a GPU execution provider is selected
/// (#74) — the int8 exports are QDQ graphs calibrated for CPU kernels and
/// only conformance-validated there. An explicit `DOCLING_*_ONNX` path
/// override still wins over this at every call site.
pub(crate) fn prefer_fp32() -> bool {
    fp32_forced() || docling_onnx::prefers_fp32()
}

#[cfg(feature = "render")]
/// Resolve a default (CWD-relative) asset path — the shared chain in
/// [`docling_core::assets`]: CWD, then next to the executable and one level
/// above it (the `scripts/install/install.sh` layout).
pub(crate) fn resolve_asset(rel: &str) -> String {
    docling_core::assets::resolve(rel)
}

/// One resolved runtime asset — which file a stage would load right now,
/// given the CWD, the env overrides and the int8/fp32 preference.
#[cfg(feature = "ml")]
#[derive(Debug, Clone)]
pub struct ModelEntry {
    /// Pipeline stage, e.g. `layout`, `tableformer.decoder`, `ocr.rec`.
    pub stage: &'static str,
    /// The resolved path (absolute or CWD-relative, as it will be opened).
    pub path: String,
    /// Whether the file exists right now.
    pub found: bool,
    /// File size in bytes (0 when missing) — enough to tell an int8 quant
    /// from an fp32 graph, or a stale model from a re-published one, at a
    /// glance without hashing gigabytes per request.
    pub bytes: u64,
    /// Why the stage's model failed to load the last time this process
    /// tried (#1431; the TableFormer graphs so far) — a file can be found
    /// and still be unusable: truncated, its external data missing, refused
    /// by the execution provider. `None` before any load, after a
    /// successful one, and for the stages that do not record it.
    pub load_error: Option<String>,
}

/// Resolve the whole runtime model set **without loading anything** — the
/// exact selection each stage performs at load time (layout honors the
/// int8/fp32 preference, TableFormer its decoder ranking, OCR the language
/// pair), plus the pdfium library. docling-serve exposes this at
/// `/v1/config` and logs it at startup, so "the server picked up different
/// models" is one `curl` away instead of a mystery of dissolved tables.
/// Resolution is CWD-relative with an exe-dir fallback, so the answer can
/// legitimately differ between two working directories.
#[cfg(feature = "ml")]
pub fn model_inventory() -> Vec<ModelEntry> {
    fn entry(stage: &'static str, path: String) -> ModelEntry {
        let meta = std::fs::metadata(&path).ok();
        ModelEntry {
            stage,
            found: meta.is_some(),
            bytes: meta.map(|m| m.len()).unwrap_or(0),
            path,
            load_error: stage
                .starts_with("tableformer.")
                .then(tableformer::last_load_error)
                .flatten(),
        }
    }
    let (enc, dec, bbx) = tableformer::resolved_paths();
    let (rec, dict) = ocr::resolve_rec_pair(ocr::OcrLang::from_env());
    let pdfium =
        env::nonempty("PDFIUM_DYNAMIC_LIB_PATH").unwrap_or_else(|| resolve_asset(".pdfium/lib"));
    vec![
        entry(
            "layout",
            model_path(
                "DOCLING_LAYOUT_ONNX",
                ".models/layout_heron.onnx",
                ".models/layout_heron_int8.onnx",
            ),
        ),
        entry("tableformer.encoder", enc),
        entry("tableformer.decoder", dec),
        entry("tableformer.bbox", bbx),
        entry("ocr.rec", rec),
        entry("ocr.dict", dict),
        entry("ocr.textline_ori", ocr_cls::resolve_cls_path()),
        entry("pdfium", pdfium),
    ]
}

/// Resolve a model path: an explicit env override always wins; otherwise the
/// INT8 variant of the default path when it exists on disk (the quantized
/// models are conformance-validated — see docs/PDF_CONFORMANCE.md — and load/run
/// markedly faster on CPU), unless `DOCLING_RS_FP32` opts back into full
/// precision; else the fp32 default.
#[cfg(feature = "ml")]
pub(crate) fn model_path(key: &str, fp32_default: &str, int8_default: &str) -> String {
    if let Some(p) = env::nonempty(key) {
        return p;
    }
    if !prefer_fp32() {
        let p = resolve_asset(int8_default);
        if std::path::Path::new(&p).exists() {
            return p;
        }
    }
    resolve_asset(fp32_default)
}

/// Decode a standalone image with hard resource limits. A crafted image can
/// declare enormous dimensions in a few-KB file; `image::load_from_memory`
/// then tries to allocate the full pixel buffer (e.g. 60000×60000 → ~10 GB),
/// and allocation failure aborts the whole process, bypassing the per-request
/// panic catch. The 256 MiB alloc / 30000-px caps below turn that into a
/// recoverable decode error instead. `DOCLING_RS_MAX_IMAGE_PIXELS` overrides
/// the per-side pixel cap for the rare legitimately-huge scan.
///
/// Gated on `ml`: the only callers (`convert_image`, the METS backend) are
/// ML-only, and the `image` crate is an `ml`-feature dependency — the
/// text-layer wasm build has neither.
#[cfg(feature = "ml")]
pub(crate) fn decode_image_limited(bytes: &[u8]) -> Result<image::RgbImage, PdfError> {
    decode_image_with_max_side(bytes, max_image_side())
}

/// `DOCLING_RS_MAX_IMAGE_PIXELS`: the per-side pixel cap of an image input
/// (30000).
#[cfg(feature = "ml")]
pub(crate) fn max_image_side() -> u32 {
    env::parse("DOCLING_RS_MAX_IMAGE_PIXELS").unwrap_or(30_000)
}

/// The `(horizontal, vertical)` resolution an image input's page is sized by,
/// as docling's `ImageDocumentBackend` reads it (#1093): Pillow's
/// `info["dpi"]` ([`docling_core::image_dpi::resolution`]), 72 when the file
/// records none or the `(1, 1)` / `(0, 0)` placeholders, the axes swapped when
/// the EXIF orientation turned the frame a quarter (`decoded` is the size
/// after [`decode_image_limited`] applied it; docling's `_oriented_frame`
/// compares the sizes the same way). A resolution docling rejects — not
/// finite, zero or negative on one axis — fails its conversion; here it reads
/// as 72, degradation over failure.
#[cfg(feature = "ml")]
fn image_page_dpi(bytes: &[u8], decoded: (u32, u32)) -> (f64, f64) {
    const DEFAULT: (f64, f64) = (72.0, 72.0);
    let dpi = match docling_core::image_dpi::resolution(bytes) {
        None => return DEFAULT,
        Some(d) if d == (1.0, 1.0) || d == (0.0, 0.0) => return DEFAULT,
        Some((x, y)) if !(x.is_finite() && y.is_finite() && x > 0.0 && y > 0.0) => return DEFAULT,
        Some(d) => d,
    };
    let stored = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok());
    match stored {
        Some(size) if size != decoded => (dpi.1, dpi.0),
        _ => dpi,
    }
}

/// Whether `bytes` is an ISOBMFF HEIF/HEIC container (the `ftyp` brands
/// iPhones write). Checked by content, not extension — HEIC regularly
/// arrives misnamed `.jpg`.
pub fn is_heif(bytes: &[u8]) -> bool {
    bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && matches!(
            &bytes[8..12],
            b"heic" | b"heix" | b"hevc" | b"heim" | b"heis" | b"hevm" | b"hevs" | b"mif1" | b"msf1"
        )
}

#[cfg(feature = "ml")]
fn decode_image_with_max_side(bytes: &[u8], max_side: u32) -> Result<image::RgbImage, PdfError> {
    use image::{ImageDecoder, ImageReader};
    use std::io::Cursor;

    if is_heif(bytes) {
        #[cfg(feature = "heif")]
        return heif::decode(bytes, max_side).map_err(|e| PdfError::Pdfium(format!("heif: {e}")));
        #[cfg(not(feature = "heif"))]
        return Err(PdfError::Pdfium(
            "HEIC/HEIF input needs a build with the `heif` cargo feature \
             (rebuild with --features heif)"
                .into(),
        ));
    }

    let mut limits = image::Limits::default();
    limits.max_image_width = Some(max_side);
    limits.max_image_height = Some(max_side);
    limits.max_alloc = Some(256 * 1024 * 1024);

    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| PdfError::Pdfium(format!("image: {e}")))?;
    reader.limits(limits.clone());
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| PdfError::Pdfium(format!("image: {e}")))?;
    // `ImageReader::into_decoder` skips the `total_bytes` check that
    // `ImageReader::decode` performs before `DynamicImage::from_decoder`,
    // and `from_decoder` allocates the full pixel buffer without checking
    // `Limits::max_alloc` (e.g. a 100-byte 27376×26465 GIF allocates ~2.7 GiB
    // despite passing the 30000-px per-side cap). Check it before reading
    // orientation or decoding; leave the decoder's own `set_limits` budget
    // intact so TIFF does not subtract `total_bytes` twice.
    limits
        .reserve(decoder.total_bytes())
        .map_err(|e| PdfError::Pdfium(format!("image: {e}")))?;
    // docling#4247 (2.128, `ImageOps.exif_transpose`): a camera stores the
    // sensor readout plus an orientation tag rather than rotated pixels, so
    // a portrait photo would reach layout and OCR on its side unless the tag
    // is honoured. An unreadable tag is no orientation, not an error.
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder)
        .map_err(|e| PdfError::Pdfium(format!("image: {e}")))?;
    img.apply_orientation(orientation);
    // Transparency onto white, 16-bit samples truncated — docling's
    // `to_rgb` (#1149).
    Ok(ocr_prep::flatten_onto_white(img))
}

/// Image outputs of the PDF/image pipeline (#519/#520): the scale picture
/// crops are delivered at and whether each page's render is kept as the
/// document's page image. See [`Pipeline::images_scale`] /
/// [`Pipeline::generate_page_images`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ImageOutput {
    /// Pixels per PDF point for picture crops and page images — docling's
    /// `images_scale`. `None` keeps the pipeline's own page render (2.0
    /// px/pt), resampling nothing.
    pub scale: Option<f32>,
    /// Keep every page's render as the document's page image — docling's
    /// `generate_page_images`.
    pub page_images: bool,
    /// A picture region holding exactly one safe embedded image gets that
    /// bitmap at native resolution (`dpi` 72) instead of a render crop —
    /// docling's `use_embedded_picture_images` (#1007, docling#5143; see
    /// [`embedded`]). Anything uncertain keeps the crop.
    pub embedded_pictures: bool,
}

#[cfg(feature = "ml")]
/// Whether a page's text layer is furniture rather than its text (#936): a
/// page number, a running header — at most [`SPARSE_LAYER_WORDS`] non-blank
/// words covering under 2 % of the page — beside text drawn as outlines. A
/// digital page's body text covers far more, so it never pays for the
/// orientation probe. The area test alone was not enough: a figure page with
/// a one-line caption (1–2 % covered, 20–30 words — three of the sixteen
/// pages of `2203.01017v2.pdf`) passed it and paid the full-page text
/// detector on every such page, +44 % on the document; the word cap keeps
/// the probe for the layer a sideways outline page keeps (the reporter's
/// `Page 1`: 2 words, 0.05 %).
fn sparse_text_layer(page: &PdfPage) -> bool {
    let (mut covered, mut words) = (0.0f32, 0usize);
    for c in page.cells.iter().filter(|c| !c.text.trim().is_empty()) {
        covered += (c.r - c.l).max(0.0) * (c.b - c.t).max(0.0);
        words += c.text.split_whitespace().count();
    }
    words <= SPARSE_LAYER_WORDS && covered < 0.02 * page.width * page.height
}

#[cfg(feature = "ml")]
/// The detector's longer-side cap for the orientation probe of a page that
/// has a text layer (#945): the pre-#570 budget, enough for the few wide
/// lines the probe scores.
const PROBE_DET_MAX_SIDE: u32 = 960;

#[cfg(feature = "ml")]
/// [`sparse_text_layer`]'s word cap: a page number plus a running header of
/// a few words, not a caption.
const SPARSE_LAYER_WORDS: usize = 12;

#[cfg(feature = "ml")]
/// The layout regions of a page with a text layer that no programmatic text
/// touches — docling's "clusters without any visible programmatic text"
/// (`_find_pdf_aware_layout_ocr_rects`: any text cell intersecting the
/// cluster counts), so their text, if any, is drawn as outlines (#931).
/// Text, furniture and table regions only: pictures have their own pass.
/// Furniture is relabeled `text`, the label region OCR reads.
fn text_less_regions(regions: &[layout::Region], cells: &[TextCell]) -> Vec<layout::Region> {
    regions
        .iter()
        .filter(|r| {
            ocr_prep::is_text_label(r.label)
                || assemble::is_table_like(r.label)
                || matches!(r.label, "page_header" | "page_footer")
        })
        .filter(|r| {
            !cells.iter().any(|c| {
                !c.text.trim().is_empty()
                    && c.r.min(r.r) > c.l.max(r.l)
                    && c.b.min(r.b) > c.t.max(r.t)
            })
        })
        .map(|r| layout::Region {
            label: match r.label {
                "page_header" | "page_footer" => "text",
                l => l,
            },
            ..r.clone()
        })
        .collect()
}

#[cfg(feature = "ml")]
/// docling's `THIN_SHAPE_LINE_HEIGHTS`: a band no thicker than this many
/// text lines is accounted for by any text on it.
const THIN_BAND_LINES: f32 = 2.0;
#[cfg(feature = "ml")]
/// docling's `TEXT_BACKED_MIN_COVERAGE`: a thicker area is accounted for
/// when text covers this share of it.
const TEXT_BACKED_MIN_COVERAGE: f32 = 0.1;
#[cfg(feature = "ml")]
/// The share of a region a bitmap must cover for [`bitmap_regions`] to OCR
/// it.
const BITMAP_REGION_COVER: f32 = 0.5;

#[cfg(feature = "ml")]
/// The layout regions of a page with a text layer that lie on a bitmap the
/// text layer does not account for (#999) — docling's other
/// `_find_pdf_aware_layout_ocr_rects` trigger, "clusters overlapping a
/// bitmap": a scanned form with one typed-in value has text in its table
/// region, so [`text_less_regions`] skipped it and the table read the one
/// native word. The same labels as there; regions [`text_less_regions`]
/// already takes are left to it.
///
/// Narrower than docling, on purpose: docling OCRs every cluster that
/// touches a bitmap. Here the bitmap must cover at least
/// [`BITMAP_REGION_COVER`] of the region, and its part inside the region
/// must not be accounted for by the text layer, judged with docling's own
/// rule for shapes (`_text_accounts_for`: a band no thicker than two text
/// lines is explained by any text on it, a thicker one by text over a
/// tenth of it). A searchable scan — an invisible text layer over the
/// page image — and a digital page's logo or figure beside its text are
/// left to their text layer instead of being OCR'd a second time.
fn bitmap_regions(
    regions: &[layout::Region],
    cells: &[TextCell],
    bitmaps: &[[f32; 4]],
) -> Vec<layout::Region> {
    if bitmaps.is_empty() {
        return Vec::new();
    }
    let ink = |c: &&TextCell| !c.text.trim().is_empty();
    regions
        .iter()
        .filter(|r| {
            ocr_prep::is_text_label(r.label)
                || assemble::is_table_like(r.label)
                || matches!(r.label, "page_header" | "page_footer")
        })
        .filter(|r| {
            // Regions with no text at all are `text_less_regions`'.
            cells
                .iter()
                .filter(ink)
                .any(|c| c.r.min(r.r) > c.l.max(r.l) && c.b.min(r.b) > c.t.max(r.t))
        })
        .filter(|r| {
            let area = ((r.r - r.l) * (r.b - r.t)).max(1.0);
            bitmaps.iter().any(|&[bl, bt, br, bb]| {
                let (l, t, rr, b) = (bl.max(r.l), bt.max(r.t), br.min(r.r), bb.min(r.b));
                let (w, h) = (rr - l, b - t);
                if w <= 0.0 || h <= 0.0 || w * h < BITMAP_REGION_COVER * area {
                    return false;
                }
                let under: Vec<(f32, f32)> = cells
                    .iter()
                    .filter(ink)
                    .filter_map(|c| {
                        let iw = c.r.min(rr) - c.l.max(l);
                        let ih = c.b.min(b) - c.t.max(t);
                        (iw > 0.0 && ih > 0.0).then_some((c.b - c.t, iw * ih))
                    })
                    .collect();
                if under.is_empty() {
                    return true;
                }
                let mut heights: Vec<f32> = under.iter().map(|u| u.0).collect();
                heights.sort_by(f32::total_cmp);
                let line = heights[heights.len() / 2];
                if w.min(h) <= THIN_BAND_LINES * line {
                    return false;
                }
                let covered: f32 = under.iter().map(|u| u.1).sum();
                covered / (w * h) < TEXT_BACKED_MIN_COVERAGE
            })
        })
        .map(|r| layout::Region {
            label: match r.label {
                "page_header" | "page_footer" => "text",
                l => l,
            },
            ..r.clone()
        })
        .collect()
}

#[cfg(feature = "ml")]
/// The OCR'd cells with their recognition confidence, for the per-cell report
/// (#915): a copy of what feeds the page `ocr_score`, kept beside it.
fn cell_confs(scored: &[(TextCell, f32)]) -> Vec<docling_core::OcrCellConfidence> {
    scored
        .iter()
        .map(|(c, conf)| docling_core::OcrCellConfidence {
            text: c.text.clone(),
            l: c.l,
            t: c.t,
            r: c.r,
            b: c.b,
            confidence: *conf,
        })
        .collect()
}

#[cfg(feature = "ml")]
/// The document's report: page scores plus the per-cell OCR confidences (#915).
fn confidence_report(
    confs: std::collections::BTreeMap<usize, docling_core::confidence::PageConfidence>,
    cells: std::collections::BTreeMap<usize, Vec<docling_core::OcrCellConfidence>>,
    layer: &TextLayer,
) -> docling_core::ConfidenceReport {
    cells.into_iter().fold(
        docling_core::ConfidenceReport::from_pages(confs),
        |report, (n, cells)| {
            let report = report.with_ocr_cells(n, cells);
            if layer.drops(n) {
                report.with_forced_ocr(n)
            } else {
                report
            }
        },
    )
}

#[cfg(feature = "ml")]
/// One page's assembled output: typed nodes plus the page's hyperlinks (kept
/// separate so pages processed out of order can be stitched back in page
/// order) and its confidence scores (#183).
type PageOut = (
    Vec<Node>,
    Vec<(String, String)>,
    docling_core::confidence::PageConfidence,
    // The page image, when page images are requested (#520).
    Option<docling_core::PictureImage>,
    // The page's OCR cells with their recognition confidence (#915).
    Vec<docling_core::OcrCellConfidence>,
);

/// One page from its text layer alone — the fastest path: no layout, OCR
/// or TableFormer inference at all. The embedded text cells (if any) become
/// flat, line-grouped paragraphs in reading order via the same
/// orphan-region machinery that normally rescues text the detector missed —
/// here it rescues *all* of it. A page with no text layer (scanned /
/// image-only) yields nothing. Shared by the `no_ocr` worker branch
/// (images, METS) and the worker-less PDF loop of
/// [`Pipeline::convert_text_only`], so `text_layer_only=true` and an
/// `auto` document with text come out byte-identical.
#[cfg(feature = "ml")]
fn text_only_page(
    page: &PdfPage,
    images_scale: Option<f32>,
) -> (
    Vec<Node>,
    Vec<(String, String)>,
    docling_core::confidence::PageConfidence,
) {
    let parse = quality::parse_score(&page.cells);
    let mut regions = Vec::new();
    assemble::add_orphan_regions(&mut regions, &page.cells);
    let table_rows = vec![None; regions.len()];
    let enrich_out = vec![None; regions.len()];
    let conf = quality::page_confidence(parse, &regions, &[]);
    let (nodes, links) = timing::timed("assemble_page", || {
        assemble::assemble_text_layer_page(page, regions, &table_rows, &enrich_out, images_scale)
    });
    (nodes, links, conf)
}

/// The page's image for the document's page images (#520) under `images`:
/// `None` unless page images were requested, or when the page has no bitmap
/// (the text-layer-only paths never render one).
#[cfg(feature = "ml")]
fn page_image_under(
    images: ImageOutput,
    n: usize,
    page: &PdfPage,
) -> Option<docling_core::PictureImage> {
    if !images.page_images {
        return None;
    }
    let image = assemble::page_image(page, images.scale);
    if image.is_none() {
        docling_core::debug_log!("page {}: no page bitmap for the page image", n + 1);
    }
    image
}

#[cfg(feature = "ml")]
/// A page between region resolution and TableFormer: what `prepare_page`
/// produced and `complete_page` still needs, so a pool worker can park the
/// page while another worker holds the shared TableFormer (see `Staged`).
struct Prepared {
    regions: Vec<layout::Region>,
    ocr_confs: Vec<f32>,
    ocr_cells: Vec<docling_core::OcrCellConfidence>,
    parse: Option<f64>,
    /// The OCR lines read inside the pictures of a text-layer page under
    /// `picture_ocr` (#1219), hung on the assembled pictures.
    picture_text: Vec<pdfium_backend::TextCell>,
    /// The table regions `keep_table_regions` keeps beside their released
    /// words (#1371), emitted as empty tables after assembly.
    kept_tables: Vec<layout::Region>,
}

#[cfg(feature = "ml")]
/// A pool worker's per-page outcome. `NeedsTables` is a page whose only
/// remaining stage is the shared TableFormer, which was busy when the worker
/// got there: rather than block on the mutex — one worker idle for the
/// whole of another worker's table decode, ~9.5 s of the 60-page .NET slice
/// on a 2-worker pool — the worker keeps the page aside, pulls the next one
/// off the render channel, and comes back once the slot is free. Results
/// are reassembled by page index anyway, so completion order is free.
enum Staged {
    Done(PageOut),
    NeedsTables(Prepared),
}

#[cfg(feature = "ml")]
/// How many pages a pool worker keeps parked on the TableFormer before it
/// falls back to waiting: each carries its ~5 MB bitmaps, so this bounds the
/// extra residency to two pages per worker on top of the render channel.
const MAX_DEFERRED_PAGES: usize = 2;

#[cfg(feature = "ml")]
/// The pool-wide TableFormer slot: one instance shared by every worker, loaded
/// lazily on the first table region any worker sees. Tables appear on a
/// minority of pages, so per-worker copies mostly multiplied ~0.4 GB of
/// weights+arenas by the pool size for nothing; a single shared instance keeps
/// the peak flat regardless of pool width, and a table's structure prediction
/// is independent of which worker runs it, so output is byte-identical. The
/// mutex serialises concurrent tables — the shared instance is loaded with the
/// full intra-op thread budget to compensate (one wide TableFormer instead of
/// several narrow ones).
enum TfSlot {
    /// Not attempted yet (no table seen so far).
    Unloaded,
    /// Load attempted, graphs absent — geometric fallback (warned once) —
    /// or `geometric_tables` asked for that fallback.
    Missing,
    /// Load attempted, graphs present but not loadable (#1431) — the
    /// geometric fallback too, warned once with `reason`, and reported on
    /// the documents whose tables took it: `unserved` is set by a table
    /// region that found the slot so, and cleared by
    /// [`Pipeline::take_table_structure_error`].
    Failed {
        reason: String,
        unserved: bool,
    },
    Ready(tableformer::TableFormer),
}

#[cfg(feature = "ml")]
impl TfSlot {
    /// Load TableFormer on the first call: `Ready`, `Missing` when its
    /// graphs are absent (the geometric fallback — degradation, not an
    /// error), `Failed` when they would not load. Later calls are no-ops
    /// either way.
    fn load(&mut self) {
        if matches!(self, TfSlot::Unloaded) {
            *self = match tableformer::TableFormer::try_load_with(tf_intra()) {
                Ok(tf) => TfSlot::Ready(tf),
                Err(tableformer::Unavailable::Missing) => TfSlot::Missing,
                Err(tableformer::Unavailable::LoadFailed(reason)) => TfSlot::Failed {
                    reason,
                    unserved: false,
                },
            };
        }
    }
}

#[cfg(feature = "ml")]
type SharedTables = Arc<Mutex<TfSlot>>;

#[cfg(feature = "ml")]
/// The same lazy shared-slot pattern for the (rarer still) enrichment models:
/// one instance per pipeline, loaded on the first region that needs it.
enum EnrichSlot<T> {
    Unloaded,
    /// Load attempted, model files absent — enrichment skipped (warned once).
    Missing,
    Ready(T),
}

#[cfg(feature = "ml")]
type SharedClassifier = Arc<Mutex<EnrichSlot<enrich::PictureClassifier>>>;
#[cfg(feature = "ml")]
type SharedCodeFormula = Arc<Mutex<EnrichSlot<enrich::CodeFormula>>>;

#[cfg(feature = "ml")]
/// The opt-in enrichment passes, mirroring docling's `PdfPipelineOptions`
/// flags (`do_picture_classification`, `do_code_enrichment`,
/// `do_formula_enrichment`). All off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnrichmentOptions {
    /// Classify each picture with DocumentFigureClassifier (26 classes).
    pub picture_classification: bool,
    /// Rewrite code blocks (and detect their language) with CodeFormulaV2.
    pub code: bool,
    /// Decode display formulas to LaTeX with CodeFormulaV2.
    pub formula: bool,
}

#[cfg(feature = "ml")]
impl EnrichmentOptions {
    fn any(&self) -> bool {
        self.picture_classification || self.code || self.formula
    }
}

#[cfg(feature = "ml")]
/// The layout model's input for a page: the pypdfium2-exact scale-1.0 page
/// image (#478) when the renderer produced one, else the legacy stretch of the 2×
/// bitmap (browser / METS paths) — see [`layout::LayoutSrc`]. Public so the
/// diagnostic examples feed [`layout::LayoutModel::predict`] the same input
/// the pipeline does.
pub fn layout_src(page: &PdfPage) -> layout::LayoutSrc<'_> {
    match &page.image_layout {
        Some(img) => layout::LayoutSrc::PageImage(img),
        None => layout::LayoutSrc::Raw(&page.image),
    }
}

#[cfg(feature = "ml")]
/// RapidOCR's longest side (`Global.max_side_len`, 2000): docling renders the
/// OCR input at `OcrOptions.scale` = 3 and RapidOCR then shrinks what exceeds
/// this before detecting and recognizing, so that is the resolution its
/// models actually see.
pub(crate) const RAPIDOCR_MAX_SIDE: f32 = 2000.0;

#[cfg(feature = "ml")]
/// The px/pt the OCR reads a page at: the caller's `ocr_scale` when set; else,
/// for a standalone bitmap input — its own scale-1.0 page, a resolution the
/// pipeline did not choose — docling's rule (#570): three pixels per point
/// (`OcrOptions.scale`), shrunk so the longer side stays within RapidOCR's
/// 2000 px (a 754 × 1000 scanned form reads at 2.0; a 3000 px photo at 0.67,
/// as RapidOCR would downsample it). `None` for a rendered page (PDF, hOCR),
/// which keeps its own render — the 2.0 px/pt the conformance baselines are
/// pinned to. Measured on FUNSD at 1.0 / 2.0 / 3.0 px/pt: 0.825 / 0.856 /
/// 0.836 word recall — the recognizer likes its crops at the resolution
/// RapidOCR hands it, no more.
fn page_ocr_scale(ocr_scale: Option<f32>, width: f32, height: f32, scale: f32) -> Option<f32> {
    if ocr_scale.is_some() || scale != 1.0 {
        return ocr_scale;
    }
    let longest = width.max(height);
    if longest <= 0.0 {
        return None;
    }
    let s = 3.0f32.min(RAPIDOCR_MAX_SIDE / longest);
    ((s - 1.0).abs() > 1e-3).then_some(s)
}

#[cfg(feature = "ml")]
/// The bitmap + px/pt scale the OCR reads (#254, docling#3877's
/// `OcrOptions.scale`): the page's own render unless `ocr_scale` asks for a
/// different resolution, where a PIL-bicubic resample of that render is built
/// once per page (cached in `cache`) and shared by every OCR pass. Resampling
/// — rather than a second native pdfium render — keeps one code path across
/// PDF, image, and hOCR inputs and leaves the layout/TableFormer pixels (and
/// with them the conformance baseline) untouched; the 144-dpi base render is
/// itself supersampled down from 216 dpi, so an upscaled OCR view loses
/// little against a native render.
fn ocr_input<'a>(
    cache: &'a mut Option<image::RgbImage>,
    image: &'a image::RgbImage,
    scale: f32,
    ocr_scale: Option<f32>,
) -> (&'a image::RgbImage, f32) {
    match ocr_scale {
        Some(s) if (s - scale).abs() > 1e-3 && image.width() > 1 => {
            let f = s / scale;
            let img = cache.get_or_insert_with(|| {
                let dw = ((image.width() as f32 * f).round() as u32).max(1);
                let dh = ((image.height() as f32 * f).round() as u32).max(1);
                resample::pil_resize(image, dw, dh, resample::PilFilter::Bicubic)
            });
            (img, s)
        }
        _ => (image, scale),
    }
}

#[cfg(feature = "ml")]
/// A self-contained set of the per-page models (layout, OCR). Each parallel
/// page-worker owns its own `Worker` so inference runs concurrently without
/// sharing an ONNX session (`ort`'s `Session::run` is `&mut self`); only the
/// rarely-hit TableFormer is shared (see [`TfSlot`]).
struct Worker {
    /// `None` when `no_ocr` skips layout entirely — no model load, no inference.
    layout: Option<layout::LayoutModel>,
    ocr: OcrSlot,
    /// What this worker's OCR requests met since the pipeline last asked
    /// (#1210): set by [`Self::ocr_model`] whenever a page wants OCR, read
    /// and cleared by [`Pipeline::take_ocr_status`]. `None` = no request.
    ocr_status: Option<docling_core::OcrStatus>,
    det: SharedDet,
    /// Text-detector results computed ahead of a page's OCR pass (#429), keyed
    /// by page index: the detector reads nothing but the page image, so it
    /// runs on its own thread while the layout model predicts — see
    /// [`Self::detect_alongside`] — and the OCR block collects the boxes here
    /// instead of paying for detection serially.
    pending_det: BTreeMap<usize, Result<Vec<ocr_det::DetBox>, String>>,
    /// This worker's intra-op thread budget — also the OCR lane count (see
    /// [`ocr::OcrModel::load_with`]): a pool worker with two threads runs two
    /// single-thread recognisers, the primary as many as its cores.
    intra: usize,
    /// Shared TableFormer slot; `None` when `no_table_former`/`no_ocr` skip it.
    tables: Option<SharedTables>,
    /// Shared enrichment slots; `None` unless the corresponding flag is on.
    classifier: Option<SharedClassifier>,
    code_formula: Option<SharedCodeFormula>,
    enrich: EnrichmentOptions,
    /// Skip layout, OCR, and TableFormer; reconstruct text purely from the PDF's
    /// embedded text layer. See [`Pipeline::no_ocr`].
    no_ocr: bool,
    /// Discard the embedded text layer and OCR every page. See
    /// [`Pipeline::force_full_page_ocr`].
    force_full_page_ocr: bool,
    /// OCR a page whose text layer [`quality::is_broken_text_layer`] judges
    /// broken, that page only (#1006). See
    /// [`Pipeline::replace_broken_text_layer`].
    replace_broken_text_layer: bool,
    /// Read the pictures of a text-layer page (#1219). See
    /// [`Pipeline::picture_ocr`].
    picture_ocr: bool,
    /// Keep text-panel pictures as pictures instead of demoting them to
    /// paragraphs. See [`Pipeline::no_text_panels`].
    no_text_panels: bool,
    /// Tables off: keep each layout table region as an empty table (#1371).
    /// See [`Pipeline::keep_table_regions`].
    keep_table_regions: bool,
    /// Never run OCR, but keep layout + TableFormer (#244) — docling's
    /// `do_ocr=False`. See [`Pipeline::skip_ocr`].
    skip_ocr: bool,
    /// Which recognition model [`Self::ocr`] loads. See [`Pipeline::ocr_lang`].
    ocr_lang: ocr::OcrLang,
    /// Which engine [`Self::ocr`] is (#460). See [`Pipeline::ocr_engine`].
    ocr_engine: ocr::OcrEngine,
    /// Tesseract's `-l` argument (#460). See [`Pipeline::tesseract_lang`].
    tesseract_lang: Option<String>,
    /// OCR render scale override (px/pt, #254). See [`Pipeline::ocr_scale`].
    ocr_scale: Option<f32>,
    /// RapidOCR's line orientation handling (#666), handed to the PP-OCR
    /// recognizer. See [`Pipeline::ocr_textline_orientation`].
    textline_orientation: bool,
    /// Picture-crop scale and page images (#519/#520). See [`ImageOutput`].
    images: ImageOutput,
}

#[cfg(feature = "ml")]
/// The worker's lazily-loaded OCR recognition model. `Missing` records a
/// failed load (#244: degradation over failure — a deployment without the OCR
/// model still gets layout + TableFormer, and OCR-dependent regions stay
/// empty) so the load isn't retried per page. It keeps the load error: every
/// later conversion that wants OCR reports it on its result (#1210), not
/// only the first one the one-time warning reached.
enum OcrSlot {
    Unloaded,
    Ready(Recognizer),
    Missing(String),
}

#[cfg(feature = "ml")]
/// The loaded OCR engine (#460): PP-OCRv3 via ONNX Runtime or the
/// `tesseract` binary. Both answer the two questions the page assembly asks
/// — line cells for text regions, word cells for table regions — in page
/// points with a 0–1 confidence, so the call sites never know which runs.
pub(crate) enum Recognizer {
    PpOcr(ocr::OcrModel),
    Tesseract(tesseract::TesseractOcr),
}

#[cfg(feature = "ml")]
impl Recognizer {
    /// See [`ocr::OcrModel::ocr_page_with`].
    fn ocr_page(
        &mut self,
        img: &image::RgbImage,
        regions: &[layout::Region],
        scale: f32,
    ) -> Result<Vec<(TextCell, f32)>, String> {
        self.ocr_page_with(img, regions, scale, None)
    }

    /// [`Self::ocr_page`] with the detector's boxes (#570). Tesseract segments its
    /// own lines and ignores the detector's boxes.
    fn ocr_page_with(
        &mut self,
        img: &image::RgbImage,
        regions: &[layout::Region],
        scale: f32,
        detected: Option<&[ocr_det::DetBox]>,
    ) -> Result<Vec<(TextCell, f32)>, String> {
        match self {
            Self::PpOcr(m) => m.ocr_page_with(img, regions, scale, detected),
            Self::Tesseract(t) => t.ocr_page(img, regions, scale),
        }
    }

    /// See [`ocr::OcrModel::ocr_table_words`].
    fn ocr_table_words(
        &mut self,
        img: &image::RgbImage,
        regions: &[layout::Region],
        scale: f32,
        detected: Option<&[ocr_det::DetBox]>,
    ) -> Result<Vec<(TextCell, f32)>, String> {
        match self {
            Self::PpOcr(m) => m.ocr_table_words(img, regions, scale, detected),
            Self::Tesseract(t) => t.ocr_table_words(img, regions, scale),
        }
    }
}

#[cfg(feature = "ml")]
/// The text detector (#429), loaded on the first OCR'd page like the
/// recognizer; `Missing` keeps the pipeline recognition-only. One instance
/// is shared by every worker ([`SharedDet`], #945, as TableFormer is): the
/// DB net's activation arena at the 2000 px input (#570) is ~250 MB, the
/// largest of any OCR model, and per-worker copies multiplied it by the
/// pool width for a model that runs once per page. The mutex serializes
/// concurrent detections; each worker's layout still runs alongside its
/// own, so the wall time is unchanged, and a page's boxes do not depend on
/// which worker detected them, so the output is byte-identical.
enum DetSlot {
    Unloaded,
    Ready(ocr_det::DetModel),
    Missing,
}

#[cfg(feature = "ml")]
impl DetSlot {
    /// Load the detector on the first call — with the full intra-op budget,
    /// one wide session for the pool — `Missing` (said once under
    /// `DOCLING_RS_DEBUG`) when the model is not installed.
    fn load(&mut self) {
        if matches!(self, DetSlot::Unloaded) {
            *self = match ocr_det::DetModel::load(intra_threads()) {
                Ok(model) => DetSlot::Ready(model),
                Err(e) => {
                    docling_core::debug_log!(
                        "docling-pdf: text detection unavailable ({e}); OCR stays region-scoped"
                    );
                    DetSlot::Missing
                }
            };
        }
    }
}

#[cfg(feature = "ml")]
type SharedDet = Arc<Mutex<DetSlot>>;

#[cfg(feature = "ml")]
impl Worker {
    #[allow(clippy::too_many_arguments)] // mirrors the Pipeline's option set
    fn load(
        intra: usize,
        tables: Option<SharedTables>,
        det: SharedDet,
        enrich_slots: (Option<SharedClassifier>, Option<SharedCodeFormula>),
        enrich: EnrichmentOptions,
        no_ocr: bool,
        skip_ocr: bool,
        force_full_page_ocr: bool,
        no_text_panels: bool,
        ocr_lang: ocr::OcrLang,
        ocr_engine: ocr::OcrEngine,
        tesseract_lang: Option<String>,
        ocr_scale: Option<f32>,
        textline_orientation: bool,
        images: ImageOutput,
    ) -> Result<Self, PdfError> {
        Ok(Self {
            images,
            layout: if no_ocr {
                None
            } else {
                Some(layout::LayoutModel::load_with(intra).map_err(PdfError::Layout)?)
            },
            ocr: OcrSlot::Unloaded,
            ocr_status: None,
            det,
            pending_det: BTreeMap::new(),
            intra,
            tables,
            classifier: enrich_slots.0,
            code_formula: enrich_slots.1,
            enrich,
            no_ocr,
            skip_ocr,
            force_full_page_ocr,
            // Set by the pipeline after loading (`sync_ocr_config`).
            replace_broken_text_layer: false,
            picture_ocr: false,
            keep_table_regions: false,
            no_text_panels,
            ocr_lang,
            ocr_engine,
            tesseract_lang,
            ocr_scale,
            textline_orientation,
        })
    }

    /// Set [`Pipeline::ocr_textline_orientation`] here and on a loaded
    /// PP-OCR recognizer.
    fn set_textline_orientation(&mut self, enable: bool) {
        self.textline_orientation = enable;
        if let OcrSlot::Ready(Recognizer::PpOcr(m)) = &mut self.ocr {
            m.set_textline_orientation(enable);
        }
    }

    /// The OCR model, or `None` when this conversion must not (or cannot) OCR:
    /// `skip_ocr` short-circuits, and a failed model load degrades to `None`
    /// with a one-time warning instead of failing the conversion (#244) —
    /// unless `force_full_page_ocr` demanded OCR explicitly, where a missing
    /// model stays a hard error (the text layer was deliberately discarded, so
    /// degrading would silently emit an empty document).
    fn ocr_model(&mut self) -> Result<Option<&mut Recognizer>, PdfError> {
        if self.skip_ocr {
            return Ok(None);
        }
        self.load_ocr(self.force_full_page_ocr)?;
        // Every call is a page (or picture) asking for OCR — the callers
        // reach here only once a text-less region needs reading — so the
        // slot's state is what that request met (#1210).
        let met = match &self.ocr {
            OcrSlot::Ready(_) => docling_core::OcrStatus::Available,
            OcrSlot::Missing(reason) => docling_core::OcrStatus::Unavailable {
                reason: reason.clone(),
            },
            OcrSlot::Unloaded => unreachable!("loaded above"),
        };
        self.ocr_status = docling_core::OcrStatus::merge_opt(self.ocr_status.take(), Some(met));
        Ok(match &mut self.ocr {
            OcrSlot::Ready(model) => Some(model),
            _ => None,
        })
    }

    /// A page selected for full-page OCR ([`Pipeline::force_ocr_pages`]) had
    /// its text layer dropped, so — as under a document-wide
    /// `force_full_page_ocr` — a missing recognizer is an error, not an
    /// empty page. Asked before the page's first stage; a no-op on any
    /// other page.
    fn require_ocr_if_forced(&mut self, page: &PdfPage) -> Result<(), PdfError> {
        if page.dropped_layer.is_none() {
            return Ok(());
        }
        self.load_ocr(true)?;
        match &self.ocr {
            // An earlier page of the document found the model missing and
            // did without it.
            OcrSlot::Missing(reason) => Err(PdfError::Ocr(reason.clone())),
            _ => Ok(()),
        }
    }

    /// Fill the [`Self::ocr`] slot on first use. A failed load is an error
    /// when the text was `required` from OCR, else a warning and
    /// [`OcrSlot::Missing`].
    fn load_ocr(&mut self, required: bool) -> Result<(), PdfError> {
        if matches!(self.ocr, OcrSlot::Unloaded) {
            let loaded = match self.ocr_engine {
                ocr::OcrEngine::PpOcr => {
                    ocr::OcrModel::load_with(self.ocr_lang, self.intra).map(|mut m| {
                        m.set_textline_orientation(self.textline_orientation);
                        Recognizer::PpOcr(m)
                    })
                }
                ocr::OcrEngine::Tesseract => tesseract::TesseractOcr::load(
                    tesseract::TesseractOptions::from_env(self.tesseract_lang.clone()),
                    self.intra,
                )
                .map(Recognizer::Tesseract),
            };
            match loaded {
                Ok(model) => self.ocr = OcrSlot::Ready(model),
                Err(e) if required => return Err(PdfError::Ocr(e)),
                Err(e) => {
                    static WARNED: std::sync::Once = std::sync::Once::new();
                    let hint = match self.ocr_engine {
                        ocr::OcrEngine::PpOcr => {
                            "install the models with scripts/install/download_dependencies.sh, \
                             or docling_rs.download_models() from Python"
                        }
                        ocr::OcrEngine::Tesseract => {
                            "install tesseract-ocr with the language pack, or use --ocr-engine ppocr"
                        }
                    };
                    WARNED.call_once(|| {
                        eprintln!(
                            "warning: OCR model unavailable ({e}); continuing without OCR — \
                             scanned pages and text inside images will come back empty \
                             ({hint})"
                        );
                    });
                    self.ocr = OcrSlot::Missing(e.to_string());
                }
            }
        }
        Ok(())
    }

    /// [`Self::ocr_model`] when `wanted`, else `None` without touching the
    /// slot: the call sites that only *may* need OCR (a region left without
    /// text, a picture-table) ask through here, so a page with nothing to
    /// read neither loads the model nor counts as an OCR request on the
    /// result's status (#1210) — a born-digital page needs no OCR, whatever
    /// the engine's state.
    fn ocr_model_if(&mut self, wanted: bool) -> Result<Option<&mut Recognizer>, PdfError> {
        if wanted {
            self.ocr_model()
        } else {
            Ok(None)
        }
    }

    /// Run `f` on the shared text detector (#429/#945), loading it on first
    /// use; `None` with `skip_ocr` or when the model is not installed —
    /// recognition stays region-scoped then, exactly the pre-#429 behavior.
    /// The slot's lock is held for the call, which serializes detections
    /// across the pool.
    fn with_det<R>(&mut self, f: impl FnOnce(&mut ocr_det::DetModel) -> R) -> Option<R> {
        if self.skip_ocr {
            return None;
        }
        let mut slot = self.det.lock().unwrap_or_else(|p| p.into_inner());
        slot.load();
        match &mut *slot {
            DetSlot::Ready(model) => Some(f(model)),
            _ => None,
        }
    }

    /// Whether the text detector is there to run (loading it on first use).
    fn det_available(&mut self) -> bool {
        self.with_det(|_| ()).is_some()
    }

    /// OCR one picture of a text-layer page (#1219, `picture_ocr`) the way
    /// the picture OCR of the other formats reads an embedded image
    /// (`Pipeline::ocr_picture`): the region's own crop of the page render,
    /// the text detector's boxes on that crop as the line crops when the
    /// detector is installed — a photo's label or a seal's ring of text is
    /// no stack of horizontal strips, which is all the ink projection can
    /// cut — and the recognizer's lines mapped back to page points. Empty
    /// without the recognizer (its one-time warning says why) or `skip_ocr`.
    fn read_picture_region(
        &mut self,
        page: &PdfPage,
        r: &layout::Region,
        ocr_scale: Option<f32>,
    ) -> Result<Vec<pdfium_backend::TextCell>, String> {
        let s = page.scale;
        let (iw, ih) = (page.image.width(), page.image.height());
        let x0 = ((r.l * s).floor().max(0.0) as u32).min(iw);
        let y0 = ((r.t * s).floor().max(0.0) as u32).min(ih);
        let x1 = ((r.r * s).ceil().max(0.0) as u32).min(iw);
        let y1 = ((r.b * s).ceil().max(0.0) as u32).min(ih);
        if x1 <= x0 + 1 || y1 <= y0 + 1 {
            return Ok(Vec::new());
        }
        let crop = image::imageops::crop_imm(&page.image, x0, y0, x1 - x0, y1 - y0).to_image();
        let mut cache = None;
        let (view, scale) = ocr_input(&mut cache, &crop, s, ocr_scale);
        let (ox, oy) = (x0 as f32 / s, y0 as f32 / s);
        let region = layout::Region {
            label: "text",
            score: 1.0,
            l: 0.0,
            t: 0.0,
            r: (x1 - x0) as f32 / s,
            b: (y1 - y0) as f32 / s,
        };
        // A detector that cannot run costs the picture its detected lines,
        // not the conversion: the projection strips read it instead.
        let detected = self
            .with_det(|det| det.detect(view))
            .and_then(Result::ok)
            .filter(|d| ocr::det_lines() && !d.is_empty());
        let Some(model) = self.ocr_model().map_err(|e| e.to_string())? else {
            return Ok(Vec::new());
        };
        let cells = model.ocr_page_with(
            view,
            std::slice::from_ref(&region),
            scale,
            detected.as_deref(),
        )?;
        Ok(cells
            .into_iter()
            .map(|(mut c, _)| {
                c.l += ox;
                c.r += ox;
                c.t += oy;
                c.b += oy;
                c
            })
            .collect())
    }

    /// Run layout (+ OCR for cell-less pages) + TableFormer and assemble page `n`
    /// into its nodes and links. Pure given the page (mutates only the worker's
    /// lazily-loaded OCR model), so it is safe to run concurrently across pages.
    fn process(&mut self, n: usize, page: &mut PdfPage) -> Result<PageOut, PdfError> {
        if self.no_ocr {
            // Fastest path (`text_only_page`): the text layer alone, nothing
            // inferred. Pages with no embedded text layer yield nothing;
            // convert those without `no_ocr`.
            let (nodes, links, conf) = text_only_page(page, self.images.scale);
            return Ok((nodes, links, conf, self.page_image(n, page), Vec::new()));
        }
        self.require_ocr_if_forced(page)?;
        self.normalize_orientation(n, page)?;
        let det_pages = self.det_candidates(std::slice::from_ref(&(n, &*page)))?;
        let regions = {
            let Self {
                layout,
                det,
                pending_det,
                ocr_scale,
                ..
            } = self;
            let layout = layout.as_mut().expect("layout model loaded unless no_ocr");
            let page: &PdfPage = &*page;
            Self::detect_alongside(&*det, pending_det, *ocr_scale, &det_pages, || {
                timing::timed("layout.predict", || {
                    layout.predict(layout_src(page), page.width, page.height)
                })
            })
        }
        .map_err(|e| PdfError::Layout(format!("page {}: {e}", n + 1)))?;
        // The 2x bitmap (#682), when the detections read it (#897).
        self.ensure_bitmap(page, &regions)?;
        self.finish_page(n, page, regions)
    }

    /// The page's render as docling's `PageItem.image` (#520), at
    /// [`ImageOutput::scale`] — `None` unless page images were requested, or
    /// when the page has no bitmap (the text-layer-only `no_ocr` path never
    /// renders one).
    fn page_image(&self, n: usize, page: &PdfPage) -> Option<docling_core::PictureImage> {
        page_image_under(self.images, n, page)
    }

    /// The pages of a batch the text detector should sweep (#429): bitmap
    /// pages (no text layer) on a run with OCR and the detector available —
    /// loading both lazily here so the concurrent run below needs no `self`.
    fn det_candidates<'p>(
        &mut self,
        pages: &[(usize, &'p PdfPage)],
    ) -> Result<Vec<(usize, &'p PdfPage)>, PdfError> {
        // Pages the orientation pass already detected (#571) are skipped:
        // their boxes wait in `pending_det`.
        let scanned: Vec<(usize, &PdfPage)> = pages
            .iter()
            .filter(|(n, p)| {
                p.cells.is_empty() && p.image.width() > 1 && !self.pending_det.contains_key(n)
            })
            .copied()
            .collect();
        if scanned.is_empty() || self.ocr_model()?.is_none() || !self.det_available() {
            return Ok(Vec::new());
        }
        Ok(scanned)
    }

    /// Run `layout` on the calling thread while the text detector sweeps
    /// `det_pages` on another (#429): the detector only reads each page's
    /// image, layout only reads the pages too, and the two sessions are
    /// independent, so on a scanned page the ~0.7 s detection hides behind
    /// layout instead of adding to it. Results land in `pending_det` for the
    /// OCR block; a detector failure is recorded per page and surfaces there.
    fn detect_alongside<T>(
        det: &SharedDet,
        pending_det: &mut BTreeMap<usize, Result<Vec<ocr_det::DetBox>, String>>,
        ocr_scale: Option<f32>,
        det_pages: &[(usize, &PdfPage)],
        layout: impl FnOnce() -> T,
    ) -> T {
        if det_pages.is_empty() {
            return layout();
        }
        // Loaded by `det_candidates` (which produced a non-empty list); the
        // lock is held while this worker's layout runs, so another worker's
        // detection waits for this one — its layout does not.
        let mut slot = det.lock().unwrap_or_else(|p| p.into_inner());
        let DetSlot::Ready(det) = &mut *slot else {
            return layout();
        };
        std::thread::scope(|s| {
            let handle = s.spawn(move || {
                det_pages
                    .iter()
                    .map(|&(n, page)| {
                        let mut view = None;
                        let (img, _) = ocr_input(
                            &mut view,
                            &page.image,
                            page.scale,
                            page_ocr_scale(ocr_scale, page.width, page.height, page.scale),
                        );
                        (
                            n,
                            timing::timed("ocr.det", || {
                                det.detect_scan(img, ocr_scale.is_none() && page.scale != 1.0)
                            }),
                        )
                    })
                    .collect::<Vec<_>>()
            });
            let out = layout();
            match handle.join() {
                Ok(results) => pending_det.extend(results),
                Err(_) => {
                    for &(n, _) in det_pages {
                        pending_det.insert(n, Err("ocr-det: detection thread panicked".into()));
                    }
                }
            }
            out
        })
    }

    /// Content-based orientation normalization (#225), before any inference:
    /// a physically rotated scan (sideways phone photo, landscape-fed sheet)
    /// has `/Rotate 0`, so the metadata pass in `extract_page` never fires and
    /// layout+OCR would read a sideways raster. Only pages with no text layer
    /// at all are probed (a digital page's raster is upright by construction,
    /// and its cells — not its pixels — carry the text); the detected angle
    /// composes with any `/Rotate` normalization through the same
    /// [`PdfPage::unrotate`] + display-space assembly mapping. Detection is
    /// evidence-gated and degrades to a no-op — see [`orient`].
    fn normalize_orientation(&mut self, n: usize, page: &mut PdfPage) -> Result<(), PdfError> {
        let scanned =
            page.cells.is_empty() && page.word_cells.is_empty() && page.code_cells.is_empty();
        if self.no_ocr || self.skip_ocr || !orient::enabled() {
            return Ok(());
        }
        // A sideways page drawn as vector outlines keeps a small upright text
        // layer (a page number, a running header, #936): the layer is too thin
        // to be the page's text, so the raster is probed like a scan's. The
        // render may still be deferred for a page that needed no bitmap.
        if !scanned {
            if !sparse_text_layer(page) {
                return Ok(());
            }
            page.resolve_image()?;
        }
        if page.image.width() <= 1 {
            return Ok(());
        }
        // The probe reads text through the OCR model; without one (missing —
        // #244 degradation) the page stays as rendered.
        if self.ocr_model()?.is_none() {
            return Ok(());
        }
        // The text detector's lines are the probe's crops (#571). Detected on
        // the page image as rendered; an upright scan keeps them for the OCR
        // pass (`pending_det`) when that pass reads the same bitmap, so the
        // detector runs once per page as before — a rotated page detects
        // again on the un-rotated image, alongside layout. A page with a
        // (thin) text layer only needs the probe's few wide lines and its
        // OCR pass detects on region crops (#931), so it pays the pre-#570
        // 960 px budget here instead of the full one (#945).
        let ocr_scale = page_ocr_scale(self.ocr_scale, page.width, page.height, page.scale);
        let image = &page.image;
        let boxes: Vec<ocr_det::DetBox> = self
            .with_det(|det| {
                timing::timed("orient.det", || {
                    if scanned {
                        det.detect_scan(image, ocr_scale.is_none() && page.scale != 1.0)
                    } else {
                        det.detect_capped(image, PROBE_DET_MAX_SIDE)
                    }
                })
            })
            .unwrap_or(Ok(Vec::new()))
            .unwrap_or_else(|e| {
                debug_log!(
                    "docling-pdf: page {}: text detection failed ({e}); probing projection strips",
                    n + 1
                );
                Vec::new()
            });
        let Some(ocr) = self.ocr_model()? else {
            return Ok(());
        };
        let deg = timing::timed("orient.detect", || {
            orient::detect(&page.image, ocr, page.scale, &boxes)
        });
        if deg != 0 {
            debug_log!(
                "docling-pdf: page {}: content rotated {deg}° in the raster; \
                 un-rotating before layout/OCR",
                n + 1
            );
            page.unrotate(deg);
        } else if scanned
            && !boxes.is_empty()
            && ocr_scale.is_none_or(|s| (s - page.scale).abs() <= 1e-3)
        {
            self.pending_det.insert(n, Ok(boxes));
        }
        Ok(())
    }

    /// Layout-detect a whole batch of pages with one inference call (issue #73),
    /// then run each page's remaining stages (OCR / TableFormer / enrichment /
    /// assembly) per page. Index-aligned with `items`; a layout failure fails
    /// every page in the batch (they shared the one inference call).
    fn process_batch(&mut self, items: &mut [(usize, PdfPage)]) -> Vec<Result<Staged, PdfError>> {
        if self.no_ocr {
            // No layout model to batch — the text-layer-only path is per page.
            return items
                .iter_mut()
                .map(|(n, page)| {
                    let n = *n;
                    self.process(n, page).map(Staged::Done)
                })
                .collect();
        }
        // Orientation-normalize every scanned page before the shared layout
        // call — the batched inference must see upright bitmaps too (#225).
        for (n, page) in items.iter_mut() {
            let n = *n;
            if let Err(e) = self
                .require_ocr_if_forced(page)
                .and_then(|()| self.normalize_orientation(n, page))
            {
                // Model-load failure — every page in the batch needs the same
                // model, so they all fail alike (mirrors the layout-error arm).
                let msg = e.to_string();
                return items
                    .iter()
                    .map(|_| Err(PdfError::Ocr(msg.clone())))
                    .collect();
            }
        }
        let inputs: Vec<(layout::LayoutSrc<'_>, f32, f32)> = items
            .iter()
            .map(|(_, page)| (layout_src(page), page.width, page.height))
            .collect();
        let refs: Vec<(usize, &PdfPage)> = items.iter().map(|(n, page)| (*n, page)).collect();
        let det_pages = match self.det_candidates(&refs) {
            Ok(p) => p,
            Err(e) => {
                let msg = e.to_string();
                return items
                    .iter()
                    .map(|_| Err(PdfError::Ocr(msg.clone())))
                    .collect();
            }
        };
        let batched = {
            let Self {
                layout,
                det,
                pending_det,
                ocr_scale,
                ..
            } = self;
            let layout = layout.as_mut().expect("layout model loaded unless no_ocr");
            Self::detect_alongside(&*det, pending_det, *ocr_scale, &det_pages, || {
                timing::timed("layout.predict", || layout.predict_batch(&inputs))
            })
        };
        match batched {
            Ok(all) => items
                .iter_mut()
                .zip(all)
                .map(|((n, page), regions)| {
                    // The 2x bitmap (#682), when the detections read it (#897).
                    self.ensure_bitmap(page, &regions)?;
                    self.stage_page(*n, page, regions)
                })
                .collect(),
            Err(e) => items
                .iter()
                .map(|(n, _)| Err(PdfError::Layout(format!("page {}: {e}", n + 1))))
                .collect(),
        }
    }

    /// A pool worker's main loop: pull rendered pages off the shared channel
    /// (whatever is already there, up to the layout batch size), process them,
    /// and hand each finished page — or its error — to `deliver`, which returns
    /// `false` to stop early (the streaming consumer went away). Returns when
    /// the channel is closed and every page this worker took is delivered.
    ///
    /// Pages whose TableFormer turn would have to wait are parked (see
    /// `Staged`) and retried before every new pull; while any are parked the
    /// pull is non-blocking, so an empty channel means the worker waits for
    /// the TableFormer rather than for the renderer. The parking budget
    /// (`MAX_DEFERRED_PAGES`) bounds resident bitmaps; past it the worker waits
    /// like the serial path. Output is independent of completion order — the
    /// callers reassemble by page index.
    fn run_pool(
        &mut self,
        work_rx: &Mutex<Receiver<(usize, PdfPage)>>,
        layout_batch: usize,
        deadline: &Budget,
        mut deliver: impl FnMut(usize, Result<PageOut, PdfError>) -> bool,
    ) {
        use std::sync::mpsc::TryRecvError;
        let mut deferred: std::collections::VecDeque<(usize, PdfPage, Prepared)> =
            std::collections::VecDeque::new();
        loop {
            // The document budget (#497), checked between pages: once it is
            // spent, every page still queued or parked is reported as timed
            // out instead of processed — the renderer stops feeding at the
            // same check, so the queue drains quickly.
            if expired(deadline) {
                while let Some((idx, _, _)) = deferred.pop_front() {
                    if !deliver(idx, Err(timeout_sentinel())) {
                        return;
                    }
                }
                let rx = work_rx.lock().unwrap();
                loop {
                    match rx.recv() {
                        Ok((idx, _page)) => {
                            if !deliver(idx, Err(timeout_sentinel())) {
                                return;
                            }
                        }
                        Err(_) => return,
                    }
                }
            }
            // Any parked page the slot has since freed up for, oldest first.
            let mut i = 0;
            while i < deferred.len() {
                let (_, page, prepared) = &deferred[i];
                match self.table_rows_try(page, &prepared.regions) {
                    Some(rows) => {
                        let (idx, mut page, prepared) = deferred.remove(i).expect("index in range");
                        if !deliver(idx, self.complete_page(idx, &mut page, prepared, rows)) {
                            return;
                        }
                    }
                    None => i += 1,
                }
            }
            // Hold the receiver lock only for the recv (plus a non-blocking drain
            // up to the layout batch size); release before the (long) per-page
            // work so other workers can pull concurrently.
            let mut batch: Vec<(usize, PdfPage)> = Vec::new();
            let mut closed = false;
            {
                let rx = work_rx.lock().unwrap();
                let first = if deferred.is_empty() {
                    rx.recv().map_err(|_| TryRecvError::Disconnected)
                } else {
                    rx.try_recv()
                };
                match first {
                    Ok(item) => {
                        batch.push(item);
                        while batch.len() < layout_batch {
                            match rx.try_recv() {
                                Ok(item) => batch.push(item),
                                Err(_) => break,
                            }
                        }
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => closed = true,
                }
            }
            if batch.is_empty() {
                // Nothing new rendered (or the channel is closed): wait our turn
                // on the oldest parked page instead.
                match deferred.pop_front() {
                    Some((idx, mut page, prepared)) => {
                        let rows = self.table_rows_blocking(&page, &prepared.regions);
                        if !deliver(idx, self.complete_page(idx, &mut page, prepared, rows)) {
                            return;
                        }
                        continue;
                    }
                    None if closed => return,
                    None => continue,
                }
            }
            let outs = self.process_batch(&mut batch);
            for ((idx, mut page), out) in batch.into_iter().zip(outs) {
                let delivered = match out {
                    Ok(Staged::Done(out)) => deliver(idx, Ok(out)),
                    Ok(Staged::NeedsTables(prepared)) => {
                        if deferred.len() < MAX_DEFERRED_PAGES {
                            deferred.push_back((idx, page, prepared));
                            true
                        } else {
                            let rows = self.table_rows_blocking(&page, &prepared.regions);
                            deliver(idx, self.complete_page(idx, &mut page, prepared, rows))
                        }
                    }
                    Err(e) => deliver(idx, Err(e)),
                };
                if !delivered {
                    return;
                }
            }
        }
    }

    /// Everything after layout detection: per-label confidence thresholds,
    /// overlap resolution, orphan-text recovery, OCR for cell-less pages,
    /// TableFormer, enrichment, and page assembly. The serial path: waits
    /// for the shared TableFormer when a table needs it.
    fn finish_page(
        &mut self,
        n: usize,
        page: &mut PdfPage,
        regions: Vec<layout::Region>,
    ) -> Result<PageOut, PdfError> {
        let prepared = self.prepare_page(n, page, regions)?;
        self.ensure_bitmap(page, &prepared.regions)?;
        let table_rows = self.table_rows_blocking(page, &prepared.regions);
        self.complete_page(n, page, prepared, table_rows)
    }

    /// The pool path: like [`finish_page`](Self::finish_page), except that a
    /// page whose TableFormer turn would have to wait comes back as
    /// [`Staged::NeedsTables`] for the worker loop to park (see `Staged`).
    fn stage_page(
        &mut self,
        n: usize,
        page: &mut PdfPage,
        regions: Vec<layout::Region>,
    ) -> Result<Staged, PdfError> {
        let prepared = self.prepare_page(n, page, regions)?;
        self.ensure_bitmap(page, &prepared.regions)?;
        match self.table_rows_try(page, &prepared.regions) {
            Some(rows) => Ok(Staged::Done(self.complete_page(n, page, prepared, rows)?)),
            None => Ok(Staged::NeedsTables(prepared)),
        }
    }

    /// Does this page read its 2x bitmap (#897)? Layout reads the separate
    /// 1x render; after it, the bitmap feeds TableFormer, picture crops (and
    /// the picture classifier, in-picture OCR and the image outputs on
    /// them), the code/formula enrichment crops, page images and OCR. A
    /// page without any of those — on a text-heavy document most pages —
    /// never renders it. Decided on the detections as they stand (a
    /// superset of what survives postprocessing, which only drops or
    /// demotes pictures and tables), and asked again wherever the regions
    /// change.
    fn needs_bitmap(&self, page: &PdfPage, regions: &[layout::Region]) -> bool {
        self.images.page_images
            || self.force_full_page_ocr
            || page.cells.is_empty()
            || regions.iter().any(|r| {
                r.label == "picture"
                    || assemble::is_table_like(r.label)
                    || (r.label == "code" && self.enrich.code)
                    || (r.label == "formula" && self.enrich.formula)
            })
    }

    /// Install the page's deferred 2x bitmap (#682) if [`Self::needs_bitmap`]
    /// says it is read — rendering it now when it was not rendered already —
    /// and otherwise decline it, so the render helper skips it when it has
    /// not got to it yet (#897). Idempotent, and a declined page can still
    /// be resolved later (an fp32 layout retry with new detections).
    fn ensure_bitmap(
        &self,
        page: &mut PdfPage,
        regions: &[layout::Region],
    ) -> Result<(), PdfError> {
        if page.image_pending() {
            if self.needs_bitmap(page, regions) {
                page.resolve_image()?;
            } else {
                page.decline_image();
            }
        }
        Ok(())
    }

    /// Does this page need the shared TableFormer at all? Table-free pages
    /// never touch (or load) it.
    fn needs_tables(&self, regions: &[layout::Region]) -> bool {
        self.tables.is_some() && regions.iter().any(|r| assemble::is_table_like(r.label))
    }

    /// TableFormer structure for every table region of the page, on an
    /// already-locked slot (loading the model on first use). Tables serialise
    /// on this mutex, so the one instance gets the shared thread budget
    /// (quota-aware, #262) — DOCLING_RS_TF_INTRA narrows it further where the
    /// memory-per-thread tradeoff matters more than table latency.
    fn predict_tables(
        guard: &mut TfSlot,
        page: &PdfPage,
        regions: &[layout::Region],
    ) -> Vec<Option<tf_core::TableGrid>> {
        let mut table_rows: Vec<Option<tf_core::TableGrid>> = vec![None; regions.len()];
        debug_assert!(
            !page.image_pending(),
            "TableFormer reached an unrendered page bitmap"
        );
        guard.load();
        // This page's tables go without the model that is there but broken
        // (#1431): the document says so.
        if let TfSlot::Failed { unserved, .. } = guard {
            *unserved = true;
        }
        if let TfSlot::Ready(tf) = guard {
            // One 1024-px frame per page, shared by all of its tables, and one
            // call for all of them: with the dynamic-batch decoder their
            // decode steps are shared (each step costs about the same for B
            // tables as for one).
            let (idx, boxes): (Vec<usize>, Vec<[f32; 4]>) = regions
                .iter()
                .enumerate()
                .filter(|(_, r)| assemble::is_table_like(r.label))
                // docling#5538: no text, no decode — the table stays docling's
                // empty table ([`assemble::table_box_has_text`]).
                .filter(|(_, r)| {
                    assemble::table_box_has_text(
                        r,
                        &[&page.word_cells, &page.cells, &page.code_cells],
                    )
                })
                .map(|(i, r)| (i, [r.l, r.t, r.r, r.b]))
                .unzip();
            if idx.is_empty() {
                return table_rows;
            }
            let page1024 = tableformer::TableFormer::page_1024(&page.image);
            let rows =
                tf.predict_tables_on(page.image.height(), &page1024, &boxes, &page.word_cells);
            for (i, grid) in idx.into_iter().zip(rows) {
                table_rows[i] = grid;
            }
        }
        table_rows
    }

    /// Table structure for the page, waiting for the shared slot if another
    /// worker holds it (else geometric fallback downstream when there is no
    /// TableFormer at all). The `tableformer` timing stage here includes any
    /// wait.
    fn table_rows_blocking(
        &self,
        page: &PdfPage,
        regions: &[layout::Region],
    ) -> Vec<Option<tf_core::TableGrid>> {
        match self.tables.as_ref().filter(|_| self.needs_tables(regions)) {
            Some(slot) => timing::timed("tableformer", || {
                Self::predict_tables(&mut slot.lock().unwrap(), page, regions)
            }),
            None => vec![None; regions.len()],
        }
    }

    /// Non-blocking variant: `None` when the slot is held by another worker
    /// right now — the caller parks the page and tries again later.
    fn table_rows_try(
        &self,
        page: &PdfPage,
        regions: &[layout::Region],
    ) -> Option<Vec<Option<tf_core::TableGrid>>> {
        let Some(slot) = self.tables.as_ref().filter(|_| self.needs_tables(regions)) else {
            return Some(vec![None; regions.len()]);
        };
        match slot.try_lock() {
            Ok(mut guard) => Some(timing::timed("tableformer", || {
                Self::predict_tables(&mut guard, page, regions)
            })),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(e)) => panic!("TableFormer slot poisoned: {e}"),
        }
    }

    /// The stages before TableFormer: fp32 escalation, per-label confidence
    /// thresholds, overlap resolution, orphan-text recovery, OCR for cell-less
    /// pages, in-picture text and table-word recognition.
    fn prepare_page(
        &mut self,
        n: usize,
        page: &mut PdfPage,
        regions: Vec<layout::Region>,
    ) -> Result<Prepared, PdfError> {
        // Force-OCR is exactly "pretend the text layer is not there": clear
        // every cell kind the extractors produced before anything reads them,
        // and the ordinary no-text-layer machinery below — full-page OCR,
        // OCR-fed TableFormer matching — takes over unchanged. (`no_ocr` wins
        // when both are set, mirroring docling, where `force_full_page_ocr`
        // is a sub-option of `do_ocr`; the no-ocr path never reaches here.)
        // Done here rather than in `process` so the batched layout path
        // (`process_batch` → `finish_page`) honors the flag too.
        // Parse quality is scored on the extracted text layer before force-OCR
        // discards it (docling's page-preprocessing stage runs before OCR too,
        // so its parse_score also reflects the original text layer). A page
        // selected for OCR (#1410) arrives with its layer already set aside.
        let mut parse = match page.dropped_layer {
            Some(layer) => layer.parse_score,
            None => quality::parse_score(&page.cells),
        };
        // docling#4654 (#1006): a text layer a broken font mapping produced
        // (`quality::is_broken_text_layer`) is replaced by full-page OCR on
        // this page only, its `parse_score` zeroed — it keeps describing the
        // PDF layer. Judged only with OCR available: a page whose layer is
        // discarded with no recognizer to read it would lose its text, so a
        // missing model keeps the (broken) layer, degradation over failure.
        let replace_broken = !self.force_full_page_ocr
            && self.replace_broken_text_layer
            && parse.is_some()
            && quality::is_broken_text_layer(
                &page
                    .cells
                    .iter()
                    .map(|c| c.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            && self.ocr_model()?.is_some();
        if replace_broken {
            debug_log!(
                "docling-pdf: page {}: broken text layer — replaced by full-page OCR",
                n + 1
            );
            parse = Some(0.0);
        }
        // Recognition confidences of every OCR'd cell on this page → ocr_score.
        let mut ocr_confs: Vec<f32> = Vec::new();
        let mut ocr_cells: Vec<docling_core::OcrCellConfidence> = Vec::new();
        // The bitmap the OCR reads (#254): with `ocr_scale` set, a resample of
        // the page render at the requested px/pt, built lazily on the first
        // OCR use so non-OCR pages never pay for it. Copied out of `self` up
        // front — the OCR sites hold `self.ocr_model()`'s mutable borrow.
        let ocr_scale = page_ocr_scale(self.ocr_scale, page.width, page.height, page.scale);
        let mut ocr_view: Option<image::RgbImage> = None;
        if self.force_full_page_ocr || replace_broken {
            page.cells.clear();
            page.code_cells.clear();
            page.word_cells.clear();
        }
        if replace_broken {
            // The bitmap was judged on the text layer just discarded (a prose
            // page declines it, #897); the OCR reads it now.
            self.ensure_bitmap(page, &regions)?;
        }
        // Quant-robustness guard: the default int8 layout graph keeps its
        // confidences near the 0.5 label thresholds, and a different CPU's
        // quantized kernels can flip a whole page's detections under them —
        // tables and paragraphs then dissolve into orphan one-liners while the
        // same build converts the page perfectly elsewhere. When a dense
        // digital page ends up with detections covering almost none of its
        // text cells, re-run that one page on the fp32 graph (lazy-loaded,
        // auto-int8 selection only) and keep whichever detections cover more.
        let mut regions = regions;
        if !page.cells.is_empty() {
            let thresholded = |rs: &[layout::Region]| -> Vec<layout::Region> {
                rs.iter()
                    .filter(|r| r.score >= layout::label_threshold(r.label))
                    .cloned()
                    .collect()
            };
            let text_cells = page
                .cells
                .iter()
                .filter(|c| !c.text.trim().is_empty())
                .count();
            let first = thresholded(&regions);
            let cov = assemble::layout_cell_coverage(&first, &page.cells);
            // The second signature (#1370): pictures burying the page's
            // figures. A page whose numeric cells are mostly picture children
            // (a spreadsheet printed to PDF the int8 graph reads as pictures,
            // its tables tipped under the threshold) re-runs on fp32 too.
            // Only a picture the model also proposed as a table counts (see
            // `picture_silenced_cells`), so a chart's tick labels don't.
            let (silenced, silenced_num, numeric) = assemble::picture_silenced_cells(
                &first,
                &regions,
                &page.cells,
                page.width,
                page.height,
            );
            let buried = silenced_num >= 8 && silenced_num * 10 >= numeric * 3;
            let sparse = text_cells >= 15 && cov < 0.5;
            if sparse || buried {
                let retry = self
                    .layout
                    .as_mut()
                    .expect("layout model loaded unless no_ocr")
                    .predict_fp32_fallback(layout_src(page), page.width, page.height)
                    .map_err(|e| PdfError::Layout(format!("page {}: {e}", n + 1)))?;
                if let Some(retry) = retry {
                    let second = thresholded(&retry);
                    let cov2 = assemble::layout_cell_coverage(&second, &page.cells);
                    let (silenced2, _, _) = assemble::picture_silenced_cells(
                        &second,
                        &retry,
                        &page.cells,
                        page.width,
                        page.height,
                    );
                    // Each trigger judges the retry by its own measure: a
                    // `buried` page whose fp32 pass covers more cells but
                    // buries more of them (pictures over every block) keeps
                    // the int8 detections.
                    let better = if buried {
                        silenced2 < silenced && cov2 >= cov
                    } else {
                        cov2 > cov
                    };
                    if better {
                        debug_log!(
                            "docling-pdf: page {}: int8 layout covered {:.0}% of the text \
                             cells ({} in pictures); the fp32 retry covers {:.0}% ({} in \
                             pictures) — using it",
                            n + 1,
                            cov * 100.0,
                            silenced,
                            cov2 * 100.0,
                            silenced2
                        );
                        regions = retry;
                        // New detections may read the bitmap the first ones
                        // did not (#897).
                        self.ensure_bitmap(page, &regions)?;
                    }
                }
            }
        }
        // docling's LayoutPostprocessor drops each detection below its label's
        // confidence threshold (stricter than the 0.3 base the predictor keeps),
        // before any overlap resolution. This removes the low-confidence tables /
        // pictures / list-items that otherwise double-emit or mis-classify.
        if env::flag("DOCLING_RS_DEBUG_REGIONS") {
            for r in &regions {
                eprintln!(
                    "DBG raw {} {:.2} [{:.2},{:.2},{:.2},{:.2}]",
                    r.label, r.score, r.l, r.t, r.r, r.b
                );
            }
        }
        regions.retain(|r| r.score >= layout::label_threshold(r.label));
        // docling's full-page picture filter and same-label picture dedup run
        // on the thresholded detections, before overlap resolution: a picture
        // that is the whole page goes (its text reads out as text), and a
        // figure proposed both whole and as sub-panels collapses to one box
        // (see `dedup_pictures`).
        assemble::drop_full_page_pictures(&mut regions, page.width, page.height);
        assemble::dedup_pictures(&mut regions);
        // Resolve overlapping detections once, before OCR.
        let mut regions = assemble::resolve(regions);
        // Emit text the detector missed as orphan text regions (docling parity).
        assemble::add_orphan_regions(&mut regions, &page.cells);
        // Drop phantom empty low-confidence picture boxes (docling parity).
        assemble::drop_false_pictures(&mut regions, &page.cells, page.width, page.height);
        // A regular region fully inside a surviving table/index/picture is that
        // special's child (a cell / in-figure label), not a separate block —
        // remove it so it isn't emitted twice (docling parity).
        assemble::drop_contained_regulars(&mut regions);
        // A one-line paragraph in the bottom margin under a body-less heading
        // is that heading's text, not furniture (deliberate deviation).
        assemble::reclaim_heading_body_footers(&mut regions, page.width);
        // No text layer → recognise text from the page image via OCR.
        let ocred = page.cells.is_empty();
        // Lines the text detector found outside every layout region (#429).
        let mut det_cells: Vec<pdfium_backend::TextCell> = Vec::new();
        if ocred {
            // Region-scoped OCR recognizes each region's crop, so two regular
            // regions over the same ink would read it twice — a low-score
            // paragraph box over the high-score line boxes `greedy` keeps.
            // Collapse such groups to one region first; a digital
            // page resolves the same overlap through cell ownership in
            // `fit_regions_to_cells` and needs nothing here.
            assemble::merge_overlapping_regulars(&mut regions);
            // The text detector's lines (#429), fetched before the region
            // pass: with `det` line mode (#570, the default) they are the
            // recognizer's crops inside the regions too — RapidOCR's own line
            // source — not only the supplement outside them. Usually computed
            // already, alongside layout (see `detect_alongside`); a page that
            // reached OCR another way detects here. Degradation over failure:
            // a detector that loaded but cannot run (a damaged file, an
            // allocation failure) costs the page its detected lines, not its
            // conversion — the projection segmentation is complete on its own.
            let detected: Vec<ocr_det::DetBox> = if self.ocr_model()?.is_some() {
                let (img, _) = ocr_input(&mut ocr_view, &page.image, page.scale, ocr_scale);
                match self.pending_det.remove(&n) {
                    Some(result) => result,
                    None => self
                        .with_det(|det| {
                            timing::timed("ocr.det", || {
                                det.detect_scan(img, ocr_scale.is_none() && page.scale != 1.0)
                            })
                        })
                        .unwrap_or(Ok(Vec::new())),
                }
                .unwrap_or_else(|e| {
                    docling_core::debug_log!(
                        "docling-pdf: page {}: text detection failed ({e}); keeping the \
                         region-scoped OCR only",
                        n + 1
                    );
                    Vec::new()
                })
            } else {
                Vec::new()
            };
            docling_core::debug_log!(
                "docling-pdf: page {}: text detector found {} line(s): {:?}",
                n + 1,
                detected.len(),
                detected
                    .iter()
                    .map(|d| (
                        d.l.round(),
                        d.t.round(),
                        d.r.round(),
                        d.b.round(),
                        (d.score * 100.0).round() / 100.0
                    ))
                    .collect::<Vec<_>>()
            );
            let det_lines =
                (ocr::det_lines() && !detected.is_empty()).then_some(detected.as_slice());
            // `None` = `skip_ocr` or a missing model (#244): the page keeps
            // its layout regions (and TableFormer structure below) with no
            // recognized text, instead of failing the conversion.
            if let Some(ocr) = self.ocr_model()? {
                let (img, scl) = ocr_input(&mut ocr_view, &page.image, page.scale, ocr_scale);
                let cells = timing::timed("ocr.page", || {
                    ocr.ocr_page_with(img, &regions, scl, det_lines)
                })
                .map_err(|e| PdfError::Ocr(format!("page {}: {e}", n + 1)))?;
                ocr_confs.extend(cells.iter().map(|(_, conf)| conf));
                ocr_cells.extend(cell_confs(&cells));
                page.cells = cells.into_iter().map(|(cell, _)| cell).collect();
                // Table interiors carry no words yet: region-scoped OCR skips
                // table labels, and a scanned page has no pdfium text layer — so
                // TableFormer's cell matcher got an empty word list and the table
                // dissolved (#173). Recognize the table regions' word crops
                // (mirroring the browser scanned path): `word_cells` feeds the
                // matcher, and the same cells join `cells` so the geometric
                // fallback and the table's region text see them too.
                if regions.iter().any(|r| assemble::is_table_like(r.label)) {
                    let (img, scl) = ocr_input(&mut ocr_view, &page.image, page.scale, ocr_scale);
                    let words = timing::timed("ocr.table_words", || {
                        ocr.ocr_table_words(img, &regions, scl, det_lines)
                    })
                    .map_err(|e| PdfError::Ocr(format!("page {}: {e}", n + 1)))?;
                    ocr_confs.extend(words.iter().map(|(_, conf)| conf));
                    ocr_cells.extend(cell_confs(&words));
                    let words: Vec<_> = words.into_iter().map(|(cell, _)| cell).collect();
                    page.cells.extend(words.iter().cloned());
                    page.word_cells = words;
                }
            }
            // docling's OCR engines detect text lines over the whole bitmap
            // and every line becomes a cell, so text the layout model gave no
            // region — a diagram's labels, a stamp, a margin note — still
            // reads out as orphan text. Region-scoped recognition above stays
            // the source inside layout regions; the detector (#429) adds only
            // the lines no recognized cell already covers, and the orphan pass
            // below places them (those inside a kept picture or table become
            // that special's silent children, as upstream).
            if self.ocr_model()?.is_some() {
                let (img, scl) = ocr_input(&mut ocr_view, &page.image, page.scale, ocr_scale);
                let uncovered = ocr_det::uncovered_lines(&detected, scl, &regions, &page.cells);
                docling_core::debug_log!(
                    "docling-pdf: page {}: {} of {} detected line(s) not covered by the region pass",
                    n + 1,
                    uncovered.len(),
                    detected.len()
                );
                if let Some(ocr) = self.ocr_model_if(!uncovered.is_empty())? {
                    let scored =
                        timing::timed("ocr.det_lines", || ocr.ocr_page(img, &uncovered, scl))
                            .map_err(|e| PdfError::Ocr(format!("page {}: {e}", n + 1)))?;
                    ocr_confs.extend(scored.iter().map(|(_, conf)| conf));
                    ocr_cells.extend(cell_confs(&scored));
                    det_cells = scored.into_iter().map(|(cell, _)| cell).collect();
                    page.cells.extend(det_cells.iter().cloned());
                }
            }
        } else {
            // A page with a text layer can still draw part of its text as
            // vector outlines (`gs -dNoOutputFonts`, flattened print PDFs):
            // the layout model finds the paragraph, the text layer holds
            // nothing there, and the region dropped empty — one native `Page
            // 1` footer was enough to switch the page's OCR off (#931).
            // docling's default `pdf_aware_layout_regions` OCRs every layout
            // cluster without any programmatic text in it
            // (`_find_pdf_aware_layout_ocr_rects`); do the same for the text,
            // furniture and table regions (pictures go through the bare-
            // picture pass below). Its other trigger, a cluster over a
            // bitmap, takes the regions a scan's image covers past a thin
            // text layer (#999, `bitmap_regions`).
            let mut empty = text_less_regions(&regions, &page.cells);
            empty.extend(bitmap_regions(&regions, &page.cells, &page.bitmaps));
            if !empty.is_empty() && self.ocr_model()?.is_some() {
                // A page with a text layer and no picture or table had its
                // bitmap declined (#897); render it now — rare, and only
                // for the page that needs it.
                page.resolve_image()?;
                let (img, scl) = ocr_input(&mut ocr_view, &page.image, page.scale, ocr_scale);
                // Detected on the empty regions' crops, not the page (#945):
                // the page at the 2000 px budget cost ~2.3 s and ~250 MB per
                // such page for a caption's worth of lines; a crop reads at
                // full render resolution for a fraction of it. A margin of
                // half a line keeps the DB net's context at the edges.
                let rects: Vec<(u32, u32, u32, u32)> = empty
                    .iter()
                    .map(|r| {
                        let m = (0.5 * (r.b - r.t)).clamp(4.0, 24.0) * scl;
                        (
                            ((r.l * scl - m).max(0.0)) as u32,
                            ((r.t * scl - m).max(0.0)) as u32,
                            (r.r * scl + m).ceil() as u32,
                            (r.b * scl + m).ceil() as u32,
                        )
                    })
                    .collect();
                let detected = self
                    .with_det(|det| timing::timed("ocr.det", || det.detect_regions(img, &rects)))
                    .unwrap_or(Ok(Vec::new()))
                    .unwrap_or_else(|e| {
                        docling_core::debug_log!(
                            "docling-pdf: page {}: text detection failed ({e}); keeping the \
                             region-scoped OCR only",
                            n + 1
                        );
                        Vec::new()
                    });
                let det_lines =
                    (ocr::det_lines() && !detected.is_empty()).then_some(detected.as_slice());
                let ocr = self.ocr_model()?.expect("checked above");
                // docling's merge for this mode (`PDF_FIRST`): every native
                // cell is kept, and an OCR cell only where it touches none —
                // a typed-in value over its own scanned pixels is read once.
                let native = page.cells.clone();
                let pdf_first = |cells: &mut Vec<(TextCell, f32)>| {
                    cells.retain(|(c, _)| table_tokens::uncovered([c], &native).len() == 1)
                };
                let mut scored = timing::timed("ocr.page", || {
                    ocr.ocr_page_with(img, &empty, scl, det_lines)
                })
                .map_err(|e| PdfError::Ocr(format!("page {}: {e}", n + 1)))?;
                pdf_first(&mut scored);
                docling_core::debug_log!(
                    "docling-pdf: page {}: {} text-less layout region(s) OCR'd, {} line(s)",
                    n + 1,
                    empty.len(),
                    scored.len()
                );
                ocr_confs.extend(scored.iter().map(|(_, conf)| conf));
                ocr_cells.extend(cell_confs(&scored));
                page.cells.extend(scored.into_iter().map(|(cell, _)| cell));
                if empty.iter().any(|r| assemble::is_table_like(r.label)) {
                    let mut words = timing::timed("ocr.table_words", || {
                        ocr.ocr_table_words(img, &empty, scl, det_lines)
                    })
                    .map_err(|e| PdfError::Ocr(format!("page {}: {e}", n + 1)))?;
                    pdf_first(&mut words);
                    ocr_confs.extend(words.iter().map(|(_, conf)| conf));
                    ocr_cells.extend(cell_confs(&words));
                    let words: Vec<_> = words.into_iter().map(|(cell, _)| cell).collect();
                    page.cells.extend(words.iter().cloned());
                    // TableFormer's tokens (#999, docling's
                    // `_words_and_ocr_cells`): the native words beside the
                    // surviving OCR lines — the matcher saw the natives
                    // alone, and one typed-in value made the whole table.
                    page.word_cells =
                        table_tokens::words_and_ocr_cells(&page.word_cells, &[], &words);
                }
            }
        }
        // Region-scoped OCR skips `picture` interiors, and a digital page's
        // text layer cannot see into an embedded raster either — so a figure
        // that is really a text box (terms-and-conditions exported as an
        // image) lost its words on every page kind. Python docling OCRs the
        // bitmap-covered areas of *every* page — even digital ones — once they
        // exceed `bitmap_area_threshold` (5 % of the page); the browser paths
        // already do. Recognize the big text-less crops here too; the panel
        // demotion / orphan recovery below place the lines.
        let mut pic_cells: Vec<pdfium_backend::TextCell> = Vec::new();
        {
            let page_area = (page.width * page.height).max(1.0);
            let has_text = |r: &layout::Region| {
                page.cells.iter().any(|c| {
                    let ca = ((c.r - c.l) * (c.b - c.t)).max(1.0);
                    let ix = (r.r.min(c.r) - r.l.max(c.l)).max(0.0);
                    let iy = (r.b.min(c.b) - r.t.max(c.t)).max(0.0);
                    !c.text.trim().is_empty() && ix * iy / ca > 0.5
                })
            };
            // A captioned picture can never demote to a text panel (see
            // recover_text_panels), and on digital pages its speculative OCR
            // would be discarded anyway — don't pay for it.
            let captioned = |r: &layout::Region| {
                regions.iter().any(|c| {
                    c.label == "caption"
                        && c.r.min(r.r) - c.l.max(r.l) > 0.0
                        && ((c.t >= r.b && c.t - r.b <= 25.0) || (r.t >= c.b && r.t - c.b <= 25.0))
                })
            };
            let bare: Vec<layout::Region> = regions
                .iter()
                .filter(|r| {
                    r.label == "picture"
                        && (r.r - r.l) * (r.b - r.t) / page_area >= 0.05
                        && !has_text(r)
                        && (ocred || !captioned(r))
                })
                .map(|r| layout::Region {
                    label: "text",
                    ..r.clone()
                })
                .collect();
            // Speculative OCR (#244): with `skip_ocr` or no model, big bare
            // pictures simply stay pictures.
            if let Some(ocr) = self.ocr_model_if(!bare.is_empty())? {
                let (img, scl) = ocr_input(&mut ocr_view, &page.image, page.scale, ocr_scale);
                let scored = timing::timed("ocr.pictures", || ocr.ocr_page(img, &bare, scl))
                    .map_err(|e| PdfError::Ocr(format!("page {}: {e}", n + 1)))?;
                // Speculative in-picture OCR counts toward ocr_score only on
                // OCR'd pages, where the recognized lines actually join the
                // output; on a digital page they may be discarded below.
                if ocred {
                    ocr_confs.extend(scored.iter().map(|(_, conf)| conf));
                    ocr_cells.extend(cell_confs(&scored));
                }
                pic_cells = scored.into_iter().map(|(cell, _)| cell).collect();
                page.cells.extend(pic_cells.iter().cloned());
            }
        }
        let cells_before_pic_ocr = page.cells.len() - pic_cells.len();
        // A "picture" that is really a colored text panel — dense, wide,
        // multi-line — reads out as paragraphs instead of shipping as pixels;
        // sparse in-picture text (a chart's labels) keeps the crop and stays
        // inside it as the picture's silent children (docling parity, #200).
        // `no_text_panels` (#173) opts out entirely for image-extraction
        // workflows.
        if !self.no_text_panels {
            assemble::recover_text_panels(&mut regions, &page.cells);
        }
        // On an OCR'd page, in-picture text that did NOT demote its picture
        // mostly stays silent, exactly as in docling: its postprocess step
        // "Remove regular clusters that are included in wrappers" walks
        // SPECIAL_TYPES — which includes PICTURE — so an orphan text cluster
        // >80 % contained in a kept picture becomes that picture's child and
        // never reaches the serializer. Only border-straddlers (≤80 %
        // containment) survive as text. Emitting *everything* here used to
        // splice a chart's OCR'd axis ticks into the body text right next to
        // the image chunk (#200) — so the orphan pass places the recognized
        // lines, the containment drop re-runs for the in-table ones, and
        // `assemble_page` nests the in-picture ones under their picture
        // (JSON-only children, `assemble::picture_parents`).
        if ocred && (!pic_cells.is_empty() || !det_cells.is_empty()) {
            // Pictures (and wrappers) no longer count as claimers (#165), so
            // the plain orphan pass places the recognized lines directly —
            // the detector's lines (#429) the same way.
            assemble::add_orphan_regions(&mut regions, &pic_cells);
            assemble::add_orphan_regions(&mut regions, &det_cells);
            assemble::drop_contained_regulars(&mut regions);
        } else if !ocred && !pic_cells.is_empty() {
            // Digital page, picture kept: its speculative OCR cells must not
            // linger in the text-cell set (they were appended at the tail).
            let kept: Vec<layout::Region> = regions
                .iter()
                .filter(|r| r.label == "picture")
                .cloned()
                .collect();
            let tail = page.cells.split_off(cells_before_pic_ocr);
            page.cells.extend(tail.into_iter().filter(|c| {
                !kept.iter().any(|r| {
                    let ca = ((c.r - c.l) * (c.b - c.t)).max(1.0);
                    let ix = (r.r.min(c.r) - r.l.max(c.l)).max(0.0);
                    let iy = (r.b.min(c.b) - r.t.max(c.t)).max(0.0);
                    ix * iy / ca > 0.5
                })
            }));
        }
        // `picture_ocr` (#1219): on a text-layer page, every picture that
        // stayed a picture is read — the small ones the 5 % threshold skips
        // (a seal, a stamp) and the big ones whose speculative lines were just
        // discarded (a photo's rating label) — and its lines become the
        // picture's description after assembly. Each is read on its own crop
        // with the detector's line boxes (`read_picture_region`), not reusing
        // the speculative pass's lines: those are the ink-projection strips a
        // text panel splits into, which read a label inside a photo as
        // nothing. The lines never join `page.cells`: the text layer and the
        // layout stay exactly as without the option, only the pictures gain
        // an annotation.
        let mut picture_text: Vec<pdfium_backend::TextCell> = Vec::new();
        if self.picture_ocr && !ocred {
            let todo: Vec<layout::Region> = regions
                .iter()
                .filter(|r| r.label == "picture")
                .cloned()
                .collect();
            for r in &todo {
                let cells = timing::timed("ocr.picture_text", || {
                    self.read_picture_region(page, r, ocr_scale)
                })
                .map_err(|e| PdfError::Ocr(format!("page {}: {e}", n + 1)))?;
                picture_text.extend(cells);
            }
        }
        // A text-less *table* detected inside a picture on a digital page — a
        // screenshot of a table (2203's Figure 10) — has no text layer and no
        // scanned-path OCR to feed it, so its grid used to serialize empty and
        // the whole element vanished. docling OCRs bitmap-covered areas on
        // every page kind and its table cluster collects those cells; mirror
        // the scanned path for exactly these tables: recognize word crops and
        // feed them to the TableFormer matcher and the cell set.
        if !ocred {
            let has_text = |t: &layout::Region| {
                page.cells.iter().any(|c| {
                    let ca = ((c.r - c.l) * (c.b - c.t)).max(1.0);
                    let ix = (t.r.min(c.r) - t.l.max(c.l)).max(0.0);
                    let iy = (t.b.min(c.b) - t.t.max(c.t)).max(0.0);
                    !c.text.trim().is_empty() && ix * iy / ca > 0.5
                })
            };
            let in_picture = |t: &layout::Region| {
                regions.iter().any(|r| {
                    r.label == "picture" && {
                        let ta = ((t.r - t.l) * (t.b - t.t)).max(1.0);
                        let ix = (r.r.min(t.r) - r.l.max(t.l)).max(0.0);
                        let iy = (r.b.min(t.b) - r.t.max(t.t)).max(0.0);
                        ix * iy / ta > 0.5
                    }
                })
            };
            let pic_tables: Vec<layout::Region> = regions
                .iter()
                .filter(|t| assemble::is_table_like(t.label) && !has_text(t) && in_picture(t))
                .cloned()
                .collect();
            // Same degradation as above: without OCR the in-picture table
            // keeps its structure (TableFormer is geometry-driven) minus text.
            if let Some(ocr) = self.ocr_model_if(!pic_tables.is_empty())? {
                let (img, scl) = ocr_input(&mut ocr_view, &page.image, page.scale, ocr_scale);
                let words = timing::timed("ocr.table_words", || {
                    ocr.ocr_table_words(img, &pic_tables, scl, None)
                })
                .map_err(|e| PdfError::Ocr(format!("page {}: {e}", n + 1)))?;
                ocr_confs.extend(words.iter().map(|(_, conf)| conf));
                ocr_cells.extend(cell_confs(&words));
                let words: Vec<_> = words.into_iter().map(|(cell, _)| cell).collect();
                page.cells.extend(words.iter().cloned());
                page.word_cells.extend(words);
            }
        }
        // `do_table_structure=False`: OCR has already read any table crops.
        // `tables` is `None` only then on this path (`no_ocr` returns before
        // layout). A scan has no text layer, so dropping the region earlier
        // loses those words when the text detector is absent. docling emits
        // an empty table here; the words stay text. A missing TableFormer
        // model keeps `tables` as `Some` and still reconstructs.
        let mut kept_tables = Vec::new();
        if self.tables.is_none() {
            // `keep_table_regions` (#1371): the words are released exactly
            // as without it; the regions ride beside the page to be added
            // as empty tables once it is assembled (`complete_page`).
            if self.keep_table_regions {
                kept_tables = regions
                    .iter()
                    .filter(|r| assemble::is_table_like(r.label))
                    .cloned()
                    .collect();
            }
            assemble::release_unstructured_tables_after_ocr(&mut regions, &page.cells);
        }
        // The cells are final: fit every regular region to the cells it
        // claims and fold the orphans it now surrounds (#419), before
        // TableFormer and the reading order see the boxes.
        assemble::fit_regions_to_cells(&mut regions, &page.cells);
        Ok(Prepared {
            regions,
            ocr_confs,
            ocr_cells,
            parse,
            picture_text,
            kept_tables,
        })
    }

    /// The stages after TableFormer: enrichment, the page confidence report and
    /// assembly into typed nodes.
    fn complete_page(
        &mut self,
        n: usize,
        page: &mut PdfPage,
        prepared: Prepared,
        table_rows: Vec<Option<tf_core::TableGrid>>,
    ) -> Result<PageOut, PdfError> {
        let Prepared {
            regions,
            ocr_confs,
            ocr_cells,
            parse,
            picture_text,
            kept_tables,
        } = prepared;
        // The crops and the page image below read the bitmap (#897).
        self.ensure_bitmap(page, &regions)?;
        if env::flag("DOCLING_RS_DEBUG_REGIONS") {
            for (i, r) in regions.iter().enumerate() {
                eprintln!(
                    "DBG final {} {:.2} [{:.0},{:.0},{:.0},{:.0}] rows={:?}",
                    r.label,
                    r.score,
                    r.l,
                    r.t,
                    r.r,
                    r.b,
                    table_rows[i]
                        .as_ref()
                        .map(|t| (t.rows.len(), t.rows.first().map(|r| r.len())))
                );
            }
            eprintln!(
                "DBG cells={} words={}",
                page.cells.len(),
                page.word_cells.len()
            );
        }
        // Enrichment passes (opt-in): DocumentPictureClassifier over picture
        // regions, CodeFormulaV2 over code/formula regions. Same shared-slot
        // shape as TableFormer — one lazily-loaded instance per pipeline, only
        // ever locked when a page actually has a matching region.
        let mut enrich_out: Vec<Option<assemble::Enrichment>> = vec![None; regions.len()];
        if let Some(slot) = self.classifier.as_ref() {
            if regions.iter().any(|r| r.label == "picture") {
                timing::timed("picture_classifier", || {
                    let mut guard = slot.lock().unwrap();
                    if matches!(*guard, EnrichSlot::Unloaded) {
                        *guard = match enrich::PictureClassifier::load_with(intra_threads()) {
                            Some(m) => EnrichSlot::Ready(m),
                            None => EnrichSlot::Missing,
                        };
                    }
                    if let EnrichSlot::Ready(model) = &mut *guard {
                        for (i, r) in regions.iter().enumerate() {
                            if r.label != "picture" {
                                continue;
                            }
                            let Some(crop) = assemble::crop_region_scaled(
                                page,
                                [r.l, r.t, r.r, r.b],
                                enrich::CLASSIFIER_SCALE,
                            ) else {
                                continue;
                            };
                            match model.classify(&crop) {
                                Ok(classes) => {
                                    enrich_out[i] =
                                        Some(assemble::Enrichment::PictureClasses(classes));
                                }
                                Err(e) => eprintln!("docling-pdf: page {}: {e}", n + 1),
                            }
                        }
                    }
                });
            }
        }
        if let Some(slot) = self.code_formula.as_ref() {
            let wants = |label: &str| {
                (label == "code" && self.enrich.code) || (label == "formula" && self.enrich.formula)
            };
            if regions.iter().any(|r| wants(r.label)) {
                timing::timed("code_formula", || {
                    let mut guard = slot.lock().unwrap();
                    if matches!(*guard, EnrichSlot::Unloaded) {
                        *guard = match enrich::CodeFormula::load_with(intra_threads()) {
                            Some(m) => EnrichSlot::Ready(m),
                            None => EnrichSlot::Missing,
                        };
                    }
                    if let EnrichSlot::Ready(model) = &mut *guard {
                        for (i, r) in regions.iter().enumerate() {
                            if !wants(r.label) {
                                continue;
                            }
                            // docling crops the postprocessed cluster box — the
                            // union of the region's text cells, not the raw
                            // detector box — expanded by 18% per side, at
                            // ~120 dpi.
                            let [bl, bt, br, bb] = assemble::region_cell_bbox(r, &page.cells)
                                .unwrap_or([r.l, r.t, r.r, r.b]);
                            let (w, h) = (br - bl, bb - bt);
                            let ex = enrich::CODE_FORMULA_EXPANSION;
                            let bbox = [bl - w * ex, bt - h * ex, br + w * ex, bb + h * ex];
                            let Some(crop) = assemble::crop_region_scaled(
                                page,
                                bbox,
                                enrich::CODE_FORMULA_SCALE,
                            ) else {
                                continue;
                            };
                            let kind = if r.label == "code" {
                                enrich::CodeFormulaKind::Code
                            } else {
                                enrich::CodeFormulaKind::Formula
                            };
                            match model.predict(&crop, kind) {
                                Ok(text) => {
                                    enrich_out[i] = Some(match kind {
                                        enrich::CodeFormulaKind::Code => {
                                            let (code, language) =
                                                enrich::extract_code_language(&text);
                                            assemble::Enrichment::Code {
                                                language,
                                                text: code,
                                            }
                                        }
                                        enrich::CodeFormulaKind::Formula => {
                                            assemble::Enrichment::Formula { latex: text }
                                        }
                                    });
                                }
                                Err(e) => eprintln!("docling-pdf: page {}: {e}", n + 1),
                            }
                        }
                    }
                });
            }
        }
        // Score the final region set (docling assigns layout_score over the
        // postprocessed clusters — the page elements assemble_page emits,
        // which leave out the regulars nested in a picture as its children).
        let parents = assemble::picture_parents(&regions);
        let elements: Vec<layout::Region> = regions
            .iter()
            .zip(&parents)
            .filter(|(_, p)| p.is_none())
            .map(|(r, _)| r.clone())
            .collect();
        let conf = quality::page_confidence(parse, &elements, &ocr_confs);
        let (mut nodes, links) = timing::timed("assemble_page", || {
            assemble::assemble_page(page, regions, &table_rows, &enrich_out, self.images.scale)
        });
        assemble::insert_region_tables(&mut nodes, page, &kept_tables);
        if !picture_text.is_empty() {
            let provenance = match self.ocr_engine {
                ocr::OcrEngine::PpOcr => "ppocr",
                ocr::OcrEngine::Tesseract => "tesseract",
            };
            picture::describe_pictures(&mut nodes, page, &picture_text, provenance);
        }
        Ok((nodes, links, conf, self.page_image(n, page), ocr_cells))
    }
}

#[cfg(feature = "ml")]
/// Per-worker ONNX intra-op threads. The layout model is memory-bandwidth bound,
/// so on a typical machine two threads per worker (sharing one in-cache copy of
/// the weights) extracts more throughput than one fat model or many single-thread
/// workers. `DOCLING_RS_PDF_INTRA` overrides for per-machine tuning.
fn pdf_intra() -> usize {
    if let Some(n) = env::parse::<usize>("DOCLING_RS_PDF_INTRA").filter(|&n| n > 0) {
        return n;
    }
    if intra_threads() >= 2 {
        2
    } else {
        1
    }
}

#[cfg(feature = "ml")]
/// How many page-workers to spin up for a multi-page PDF. `DOCLING_RS_PDF_WORKERS`
/// overrides; otherwise size the pool so `workers × intra ≈ cores`.
///
/// The pool scales with the machine (#324 follow-up testing): the old hard cap
/// of 4 left most of a many-core box idle — on a 16-core M4 Max, 10 workers
/// measured ~1.2× over the capped pool (10.0 → 8.5 s on a 130-page document,
/// byte-identical output). The ceiling of 16 is a memory bound, not a
/// performance one: each worker holds its own layout/OCR sessions (~0.4 GB),
/// so a worst-case pool stays under ~6.5 GB even on a ≥32-core host — and
/// docling-serve's per-request pools sit behind its `DOCLING_RS_MAX_MEMORY_MB`
/// admission control besides. Machines with 4 or fewer effective threads keep
/// the exact old sizing (`threads / intra`, min 1).
fn pdf_worker_count() -> usize {
    if let Some(n) = env::parse::<usize>("DOCLING_RS_PDF_WORKERS").filter(|&n| n > 0) {
        return n;
    }
    // One GPU behind every worker (#842): the pool multiplies the sessions,
    // and on the device that is memory, not speed — the serial primary's
    // render-ahead already overlaps rasterization with inference.
    if docling_onnx::prefers_single_worker() {
        return 1;
    }
    (intra_threads() / pdf_intra()).clamp(1, 16)
}

#[cfg(feature = "ml")]
/// Max pages a worker layout-detects with one batched inference call (issue
/// #73). Workers drain the work channel opportunistically up to this size —
/// whatever is already rendered gets batched, so batching never *waits* for
/// pages and adds no latency when rendering is the bottleneck.
///
/// Default: per-page (1) on the CPU provider, 4 when a CUDA-class GPU
/// provider is selected (#338) — CoreML stays per-page (#602,
/// [`docling_onnx::prefers_batching`]): only the pinned batch=1 graph is
/// static, and static partitions are all CoreML is allowed to take. The old
/// "4 on 8+ cores" CPU default was a hypothesis — that single-session
/// amortization pays off with a wider thread budget —
/// and every actual CPU measurement lands the other way: a 4-core x86 box
/// runs the 9-page 2206.01062 fixture in 8.5 s/conv at batch=1 vs 9.3 s at
/// batch=4 (re-measured for #338; the original 8.1 vs 9.3 agrees), and the
/// issue-#338 report measured batch=1 ~2× faster on a 16-core M4 Max at
/// every worker count — batching only adds cache pressure once workers
/// saturate the cores. On a GPU the per-call dispatch overhead is real and
/// batching amortizes it, so the GPU default stays. Output is bit-identical
/// at every batch size, so this is purely a throughput knob.
/// `DOCLING_RS_PDF_LAYOUT_BATCH` overrides either way; `1` = per-page.
pub(crate) fn pdf_layout_batch() -> usize {
    env::parse::<usize>("DOCLING_RS_PDF_LAYOUT_BATCH")
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            if docling_onnx::prefers_batching() {
                4
            } else {
                1
            }
        })
}

#[cfg(feature = "ml")]
/// Pages the serial path renders ahead of the one being processed
/// ([`Pipeline::render_ahead`], #682): one in flight on the worker, two
/// rendered and waiting — a bound on resident page bitmaps, like the
/// pool's channel.
const RENDER_AHEAD: usize = 2;

#[cfg(feature = "ml")]
/// Minimum page count before a PDF goes to the parallel worker pool; below
/// it the serial primary runs its model on every core. Four since #682 (was
/// six, from the days of the pool's uncached model load): the layout model's
/// intra-op scaling is weak (on a 4-core x86 box 4 threads run a page 2.35×
/// faster than one, 2 threads 1.6×), so two workers of two threads convert
/// pages faster than one worker of four converts them in turn — 4–5-page
/// digital documents measured 18% faster than the serial path with its
/// render-ahead, the pool's load included (the pool is sized to the page
/// count, [`Pipeline::ensure_pool_for`]). Not lower: the text detector a
/// scanned page needs scales well with threads, so a 2–3-page scan runs
/// 15–20% *slower* split across two-thread workers than on the four-thread
/// primary. `DOCLING_RS_PDF_PARALLEL_MIN` overrides.
fn pdf_parallel_min() -> usize {
    env::parse::<usize>("DOCLING_RS_PDF_PARALLEL_MIN")
        .filter(|&n| n > 0)
        .unwrap_or(4)
}

#[cfg(feature = "ml")]
/// A reusable PDF pipeline. The **primary** worker runs its models on every core,
/// so a single-page / small / image / METS input is converted at full intra-op
/// speed with no pool to load. A document with enough pages instead fans out
/// across a **pool** of narrower workers processed concurrently. Both load lazily
/// and are cached for reuse, so a one-shot conversion only pays for what it uses.
pub struct Pipeline {
    /// Full-intra worker for the serial path; loaded on first serial use.
    primary: Option<Worker>,
    /// Narrower workers (≈cores/`target_workers` threads each) for the parallel
    /// path; loaded on first multi-page use and cached.
    pool: Vec<Worker>,
    /// The single TableFormer instance every worker shares (see [`TfSlot`]).
    tables: SharedTables,
    /// The pool-wide text detector slot (#945), see [`DetSlot`].
    det: SharedDet,
    /// The shared enrichment-model slots (same pattern as [`TfSlot`]).
    classifier: SharedClassifier,
    code_formula: SharedCodeFormula,
    /// Desired pool size for multi-page documents.
    target_workers: usize,
    /// Page count at/above which the parallel pool is worth its load cost.
    parallel_min: usize,
    /// Skip loading/running TableFormer; table regions fall back to geometric
    /// reconstruction. See [`Pipeline::no_table_former`].
    no_table_former: bool,
    /// Table regions from the geometric grid, TableFormer never loaded
    /// (#1330). See [`Pipeline::geometric_tables`].
    geometric_tables: bool,
    /// Tables off: keep the layout table regions as empty tables (#1371).
    /// See [`Pipeline::keep_table_regions`].
    keep_table_regions: bool,
    /// Skip layout, OCR, and TableFormer entirely. See [`Pipeline::no_ocr`].
    no_ocr: bool,
    /// Per document: the text layer alone when it carries the text, the
    /// full pipeline otherwise. See [`Pipeline::text_layer_auto`].
    text_layer_auto: bool,
    /// Keep layout + TableFormer, never OCR (#244). See [`Pipeline::skip_ocr`].
    skip_ocr: bool,
    /// OCR every page even when it carries a text layer. See
    /// [`Pipeline::force_full_page_ocr`].
    force_full_page_ocr: bool,
    /// OCR these pages even when they carry a text layer (#1410), 1-based
    /// inclusive ranges. See [`Pipeline::force_ocr_pages`].
    force_ocr_pages: Arc<[(usize, usize)]>,
    /// OCR only the pages whose text layer is broken (#1006). See
    /// [`Pipeline::replace_broken_text_layer`].
    replace_broken_text_layer: bool,
    /// Read the pictures of a text-layer page (#1219). See
    /// [`Pipeline::picture_ocr`].
    picture_ocr: bool,
    /// Mark superscripts and subscripts (#1005). See
    /// [`Pipeline::script_positions`].
    script_positions: bool,
    /// Never demote text-panel pictures. See [`Pipeline::no_text_panels`].
    no_text_panels: bool,
    /// Opt-in enrichment passes. See [`Pipeline::enrichments`].
    enrich: EnrichmentOptions,
    /// 1-based inclusive page window to convert. See [`Pipeline::pages`].
    page_range: Option<(usize, usize)>,
    /// OCR recognition language. See [`Pipeline::ocr_lang`].
    ocr_lang: ocr::OcrLang,
    /// Which OCR engine runs (#460). See [`Pipeline::ocr_engine`].
    ocr_engine: ocr::OcrEngine,
    /// Tesseract's languages (#460). See [`Pipeline::tesseract_lang`].
    tesseract_lang: Option<String>,
    /// Which regions feed the OCR (#254). See [`Pipeline::ocr_mode`].
    ocr_mode: ocr::OcrMode,
    /// OCR render scale override in px/pt (#254). See [`Pipeline::ocr_scale`].
    ocr_scale: Option<f32>,
    /// Picture OCR scale (#666). See [`Pipeline::picture_ocr_scale`].
    picture_ocr_scale: Option<f32>,
    /// The text layer's word-gap rule (#921); `None` = the environment's
    /// (`DOCLING_RS_PDF_WORD_GAP`), else [`WordGap::Adaptive`].
    word_gap: Option<WordGap>,
    /// Keep typographic punctuation as drawn (#921); `None` = the
    /// environment's (`DOCLING_RS_PDF_KEEP_TYPOGRAPHY`), else folding.
    keep_typography: Option<bool>,
    /// RapidOCR's line orientation handling (#666). See
    /// [`Pipeline::ocr_textline_orientation`].
    textline_orientation: bool,
    /// Picture-crop scale and page images (#519/#520). See
    /// [`Pipeline::images_scale`] / [`Pipeline::generate_page_images`].
    images: ImageOutput,
    /// Heading-level inference (#302). See [`Pipeline::heading_hierarchy`].
    heading_hierarchy: HeadingHierarchyOptions,
    /// Optional per-page progress hook, invoked after each page finishes on
    /// every walk — the serial and parallel buffered paths, both streaming
    /// paths and the pre-rendered page path (images, METS). The converter
    /// turns it into its progress events (#783); `None` costs nothing.
    progress: Option<PageProgressHook>,
    /// Per-document wall-clock budget (docling's `document_timeout`, #497).
    /// See [`Pipeline::document_timeout`].
    document_timeout: Option<std::time::Duration>,
    /// Cooperative cancellation (#1260). See [`Pipeline::set_cancel`].
    cancel: Option<CancelToken>,
}

#[cfg(feature = "ml")]
impl Pipeline {
    /// Construct the pipeline. Models load lazily on first use (full-intra primary
    /// for serial inputs, the helper pool for multi-page PDFs), so nothing is
    /// loaded that a given document doesn't need.
    pub fn new() -> Result<Self, PdfError> {
        Ok(Self {
            primary: None,
            pool: Vec::new(),
            tables: Arc::new(Mutex::new(TfSlot::Unloaded)),
            det: Arc::new(Mutex::new(DetSlot::Unloaded)),
            classifier: Arc::new(Mutex::new(EnrichSlot::Unloaded)),
            code_formula: Arc::new(Mutex::new(EnrichSlot::Unloaded)),
            target_workers: pdf_worker_count(),
            parallel_min: pdf_parallel_min(),
            no_table_former: false,
            geometric_tables: false,
            keep_table_regions: false,
            no_ocr: false,
            text_layer_auto: false,
            skip_ocr: false,
            force_full_page_ocr: false,
            force_ocr_pages: Arc::new([]),
            replace_broken_text_layer: false,
            picture_ocr: false,
            script_positions: false,
            no_text_panels: false,
            enrich: EnrichmentOptions::default(),
            page_range: None,
            ocr_lang: ocr::OcrLang::from_env(),
            ocr_engine: ocr::OcrEngine::from_env(),
            tesseract_lang: None,
            ocr_mode: ocr::OcrMode::from_env(),
            ocr_scale: ocr::scale_from_env(),
            picture_ocr_scale: ocr::picture_scale_from_env(),
            word_gap: None,
            keep_typography: None,
            textline_orientation: ocr::textline_orientation_from_env(),
            images: ImageOutput::default(),
            heading_hierarchy: HeadingHierarchyOptions::default(),
            progress: None,
            document_timeout: None,
            cancel: None,
        })
    }

    /// A wall-clock budget for each document (docling's
    /// `PipelineOptions.document_timeout`, #497; `None` = unlimited, the
    /// default). The budget starts when a conversion starts and is checked
    /// cooperatively between pages: once it is spent, no further page is
    /// rendered or processed, the pages already finished are assembled into
    /// the document, and the outcome says so (`Completion::TimedOut`, which
    /// the converter reports as `PartialSuccess` with a timeout error, the
    /// way docling does). A page in flight finishes — the check costs
    /// nothing inside a page, and a single-page document (an image) is never
    /// cut. For a long-lived pipeline use
    /// [`set_document_timeout`](Self::set_document_timeout) before each
    /// conversion.
    pub fn document_timeout(mut self, timeout: Option<std::time::Duration>) -> Self {
        self.document_timeout = timeout;
        self
    }

    /// In-place variant of [`document_timeout`](Self::document_timeout) for a
    /// warm pipeline — set it before every conversion so no request inherits
    /// a previous one's budget.
    pub fn set_document_timeout(&mut self, timeout: Option<std::time::Duration>) {
        self.document_timeout = timeout;
    }

    /// Cooperative cancellation of the next conversions (#1260): once the
    /// token is cancelled, the running conversion stops at its next page
    /// boundary and fails with [`PdfError::Cancelled`]. `None` (the
    /// default) = never cancelled. A warm pipeline sets it before every
    /// conversion, like the budget, so no request inherits another's token.
    pub fn set_cancel(&mut self, cancel: Option<CancelToken>) {
        self.cancel = cancel;
    }

    /// The budget of a conversion starting now: the configured
    /// `document_timeout` as a deadline, plus the cancellation token.
    fn deadline(&self) -> Budget {
        Budget {
            deadline: self.document_timeout.map(|t| std::time::Instant::now() + t),
            cancel: self.cancel.clone(),
        }
    }

    /// The error a cancelled conversion fails with, `Ok` when it was not.
    fn check_cancelled(budget: &Budget) -> Result<(), PdfError> {
        if budget.cancelled() {
            return Err(PdfError::Cancelled);
        }
        Ok(())
    }

    /// The [`Completion`] of a walk that processed `done` of `selected` pages.
    fn completion(&self, timed_out: bool, done: usize, selected: usize) -> Completion {
        match (timed_out, self.document_timeout) {
            (true, Some(budget)) => Completion::TimedOut {
                pages_done: done,
                pages_selected: selected,
                budget,
            },
            _ => Completion::Complete,
        }
    }

    /// Infer section-header levels after assembly (#302, docling's
    /// `HeadingHierarchyModel`): PDF bookmarks > legal/outline numbering >
    /// font style, off by default — see [`HeadingHierarchyOptions`]. Pure
    /// post-processing configuration; for a warm pipeline use
    /// [`set_heading_hierarchy`](Self::set_heading_hierarchy).
    pub fn heading_hierarchy(mut self, opts: HeadingHierarchyOptions) -> Self {
        self.heading_hierarchy = opts;
        self
    }

    /// In-place variant of [`heading_hierarchy`](Self::heading_hierarchy) for
    /// a long-lived pipeline (docling-serve's warm instance) — like
    /// [`set_pages`](Self::set_pages), set it before every conversion so no
    /// request inherits a previous one's choice.
    pub fn set_heading_hierarchy(&mut self, opts: HeadingHierarchyOptions) {
        self.heading_hierarchy = opts;
    }

    /// Run the enabled heading-hierarchy stage (#302) on an assembled
    /// document: gather the outline (bookmarks) and the per-page glyph styles
    /// on demand, then assign levels in place. `bytes` is `None` on paths
    /// with no PDF behind them (standalone images, METS) — those degrade to
    /// the numbering signal, exactly like docling without parsed pages.
    fn apply_heading_hierarchy(&self, nodes: &mut [Node], bytes: Option<&[u8]>) {
        let opts = &self.heading_hierarchy;
        if !opts.enabled {
            return;
        }
        let outline = match bytes {
            Some(bytes) if opts.use_bookmarks => outline::extract_outline(bytes),
            _ => Vec::new(),
        };
        let styles = match bytes {
            Some(bytes) if opts.use_style => {
                let pages = heading_hierarchy::heading_pages(nodes);
                textparse::glyph_styles(bytes, &pages)
            }
            _ => Default::default(),
        };
        heading_hierarchy::apply(nodes, &outline, &styles, opts);
    }

    /// Run the opt-in script-position stage (#1005) on an assembled
    /// document, after the heading hierarchy as docling runs it.
    fn apply_script_positions(&self, nodes: &mut [Node], bytes: &[u8]) {
        if self.script_positions {
            timing::timed("script_position", || script_position::apply(nodes, bytes));
        }
    }

    /// Mark superscript and subscript text — docling's
    /// `script_position_options.enabled` (docling#4815, #1005). Characters
    /// drawn smaller than their line and raised or lowered against it
    /// (footnote markers, `1st`, `mc²`, `H₂O`) become runs with
    /// `formatting.script`: a paragraph or footnote holding them keeps its
    /// place, and its text moves into an inline group of the runs in the
    /// JSON (HTML `<sup>`/`<sub>`, DocLang `<superscript>`/`<subscript>`);
    /// Markdown joins the runs as docling does (`E = mc2 in 1905.`, where the
    /// plain text layer reads `E = mc 2 in 1905.`). Headings, captions,
    /// tables, code, formulas, list items, OCR'd and invisible text are left
    /// alone. Off by default: the output is unchanged.
    pub fn script_positions(mut self, enable: bool) -> Self {
        self.set_script_positions(enable);
        self
    }

    /// In-place variant of [`script_positions`](Self::script_positions).
    pub fn set_script_positions(&mut self, enable: bool) {
        self.script_positions = enable;
    }

    /// Install (or clear) the per-page progress hook: called with a
    /// [`PageProgress`] after each page completes, on every conversion entry
    /// point ([`convert`](Self::convert), the streaming variants,
    /// [`convert_image`](Self::convert_image), [`process_pages`](Self::process_pages)).
    /// Shared with the parallel workers, so the callback must be cheap and
    /// thread-safe. A page the budget cut off is never reported here — the
    /// walk's [`Completion`] says how many were; the converter reports those
    /// as failed pages (#783).
    pub fn set_progress(&mut self, cb: Option<PageProgressHook>) {
        self.progress = cb;
    }

    /// Convert only pages `first..=last` (**1-based**, like the page numbers a
    /// PDF viewer shows — issue #80's `--pages A-B`). Out-of-range pages are
    /// skipped before rasterization, so the cost is proportional to the window,
    /// not the document. `last` past the end of the document clamps; a window
    /// that selects no pages at all (`first` beyond the last page) is an error
    /// at convert time. `None` (the default) converts everything.
    pub fn pages(mut self, range: Option<(usize, usize)>) -> Self {
        self.page_range = range;
        self
    }

    /// In-place variant of [`pages`](Self::pages) for a long-lived pipeline
    /// (e.g. docling-serve's warm instance) that applies a per-request window
    /// without rebuilding — unlike the model switches, the window is pure
    /// configuration. Set it before every conversion; it stays until changed.
    pub fn set_pages(&mut self, range: Option<(usize, usize)>) {
        self.page_range = range;
    }

    /// OCR recognition language (see [`OcrLang`]): English by default, `ch`
    /// for the multilingual docling-conformance model. `None` keeps the
    /// process default (`DOCLING_RS_OCR_LANG`, else English). Set before the
    /// first conversion; for a warm pipeline use
    /// [`set_ocr_lang`](Self::set_ocr_lang).
    pub fn ocr_lang(mut self, lang: Option<ocr::OcrLang>) -> Self {
        self.set_ocr_lang(lang);
        self
    }

    /// In-place variant of [`ocr_lang`](Self::ocr_lang) for a long-lived
    /// pipeline (docling-serve's warm instance). Unlike the page window this
    /// is a *model* switch: any worker whose cached recognition model was
    /// loaded for a different language drops it, to be lazily reloaded on the
    /// next OCR-needing page (cheap — the rec models are ~10 MB).
    pub fn set_ocr_lang(&mut self, lang: Option<ocr::OcrLang>) {
        let lang = lang.unwrap_or_else(ocr::OcrLang::from_env);
        self.ocr_lang = lang;
        for worker in self.primary.iter_mut().chain(self.pool.iter_mut()) {
            if worker.ocr_lang != lang {
                worker.ocr_lang = lang;
                worker.ocr = OcrSlot::Unloaded;
            }
        }
    }

    /// Which OCR engine recognizes text (#460, see [`OcrEngine`]): the
    /// built-in PP-OCRv3 recognizer by default, or the system `tesseract`
    /// binary (docling's `TesseractCliOcrOptions`) — same layout-region
    /// crops, same cells; Tesseract does its own line/word segmentation and
    /// reads orientation from its OSD. `None` keeps the process default
    /// (`DOCLING_RS_OCR_ENGINE`, else PP-OCR). Set before the first
    /// conversion; for a warm pipeline use
    /// [`set_ocr_engine`](Self::set_ocr_engine).
    pub fn ocr_engine(mut self, engine: Option<ocr::OcrEngine>) -> Self {
        self.set_ocr_engine(engine);
        self
    }

    /// In-place variant of [`ocr_engine`](Self::ocr_engine): a model switch
    /// like [`set_ocr_lang`](Self::set_ocr_lang) — workers holding the other
    /// engine drop it, to be lazily reloaded.
    pub fn set_ocr_engine(&mut self, engine: Option<ocr::OcrEngine>) {
        let engine = engine.unwrap_or_else(ocr::OcrEngine::from_env);
        self.ocr_engine = engine;
        for worker in self.primary.iter_mut().chain(self.pool.iter_mut()) {
            if worker.ocr_engine != engine {
                worker.ocr_engine = engine;
                worker.ocr = OcrSlot::Unloaded;
            }
        }
    }

    /// What the OCR requests of the conversions since the last call met
    /// (#1210), and clear it: `None` when nothing asked for OCR (a digital
    /// PDF, `skip_ocr`, `no_ocr`), [`OcrStatus::Available`] when the engine
    /// read every request, [`OcrStatus::Unavailable`] — with the load error
    /// — when one went without it because the engine could not load (the
    /// #244 degradation: the conversion succeeds, the text OCR would have
    /// read is missing). A caller reads it after each conversion; a warm
    /// pipeline's caller also once before, to drop what an earlier
    /// conversion that failed half-way left behind.
    ///
    /// [`OcrStatus::Available`]: docling_core::OcrStatus::Available
    /// [`OcrStatus::Unavailable`]: docling_core::OcrStatus::Unavailable
    pub fn take_ocr_status(&mut self) -> Option<docling_core::OcrStatus> {
        self.primary
            .iter_mut()
            .chain(self.pool.iter_mut())
            .fold(None, |acc, worker| {
                docling_core::OcrStatus::merge_opt(acc, worker.ocr_status.take())
            })
    }

    /// Why the tables of the conversions since the last call went without
    /// TableFormer although its graphs are installed (#1431), and clear it:
    /// `Some(load error)` when a table region met a model that failed to
    /// load, `None` otherwise — no table, a loaded model, or no model
    /// installed (the supported geometric configuration, noted once on
    /// stderr). [`convert_outcome`](Self::convert_outcome) and
    /// [`convert_image`](Self::convert_image) already record it on the
    /// document as a [`docling_core::Notice`] (and clear what an earlier
    /// conversion left first); the streaming walk, which builds no
    /// document, does not report it.
    pub fn take_table_structure_error(&mut self) -> Option<String> {
        #[cfg(feature = "ml")]
        {
            let mut slot = self.tables.lock().unwrap_or_else(|p| p.into_inner());
            if let TfSlot::Failed { reason, unserved } = &mut *slot {
                if std::mem::take(unserved) {
                    return Some(reason.clone());
                }
            }
        }
        None
    }

    /// The document's [`NoticeKind::ModelUnavailable`] notice when its
    /// tables went without a TableFormer that failed to load (#1431).
    ///
    /// [`NoticeKind::ModelUnavailable`]: docling_core::NoticeKind::ModelUnavailable
    fn note_table_structure_error(&mut self, doc: &mut DoclingDocument) {
        if let Some(reason) = self.take_table_structure_error() {
            doc.notices.push(docling_core::Notice::model_unavailable(
                "table_structure",
                format!(
                    "TableFormer failed to load; tables use geometric reconstruction: {reason}"
                ),
            ));
        }
    }

    /// Tesseract's languages (#460): the `-l` argument, tessdata stems joined
    /// with `+` — build it from an `ocr_lang` value with
    /// [`tesseract_lang_arg`], which also maps BCP-47 tags and the PP-OCR
    /// codes. `None` runs Tesseract's default (`eng`). Ignored under the
    /// PP-OCR engine, whose language is [`ocr_lang`](Self::ocr_lang). For a
    /// warm pipeline use [`set_tesseract_lang`](Self::set_tesseract_lang).
    pub fn tesseract_lang(mut self, lang: Option<String>) -> Self {
        self.set_tesseract_lang(lang);
        self
    }

    /// In-place variant of [`tesseract_lang`](Self::tesseract_lang): a model
    /// switch like [`set_ocr_lang`](Self::set_ocr_lang) — a worker whose
    /// Tesseract was probed for other languages drops it.
    pub fn set_tesseract_lang(&mut self, lang: Option<String>) {
        self.tesseract_lang = lang.clone();
        for worker in self.primary.iter_mut().chain(self.pool.iter_mut()) {
            if worker.tesseract_lang != lang {
                worker.tesseract_lang = lang.clone();
                if worker.ocr_engine == ocr::OcrEngine::Tesseract {
                    worker.ocr = OcrSlot::Unloaded;
                }
            }
        }
    }

    /// Resolve the configured 1-based window against a page count into the
    /// 0-based inclusive form the backend walks, validating it selects at
    /// least one existing page.
    fn resolve_range(&self, total: usize) -> Result<Option<(usize, usize)>, PdfError> {
        let Some((first, last)) = self.page_range else {
            return Ok(None);
        };
        if first == 0 || last < first {
            return Err(PdfError::Pdfium(format!(
                "invalid page range {first}-{last} (pages are 1-based, first <= last)"
            )));
        }
        if first > total {
            return Err(PdfError::Pdfium(format!(
                "page range {first}-{last} is outside the document ({total} page(s))"
            )));
        }
        Ok(Some((first - 1, last.min(total) - 1)))
    }

    /// Enable the opt-in enrichment passes (docling's
    /// `do_picture_classification` / `do_code_enrichment` /
    /// `do_formula_enrichment`). Each enabled pass lazily loads its model on
    /// the first matching region; a missing model warns once and is skipped.
    /// Set before the first conversion (no effect on already-loaded workers).
    pub fn enrichments(mut self, opts: EnrichmentOptions) -> Self {
        self.enrich = opts;
        self
    }

    /// Skip table structure — docling's `do_table_structure=False`
    /// (`--no-tables`). Layout still runs. docling 2.150 still emits an
    /// empty table for that region (`text=""`, no cells). This port drops
    /// it after OCR and keeps the words as text items, each with its own
    /// box. The geometric grid is the other case, when TableFormer was
    /// requested and its model files are missing.
    /// No effect if a worker is already loaded; set this before the first
    /// conversion.
    pub fn no_table_former(mut self, disable: bool) -> Self {
        self.no_table_former = disable;
        self
    }

    /// Reconstruct every table region from the geometric grid — rows and
    /// columns from the words' positions — and never load or run
    /// TableFormer (#1330, a docling.rs extension). What this port did for
    /// `do_table_structure=False` before #1142, and still does when
    /// TableFormer is requested but its model files are missing: usable
    /// tables at almost no cost, where [`no_table_former`](Self::no_table_former)
    /// leaves the words as text (docling's behaviour). Wins over
    /// `no_table_former`. No effect if a worker is already loaded.
    pub fn geometric_tables(mut self, enable: bool) -> Self {
        self.geometric_tables = enable;
        self
    }

    /// With table structure off ([`no_table_former`](Self::no_table_former)),
    /// keep each layout `table` / `document_index` region as an *empty*
    /// table — its label, page and box as provenance, no cells — beside the
    /// region's words, which stay text items exactly as without this flag
    /// (#1371). For callers that build the cells themselves (from ruling
    /// lines, say) and only need to know where the tables are; the
    /// Markdown is the same as without it, an empty table printing nothing.
    /// docling emits the region as a `TableItem` here too (one empty cell
    /// holding the words); the default drops it (#1142). No effect while
    /// TableFormer or [`geometric_tables`](Self::geometric_tables) runs.
    pub fn keep_table_regions(mut self, enable: bool) -> Self {
        self.set_keep_table_regions(enable);
        self
    }

    /// In-place variant of [`keep_table_regions`](Self::keep_table_regions);
    /// applies to already-loaded workers too.
    pub fn set_keep_table_regions(&mut self, enable: bool) {
        self.keep_table_regions = enable;
        self.sync_ocr_config();
    }

    /// Keep every detected `picture` region as a picture. By default an
    /// *uncaptioned* picture that reads like a dense, uniform text panel (a
    /// terms-and-conditions box exported as an image) is demoted into
    /// paragraphs (#157); a chart the layout mislabels can still trip that
    /// heuristic on scanned pages, and image-extraction workflows may simply
    /// want every crop — this flag disables the demotion entirely (#173).
    /// No effect on already-loaded workers; set before the first conversion.
    pub fn no_text_panels(mut self, disable: bool) -> Self {
        self.no_text_panels = disable;
        self
    }

    /// Skip layout detection, OCR, and TableFormer entirely — no model load, no
    /// inference of any kind. The PDF's embedded text cells are grouped by line
    /// and emitted as plain paragraphs in reading order: no headings, lists,
    /// tables, code blocks, or pictures, since that structure comes from the
    /// layout model. The fastest possible PDF path, but pages with no embedded
    /// text layer (scanned/image-only PDFs) yield no text at all — convert those
    /// without this flag. Implies `no_table_former`. A PDF conversion reads
    /// the flag per call (its pages never touch a worker); image and METS
    /// pages read the flag the workers were loaded with, so set it before
    /// the first conversion for those.
    pub fn no_ocr(mut self, disable: bool) -> Self {
        self.no_ocr = disable;
        self
    }

    /// Decide per document between the two: a PDF whose embedded text layer
    /// carries its text converts as under [`no_ocr`](Self::no_ocr) — the
    /// text layer alone, flat paragraphs, no model loaded, no inference —
    /// and one without a usable layer (scanned / image-only, or a vestigial
    /// layer of a few typed-in form fields; [`text_layer_has_text`]) runs the
    /// full pipeline, which OCRs its pages. The verdict is the document's,
    /// not a page's: a digital file with a few scanned pages inserted keeps
    /// the text path, and those pages come back empty as under `no_ocr`.
    /// `no_ocr` wins when both are set; forcing (`force_full_page_ocr`,
    /// `ocr_mode`) is read only on the pipeline side of the verdict, as
    /// under `no_ocr`. A per-conversion setting: the workers and their
    /// models are untouched, so a warm pipeline serving digital and scanned
    /// documents in turn reloads nothing.
    pub fn text_layer_auto(mut self, enable: bool) -> Self {
        self.text_layer_auto = enable;
        self
    }

    /// Set [`text_layer_auto`](Self::text_layer_auto) on a built pipeline.
    pub fn set_text_layer_auto(&mut self, enable: bool) {
        self.text_layer_auto = enable;
    }

    /// Never run OCR, but keep layout detection and TableFormer — docling's
    /// independent `do_ocr=False` (#244), the counterpart of
    /// [`no_table_former`](Self::no_table_former). Unlike
    /// [`no_ocr`](Self::no_ocr) (which skips the whole ML stack), structured
    /// output — headings, tables, pictures, reading order — is preserved;
    /// only text that exists solely as pixels is lost: scanned pages come
    /// back with their regions empty, and the speculative OCR of large
    /// embedded images never runs. The OCR model is never loaded. Ignored
    /// when `no_ocr` is set (there is no OCR to skip);
    /// takes precedence over [`force_full_page_ocr`](Self::force_full_page_ocr),
    /// mirroring docling where forcing is a sub-option of `do_ocr`.
    pub fn skip_ocr(mut self, disable: bool) -> Self {
        self.skip_ocr = disable;
        self
    }

    /// OCR every page from its rendered image even when the page carries an
    /// embedded text layer — docling's `force_full_page_ocr`. The escape hatch
    /// for text layers that exist but lie: broken encodings, subset fonts with
    /// garbage mappings, a scanned form with a few typed-in fields. Ignored
    /// when [`no_ocr`](Self::no_ocr) is set, mirroring docling (there
    /// `force_full_page_ocr` is a sub-option of `do_ocr`).
    pub fn force_full_page_ocr(mut self, force: bool) -> Self {
        self.force_full_page_ocr = force;
        self
    }

    /// Which document regions feed the OCR — docling's `OcrMode` (#254). The
    /// default (`default` = `pdf_aware_layout_regions`) is the standard
    /// text-layer-aware behavior; `full_page`/`layout_regions` discard the
    /// text layer like [`force_full_page_ocr`](Self::force_full_page_ocr)
    /// (see [`ocr::OcrMode`] for why both map onto it). Whichever of the flag
    /// and the mode demands forcing wins, mirroring docling's
    /// `force_full_page_ocr` → `mode=full_page` bridge. `None` keeps the
    /// process default (`DOCLING_RS_OCR_MODE`, else `default`).
    pub fn ocr_mode(mut self, mode: Option<ocr::OcrMode>) -> Self {
        self.ocr_mode = mode.unwrap_or_else(ocr::OcrMode::from_env);
        self
    }

    /// In-place variants of [`force_full_page_ocr`](Self::force_full_page_ocr),
    /// [`ocr_mode`](Self::ocr_mode) and [`ocr_scale`](Self::ocr_scale) for a
    /// long-lived pipeline (docling-serve's warm instance): all three are pure
    /// per-worker configuration — no model reloads — so they apply per request
    /// like [`set_pages`](Self::set_pages). Set them before every conversion so
    /// no request inherits a previous one's choice.
    pub fn set_force_full_page_ocr(&mut self, force: bool) {
        self.force_full_page_ocr = force;
        self.sync_ocr_config();
    }

    /// OCR the pages in `ranges` — 1-based inclusive page numbers of the
    /// document, as [`pages`](Self::pages) counts them — as
    /// [`force_full_page_ocr`](Self::force_full_page_ocr) would, and keep the
    /// usual behavior on every other page (#1410, a docling.rs extension).
    /// For the pages known to carry a text layer that reads well and is
    /// wrong, which [`replace_broken_text_layer`](Self::replace_broken_text_layer)
    /// cannot detect. The page's `parse_score` still rates that layer; its
    /// text comes from OCR alone, and a missing OCR model is an error.
    ///
    /// Numbers outside the document or the [`pages`](Self::pages) window are
    /// ignored. Moot under `force_full_page_ocr` / a forcing
    /// [`ocr_mode`](Self::ocr_mode); ignored under [`no_ocr`](Self::no_ocr)
    /// and [`skip_ocr`](Self::skip_ocr), where the pages keep their text
    /// layer. PDFs only. Empty (the default) selects nothing.
    pub fn force_ocr_pages(mut self, ranges: Vec<(usize, usize)>) -> Self {
        self.set_force_ocr_pages(ranges);
        self
    }

    /// In-place [`force_ocr_pages`](Self::force_ocr_pages) for a warm
    /// pipeline, replacing the previous document's selection. The page walk
    /// reads it — loaded workers hold no copy.
    pub fn set_force_ocr_pages(&mut self, ranges: Vec<(usize, usize)>) {
        self.force_ocr_pages = ranges.into();
    }

    /// Replace a broken PDF text layer with OCR, page by page — docling's
    /// `replace_broken_text_layer` (docling#4654, #1006). A page whose text
    /// layer [`quality::is_broken_text_layer`] judges broken — control,
    /// U+FFFD or private-use characters on the page or in many of its
    /// lines, Latin letters that stand for another script, too few vowels —
    /// is read with full-page OCR, its `parse_score` set to 0; every other
    /// page, and a page without a text layer, keeps the usual behavior. A
    /// low `parse_score` alone never replaces a page. Off by default;
    /// ignored under [`no_ocr`](Self::no_ocr) / [`skip_ocr`](Self::skip_ocr)
    /// (a sub-option of docling's `do_ocr`) and moot under
    /// [`force_full_page_ocr`](Self::force_full_page_ocr). Pure per-worker
    /// configuration, like the forcing flag.
    pub fn replace_broken_text_layer(mut self, replace: bool) -> Self {
        self.set_replace_broken_text_layer(replace);
        self
    }

    /// In-place variant of
    /// [`replace_broken_text_layer`](Self::replace_broken_text_layer).
    pub fn set_replace_broken_text_layer(&mut self, replace: bool) {
        self.replace_broken_text_layer = replace;
        self.sync_ocr_config();
    }

    /// Read the text inside the pictures of a page that has a text layer
    /// (#1219) — the PDF side of `do_picture_ocr`. By default such a page
    /// OCRs only the bare pictures that cover ≥ 5 % of it (docling's
    /// `bitmap_area_threshold`) and keeps their lines only when the
    /// picture demotes to a text panel; a seal, a stamp or a photo's
    /// rating label keeps no text at all. With this on, every picture that
    /// stays a picture is OCR'd on its own crop, with the text detector's
    /// line boxes when `ocr_det.onnx` is installed, and its lines land on it as docling's `description`
    /// annotation (`provenance` = the OCR engine), where the picture OCR of
    /// the other formats puts them — Markdown prints it under the caption,
    /// JSON writes `meta.description`. Docling instead nests the OCR cells
    /// under the picture as children, which Markdown prints only with
    /// `traverse_pictures`; the annotation keeps one shape for every
    /// format. Scanned pages are unchanged — the page OCR reads their
    /// pictures already. Off by default: same output, same time. Ignored
    /// under [`no_ocr`](Self::no_ocr) / [`skip_ocr`](Self::skip_ocr).
    pub fn picture_ocr(mut self, enable: bool) -> Self {
        self.set_picture_ocr(enable);
        self
    }

    /// In-place variant of [`picture_ocr`](Self::picture_ocr).
    pub fn set_picture_ocr(&mut self, enable: bool) {
        self.picture_ocr = enable;
        self.sync_ocr_config();
    }

    /// See [`set_force_full_page_ocr`](Self::set_force_full_page_ocr).
    pub fn set_ocr_mode(&mut self, mode: Option<ocr::OcrMode>) {
        self.ocr_mode = mode.unwrap_or_else(ocr::OcrMode::from_env);
        self.sync_ocr_config();
    }

    /// How the text layer splits words where the PDF draws no space glyph
    /// (#921): docling-parse ≥ 7's line-local [`WordGap::Adaptive`]
    /// threshold (the default), a fixed [`WordGap::Factor`] of the two
    /// flanking glyphs' mean advance, or [`WordGap::Legacy`] (docling-parse
    /// ≤ 6's running-mean rule). `None` keeps `DOCLING_RS_PDF_WORD_GAP`,
    /// else the default.
    pub fn set_word_gap(&mut self, gap: Option<WordGap>) {
        self.word_gap = gap;
    }

    /// See [`set_force_full_page_ocr`](Self::set_force_full_page_ocr).
    pub fn set_ocr_scale(&mut self, scale: Option<f32>) {
        self.ocr_scale = scale
            .filter(|s| s.is_finite() && *s > 0.0)
            .or_else(ocr::scale_from_env);
        self.sync_ocr_config();
    }

    /// Resolution of the picture-OCR enrichment (#645) in pixels per
    /// picture pixel, before RapidOCR's 2000 px longer-side cap (#666) —
    /// RapidOCR reads a picture at its native pixels (`1.0`) and only
    /// shrinks what exceeds 2000 px. `None` (default:
    /// `DOCLING_RS_PICTURE_OCR_SCALE`, else unset) keeps the image-input
    /// rule pictures shared with scanned images: [`ocr_scale`](Self::ocr_scale)
    /// when set, else 3 px/pt shrunk to the 2000 px cap — which upscales a
    /// 720 × 180 screenshot to 2000 × 500. Pages and image inputs are
    /// unaffected. Non-positive values are ignored.
    pub fn picture_ocr_scale(mut self, scale: Option<f32>) -> Self {
        self.set_picture_ocr_scale(scale);
        self
    }

    /// In-place [`picture_ocr_scale`](Self::picture_ocr_scale) for a warm
    /// pipeline.
    pub fn set_picture_ocr_scale(&mut self, scale: Option<f32>) {
        self.picture_ocr_scale = scale
            .filter(|s| s.is_finite() && *s > 0.0)
            .or_else(ocr::picture_scale_from_env);
    }

    /// RapidOCR's handling of text-line orientation (#666), off by default
    /// (`DOCLING_RS_OCR_TEXTLINE_ORIENTATION` sets the process default): the
    /// PP-LCNet text-line orientation classifier
    /// (`.models/ocr_textline_ori.onnx`, `DOCLING_OCR_TEXTLINE_ORI_ONNX`)
    /// turns lines it reads as upside down (`180` above 0.9). The crops it
    /// sees are every detected line's since #981, whatever this option says:
    /// cut along the detector's rotated rectangle (a perspective warp,
    /// `get_rotate_crop_image`) instead of the axis-aligned box, one at
    /// least 1.5× taller than wide turned 90° counter-clockwise. So skewed
    /// lines read either way; upside-down lines and bottom-to-top titles
    /// (upside down after their 90° turn) read as text only with it on. Applies to every PP-OCR line read off the detector — pages and
    /// pictures alike — but not to table words or the projection fallback;
    /// the reported boxes stay axis-aligned. A missing classifier warns once
    /// and keeps the crop and the 90° turn. Tesseract orients on its own.
    pub fn ocr_textline_orientation(mut self, enable: bool) -> Self {
        self.set_ocr_textline_orientation(Some(enable));
        self
    }

    /// In-place [`ocr_textline_orientation`](Self::ocr_textline_orientation)
    /// for a warm pipeline (serve, the bindings' `Pipeline`), applied to
    /// loaded workers too; `None` restores the process default
    /// (`DOCLING_RS_OCR_TEXTLINE_ORIENTATION`), like
    /// [`set_ocr_scale`](Self::set_ocr_scale).
    pub fn set_ocr_textline_orientation(&mut self, enable: Option<bool>) {
        self.textline_orientation = enable.unwrap_or_else(ocr::textline_orientation_from_env);
        self.sync_ocr_config();
    }

    /// What page extraction does with the text layers. Forced full-page OCR
    /// (the flag or `ocr_mode=full_page|layout_regions`) clears every
    /// extracted cell unread, so the decode is skipped outright —
    /// docling#4061's `skip_cell_extraction` (2.122). `no_ocr` wins over the
    /// forcing, as everywhere else: its fast path *is* the text layer. The
    /// pages of [`force_ocr_pages`](Self::force_ocr_pages) (#1410) are
    /// dropped one by one, unless nothing could OCR them.
    fn text_layer(&self) -> TextLayer {
        if self.no_ocr {
            TextLayer::Read
        } else if self.force_full_page_ocr || self.ocr_mode.forces_full_page() {
            TextLayer::Skip
        } else if self.skip_ocr || self.force_ocr_pages.is_empty() {
            TextLayer::Read
        } else {
            TextLayer::DropOn(Arc::clone(&self.force_ocr_pages))
        }
    }

    /// When the walk renders the 2x bitmaps of pages with a text layer
    /// (#897). Adaptively by default: while the document's recent pages read
    /// theirs, each starts on the helper thread as the page leaves the walk,
    /// overlapping layout (#682); while they do not (prose), only a page that
    /// reads it renders it, after layout. Page images read every bitmap, so
    /// they keep the #682 schedule. `DOCLING_RS_PAGE_BITMAP` picks one
    /// explicitly: `eager` (every bitmap, during layout), `adaptive`,
    /// `on-demand` (only the bitmaps read — the least CPU, with every render
    /// after layout).
    fn bitmap_render(&self) -> pdfium_backend::BitmapRender {
        use pdfium_backend::BitmapRender;
        match env::nonempty("DOCLING_RS_PAGE_BITMAP")
            .map(|v| v.to_ascii_lowercase())
            .as_deref()
        {
            Some("eager") => BitmapRender::Eager,
            Some("on-demand" | "ondemand" | "lazy") => BitmapRender::OnDemand,
            _ if self.images.page_images => BitmapRender::Eager,
            _ => BitmapRender::Adaptive,
        }
    }

    /// Push the current OCR forcing/scale choice onto already-loaded workers
    /// (new workers read it at [`Worker::load`]).
    fn sync_ocr_config(&mut self) {
        let force = self.force_full_page_ocr || self.ocr_mode.forces_full_page();
        let scale = self.ocr_scale;
        let orient = self.textline_orientation;
        let replace = self.replace_broken_text_layer;
        let pictures = self.picture_ocr;
        let keep_tables = self.keep_table_regions;
        for worker in self.primary.iter_mut().chain(self.pool.iter_mut()) {
            worker.force_full_page_ocr = force;
            worker.replace_broken_text_layer = replace;
            worker.picture_ocr = pictures;
            worker.keep_table_regions = keep_tables;
            worker.ocr_scale = scale;
            worker.set_textline_orientation(orient);
        }
    }

    /// Pixels per PDF point for picture crops and page images — docling's
    /// `images_scale` (#519/#520). `None` (the default) delivers crops at the
    /// pipeline's own page render, 2.0 px/pt (144 dpi), untouched. Another
    /// value resamples that render (CatmullRom, docling's PIL BICUBIC), so
    /// values above 2.0 upsample rather than re-render. Each picture's
    /// `dpi` (docling-core's `ImageRef.dpi`) is 72·scale, so consumers mapping
    /// pixels back to points stay exact. Layout, OCR and TableFormer inputs
    /// are unaffected. Non-positive values are ignored.
    pub fn images_scale(mut self, scale: Option<f32>) -> Self {
        self.set_images(ImageOutput {
            scale,
            ..self.images
        });
        self
    }

    /// Keep each page's render as the document's page image — docling's
    /// `generate_page_images` (#520): the JSON export writes it as the page's
    /// `image` (docling-core's `PageItem.image`, at [`Self::images_scale`],
    /// `dpi` = 72·scale), which is what docling-core's
    /// `TableItem.get_image` / `FormulaItem.get_image` crop from. Off by
    /// default: a page image is a full-page PNG per page held in memory.
    /// Pages converted with `no_ocr` (text layer only) are never rendered and
    /// get none; streaming conversions carry no page map and drop them.
    pub fn generate_page_images(mut self, enabled: bool) -> Self {
        self.set_images(ImageOutput {
            page_images: enabled,
            ..self.images
        });
        self
    }

    /// Use a picture's embedded image instead of the render crop when its
    /// region holds exactly one image XObject with nothing painted over it —
    /// docling's `use_embedded_picture_images` (#1007, docling#5143). The
    /// bitmap keeps its native pixel size and the picture's `dpi` is 72; a
    /// masked, transparent, clipped, rotated or overlapped image, a second
    /// image or text in the box, a `/Rotate`d page or an image that does not
    /// decode keep the crop. Off by default; layout, OCR and page images are
    /// unaffected.
    pub fn use_embedded_picture_images(mut self, enabled: bool) -> Self {
        self.set_images(ImageOutput {
            embedded_pictures: enabled,
            ..self.images
        });
        self
    }

    /// Both image outputs at once, also on already-loaded workers — the
    /// per-request form a warm pipeline (serve, the Node `Pipeline`) uses,
    /// like [`set_ocr_scale`](Self::set_ocr_scale). A non-finite or
    /// non-positive scale reads as unset.
    pub fn set_images(&mut self, images: ImageOutput) {
        self.images = ImageOutput {
            scale: images.scale.filter(|s| s.is_finite() && *s > 0.0),
            ..images
        };
        let images = self.images;
        for worker in self.primary.iter_mut().chain(self.pool.iter_mut()) {
            worker.images = images;
        }
    }

    /// OCR render scale in pixels per PDF point — docling's `OcrOptions.scale`
    /// (#254, upstream docling#3877; their default 3 = 216 dpi). `None`
    /// (default: `DOCLING_RS_OCR_SCALE`, else unset) feeds the recognizer the
    /// pipeline's own page render (2.0 px/pt = 144 dpi) for a rendered page,
    /// and for a standalone image input docling's own resolution (#570): 3
    /// px/pt shrunk so the longer side stays within RapidOCR's 2000 px — what
    /// its models see after RapidOCR's `max_side_len` pass (a 754 × 1000 scan
    /// reads at 2.0). A set value resamples the render / image for the OCR
    /// input only — layout and TableFormer keep their pinned-resolution
    /// pixels, so the conformance baseline never moves. Lower it when the
    /// source raster is already high-resolution and upscaling degrades
    /// recognition; raise it toward docling's 216 dpi for parity experiments.
    /// Non-positive values are ignored.
    pub fn ocr_scale(mut self, scale: Option<f32>) -> Self {
        self.ocr_scale = scale
            .filter(|s| s.is_finite() && *s > 0.0)
            .or_else(ocr::scale_from_env);
        self
    }

    /// Keep typographic punctuation as drawn — `„ “ ‚ ‘`, dashes, `…` —
    /// instead of folding it to ASCII as docling-parse's sanitizer does
    /// (`pdf_keep_typography`, #921). `None` keeps
    /// `DOCLING_RS_PDF_KEEP_TYPOGRAPHY`, else folding.
    pub fn set_keep_typography(&mut self, keep: Option<bool>) {
        self.keep_typography = keep;
    }

    /// See [`set_keep_typography`](Self::set_keep_typography).
    pub fn keep_typography(mut self, keep: Option<bool>) -> Self {
        self.keep_typography = keep;
        self
    }

    /// The text-layer settings the page walk applies.
    fn text_options(&self) -> pdfium_backend::TextOptions {
        pdfium_backend::TextOptions {
            word_gap: self.word_gap,
            keep_typography: self
                .keep_typography
                .unwrap_or_else(assemble::keep_typography_from_env),
            embedded_pictures: self.images.embedded_pictures,
        }
    }

    /// See [`set_word_gap`](Self::set_word_gap).
    pub fn word_gap(mut self, gap: Option<WordGap>) -> Self {
        self.word_gap = gap;
        self
    }

    /// The shared TableFormer slot handed to each worker, or `None` when the
    /// pipeline options skip TableFormer entirely.
    fn tables_slot(&self) -> Option<SharedTables> {
        if self.no_ocr {
            None
        } else if self.geometric_tables {
            // A slot that is already `Missing`: every table takes the
            // geometric fallback, and nothing ever loads TableFormer.
            Some(Arc::new(Mutex::new(TfSlot::Missing)))
        } else if self.no_table_former {
            None
        } else {
            Some(Arc::clone(&self.tables))
        }
    }

    /// The shared enrichment slots for a worker (`None` per model unless its
    /// flag is on; `no_ocr` skips layout, so there are no regions to enrich).
    fn enrich_slots(&self) -> (Option<SharedClassifier>, Option<SharedCodeFormula>) {
        if self.no_ocr || !self.enrich.any() {
            return (None, None);
        }
        (
            self.enrich
                .picture_classification
                .then(|| Arc::clone(&self.classifier)),
            (self.enrich.code || self.enrich.formula).then(|| Arc::clone(&self.code_formula)),
        )
    }

    /// Eagerly load the models (the full-intra serial worker: layout + OCR, and
    /// the shared TableFormer unless disabled) so the first conversion doesn't pay
    /// the load cost. Idempotent; respects `no_ocr` / `no_table_former` (with
    /// `no_ocr` there is nothing to load). The docling.rs analogue of docling's
    /// `DocumentConverter.initialize_pipeline`.
    pub fn warm_up(&mut self) -> Result<(), PdfError> {
        self.primary()?;
        // The shared TableFormer loads on the first table otherwise — a
        // document with one would still pay for it (#548).
        if let Some(tables) = self.tables_slot() {
            tables.lock().unwrap_or_else(|p| p.into_inner()).load();
        }
        Ok(())
    }

    /// [`warm_up`](Self::warm_up) plus the parallel page-worker pool, so the
    /// first *multi-page* conversion is no slower than later ones either: a
    /// document of `DOCLING_RS_PDF_PARALLEL_MIN` pages (6) or more fans out across the pool,
    /// whose workers each load their own layout/OCR sessions on first use
    /// (#548 — docling-serve's `--warmup` left a 9-page PDF paying that load).
    /// Costs the pool's memory up front (~0.4 GB a worker); with a pool of one
    /// worker it is exactly `warm_up`.
    pub fn warm_up_all(&mut self) -> Result<(), PdfError> {
        self.warm_up()?;
        if self.target_workers >= 2 {
            self.ensure_pool()?;
        }
        Ok(())
    }

    /// The full-intra serial worker, loaded on first use.
    fn primary(&mut self) -> Result<&mut Worker, PdfError> {
        if self.primary.is_none() {
            self.primary = Some(Worker::load(
                intra_threads(),
                self.tables_slot(),
                Arc::clone(&self.det),
                self.enrich_slots(),
                self.enrich,
                self.no_ocr,
                self.skip_ocr,
                // The mode-shaped spelling (#254) and the flag are one engine
                // truth: whichever demands forcing wins, mirroring docling's
                // `force_full_page_ocr` → `mode=full_page` bridge.
                self.force_full_page_ocr || self.ocr_mode.forces_full_page(),
                self.no_text_panels,
                self.ocr_lang,
                self.ocr_engine,
                self.tesseract_lang.clone(),
                self.ocr_scale,
                self.textline_orientation,
                self.images,
            )?);
            if let Some(w) = self.primary.as_mut() {
                w.replace_broken_text_layer = self.replace_broken_text_layer;
                w.picture_ocr = self.picture_ocr;
                w.keep_table_regions = self.keep_table_regions;
            }
        }
        Ok(self.primary.as_mut().unwrap())
    }

    /// Convert a PDF (bytes) to a [`DoclingDocument`]. A document with fewer than
    /// `parallel_min` pages (or a pool size of 1) streams through the full-intra
    /// primary; a larger one renders on this thread (pdfium is not thread-safe) and
    /// fans the pages out across the worker pool, reassembled in page order so the
    /// output is byte-identical to the serial path.
    pub fn convert(
        &mut self,
        bytes: &[u8],
        password: Option<&str>,
        name: &str,
    ) -> Result<DoclingDocument, PdfError> {
        self.convert_outcome(bytes, password, name)
            .map(|c| c.document)
    }

    /// [`convert`](Self::convert) that also says how the conversion ended —
    /// whether the [`document_timeout`](Self::document_timeout) cut it short
    /// and how many pages made it (`Completion`).
    pub fn convert_outcome(
        &mut self,
        bytes: &[u8],
        password: Option<&str>,
        name: &str,
    ) -> Result<Converted, PdfError> {
        // What an earlier conversion that failed half-way (or a stream)
        // left on the shared TableFormer slot is not this document's.
        let _ = self.take_table_structure_error();
        let deadline = self.deadline();
        let pages = pdfium_backend::page_count(bytes, password)?;
        let range = self.resolve_range(pages)?;
        // Serial vs parallel is decided by the pages actually converted: a
        // 3-page window over a 500-page PDF should not pay the pool load.
        let selected = range.map_or(pages, |(a, b)| b - a + 1);
        let (document, done, timed_out) = if self.text_only_for(bytes, password)? {
            self.convert_text_only(bytes, password, name, range, selected, &deadline)?
        } else if self.target_workers >= 2 && selected >= self.parallel_min {
            self.convert_parallel(bytes, password, name, range, selected, &deadline)?
        } else {
            self.convert_serial(bytes, password, name, range, selected, &deadline)?
        };
        timing::report();
        // A cancelled walk stopped like a timed-out one; nobody waits for
        // its pages, so it fails instead of reporting a partial document.
        Self::check_cancelled(&deadline)?;
        let mut document = document;
        self.note_table_structure_error(&mut document);
        Ok(Converted {
            document,
            completion: self.completion(timed_out, done, selected),
        })
    }

    /// Whether this document converts from its text layer alone: always
    /// under [`no_ocr`](Self::no_ocr); under
    /// [`text_layer_auto`](Self::text_layer_auto), when the layer carries
    /// the text ([`text_layer_has_text`]). Decided before any worker — and
    /// so any model — is touched.
    fn text_only_for(&self, bytes: &[u8], password: Option<&str>) -> Result<bool, PdfError> {
        if self.no_ocr {
            return Ok(true);
        }
        if !self.text_layer_auto {
            return Ok(false);
        }
        let has_text = text_layer_has_text(bytes, password)?;
        docling_core::debug_log!(
            "text_layer_only=auto: {}",
            if has_text {
                "the text layer carries the document, converting it alone"
            } else {
                "no usable text layer, running the full pipeline"
            }
        );
        Ok(has_text)
    }

    /// The text layer alone, page by page — no worker, no model, no page
    /// bitmap: [`text_only_page`] on each extracted page, in order. The path
    /// of [`no_ocr`](Self::no_ocr) and of an [`auto`](Self::text_layer_auto)
    /// document with text; byte-identical to the serial walk, since the
    /// worker's `no_ocr` branch is the same function.
    fn convert_text_only(
        &mut self,
        bytes: &[u8],
        password: Option<&str>,
        name: &str,
        range: Option<(usize, usize)>,
        selected: usize,
        deadline: &Budget,
    ) -> Result<(DoclingDocument, usize, bool), PdfError> {
        let mut doc = DoclingDocument::new(name);
        let mut confs = std::collections::BTreeMap::new();
        let images = self.images;
        let progress = self.progress.clone();
        let mut done = 0usize;
        let timed_out = Self::render_ahead(
            bytes,
            password,
            false,
            pdfium_backend::BitmapRender::Eager,
            TextLayer::Read,
            range,
            deadline,
            self.text_options(),
            |n, page| {
                let (mut nodes, links, conf) = text_only_page(&page, images.scale);
                assemble::stamp_page_no(&mut nodes, n + 1);
                if let Some(img) = page_image_under(images, n, &page) {
                    doc.page_images.insert(n + 1, img);
                }
                doc.nodes_mut().extend(nodes);
                doc.links.extend(links);
                confs.insert(n + 1, conf);
                done += 1;
                if let Some(cb) = &progress {
                    cb(PageProgress {
                        page_no: n + 1,
                        pages_done: done,
                        pages_selected: selected,
                    });
                }
                Ok(())
            },
        )?;
        assemble::merge_continuations(doc.nodes_mut(), assemble::Continuations::Lines);
        self.apply_heading_hierarchy(doc.nodes_mut(), Some(bytes));
        self.apply_script_positions(doc.nodes_mut(), bytes);
        doc.confidence = Some(docling_core::ConfidenceReport::from_pages(confs));
        Ok((doc, done, timed_out))
    }

    /// Stream pages one at a time through the primary worker — render → process →
    /// drop — so the document holds ~one page bitmap (~5 MB) at a time.
    fn convert_serial(
        &mut self,
        bytes: &[u8],
        password: Option<&str>,
        name: &str,
        range: Option<(usize, usize)>,
        selected: usize,
        deadline: &Budget,
    ) -> Result<(DoclingDocument, usize, bool), PdfError> {
        let mut doc = DoclingDocument::new(name);
        let mut confs = std::collections::BTreeMap::new();
        let mut ocr_cells_by_page = std::collections::BTreeMap::new();
        let render_image = !self.no_ocr;
        let bitmap = self.bitmap_render();
        let layer = self.text_layer();
        let progress = self.progress.clone();
        let mut done = 0usize;
        let text = self.text_options();
        let worker = self.primary()?;
        let timed_out = Self::render_ahead(
            bytes,
            password,
            render_image,
            bitmap,
            layer.clone(),
            range,
            deadline,
            text,
            |n, mut page| {
                let (mut nodes, links, conf, page_image, ocr_cells) =
                    worker.process(n, &mut page)?;
                assemble::stamp_page_no(&mut nodes, n + 1);
                if let Some(img) = page_image {
                    doc.page_images.insert(n + 1, img);
                }
                doc.nodes_mut().extend(nodes);
                doc.links.extend(links);
                confs.insert(n + 1, conf);
                ocr_cells_by_page.insert(n + 1, ocr_cells);
                done += 1;
                if let Some(cb) = &progress {
                    cb(PageProgress {
                        page_no: n + 1,
                        pages_done: done,
                        pages_selected: selected,
                    });
                }
                Ok(())
            },
        )?;
        assemble::merge_continuations(doc.nodes_mut(), assemble::Continuations::AcrossPages);
        self.apply_heading_hierarchy(doc.nodes_mut(), Some(bytes));
        self.apply_script_positions(doc.nodes_mut(), bytes);
        doc.confidence = Some(confidence_report(confs, ocr_cells_by_page, &layer));
        Ok((doc, done, timed_out))
    }

    /// The serial path's schedule (#682): pages render on a scoped thread
    /// and queue through a [`RENDER_AHEAD`]-page channel while the primary
    /// worker processes the previous one on the calling thread, so a page's
    /// two rasters (about a third of a digital page's cost) hide behind
    /// layout and TableFormer instead of preceding them — the render-ahead
    /// the worker pool always had, for documents too small for the pool.
    /// One consumer, pages in order: the output is byte-identical to the
    /// sequential walk. `consume` runs on the calling thread (a streaming
    /// `emit` need not be `Send`). A spent budget (#497) ends the walk at
    /// the renderer and the consumer alike; a consumer error closes the
    /// channel, which stops the renderer, and is the one reported.
    #[allow(clippy::too_many_arguments)]
    fn render_ahead<F>(
        bytes: &[u8],
        password: Option<&str>,
        render_image: bool,
        bitmap: pdfium_backend::BitmapRender,
        layer: TextLayer,
        range: Option<(usize, usize)>,
        deadline: &Budget,
        text: pdfium_backend::TextOptions,
        mut consume: F,
    ) -> Result<bool, PdfError>
    where
        F: FnMut(usize, PdfPage) -> Result<(), PdfError>,
    {
        let (tx, rx) = sync_channel::<(usize, PdfPage)>(RENDER_AHEAD);
        std::thread::scope(|s| {
            let render = s.spawn(move || {
                pdfium_backend::walk_pages(
                    bytes,
                    password,
                    render_image,
                    layer,
                    range,
                    bitmap,
                    text,
                    |n, _total, page| {
                        if expired(deadline) {
                            return Err(timeout_sentinel());
                        }
                        tx.send((n, page))
                            .map_err(|_| PdfError::Pdfium("page channel closed".into()))
                    },
                )
            });
            let mut timed_out = false;
            let mut failed = None;
            for (n, page) in rx.iter() {
                if expired(deadline) {
                    timed_out = true;
                    break;
                }
                if let Err(e) = consume(n, page) {
                    failed = Some(e);
                    break;
                }
            }
            // Closing the channel ends a walk still rendering.
            drop(rx);
            let walk = render
                .join()
                .map_err(|_| PdfError::Pdfium("page render thread panicked".into()))?;
            if let Some(e) = failed {
                return Err(e);
            }
            match walk {
                Ok(()) => Ok(timed_out),
                Err(PdfError::Timeout(_)) => Ok(true),
                Err(_) if timed_out => Ok(true),
                Err(e) => Err(e),
            }
        })
    }

    /// Render pages serially on this thread (pdfium) and process them in parallel
    /// across the worker pool. A bounded channel applies backpressure so only a
    /// handful of page bitmaps are resident at once; results carry their page
    /// index and are reassembled in order, so the output is byte-identical to the
    /// serial path.
    fn convert_parallel(
        &mut self,
        bytes: &[u8],
        password: Option<&str>,
        name: &str,
        range: Option<(usize, usize)>,
        selected: usize,
        deadline: &Budget,
    ) -> Result<(DoclingDocument, usize, bool), PdfError> {
        let text = self.text_options();
        self.ensure_pool_for(selected)?;
        let progress = self.progress.clone();
        let pages_done = std::sync::atomic::AtomicUsize::new(0);
        let timed_out = std::sync::atomic::AtomicBool::new(false);
        let n_workers = self.pool.len();
        let render_image = !self.no_ocr;
        let bitmap = self.bitmap_render();
        let layer = self.text_layer();
        let layout_batch = pdf_layout_batch();
        // Bound sized so every worker can accumulate a full layout batch while
        // rendering stays ahead (and never below the pre-#73 render-ahead of
        // two pages per worker); still a hard cap on resident page bitmaps.
        let (work_tx, work_rx) = sync_channel::<(usize, PdfPage)>(n_workers * layout_batch.max(2));
        let work_rx: Arc<Mutex<Receiver<(usize, PdfPage)>>> = Arc::new(Mutex::new(work_rx));
        let results: Arc<Mutex<Vec<(usize, PageOut)>>> = Arc::new(Mutex::new(Vec::new()));
        let first_err: Arc<Mutex<Option<PdfError>>> = Arc::new(Mutex::new(None));

        // Move the pool into the scope so each worker gets an exclusive `&mut`.
        let mut workers = std::mem::take(&mut self.pool);
        std::thread::scope(|s| {
            for worker in workers.iter_mut() {
                let work_rx = Arc::clone(&work_rx);
                let results = Arc::clone(&results);
                let first_err = Arc::clone(&first_err);
                let progress = progress.clone();
                let pages_done = &pages_done;
                let timed_out = &timed_out;
                s.spawn(move || {
                    worker.run_pool(&work_rx, layout_batch, deadline, |idx, out| {
                        match out {
                            Ok(out) => {
                                results.lock().unwrap().push((idx, out));
                                let d = pages_done
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                    + 1;
                                if let Some(cb) = &progress {
                                    cb(PageProgress {
                                        page_no: idx + 1,
                                        pages_done: d,
                                        pages_selected: selected,
                                    });
                                }
                            }
                            // The budget ran out before this page's turn: the
                            // page is left out, the document is partial.
                            Err(PdfError::Timeout(_)) => {
                                timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            Err(e) => {
                                let mut slot = first_err.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(e);
                                }
                            }
                        }
                        true
                    });
                });
            }
            // Render on this thread and feed the workers; backpressure blocks here
            // when the channel is full. Dropping `work_tx` afterwards signals the
            // workers (recv → Err) to finish. A spent budget ends the walk before
            // the next page is rendered.
            let render = pdfium_backend::walk_pages(
                bytes,
                password,
                render_image,
                layer.clone(),
                range,
                bitmap,
                text,
                |i, _total, page| {
                    if expired(deadline) {
                        return Err(timeout_sentinel());
                    }
                    work_tx
                        .send((i, page))
                        .map_err(|_| PdfError::Pdfium("page-worker channel closed".into()))
                },
            );
            drop(work_tx);
            match render {
                Ok(()) => {}
                Err(PdfError::Timeout(_)) => {
                    timed_out.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Err(e) => {
                    let mut slot = first_err.lock().unwrap();
                    if slot.is_none() {
                        *slot = Some(e);
                    }
                }
            }
        });
        // Threads have joined; restore the pool for the next conversion.
        self.pool = workers;

        if let Some(e) = first_err.lock().unwrap().take() {
            return Err(e);
        }
        let mut results = Arc::try_unwrap(results)
            .unwrap_or_else(|arc| Mutex::new(arc.lock().unwrap().clone()))
            .into_inner()
            .unwrap();
        results.sort_by_key(|(idx, _)| *idx);
        let done = results.len();
        let mut doc = DoclingDocument::new(name);
        let mut confs = std::collections::BTreeMap::new();
        let mut ocr_cells_by_page = std::collections::BTreeMap::new();
        for (idx, (mut nodes, links, conf, page_image, ocr_cells)) in results {
            assemble::stamp_page_no(&mut nodes, idx + 1);
            if let Some(img) = page_image {
                doc.page_images.insert(idx + 1, img);
            }
            doc.nodes_mut().extend(nodes);
            doc.links.extend(links);
            confs.insert(idx + 1, conf);
            ocr_cells_by_page.insert(idx + 1, ocr_cells);
        }
        assemble::merge_continuations(doc.nodes_mut(), assemble::Continuations::AcrossPages);
        self.apply_heading_hierarchy(doc.nodes_mut(), Some(bytes));
        self.apply_script_positions(doc.nodes_mut(), bytes);
        doc.confidence = Some(confidence_report(confs, ocr_cells_by_page, &layer));
        let timed_out = timed_out.load(std::sync::atomic::Ordering::Relaxed);
        Ok((doc, done, timed_out))
    }

    /// Convert a PDF in **streaming** mode: `emit` is called with each finalized,
    /// in-document-order batch of nodes (and that span's recovered links) as pages
    /// complete, so a caller can serialize Markdown page by page instead of waiting
    /// for the whole document. The batches are exactly the buffered [`convert`]'s
    /// nodes, split at safe block boundaries by [`assemble::StreamAssembler`] — the
    /// parallel path reorders pages back into document order before emitting, so
    /// the output is identical regardless of worker scheduling.
    ///
    /// `emit` runs on the calling thread (never a worker), so it needn't be `Send`
    /// and its backpressure throttles the whole pipeline. Returning `Err` from
    /// `emit` aborts the conversion with that error.
    ///
    /// The batches are the writers' internal stream: what a caller wants is
    /// `DocumentConverter::convert_streaming`, which hands back Markdown.
    #[doc(hidden)]
    pub fn convert_streaming<F>(
        &mut self,
        bytes: &[u8],
        password: Option<&str>,
        name: &str,
        emit: F,
    ) -> Result<(), PdfError>
    where
        F: FnMut(Vec<Node>, Vec<(String, String)>) -> Result<(), PdfError>,
    {
        self.convert_streaming_outcome(bytes, password, name, emit)
            .map(|_| ())
    }

    /// [`convert_streaming`](Self::convert_streaming) that also says how the
    /// conversion ended ([`Completion`]): a spent
    /// [`document_timeout`](Self::document_timeout) stops the walk, the pages
    /// finished so far are emitted (the tail included) and the outcome is
    /// `TimedOut` — never an error.
    #[doc(hidden)]
    pub fn convert_streaming_outcome<F>(
        &mut self,
        bytes: &[u8],
        password: Option<&str>,
        name: &str,
        emit: F,
    ) -> Result<Completion, PdfError>
    where
        F: FnMut(Vec<Node>, Vec<(String, String)>) -> Result<(), PdfError>,
    {
        let _ = name; // page nodes carry no name; the caller owns the document name.
                      // A stream has no document to carry the TableFormer notice (#1431):
                      // the warning printed once is all it gets, and nothing is left for
                      // the next conversion to misreport.
        let _ = self.take_table_structure_error();
        let deadline = self.deadline();
        let pages = pdfium_backend::page_count(bytes, password)?;
        let range = self.resolve_range(pages)?;
        let selected = range.map_or(pages, |(a, b)| b - a + 1);
        let r = if self.text_only_for(bytes, password)? {
            self.convert_streaming_text_only(bytes, password, range, &deadline, selected, emit)
        } else if self.target_workers >= 2 && selected >= self.parallel_min {
            self.convert_streaming_parallel(bytes, password, range, &deadline, selected, emit)
        } else {
            self.convert_streaming_serial(bytes, password, range, &deadline, selected, emit)
        };
        timing::report();
        let (done, timed_out) = r?;
        Self::check_cancelled(&deadline)?;
        Ok(self.completion(timed_out, done, selected))
    }

    /// Streaming from the text layer alone ([`convert_text_only`](Self::convert_text_only)'s
    /// emitting twin): extract → [`text_only_page`] → emit, one page at a
    /// time, holding back only the tail that might still merge into the next
    /// page. No worker, no model, no bitmap.
    fn convert_streaming_text_only<F>(
        &mut self,
        bytes: &[u8],
        password: Option<&str>,
        range: Option<(usize, usize)>,
        deadline: &Budget,
        selected: usize,
        mut emit: F,
    ) -> Result<(usize, bool), PdfError>
    where
        F: FnMut(Vec<Node>, Vec<(String, String)>) -> Result<(), PdfError>,
    {
        let mut asm = assemble::StreamAssembler::new(assemble::Continuations::Lines);
        let images = self.images;
        let progress = self.progress.clone();
        let mut done = 0usize;
        let timed_out = Self::render_ahead(
            bytes,
            password,
            false,
            pdfium_backend::BitmapRender::Eager,
            TextLayer::Read,
            range,
            deadline,
            self.text_options(),
            |n, page| {
                let (nodes, links, _conf) = text_only_page(&page, images.scale);
                done += 1;
                if let Some(cb) = &progress {
                    cb(PageProgress {
                        page_no: n + 1,
                        pages_done: done,
                        pages_selected: selected,
                    });
                }
                emit(asm.push(nodes), links)
            },
        )?;
        emit(asm.finish(), Vec::new())?;
        Ok((done, timed_out))
    }

    /// Serial streaming: render → process → emit, one page at a time, holding back
    /// only the tail that might still merge into the next page.
    fn convert_streaming_serial<F>(
        &mut self,
        bytes: &[u8],
        password: Option<&str>,
        range: Option<(usize, usize)>,
        deadline: &Budget,
        selected: usize,
        mut emit: F,
    ) -> Result<(usize, bool), PdfError>
    where
        F: FnMut(Vec<Node>, Vec<(String, String)>) -> Result<(), PdfError>,
    {
        let mut asm = assemble::StreamAssembler::new(assemble::Continuations::AcrossPages);
        let render_image = !self.no_ocr;
        let bitmap = self.bitmap_render();
        let layer = self.text_layer();
        let progress = self.progress.clone();
        let text = self.text_options();
        let worker = self.primary()?;
        let mut done = 0usize;
        let timed_out = Self::render_ahead(
            bytes,
            password,
            render_image,
            bitmap,
            layer,
            range,
            deadline,
            text,
            |n, mut page| {
                // Confidence is dropped on the streaming path: the report is
                // only complete once every page has run, which defeats
                // page-by-page emission — buffered `convert` carries it.
                let (nodes, links, _conf, _page_image, _cells) = worker.process(n, &mut page)?;
                done += 1;
                if let Some(cb) = &progress {
                    cb(PageProgress {
                        page_no: n + 1,
                        pages_done: done,
                        pages_selected: selected,
                    });
                }
                emit(asm.push(nodes), links)
            },
        )?;
        emit(asm.finish(), Vec::new())?;
        Ok((done, timed_out))
    }

    /// Parallel streaming: pages render serially on a dedicated thread (pdfium is
    /// not thread-safe) and process across the worker pool; results carry their
    /// page index and are reordered on the calling thread into a
    /// [`assemble::StreamAssembler`], which emits each page in document order as
    /// soon as its predecessors have arrived. Bounded channels keep only a handful
    /// of pages resident and let `emit`'s backpressure reach the renderer.
    fn convert_streaming_parallel<F>(
        &mut self,
        bytes: &[u8],
        password: Option<&str>,
        range: Option<(usize, usize)>,
        deadline: &Budget,
        selected: usize,
        mut emit: F,
    ) -> Result<(usize, bool), PdfError>
    where
        F: FnMut(Vec<Node>, Vec<(String, String)>) -> Result<(), PdfError>,
    {
        let text = self.text_options();
        self.ensure_pool_for(selected)?;
        let n_workers = self.pool.len();
        let render_image = !self.no_ocr;
        let bitmap = self.bitmap_render();
        let layer = self.text_layer();
        let progress = self.progress.clone();
        let layout_batch = pdf_layout_batch();
        // Bound sized so every worker can accumulate a full layout batch while
        // rendering stays ahead (and never below the pre-#73 render-ahead of
        // two pages per worker); still a hard cap on resident page bitmaps.
        let (work_tx, work_rx) = sync_channel::<(usize, PdfPage)>(n_workers * layout_batch.max(2));
        let work_rx: Arc<Mutex<Receiver<(usize, PdfPage)>>> = Arc::new(Mutex::new(work_rx));
        // Workers and the renderer report here; the calling thread drains it in
        // page order. Bounded so workers block (bounding resident bitmaps) when the
        // consumer falls behind.
        let (res_tx, res_rx) = sync_channel::<Result<(usize, PageOut), PdfError>>(n_workers * 2);

        let mut workers = std::mem::take(&mut self.pool);
        let mut asm = assemble::StreamAssembler::new(assemble::Continuations::AcrossPages);
        let mut first_err: Option<PdfError> = None;
        let mut timed_out = false;
        let mut done = 0usize;

        std::thread::scope(|s| {
            // Workers: pull a batch of pages (whatever is already rendered, up
            // to the layout batch size), process it, report (index-tagged)
            // results.
            for worker in workers.iter_mut() {
                let work_rx = Arc::clone(&work_rx);
                let res_tx = res_tx.clone();
                s.spawn(move || {
                    worker.run_pool(&work_rx, layout_batch, deadline, |idx, out| {
                        // `false` once the consumer is gone.
                        res_tx.send(out.map(|o| (idx, o))).is_ok()
                    });
                });
            }
            // Renderer: feed pages to the pool on its own thread (pdfium stays on a
            // single thread); report a render error through the same channel. A
            // spent budget ends the walk before the next page is rendered.
            {
                let res_tx = res_tx.clone();
                s.spawn(move || {
                    let render = pdfium_backend::walk_pages(
                        bytes,
                        password,
                        render_image,
                        layer,
                        range,
                        bitmap,
                        text,
                        |i, _total, page| {
                            if expired(deadline) {
                                return Err(timeout_sentinel());
                            }
                            work_tx
                                .send((i, page))
                                .map_err(|_| PdfError::Pdfium("page-worker channel closed".into()))
                        },
                    );
                    drop(work_tx); // signal workers to finish
                    if let Err(e) = render {
                        let _ = res_tx.send(Err(e));
                    }
                });
            }
            // Drop our own sender so the channel closes once the threads finish.
            drop(res_tx);

            // Collector (this thread): reorder into document order and emit.
            // With a page window, indices start at the window's first page.
            // A timed-out page leaves a hole in the sequence: everything
            // before it emits in order, the pages after it stay buffered —
            // they are the pages the budget did not cover, and the document
            // ends at the cut like the buffered path's.
            let mut buffer: BTreeMap<usize, PageOut> = BTreeMap::new();
            let mut next = range.map_or(0, |(first, _)| first);
            for msg in res_rx.iter() {
                match msg {
                    Err(PdfError::Timeout(_)) => timed_out = true,
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                    Ok((idx, out)) => {
                        buffer.insert(idx, out);
                        if first_err.is_some() {
                            continue; // keep draining so the threads can exit
                        }
                        // A stream carries Markdown, not the page map: page
                        // images (#520) have nowhere to go and are dropped.
                        while let Some((nodes, links, _conf, _page_image, _cells)) =
                            buffer.remove(&next)
                        {
                            if let Err(e) = emit(asm.push(nodes), links) {
                                first_err = Some(e);
                                break;
                            }
                            next += 1;
                            done += 1;
                            // Reported in document order, as emitted: a page
                            // that finished early counts once it is emitted.
                            if let Some(cb) = &progress {
                                cb(PageProgress {
                                    page_no: next,
                                    pages_done: done,
                                    pages_selected: selected,
                                });
                            }
                        }
                    }
                }
            }
            // Pages that finished after a hole (a page the budget skipped
            // before them) cannot follow it in document order; count them
            // out of the document like the skipped one.
            if timed_out && !buffer.is_empty() {
                buffer.clear();
            }
        });
        // Threads have joined; restore the pool for the next conversion.
        self.pool = workers;

        if let Some(e) = first_err {
            return Err(e);
        }
        emit(asm.finish(), Vec::new())?;
        Ok((done, timed_out))
    }

    /// Lazily grow the pool to `target_workers`, loading the new workers
    /// concurrently (model load is mostly I/O + mmap, so N loads overlap to roughly
    /// one load's wall-time). Cached for reuse across documents.
    fn ensure_pool(&mut self) -> Result<(), PdfError> {
        self.ensure_pool_for(self.target_workers)
    }

    /// [`ensure_pool`](Self::ensure_pool) for a document of `pages` pages:
    /// no more workers than pages (#682 — a two-page document on a 16-core
    /// host loads two workers, not eight), never fewer than two, and never
    /// more than `target_workers`; a later, longer document grows the pool.
    fn ensure_pool_for(&mut self, pages: usize) -> Result<(), PdfError> {
        let want = pages.max(2).min(self.target_workers);
        let need = want.saturating_sub(self.pool.len());
        if need == 0 {
            return Ok(());
        }
        let intra = pdf_intra();
        let no_ocr = self.no_ocr;
        let skip_ocr = self.skip_ocr;
        let force = self.force_full_page_ocr || self.ocr_mode.forces_full_page();
        let ntp = self.no_text_panels;
        let ocr_lang = self.ocr_lang;
        let ocr_engine = self.ocr_engine;
        let tesseract_lang = self.tesseract_lang.clone();
        let ocr_scale = self.ocr_scale;
        let textline_orientation = self.textline_orientation;
        let images = self.images;
        let enrich = self.enrich;
        let tables = self.tables_slot();
        let det = Arc::clone(&self.det);
        let enrich_slots = self.enrich_slots();
        let loaded: Vec<Result<Worker, PdfError>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..need)
                .map(|_| {
                    let tables = tables.clone();
                    let det = Arc::clone(&det);
                    let enrich_slots = enrich_slots.clone();
                    let tesseract_lang = tesseract_lang.clone();
                    s.spawn(move || {
                        Worker::load(
                            intra,
                            tables,
                            det,
                            enrich_slots,
                            enrich,
                            no_ocr,
                            skip_ocr,
                            force,
                            ntp,
                            ocr_lang,
                            ocr_engine,
                            tesseract_lang,
                            ocr_scale,
                            textline_orientation,
                            images,
                        )
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for w in loaded {
            let mut w = w?;
            w.replace_broken_text_layer = self.replace_broken_text_layer;
            w.picture_ocr = self.picture_ocr;
            w.keep_table_regions = self.keep_table_regions;
            self.pool.push(w);
        }
        Ok(())
    }

    /// Convert a standalone image (PNG/JPEG/TIFF/WebP/…) as a single page —
    /// docling routes images through the same layout+OCR pipeline as a PDF page.
    pub fn convert_image(&mut self, bytes: &[u8], name: &str) -> Result<DoclingDocument, PdfError> {
        let image = decode_image_limited(bytes)?;
        let (w, h) = image.dimensions();
        // The image is its own page rendered at 1 px per "point" (scale 1.0); a
        // standalone image has no text layer, so OCR supplies the cells.
        let page = PdfPage {
            width: w as f32,
            height: h as f32,
            scale: 1.0,
            cells: Vec::new(),
            code_cells: Vec::new(),
            checkboxes: Vec::new(),
            bitmaps: Vec::new(),
            shapes: Default::default(),
            word_cells: Vec::new(),
            // A standalone image *is* its own scale-1.0 page image, so the
            // layout model sees it through the docling-exact PIL kernel.
            image_layout: Some(image.clone()),
            image,
            links: Vec::new(),
            rotation: 0,
            keep_typography: false,
            #[cfg(feature = "ml")]
            dropped_layer: None,
            #[cfg(feature = "render")]
            embedded_images: Vec::new(),
            pending_image: None,
        };
        let mut doc = self.process_pages(vec![page], name)?;
        // docling sizes the page from the file's resolution (#1093); the
        // models above ran on the file's own pixels, which only the page unit
        // changes, so the text and the reading order cannot move.
        let (dpi_x, dpi_y) = image_page_dpi(bytes, (w, h));
        if (dpi_x, dpi_y) != (72.0, 72.0) {
            doc.rescale_page_units((72.0 / dpi_x) as f32, (72.0 / dpi_y) as f32);
        }
        Ok(doc)
    }

    /// Run layout (+ OCR for cell-less pages) and assemble each already-rendered
    /// page (image / METS inputs, which are small and already materialised).
    /// Public so [`mets::convert_mets_gbs_with_pipeline`] can drive a
    /// caller-configured pipeline (#244).
    pub fn process_pages(
        &mut self,
        pages: Vec<PdfPage>,
        name: &str,
    ) -> Result<DoclingDocument, PdfError> {
        let numbered = pages
            .into_iter()
            .enumerate()
            .map(|(n, p)| (n + 1, p))
            .collect();
        self.process_numbered_pages(numbered, name)
    }

    /// [`Pipeline::process_pages`] with each page's 1-based number given —
    /// a METS archive that left a page out keeps the numbers of the pages
    /// after it (#1147).
    pub fn process_numbered_pages(
        &mut self,
        mut pages: Vec<(usize, PdfPage)>,
        name: &str,
    ) -> Result<DoclingDocument, PdfError> {
        let _ = self.take_table_structure_error(); // see `convert_outcome`
        let mut doc = DoclingDocument::new(name);
        let mut confs = std::collections::BTreeMap::new();
        let mut ocr_cells_by_page = std::collections::BTreeMap::new();
        let progress = self.progress.clone();
        let total = pages.len();
        let worker = self.primary()?;
        for (done, (page_no, page)) in pages.iter_mut().enumerate() {
            let page_no = *page_no;
            let (mut nodes, links, conf, page_image, ocr_cells) =
                worker.process(page_no - 1, page)?;
            assemble::stamp_page_no(&mut nodes, page_no);
            if let Some(img) = page_image {
                doc.page_images.insert(page_no, img);
            }
            doc.nodes_mut().extend(nodes);
            doc.links.extend(links);
            confs.insert(page_no, conf);
            ocr_cells_by_page.insert(page_no, ocr_cells);
            if let Some(cb) = &progress {
                cb(PageProgress {
                    page_no,
                    pages_done: done + 1,
                    pages_selected: total,
                });
            }
        }
        assemble::merge_continuations(doc.nodes_mut(), assemble::Continuations::AcrossPages);
        // No PDF behind these pages (images, METS): the heading-hierarchy
        // stage degrades to the numbering signal — exactly docling without
        // an outline or parsed pages.
        self.apply_heading_hierarchy(doc.nodes_mut(), None);
        doc.confidence = Some(confidence_report(
            confs,
            ocr_cells_by_page,
            &TextLayer::Read,
        ));
        self.note_table_structure_error(&mut doc);
        Ok(doc)
    }
}

/// Number of pages in a PDF, without converting anything — what the CLI batch
/// mode prints in its per-document start line.
#[cfg(feature = "ml")]
pub fn page_count(bytes: &[u8], password: Option<&str>) -> Result<usize, PdfError> {
    pdfium_backend::page_count(bytes, password)
}

#[cfg(feature = "ml")]
/// Convenience one-shot conversion (loads the pipeline per call). Errors are
/// detailed and surfaced (never silently skipped).
pub fn convert(
    bytes: &[u8],
    password: Option<&str>,
    name: &str,
) -> Result<DoclingDocument, PdfError> {
    convert_with_options(
        bytes,
        password,
        name,
        false,
        false,
        false,
        false,
        EnrichmentOptions::default(),
        None,
        None,
    )
}

#[cfg(feature = "ml")]
/// Like [`convert`], but optionally skips loading/running TableFormer (see
/// [`Pipeline::no_table_former`]) and/or layout+OCR+TableFormer entirely (see
/// [`Pipeline::no_ocr`]), and/or enables the enrichment passes (see
/// [`Pipeline::enrichments`]).
// One positional per pipeline switch mirrors the Pipeline builder; growing
// past clippy's arity cap is the price of keeping this one-shot signature
// stable-ish instead of churning callers into an options struct mid-series.
#[allow(clippy::too_many_arguments)]
pub fn convert_with_options(
    bytes: &[u8],
    password: Option<&str>,
    name: &str,
    no_table_former: bool,
    no_ocr: bool,
    force_full_page_ocr: bool,
    no_text_panels: bool,
    enrich: EnrichmentOptions,
    pages: Option<(usize, usize)>,
    ocr_lang: Option<OcrLang>,
) -> Result<DoclingDocument, PdfError> {
    Pipeline::new()?
        .no_table_former(no_table_former)
        .no_ocr(no_ocr)
        .force_full_page_ocr(force_full_page_ocr)
        .no_text_panels(no_text_panels)
        .enrichments(enrich)
        .pages(pages)
        .ocr_lang(ocr_lang)
        .convert(bytes, password, name)
}

#[cfg(feature = "ml")]
/// Convenience one-shot image conversion (loads the pipeline per call).
pub fn convert_image(bytes: &[u8], name: &str) -> Result<DoclingDocument, PdfError> {
    convert_image_with_options(
        bytes,
        name,
        false,
        false,
        false,
        EnrichmentOptions::default(),
        None,
    )
}

#[cfg(feature = "ml")]
/// Like [`convert_image`], but optionally skips loading/running TableFormer (see
/// [`Pipeline::no_table_former`]) and/or layout+OCR+TableFormer entirely (see
/// [`Pipeline::no_ocr`]), and/or enables the enrichment passes.
pub fn convert_image_with_options(
    bytes: &[u8],
    name: &str,
    no_table_former: bool,
    no_ocr: bool,
    no_text_panels: bool,
    enrich: EnrichmentOptions,
    ocr_lang: Option<OcrLang>,
) -> Result<DoclingDocument, PdfError> {
    Pipeline::new()?
        .no_table_former(no_table_former)
        .no_ocr(no_ocr)
        .no_text_panels(no_text_panels)
        .enrichments(enrich)
        .ocr_lang(ocr_lang)
        .convert_image(bytes, name)
}

#[cfg(feature = "ml")]
/// Convert pre-segmented pages (image + already-known text cells, e.g. METS/hOCR
/// scans) through the shared layout + assembly pipeline.
pub fn convert_pages(pages: Vec<PdfPage>, name: &str) -> Result<DoclingDocument, PdfError> {
    convert_pages_with_options(
        pages,
        name,
        false,
        false,
        false,
        EnrichmentOptions::default(),
    )
}

#[cfg(feature = "ml")]
/// Like [`convert_pages`], but optionally skips loading/running TableFormer (see
/// [`Pipeline::no_table_former`]) and/or layout+OCR+TableFormer entirely (see
/// [`Pipeline::no_ocr`]), and/or enables the enrichment passes.
pub fn convert_pages_with_options(
    pages: Vec<PdfPage>,
    name: &str,
    no_table_former: bool,
    no_ocr: bool,
    no_text_panels: bool,
    enrich: EnrichmentOptions,
) -> Result<DoclingDocument, PdfError> {
    Pipeline::new()?
        .no_table_former(no_table_former)
        .no_text_panels(no_text_panels)
        .no_ocr(no_ocr)
        .enrichments(enrich)
        .process_pages(pages, name)
}

#[cfg(feature = "ml")]
#[cfg(all(test, feature = "ml"))]
mod image_limit_tests {
    use super::decode_image_with_max_side;

    /// A small valid PNG encoded via the `image` crate (robust vs. a hand-rolled
    /// byte literal).
    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        use std::io::Cursor;
        let img = image::RgbImage::new(w, h);
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn normal_image_decodes_under_the_cap() {
        let img = decode_image_with_max_side(&png_bytes(8, 8), 30_000).expect("8x8 decodes");
        assert_eq!(img.dimensions(), (8, 8));
    }

    /// docling#4247 (2.128): the EXIF orientation is applied when a frame is
    /// loaded — a 4×2 JPEG tagged "rotate 90° CW" (orientation 6) decodes as
    /// 2×4, with the pixels turned.
    #[test]
    fn exif_orientation_is_applied() {
        use std::io::Cursor;
        let mut img = image::RgbImage::new(4, 2);
        img.put_pixel(0, 0, image::Rgb([255, 0, 0]));
        let mut jpeg = Vec::new();
        img.write_to(&mut Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();
        // Splice an APP1 Exif segment (little-endian TIFF, one IFD entry:
        // Orientation = 6) right after the SOI marker.
        let mut tiff = b"II*\0".to_vec();
        tiff.extend(8u32.to_le_bytes());
        tiff.extend(1u16.to_le_bytes());
        tiff.extend(0x0112u16.to_le_bytes());
        tiff.extend(3u16.to_le_bytes());
        tiff.extend(1u32.to_le_bytes());
        tiff.extend(6u16.to_le_bytes());
        tiff.extend([0, 0]);
        tiff.extend(0u32.to_le_bytes());
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend(tiff);
        let mut out = jpeg[..2].to_vec();
        out.extend([0xff, 0xe1]);
        out.extend((app1.len() as u16 + 2).to_be_bytes());
        out.extend(app1);
        out.extend(&jpeg[2..]);
        let plain = decode_image_with_max_side(&jpeg, 30_000).unwrap();
        assert_eq!(plain.dimensions(), (4, 2));
        let turned = decode_image_with_max_side(&out, 30_000).unwrap();
        assert_eq!(turned.dimensions(), (2, 4), "quarter turn swaps the sides");
        // Rotating 90° CW moves the top-left pixel to the top-right corner.
        assert!(turned.get_pixel(1, 0).0[0] > 128);
        assert!(turned.get_pixel(0, 0).0[0] <= 128);
    }

    #[test]
    fn dimensions_over_the_cap_are_rejected_not_aborted() {
        // A per-side cap below the image's declared size must yield a
        // recoverable Err, never an allocation-abort — the mechanism that stops
        // a crafted image declaring 60000×60000 from OOM-killing the process.
        let r = decode_image_with_max_side(&png_bytes(8, 8), 4);
        assert!(
            r.is_err(),
            "decode must fail under the pixel cap, not abort"
        );
    }

    /// A tiny valid GIF declaring dimensions within the 30000-px per-side cap
    /// whose decoded RGBA8 buffer exceeds the 256 MiB `max_alloc` budget must
    /// be rejected before `DynamicImage::from_decoder` allocates the buffer.
    /// `ImageReader::into_decoder` skips `ImageReader::decode`'s
    /// `limits.reserve(decoder.total_bytes())` check, so without the explicit
    /// guard a 41-byte GIF triggers a >300 MiB (up to 3.6 GiB) allocation.
    #[test]
    fn gif_over_alloc_cap_is_rejected_before_decoding() {
        let mut gif = b"GIF89a".to_vec();
        // 9000 × 9000 RGBA8 = 324,000,000 bytes (~309 MiB > 256 MiB cap),
        // while both sides are well under the 30,000-px per-side cap.
        gif.extend(9_000u16.to_le_bytes());
        gif.extend(9_000u16.to_le_bytes());
        // Packed byte: GCT flag = 1, color resolution = 5, 4-entry GCT (12 B).
        gif.extend([0xc1, 0x00, 0x00]);
        gif.extend([0u8; 12]);
        // Valid 1×1 image descriptor + LZW data + trailer so header parsing
        // succeeds (an unpatched build actually allocates 309 MiB and decodes).
        gif.extend([0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0]);
        gif.extend([0x02, 0x02, 0x4c, 0x01, 0x00, 0x3b]);
        let err = decode_image_with_max_side(&gif, 30_000)
            .expect_err("309 MiB GIF must fail the 256 MiB alloc cap");
        let msg = err.to_string();
        assert!(
            msg.contains("Memory limit exceeded"),
            "expected memory limit rejection before GIF decoding, got: {msg}"
        );
    }
}

#[cfg(all(test, feature = "ml"))]
mod image_page_dpi_tests {
    use super::{decode_image_with_max_side, image_page_dpi};
    use image::codecs::jpeg::{JpegEncoder, PixelDensity, PixelDensityUnit};

    /// A 4 × 2 JPEG whose JFIF records `density`, tagged with EXIF
    /// `orientation` when given.
    fn jpeg(density: PixelDensity, orientation: Option<u16>) -> Vec<u8> {
        let img = image::RgbImage::new(4, 2);
        let mut out = Vec::new();
        let mut enc = JpegEncoder::new(&mut out);
        enc.set_pixel_density(density);
        enc.encode_image(&img).unwrap();
        let Some(o) = orientation else {
            return out;
        };
        // An APP1 Exif segment (little-endian TIFF, one IFD entry:
        // Orientation) right after SOI; the JFIF density stays authoritative.
        let mut app1 = b"Exif\0\0II*\0".to_vec();
        app1.extend(8u32.to_le_bytes());
        app1.extend(1u16.to_le_bytes());
        app1.extend(0x0112u16.to_le_bytes());
        app1.extend(3u16.to_le_bytes());
        app1.extend(1u32.to_le_bytes());
        app1.extend(o.to_le_bytes());
        app1.extend([0, 0, 0, 0, 0, 0]);
        let mut spliced = out[..2].to_vec();
        spliced.extend([0xff, 0xe1]);
        spliced.extend((app1.len() as u16 + 2).to_be_bytes());
        spliced.extend(app1);
        spliced.extend(&out[2..]);
        spliced
    }

    fn dpi_of(bytes: &[u8]) -> (f64, f64) {
        let decoded = decode_image_with_max_side(bytes, 30_000).unwrap();
        image_page_dpi(bytes, decoded.dimensions())
    }

    /// docling's `_get_frame_dpi`: each axis's resolution as Pillow reads it;
    /// none, `(1, 1)` and `(0, 0)` read as 72.
    #[test]
    fn the_page_takes_the_files_resolution() {
        let anisotropic = PixelDensity {
            density: (300, 150),
            unit: PixelDensityUnit::Inches,
        };
        assert_eq!(dpi_of(&jpeg(anisotropic, None)), (300.0, 150.0));
        assert_eq!(dpi_of(&jpeg(PixelDensity::default(), None)), (72.0, 72.0));
        assert_eq!(dpi_of(&jpeg(PixelDensity::dpi(1), None)), (72.0, 72.0));
        assert_eq!(dpi_of(&jpeg(PixelDensity::dpi(0), None)), (72.0, 72.0));
    }

    /// docling's `_oriented_frame`: a quarter-turn EXIF orientation swaps the
    /// frame's sides, and the resolution's axes with them; a half turn does
    /// not.
    #[test]
    fn a_quarter_turn_swaps_the_axes() {
        let anisotropic = PixelDensity {
            density: (300, 150),
            unit: PixelDensityUnit::Inches,
        };
        assert_eq!(dpi_of(&jpeg(anisotropic, Some(6))), (150.0, 300.0));
        assert_eq!(dpi_of(&jpeg(anisotropic, Some(3))), (300.0, 150.0));
    }
}

#[cfg(all(test, feature = "ml"))]
mod ocr_scale_tests {
    use super::*;

    /// #570: an explicit scale wins everywhere; a rendered page keeps its
    /// render; a scale-1.0 image page reads at docling's 3 px/pt, shrunk to
    /// RapidOCR's 2000 px longer side (a FUNSD scan at 2.0, a 3000 px photo
    /// downsampled to 0.67), and an image that lands at 1.0 is not resampled.
    #[test]
    fn image_inputs_follow_rapidocrs_resolution() {
        assert_eq!(page_ocr_scale(Some(1.5), 754.0, 1000.0, 1.0), Some(1.5));
        assert_eq!(page_ocr_scale(None, 612.0, 792.0, 2.0), None);
        assert_eq!(page_ocr_scale(None, 754.0, 1000.0, 1.0), Some(2.0));
        assert_eq!(page_ocr_scale(None, 400.0, 600.0, 1.0), Some(3.0));
        let s = page_ocr_scale(None, 3000.0, 2000.0, 1.0).unwrap();
        assert!((s - 2.0 / 3.0).abs() < 1e-6, "{s}");
        assert_eq!(page_ocr_scale(None, 2000.0, 1500.0, 1.0), None);
    }
}

#[cfg(test)]
mod median_tests {
    #[test]
    fn median_of_empty_is_zero_not_a_panic() {
        // A crafted table can leave a row/column with zero matched cells; the
        // even-count branch would index values[0 - 1] and panic (→ remote crash
        // via docling-serve) without the empty guard.
        assert_eq!(super::tf_match::median_for_test(&mut []), 0.0);
        assert_eq!(super::tf_match::median_for_test(&mut [4.0, 2.0]), 3.0);
        assert_eq!(super::tf_match::median_for_test(&mut [5.0, 1.0, 3.0]), 3.0);
    }
}

#[cfg(test)]
mod unreadable_tests {
    /// The text-layer path (the wasm build's only one) tells a file nothing
    /// can open apart from a PDF that merely has no text layer: garbage is
    /// an error about the file, a real PDF converts.
    #[test]
    fn text_layer_path_reports_an_unreadable_file() {
        for bytes in [b"garbage".as_slice(), b"", b"%PDF-1.7\n%%EOF\n"] {
            let err = super::convert_text_layer(bytes, "x.pdf").unwrap_err();
            assert!(err.to_string().contains("not a readable PDF"), "{err}");
        }
        let real = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/data/pdf/sources/multi_page.pdf"),
        )
        .unwrap();
        assert!(!super::convert_text_layer(&real, "multi_page.pdf")
            .unwrap()
            .nodes()
            .is_empty());
    }

    /// #1443: a cross-reference-stream PDF (no `trailer`) followed by more
    /// than 512 bytes of padding is still the same PDF, so it converts to
    /// the same document as the unpadded file.
    #[test]
    fn text_layer_path_reads_a_cross_reference_stream_file_with_padding_after_eof() {
        let real = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/data/pdf/sources/normal_4pages.pdf"),
        )
        .unwrap();
        let expected = super::convert_text_layer(&real, "normal_4pages.pdf")
            .unwrap()
            .export_to_markdown();
        assert!(!expected.is_empty());
        for pad in [b"\0".as_slice(), b" ".as_slice()] {
            let mut padded = real.clone();
            padded.extend(pad.repeat(5000));
            let got = super::convert_text_layer(&padded, "normal_4pages.pdf")
                .unwrap_or_else(|err| panic!("padded with {pad:?}: {err}"))
                .export_to_markdown();
            assert_eq!(got, expected);
        }
    }
}

#[cfg(test)]
mod send_check {
    /// The Node bindings (`docling-node`) run a shared [`super::Pipeline`] on
    /// libuv worker threads (`Arc<Mutex<Pipeline>>`), which is only sound while
    /// `Pipeline: Send` holds — this fails to compile if a non-`Send` field
    /// (e.g. an `Rc` or a raw pdfium handle) ever lands in the pipeline.
    fn assert_send<T: Send>() {}

    #[test]
    fn pipeline_is_send() {
        assert_send::<super::Pipeline>();
    }
}

#[cfg(all(test, feature = "ml"))]
mod ocr_input_tests {
    /// #254: without an `ocr_scale` (or with one equal to the render scale)
    /// the OCR reads the page render untouched and the cache stays cold; a
    /// different scale builds one resampled view, reuses it across calls, and
    /// reports the requested px/pt so cell geometry divides back to points.
    #[test]
    fn ocr_input_resamples_only_on_a_real_scale_change() {
        let img = image::RgbImage::new(200, 100);
        let mut cache = None;
        let (v, s) = super::ocr_input(&mut cache, &img, 2.0, None);
        assert!(std::ptr::eq(v, &img) && s == 2.0 && cache.is_none());
        let (v, s) = super::ocr_input(&mut cache, &img, 2.0, Some(2.0));
        assert!(std::ptr::eq(v, &img) && s == 2.0 && cache.is_none());

        let (v, s) = super::ocr_input(&mut cache, &img, 2.0, Some(3.0));
        assert_eq!((v.width(), v.height(), s), (300, 150, 3.0));
        let first = cache.as_ref().map(|c| c as *const image::RgbImage);
        let (v, _) = super::ocr_input(&mut cache, &img, 2.0, Some(3.0));
        assert_eq!(
            Some(v as *const image::RgbImage),
            first,
            "cached, not rebuilt"
        );

        let mut down = None;
        let (v, s) = super::ocr_input(&mut down, &img, 2.0, Some(1.0));
        assert_eq!((v.width(), v.height(), s), (100, 50, 1.0));
    }
}

#[cfg(all(test, feature = "ml"))]
mod text_layer_auto_tests {
    use std::path::Path;

    fn fixture(rel: &str) -> Vec<u8> {
        std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(rel),
        )
        .unwrap()
    }

    /// The verdict behind `text_layer_only=auto`: a digital PDF's layer
    /// carries it, a scan's does not, and garbage is the file's error.
    #[test]
    fn text_layer_verdict_tells_digital_from_scanned() {
        let digital = fixture("tests/data/pdf/sources/multi_page.pdf");
        assert!(super::text_layer_has_text(&digital, None).unwrap());
        let scanned = fixture("tests/data/scanned/sources/ocr_test_raster.pdf");
        assert!(!super::text_layer_has_text(&scanned, None).unwrap());
        let err = super::text_layer_has_text(b"garbage", None).unwrap_err();
        assert!(err.to_string().contains("not a readable PDF"), "{err}");
    }

    /// On a digital PDF `auto` is the `no_ocr` path byte for byte — the
    /// buffered and the streaming conversion alike — and touches no model:
    /// the pipeline below has none to load (`Pipeline::new` loads lazily),
    /// so a conversion that reached a worker would fail.
    #[test]
    fn auto_on_a_digital_pdf_is_the_text_layer_path() {
        let bytes = fixture("tests/data/pdf/sources/multi_page.pdf");
        let mut only = super::Pipeline::new().unwrap().no_ocr(true);
        let mut auto = super::Pipeline::new().unwrap().text_layer_auto(true);
        let a = only.convert(&bytes, None, "multi_page.pdf").unwrap();
        let b = auto.convert(&bytes, None, "multi_page.pdf").unwrap();
        assert!(!a.nodes().is_empty());
        assert_eq!(a.export_to_markdown(), b.export_to_markdown());
        assert_eq!(a.confidence, b.confidence);
        let streamed = |p: &mut super::Pipeline| {
            let mut nodes = Vec::new();
            p.convert_streaming(&bytes, None, "multi_page.pdf", |page, _| {
                nodes.extend(page);
                Ok(())
            })
            .unwrap();
            nodes
        };
        assert_eq!(streamed(&mut only), streamed(&mut auto));
    }
}

#[cfg(all(test, feature = "ml"))]
mod bitmap_region_tests {
    use super::{bitmap_regions, layout::Region, TextCell};

    fn region(label: &'static str, l: f32, t: f32, r: f32, b: f32) -> Region {
        Region {
            label,
            score: 1.0,
            l,
            t,
            r,
            b,
        }
    }

    fn cell(text: &str, l: f32, t: f32, r: f32, b: f32) -> TextCell {
        TextCell {
            text: text.into(),
            l,
            t,
            r,
            b,
        }
    }

    const PAGE: [f32; 4] = [0.0, 0.0, 612.0, 792.0];

    /// #999: a scanned table with one typed-in value is OCR'd; a text-less
    /// region is left to `text_less_regions`; a page without a bitmap, or a
    /// region the scan barely touches, is not.
    #[test]
    fn a_scan_under_a_thin_layer_is_read() {
        let table = region("table", 100.0, 300.0, 500.0, 500.0);
        let blank = region("text", 100.0, 100.0, 500.0, 120.0);
        let cells = [cell("420", 226.0, 444.0, 251.0, 458.0)];
        let got = bitmap_regions(&[table.clone(), blank], &cells, &[PAGE]);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].label, got[0].t), ("table", 300.0));
        assert!(bitmap_regions(std::slice::from_ref(&table), &cells, &[]).is_empty());
        // A logo over a corner of the region: not half of it.
        let logo = [450.0, 290.0, 520.0, 340.0];
        assert!(bitmap_regions(&[table], &cells, &[logo]).is_empty());
    }

    /// A searchable scan — an invisible layer over the page image — keeps
    /// its text layer: a one-line region is a thin band any text explains,
    /// a paragraph is covered well past a tenth of its area.
    #[test]
    fn a_searchable_scan_keeps_its_text_layer() {
        let line = region("text", 72.0, 100.0, 540.0, 114.0);
        let para = region("text", 72.0, 200.0, 540.0, 260.0);
        let cells: Vec<TextCell> = std::iter::once(cell("Heading", 72.0, 100.0, 300.0, 114.0))
            .chain((0..4).map(|i| {
                let t = 200.0 + 15.0 * i as f32;
                cell("body text", 72.0, t, 540.0, t + 12.0)
            }))
            .collect();
        assert!(bitmap_regions(&[line, para], &cells, &[PAGE]).is_empty());
    }
}

/// The worker decides tables-off from an empty TableFormer slot. A missing
/// model is a present slot whose load came back empty, and that path keeps
/// the table region for the geometric grid.
#[cfg(all(test, feature = "ml"))]
mod tables_off_gate {
    use std::sync::{Arc, Mutex};

    use super::{
        assemble, layout::Region, pdfium_backend::PdfPage, pdfium_backend::TextCell, DetSlot,
        EnrichmentOptions, ImageOutput, OcrSlot, TfSlot, Worker,
    };

    fn worker(tables: Option<super::SharedTables>) -> Worker {
        Worker {
            layout: None,
            ocr: OcrSlot::Unloaded,
            ocr_status: None,
            det: Arc::new(Mutex::new(DetSlot::Missing)),
            pending_det: Default::default(),
            intra: 1,
            tables,
            classifier: None,
            code_formula: None,
            enrich: EnrichmentOptions::default(),
            no_ocr: false,
            force_full_page_ocr: false,
            replace_broken_text_layer: false,
            picture_ocr: false,
            keep_table_regions: false,
            no_text_panels: true,
            // No recognizer in the test. The scanned-page test covers the
            // cells `ocr_table_words` would have appended before the release.
            skip_ocr: true,
            ocr_lang: Default::default(),
            ocr_engine: Default::default(),
            tesseract_lang: None,
            ocr_scale: None,
            textline_orientation: false,
            images: ImageOutput::default(),
        }
    }

    /// #1210: a failed OCR load is reported for every request, and only for
    /// a request — a page that may need OCR but has nothing to read does not
    /// count, nor touch the slot.
    #[test]
    fn a_missing_ocr_model_is_recorded_per_request() {
        let mut w = worker(None);
        w.skip_ocr = false;
        w.ocr = OcrSlot::Missing("no model".into());
        assert!(w.ocr_model_if(false).unwrap().is_none());
        assert_eq!(w.ocr_status, None, "nothing asked for OCR");
        assert!(w.ocr_model().unwrap().is_none(), "degrades, not fails");
        let unavailable = docling_core::OcrStatus::Unavailable {
            reason: "no model".into(),
        };
        assert_eq!(w.ocr_status, Some(unavailable.clone()));
        // The pipeline folds its workers' state and clears it.
        let Ok(mut p) = super::Pipeline::new() else {
            return;
        };
        p.primary = Some(w);
        assert_eq!(p.take_ocr_status(), Some(unavailable));
        assert_eq!(p.take_ocr_status(), None, "taken");
        // `skip_ocr` never asks.
        let mut skipped = worker(None);
        skipped.ocr = OcrSlot::Missing("no model".into());
        assert!(skipped.ocr_model().unwrap().is_none());
        assert_eq!(skipped.ocr_status, None);
    }

    /// #1410: a page whose text layer was dropped for OCR needs the
    /// recognizer, also when an earlier page already did without it; any
    /// other page still degrades.
    #[test]
    fn a_selected_page_fails_without_an_ocr_model() {
        let mut w = worker(None);
        w.skip_ocr = false;
        w.ocr = OcrSlot::Missing("no model".into());
        let mut page = PdfPage::from_cells(600.0, 800.0, 1.0, Vec::new());
        assert!(w.require_ocr_if_forced(&page).is_ok());
        page.dropped_layer = Some(super::pdfium_backend::DroppedLayer { parse_score: None });
        match w.require_ocr_if_forced(&page) {
            Err(super::PdfError::Ocr(reason)) => assert_eq!(reason, "no model"),
            other => panic!("{other:?}"),
        }
    }

    /// #1410: which of the OCR switches decides about the text layers, and
    /// that a warm pipeline forgets the previous document's selection.
    #[test]
    fn page_selection_yields_to_the_document_wide_switches() {
        use super::pdfium_backend::TextLayer;
        let mut p = super::Pipeline::new()
            .unwrap()
            .ocr_mode(Some(super::OcrMode::Default))
            .force_ocr_pages(vec![(2, 2), (5, 7)]);
        let layer = p.text_layer();
        let dropped: Vec<usize> = (1..=9).filter(|n| layer.drops(*n)).collect();
        assert_eq!(dropped, [2, 5, 6, 7]);
        p.set_force_full_page_ocr(true);
        assert_eq!(p.text_layer(), TextLayer::Skip);
        p.set_force_full_page_ocr(false);
        p = p.skip_ocr(true);
        assert_eq!(p.text_layer(), TextLayer::Read, "nothing would read them");
        p = p.skip_ocr(false);
        assert_eq!(p.text_layer(), layer);
        p.set_force_ocr_pages(Vec::new());
        assert_eq!(p.text_layer(), TextLayer::Read);
    }

    fn axle_page() -> (PdfPage, Vec<Region>) {
        let cells = vec![TextCell {
            text: "Axle:".into(),
            l: 40.0,
            t: 100.0,
            r: 90.0,
            b: 112.0,
        }];
        let regions = vec![Region {
            label: "table",
            score: 0.9,
            l: 30.0,
            t: 90.0,
            r: 220.0,
            b: 180.0,
        }];
        (PdfPage::from_cells(600.0, 800.0, 1.0, cells), regions)
    }

    #[test]
    fn tables_off_drops_the_table_region() {
        let (mut page, regions) = axle_page();
        let prepared = worker(None).prepare_page(0, &mut page, regions).unwrap();
        assert!(prepared
            .regions
            .iter()
            .all(|r| !assemble::is_table_like(r.label)));
        assert!(prepared.regions.iter().any(|r| r.label == "text"));
    }

    /// #1371: `keep_table_regions` keeps the region beside the released
    /// words, which stay a text region of their own.
    #[test]
    fn tables_off_keeps_the_region_on_request() {
        let (mut page, regions) = axle_page();
        let mut w = worker(None);
        w.keep_table_regions = true;
        let prepared = w.prepare_page(0, &mut page, regions).unwrap();
        let labels: Vec<&str> = prepared.regions.iter().map(|r| r.label).collect();
        assert_eq!(labels, ["text"], "the words stay text, as without it");
        assert_eq!(prepared.kept_tables.len(), 1);
        assert_eq!(prepared.kept_tables[0].label, "table");
        // Off, nothing is kept.
        let (mut page, regions) = axle_page();
        let prepared = worker(None).prepare_page(0, &mut page, regions).unwrap();
        assert!(prepared.kept_tables.is_empty());
    }

    /// #1431: a table region that meets a TableFormer which failed to load
    /// marks the slot; the pipeline hands the reason out once and records
    /// it on the document as a notice. A missing model marks nothing.
    #[test]
    fn a_failed_tableformer_is_reported_on_the_document() {
        let (page, regions) = axle_page();
        let failed = TfSlot::Failed {
            reason: "tableformer load encoder.onnx: truncated".into(),
            unserved: false,
        };
        let tables = Arc::new(Mutex::new(failed));
        let rows = Worker::predict_tables(&mut tables.lock().unwrap(), &page, &regions);
        assert!(rows.iter().all(Option::is_none), "the geometric fallback");
        assert!(matches!(
            &*tables.lock().unwrap(),
            TfSlot::Failed { unserved: true, .. }
        ));
        let mut p = super::Pipeline::new().unwrap();
        p.tables = tables;
        let mut doc = docling_core::DoclingDocument::new("t");
        p.note_table_structure_error(&mut doc);
        assert_eq!(doc.notices.len(), 1);
        assert_eq!(
            doc.notices[0].kind,
            docling_core::NoticeKind::ModelUnavailable {
                stage: "table_structure"
            }
        );
        assert!(doc.notices[0].message.contains("truncated"));
        assert_eq!(p.take_table_structure_error(), None, "taken once");
        // Not installed: the supported geometric configuration, no notice.
        let missing = Arc::new(Mutex::new(TfSlot::Missing));
        Worker::predict_tables(&mut missing.lock().unwrap(), &page, &regions);
        p.tables = missing;
        assert_eq!(p.take_table_structure_error(), None);
    }

    #[test]
    fn missing_tableformer_keeps_the_table_region() {
        let (mut page, regions) = axle_page();
        let tables = Arc::new(Mutex::new(TfSlot::Missing));
        let prepared = worker(Some(tables))
            .prepare_page(0, &mut page, regions)
            .unwrap();
        assert!(prepared.regions.iter().any(|r| r.label == "table"));
    }
}

/// #1149: an image input decodes to the page docling reads — transparency
/// on white, a 16-bit `tRNS` key included, 16-bit samples truncated.
/// docling's `test_transparent_background_is_flattened_onto_white`,
/// `test_to_rgb_scales_the_transparency_key_of_16_bit_images` and
/// `test_16_bit_grayscale_is_scaled_to_8_bits[PNG]`.
#[cfg(all(test, feature = "ml"))]
mod image_input_tests {
    use super::decode_image_with_max_side;

    fn png(img: image::DynamicImage) -> Vec<u8> {
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    /// A PNG chunk inserted before `IDAT`.
    fn with_chunk(png: &[u8], kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let crc = |bytes: &[u8]| {
            let mut c = 0xFFFF_FFFFu32;
            for &b in bytes {
                c ^= u32::from(b);
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xEDB8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        };
        let idat = png.windows(4).position(|w| w == b"IDAT").unwrap() - 4;
        let mut chunk = (data.len() as u32).to_be_bytes().to_vec();
        let body = [kind.as_slice(), data].concat();
        chunk.extend_from_slice(&body);
        chunk.extend_from_slice(&crc(&body).to_be_bytes());
        [&png[..idat], &chunk, &png[idat..]].concat()
    }

    #[test]
    fn transparent_inputs_are_flattened_onto_white() {
        let mut rgba = image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 0, 0]));
        rgba.put_pixel(0, 0, image::Rgba([0, 0, 0, 255]));
        let page = decode_image_with_max_side(&png(rgba.into()), 1000).unwrap();
        assert_eq!(page.get_pixel(0, 0).0, [0, 0, 0]);
        assert_eq!(page.get_pixel(4, 4).0, [255, 255, 255]);

        // 16-bit gray, 4000 and 60000, the 60000 key transparent.
        let g: image::ImageBuffer<image::Luma<u16>, Vec<u16>> =
            image::ImageBuffer::from_fn(2, 1, |x, _| image::Luma([[4000u16, 60000][x as usize]]));
        let plain = png(image::DynamicImage::ImageLuma16(g));
        let page = decode_image_with_max_side(&plain, 1000).unwrap();
        assert_eq!(
            (page.get_pixel(0, 0).0, page.get_pixel(1, 0).0),
            ([15; 3], [234; 3])
        );
        let keyed = with_chunk(&plain, b"tRNS", &60000u16.to_be_bytes());
        let page = decode_image_with_max_side(&keyed, 1000).unwrap();
        assert_eq!(
            (page.get_pixel(0, 0).0, page.get_pixel(1, 0).0),
            ([15; 3], [255; 3])
        );
    }
}

#[cfg(test)]
mod unfiltered_text_layer_tests {
    use super::{convert_text_layer_pages_opts, convert_text_layer_pages_unfiltered, TextOptions};
    use docling_core::Node;

    /// A minimal PDF with `pages` content streams and one shared Helvetica font.
    fn pdf_with_pages(contents: &[&str]) -> Vec<u8> {
        let content = |text: &str| {
            let body = if text.is_empty() {
                String::new()
            } else {
                format!("BT /F1 12 Tf 20 100 Td ({text}) Tj ET\n")
            };
            format!("<< /Length {} >>\nstream\n{body}endstream", body.len()).into_bytes()
        };
        let page = |num: usize| {
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents {} 0 R \
                 /Resources << /Font << /F1 3 0 R >> >> >>",
                5 + 2 * num
            )
            .into_bytes()
        };
        let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {} >>",
                (0..contents.len())
                    .map(|i| format!("{} 0 R", 4 + 2 * i))
                    .collect::<Vec<_>>()
                    .join(" "),
                contents.len()
            )
            .into_bytes(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ];
        for (i, text) in contents.iter().enumerate() {
            objects.push(page(i));
            objects.push(content(text));
        }
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        let size = objects.len() + 1;
        out.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n")
                .as_bytes(),
        );
        out
    }

    fn page_markers(doc: &docling_core::DoclingDocument) -> Vec<usize> {
        doc.nodes()
            .iter()
            .filter_map(|n| match n {
                Node::PageInfo { page_no, .. } => Some(*page_no),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn unfiltered_keeps_a_sparse_one_page_text_layer() {
        let pdf = pdf_with_pages(&["Hello PDF"]);
        let doc =
            convert_text_layer_pages_unfiltered(&pdf, "one.pdf", None, TextOptions::default())
                .expect("unfiltered converts");
        assert!(doc.export_to_markdown().contains("Hello PDF"));
        assert_eq!(page_markers(&doc), vec![1]);

        // The default entry points still drop the vestigial layer so an
        // OCR-capable caller can fall back.
        let dropped = convert_text_layer_pages_opts(&pdf, "one.pdf", None, TextOptions::default())
            .expect("opts converts");
        assert!(dropped.nodes().is_empty());
        assert_eq!(dropped.export_to_markdown(), "");
    }

    #[test]
    fn unfiltered_keeps_both_text_pages_around_a_blank_page() {
        let pdf = pdf_with_pages(&["First page text", "", "Third page text"]);
        let doc =
            convert_text_layer_pages_unfiltered(&pdf, "three.pdf", None, TextOptions::default())
                .expect("unfiltered converts");
        let md = doc.export_to_markdown();
        assert!(md.contains("First page text") && md.contains("Third page text"));
        assert_eq!(page_markers(&doc), vec![1, 2, 3]);

        // A page window still validates against the real page count and
        // stamps source page numbers.
        let windowed = convert_text_layer_pages_unfiltered(
            &pdf,
            "three.pdf",
            Some((2, 3)),
            TextOptions::default(),
        )
        .expect("window 2-3 exists");
        let wmd = windowed.export_to_markdown();
        assert!(!wmd.contains("First page text") && wmd.contains("Third page text"));
        assert_eq!(page_markers(&windowed), vec![2, 3]);

        assert!(convert_text_layer_pages_unfiltered(
            &pdf,
            "three.pdf",
            Some((4, 4)),
            TextOptions::default(),
        )
        .is_err());

        // Default `opts` drops all three pages' 30-character layer as vestigial.
        let dropped =
            convert_text_layer_pages_opts(&pdf, "three.pdf", None, TextOptions::default())
                .expect("opts converts");
        assert!(dropped.nodes().is_empty());
    }

    #[test]
    fn opts_still_drops_vestigial_layers() {
        // Three one-line pages of 21 characters: 3 lines <= 3 pages, < 32 chars.
        let pdf = pdf_with_pages(&["one", "two", "three"]);
        let doc =
            convert_text_layer_pages_opts(&pdf, "vestigial.pdf", None, TextOptions::default())
                .expect("opts converts");
        assert!(doc.nodes().is_empty());
        let kept = convert_text_layer_pages_unfiltered(
            &pdf,
            "vestigial.pdf",
            None,
            TextOptions::default(),
        )
        .expect("unfiltered converts");
        assert!(kept.export_to_markdown().contains("three"));
    }
}
