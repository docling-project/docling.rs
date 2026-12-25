//! The PDF half of the streaming conversion (`pdf` feature): the page
//! pipeline's batches serialized to Markdown as each page finishes.
//!
//! Split from `stream.rs` (#1429) so the chunk API itself —
//! [`MarkdownStream`](super::MarkdownStream), `spawn`, the buffered producer —
//! compiles without the ML stack; only what names `docling_pdf` lives here.

use docling_core::MarkdownExportOptions;

use super::{store_pages, streamer, write_artifacts, Item, PageSlot};
use crate::error::ConversionError;
use crate::source::SourceDocument;

/// The producer-side settings a stream needs off its converter, snapshotted by
/// [`DocumentConverter::stream_settings`](crate::DocumentConverter).
pub(crate) struct StreamSettings {
    pub strict: bool,
    pub password: Option<String>,
    pub force_full_page_ocr: bool,
    /// [`DocumentConverter::force_ocr_pages`] (#1410).
    pub force_ocr_pages: Vec<(usize, usize)>,
    pub page_range: Option<(usize, usize)>,
    /// Picture-crop scale (#520); page images have no place in a stream.
    pub images_scale: Option<f32>,
    /// [`DocumentConverter::use_embedded_picture_images`] (#1007).
    pub embedded_pictures: bool,
    /// [`DocumentConverter::keep_picture_images`] (#645): off, each page
    /// batch loses its pictures' bytes before it is serialized (#896), as
    /// the buffered path's document does.
    pub keep_picture_images: bool,
    /// [`DocumentConverter::page_break_placeholder`] for the streamer — the
    /// PDF path never builds a `DoclingDocument` to carry it.
    pub page_break_placeholder: Option<String>,
    /// [`DocumentConverter::compact_tables`] for the streamer, for the same
    /// reason: the buffered PDF path sets it on the document it builds, the
    /// streaming path has no document.
    pub compact_tables: bool,
    /// [`DoclingDocument::picture_alt_text`] for the stream (#676).
    pub picture_alt_text: bool,
    /// Where the metadata goes (#679): read up front on the streaming
    /// path, written as front matter ahead of the first chunk.
    pub metadata_output: docling_core::MetadataOutput,
    /// The PII pass (#621), applied to each page batch before it is
    /// serialized, so the stream matches the buffered redacted Markdown.
    pub redact: Option<docling_core::RedactionOptions>,
}

pub(super) fn run_pdf(
    converter: &crate::DocumentConverter,
    source: &SourceDocument,
    options: &MarkdownExportOptions,
    emit: &mut dyn FnMut(Item) -> bool,
    reporter: &std::sync::Arc<crate::progress::ProgressReporter>,
    pages: &PageSlot,
) {
    let settings = converter.stream_settings();
    reporter.document_started();
    // Each page's text, counted batch by batch as it is emitted (#1405).
    let mut page_text = crate::pages::PageTextCounter::default();
    // The PII pass (#621) on the streaming path: one `Redactor` across the
    // page batches, so pseudonym numbering follows document order exactly
    // as the buffered pass numbers it. `BoxOut` needs the OCR pipeline,
    // which is busy converting here — the images are dropped instead.
    let redact_opts = settings.redact.clone().map(|mut o| {
        if o.images == docling_core::ImageRedaction::BoxOut {
            crate::redact::warn_box_out_unavailable("the streaming path drops them");
            o.images = docling_core::ImageRedaction::Drop;
        }
        o
    });
    let detector = match redact_opts.as_ref().map(crate::redact::detector) {
        Some(Ok(d)) => Some(d),
        Some(Err(e)) => {
            emit(Err(e));
            return;
        }
        None => None,
    };
    let mut redactor = match (redact_opts.as_ref(), detector.as_ref()) {
        (Some(o), Some(d)) => Some(docling_core::redact::Redactor::new(o, d)),
        _ => None,
    };
    // The file's metadata (#679) when an export shows it: redacted with the
    // rest, written as front matter ahead of the first page.
    let mut metadata = settings
        .metadata_output
        .in_json()
        .then(|| crate::metadata::read(source, settings.password.as_deref()));
    if let (Some(m), Some(r)) = (metadata.as_mut(), redactor.as_mut()) {
        r.redact_metadata(m);
    }
    // Tables use the padded GitHub serializer unless the converter asked for
    // compact ones — the same knob the buffered PDF path carries on its
    // document (`--compact-tables` used to reach only `--no-stream`).
    let mut streamer = streamer(
        settings.strict,
        settings.compact_tables,
        settings.picture_alt_text,
        settings.page_break_placeholder.clone(),
        metadata
            .as_ref()
            .filter(|_| settings.metadata_output.front_matter()),
        options,
    );
    // The converter's pipeline (#1430): the lent warm one, its own cached
    // one, or a fresh one — configured by the setters the buffered path
    // uses (progress hook included), so a stream neither reloads the
    // models a warm handle holds nor drifts from `convert`'s settings.
    let mut pipeline = match converter.ml_pipeline(reporter) {
        Ok(p) => p,
        Err(e) => {
            reporter.document_completed(crate::ConversionStatus::Failure);
            emit(Err(ConversionError::Parse(e.to_string())));
            return;
        }
    };
    // What the PDF route sets for itself (`convert`'s `InputFormat::Pdf`
    // arm), and no page images: a stream has no document to carry them.
    pipeline.set_force_full_page_ocr(settings.force_full_page_ocr);
    pipeline.set_force_ocr_pages(settings.force_ocr_pages.clone());
    pipeline.set_pages(settings.page_range);
    pipeline.set_images(docling_pdf::ImageOutput {
        scale: settings.images_scale,
        page_images: false,
        embedded_pictures: settings.embedded_pictures,
    });

    let result = pipeline.convert_streaming_outcome(
        &source.bytes,
        settings.password.as_deref(),
        &source.name,
        |mut nodes, mut links| {
            if let Some(r) = redactor.as_mut() {
                r.redact_nodes(&mut nodes);
                r.redact_links(&mut links);
            }
            if !settings.keep_picture_images {
                crate::converter::strip_picture_images_in(&mut nodes);
            }
            page_text.push(&nodes);
            let chunk = streamer.push(&nodes, &links);
            // Referenced mode: this push's images hit the disk as its Markdown is
            // emitted, keeping ~one page batch of image bytes resident. A write
            // failure aborts the pipeline and surfaces through the outer error arm.
            if let Err(e) = write_artifacts(streamer.take_artifacts()) {
                return Err(docling_pdf::PdfError::Pdfium(e.to_string()));
            }
            if !chunk.is_empty() && !emit(Ok(chunk)) {
                // Consumer dropped the stream: abort the pipeline.
                return Err(docling_pdf::PdfError::Pdfium(
                    "markdown stream consumer dropped".into(),
                ));
            }
            Ok(())
        },
    );

    match result {
        Ok(completion) => {
            // Before the tail goes out, so a consumer that has read the
            // last chunk finds the report in place.
            store_pages(pages, page_text.finish(None));
            let tail = streamer.finish();
            if !tail.is_empty() {
                emit(Ok(tail));
            }
            // The pages the budget left out are failed pages (#783).
            if let docling_pdf::Completion::TimedOut { pages_selected, .. } = &completion {
                reporter.fail_pages_cut_off(
                    settings.page_range.map_or(1, |(first, _)| first),
                    *pages_selected,
                );
            }
            // A spent document budget (#497) is the stream's last item, after
            // every chunk of the partial document: the consumer has the pages
            // that fit and learns the document was cut — docling's
            // PARTIAL_SUCCESS, which a chunk stream has no status field for.
            if let Some(message) = completion.message() {
                reporter.document_completed(crate::ConversionStatus::PartialSuccess);
                emit(Err(ConversionError::Timeout(message)));
            } else {
                reporter.document_completed(crate::ConversionStatus::Success);
            }
        }
        // A consumer-drop abort and a real parse error both end here; the send below
        // is a no-op if the consumer is already gone, so only genuine errors surface.
        // The `PdfError` stays on the chain (same text: it names `pdf:` itself), so
        // an encrypted PDF is typed on the streaming path too (#636).
        Err(e) => {
            reporter.document_completed(crate::ConversionStatus::Failure);
            emit(Err(ConversionError::with_source("pdf", e)));
        }
    }
}
