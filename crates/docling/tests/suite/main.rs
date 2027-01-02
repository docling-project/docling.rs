//! The integration tests of `docling`, as one test binary (`--test suite`).
//!
//! Each file here was its own test binary, and each binary links the whole
//! crate with every backend: with thin LTO that link was most of a test run's
//! time. As modules of one binary they share one link. Run one module with a
//! filter on its path, e.g.
//!
//! ```sh
//! cargo test -p docling --test suite pptx_list_cascade::
//! ```
//!
//! A test file that changes the process environment (`std::env::set_var`)
//! stays a binary of its own (see `[[test]]` in Cargo.toml), so it cannot
//! leak into these: `image_sources`, `no_ocr`, `pages`,
//! `picture_description`, `textline_orientation_no_model`, `youtube`. So
//! does `regression`, which the fixture docs name (`DOCLING_RS_REGEN=1 cargo
//! test --release -p docling --test regression`).

// A test gated on a feature leaves its helpers and imports unused in a build
// without it (`cargo test --no-default-features`, #1428); the default build,
// which clippy lints, still reports them.
#![cfg_attr(
    not(all(feature = "pdf", feature = "preserve-order", feature = "ner")),
    allow(dead_code, unused_imports)
)]

mod afp;
mod asciidoc_upstream;
mod borderless_list_ocr;
mod calendar;
mod charset;
mod chunk_refs;
mod dclx_roundtrip;
mod detect;
mod djvu_prov;
mod doc_runs_hidden;
mod doclang_hyperlinks;
mod doclang_page_breaks_no_location;
mod doclang_page_breaks_rtl;
mod doclang_paged;
mod doclang_reading;
mod doclang_threads;
mod doclang_track;
mod doclang_upstream;
mod docling_json_prov;
mod document_metadata;
mod document_timeout;
mod docx_numbered_cells;
mod docx_table_cells;
mod docx_upstream;
#[cfg(any(feature = "pdf", feature = "pdf-text"))]
mod empty_pages;
mod encrypted;
mod feed;
mod formatting_fallback;
mod geometric_tables;
mod heif;
mod html_deep_nesting;
mod html_depth_cap;
mod html_export;
mod html_source_blocks;
mod html_upstream;
mod image_output;
mod in_memory_assets;
mod input_robustness;
mod ipynb;
mod iwork;
mod jpx_pictures;
mod json_prov;
mod keep_table_regions;
mod latex_upstream;
mod legacy_216;
mod literal_text;
mod md_upstream;
mod mediawiki;
mod mets_gbs;
#[cfg(any(feature = "pdf", feature = "pdf-text"))]
mod no_text_layer;
mod numbers;
mod odf_drawings;
mod odf_upstream;
mod odg;
mod office_drawings;
mod options_inventory;
mod padded_crops;
mod page_breaks;
mod pandoc;
mod partial_text_layer;
mod pdf_repairs;
mod picture_alt_text;
#[cfg(feature = "pdf")]
mod picture_ocr;
mod plain_text;
mod plugins;
mod portable_paths;
mod pptx_charts;
mod pptx_hidden_layers;
mod pptx_list_cascade;
mod pptx_ole;
mod pptx_shapes;
mod progress;
mod redact;
mod scanned;
mod script_position;
mod security_doc;
mod sideways_outlines;
mod slide_media;
mod svg;
mod table_as_picture;
mod table_cell_pictures;
mod table_edits;
mod tesseract;
#[cfg(feature = "pdf")]
mod textline_orientation;
mod typst_lists;
mod utf8_mutation;
mod vector_text_ocr;
mod vlm;
mod vtt_export;
#[cfg(feature = "pdf")]
mod warm_pipeline;
mod word6;
mod xlsx_number_formats;
mod xlsx_sheet_options;
