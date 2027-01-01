//! docling.rs: a Rust port of [docling](https://github.com/docling-project/docling).
//!
//! The public surface mirrors the Python SDK, kept deliberately small:
//!
//! ```no_run
//! use docling::{DocumentConverter, SourceDocument};
//!
//! let converter = DocumentConverter::new();
//! let result = converter
//!     .convert(SourceDocument::from_file("input.md").unwrap())
//!     .unwrap();
//! println!("{}", result.document.export_to_markdown());
//! ```
//!
//! For the PDF/image ML pipeline (pdfium + layout/TableFormer/OCR ONNX), reuse a
//! [`Pipeline`] across documents to amortize model loading, instead of the
//! per-call [`DocumentConverter`]. Deploying as a service: `examples/Dockerfile`
//! is a 3-stage build that bakes the binary, native libs, and exported models
//! (including the KV-cached TableFormer decoder) into a slim, Python-free runtime
//! image — see the "Deploy in a container" section of the README.
//!
//! See `docs/MIGRATION.md` for the architecture, format-by-format parity
//! status, and how conformance against Python docling is measured.

pub mod archive;
pub mod chunks;
mod converter;
pub mod dclx;
pub mod email_attachments;
mod error;
pub mod fetch;
mod format;
// Allocator housekeeping (#669, #871) — docling-core's, so docling-onnx
// applies it to every ONNX Runtime process; re-exported under its old path.
pub use docling_core::memory;
mod metadata;
pub mod options;
pub mod pages;
pub mod plugins;
pub mod progress;
mod redact;
mod result;
mod slide_media;
mod sniff;
mod source;
mod source_assets;
mod stream;
#[cfg(feature = "vlm")]
pub mod vlm;

pub mod backend;
#[cfg(feature = "asr")]
pub mod video;

pub use archive::{ArchiveLimits, ArchiveOutcome};
pub use backend::images::{ImageLimits, ImagePolicy, ImageSources, DEFAULT_MAX_IMAGE_BYTES};
pub use backend::ipynb::{IpynbBackend, IpynbOutputs};
pub use backend::mediawiki::{MediaWikiOptions, MediaWikiReferenceMode};
#[cfg(feature = "pdf")]
pub use converter::PipelineSwitches;
#[cfg(feature = "pdf")]
pub use converter::WarmPipeline;
pub use converter::{
    parse_page_range, parse_page_ranges, DocumentConverter, ALL_VIDEO_FRAMES, DEFAULT_VIDEO_FRAMES,
};
pub use docling_core::{
    CustomPattern, ImageRedaction, PiiKind, RedactionOptions, RedactionReport, Replacement,
};
pub use email_attachments::{EmailAttachmentInfo, EmailAttachments};
pub use error::{ConversionError, EncryptionError, NoTextLayer};
pub use fetch::FetchPolicy;
pub use format::{InputFormat, OUTPUT_FORMATS};
pub use options::{
    cli_flag, merge_options, ConvertOptions, DiagramFormat, OptionInfo, OptionsError, PipelineKind,
    TextLayerOnly, OPTIONS,
};
pub use pages::{empty_pages, page_reports, PageReport, PageRoute};
pub use plugins::{BackendMatcher, RegisteredBackend};
pub use progress::{
    EnrichmentStep, ProgressCallback, ProgressEvent, ProgressKind, ProgressPrinter,
    ProgressReporter,
};
pub use result::{ConversionResult, ConversionStatus, ErrorItem};
pub use source::SourceDocument;
pub use source_assets::{AssetPathError, SourceAssets};
pub use stream::MarkdownStream;

// Re-export the core model so callers only need the one crate, and so
// `result.document.export_to_markdown()` works without an extra import.
pub use docling_core::base64;
pub use docling_core::chunker;
pub use docling_core::pandoc;
pub use docling_core::typst;
pub use docling_core::{
    ConfidenceReport, ContentLayer, ContentLayers, DocItemLabel, DoclingDocument,
    HtmlExportOptions, ImageMode, MarkdownExportOptions, PictureImage, QualityGrade, Table,
};
// The writers' internal stream (#1454): not part of the documented API.
pub use docling_core::{DocumentMetadata, GpsPosition, MetadataOutput, OcrStatus, PdfRepair};
#[doc(hidden)]
pub use docling_core::{MarkdownStreamer, Node};
pub use docling_core::{Revision, RevisionKind, TrackChanges};

// The reusable PDF/image pipeline (models loaded once, reused across documents),
// for callers that convert many files or want a warm, startup-excluded measurement.
#[cfg(feature = "pdf")]
pub use docling_pdf::{
    model_inventory, optional_model_inventory, page_count as pdf_page_count,
    render_pages as render_pdf_pages, tesseract_command, tesseract_lang_arg, tesseract_languages,
    CancelToken, Completion, EnrichmentOptions, HeadingHierarchyOptions, ImageOutput, ModelEntry,
    OcrEngine, OcrLang, OcrMode, PageProgress, PageProgressHook, PdfError, Pipeline, RenderedPage,
};
// The pure-Rust text-layer extraction (no pdfium, no models) — compiled with
// either PDF feature. The CLI uses it as the `--text-layer-only` fallback when the
// runtime assets are missing (launch blocker: a bare `cargo install` ships
// neither pdfium nor the models).
#[cfg(any(feature = "pdf", feature = "pdf-text"))]
pub use docling_pdf::{
    convert_text_layer_pages as pdf_text_layer_pages,
    convert_text_layer_pages_opts as pdf_text_layer_pages_opts,
    convert_text_layer_pages_with as pdf_text_layer_pages_with, pdf_repairs,
    TextOptions as PdfTextOptions, WordGap as PdfWordGap,
};

/// Re-execute under an absolute `argv[0]` so ONNX Runtime finds its GPU
/// provider libraries next to the binary (#664) — see
/// `docling_onnx::reexec_for_provider_libraries`. Binaries call it first
/// thing in `main`; a no-op unless a CUDA/TensorRT build was started by bare
/// name on Linux.
pub fn reexec_for_provider_libraries() {
    #[cfg(feature = "pdf")]
    docling_pdf::ep::reexec_for_provider_libraries();
}

/// Make "ONNX Runtime's CPU arena off" this process's default — for a host
/// that keeps a converter, and so its warm pipeline, across many documents
/// (the bindings call it; `serve` and `mcp` default the same). The arena
/// never shrinks: a long-lived process otherwise climbs to the largest page
/// it has converted and stays there. `DOCLING_RS_NO_ARENA=0` keeps the
/// arena. Call it before the first PDF or image conversion; see
/// `docling_onnx::prefer_no_arena` for the measurement.
pub fn prefer_no_arena() {
    #[cfg(feature = "pdf")]
    docling_pdf::ep::prefer_no_arena();
}

/// The ONNX Runtime the ML stages run on, as `(major, minor)` — the
/// statically linked one (1.31 since #523), or the library an
/// `ort-load-dynamic` build loaded. `None` without the `pdf` feature or
/// when the runtime cannot be asked.
pub fn onnx_runtime_version() -> Option<(u32, u32)> {
    #[cfg(feature = "pdf")]
    {
        docling_pdf::ep::runtime_version()
    }
    #[cfg(not(feature = "pdf"))]
    {
        None
    }
}

/// The ONNX Runtime library an `ort-load-dynamic` build loaded, or why it has
/// none; `Ok(None)` in a build that links the runtime in.
#[cfg(feature = "pdf")]
pub fn onnx_runtime_library() -> Result<Option<&'static std::path::Path>, String> {
    docling_pdf::ep::runtime_path()
}

/// The execution provider the ML stages run on (`cpu`, `cuda`, …), with the
/// reason when a GPU build falls back to the CPU — see
/// `docling_onnx::effective_provider`.
#[cfg(feature = "pdf")]
pub fn execution_provider() -> String {
    docling_pdf::ep::effective_provider()
}

/// The speech models `asr_model` accepts.
#[cfg(feature = "asr")]
pub const ASR_PRESETS: &[&str] = docling_asr::PRESETS;

/// The files the speech model `preset` loads (`None` = the default Whisper
/// tiny), as [`model_inventory`] lists the PDF pipeline's.
#[cfg(all(feature = "pdf", feature = "asr"))]
pub fn asr_model_inventory(preset: Option<&str>) -> Vec<ModelEntry> {
    ["asr.encoder", "asr.decoder", "asr.vocab"]
        .into_iter()
        .zip(docling_asr::model_files(preset))
        .map(|(stage, path)| ModelEntry::at(stage, path.to_string_lossy().into_owned()))
        .collect()
}

/// Which PDF conversion this build compiled in: the full ML pipeline (`pdf`
/// feature), the pure-Rust text-layer path (`pdf-text`, the wasm32 build), or
/// neither. Compile-time facts, exported so downstream crates (whose own
/// features can't see this crate's) can branch — e.g. docling-wasm's host
/// tests, where workspace feature unification may pull `pdf` in.
pub const PDF_ML_COMPILED: bool = cfg!(feature = "pdf");
/// True when the `pdf-text` text-layer-only PDF path is compiled in.
pub const PDF_TEXT_COMPILED: bool = cfg!(feature = "pdf-text");

/// Stand-in for `docling_pdf::EnrichmentOptions` when the `pdf` feature is
/// off: the `DocumentConverter` builder methods keep compiling (and stay
/// inert — the formats these flags affect are rejected at convert time).
#[cfg(not(feature = "pdf"))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EnrichmentOptions {
    /// Classify each picture with DocumentFigureClassifier (26 classes).
    pub picture_classification: bool,
    /// Rewrite code blocks (and detect their language) with CodeFormulaV2.
    pub code: bool,
    /// Decode display formulas to LaTeX with CodeFormulaV2.
    pub formula: bool,
}
