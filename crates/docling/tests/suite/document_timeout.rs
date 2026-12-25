//! #497: `DocumentConverter::document_timeout` — docling's `document_timeout`.
//!
//! Runs on the `text_layer_only` path (text layer only, no models): the budget is
//! checked between pages regardless of what each page costs, so a budget of
//! one nanosecond is spent before the first page arrives and the conversion
//! returns an empty, partial document instead of failing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use docling::{ConversionError, ConversionStatus, DocumentConverter, SourceDocument};

fn pdf_source() -> SourceDocument {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tests/data/pdf/sources/2206.01062.pdf");
    SourceDocument::from_file(&path).expect("multi-page PDF fixture")
}

#[cfg(feature = "pdf")] // the page pipeline; the `pdf-text` path differs (#1428)
#[test]
fn a_spent_budget_is_a_partial_success_with_a_timeout_error() {
    let result = DocumentConverter::new()
        .text_layer_only(true)
        .document_timeout(Some(Duration::from_nanos(1)))
        .convert(pdf_source())
        .expect("a timeout is not a failure");
    assert_eq!(result.status, ConversionStatus::PartialSuccess);
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
    let e = &result.errors[0];
    assert_eq!(e.component_type, "document_backend");
    assert_eq!(e.module_name, "pipeline");
    assert!(
        e.error_message.contains("document timeout") && e.error_message.contains("of 9 pages"),
        "{}",
        e.error_message
    );
    // Nothing fit the budget: the document is the pages processed — none.
    assert!(result.document.nodes().is_empty());
}

#[cfg(any(feature = "pdf", feature = "pdf-text"))] // converts a PDF (#1428)
#[test]
fn an_ample_budget_converts_the_whole_document() {
    let whole = DocumentConverter::new()
        .text_layer_only(true)
        .convert(pdf_source())
        .expect("convert")
        .document;
    let result = DocumentConverter::new()
        .text_layer_only(true)
        .document_timeout(Some(Duration::from_secs(3600)))
        .convert(pdf_source())
        .expect("convert");
    assert_eq!(result.status, ConversionStatus::Success);
    assert!(result.errors.is_empty());
    assert_eq!(result.document.nodes().len(), whole.nodes().len());
}

/// The streaming conversion emits the pages that fit and ends with
/// `ConversionError::Timeout` as its last item — the chunk stream's spelling
/// of a partial success.
#[cfg(feature = "pdf")] // `convert_streaming` rides on the PDF stack (#1428)
#[test]
fn a_streaming_conversion_ends_with_the_timeout_item() {
    let stream = DocumentConverter::new()
        .text_layer_only(true)
        .document_timeout(Some(Duration::from_nanos(1)))
        .convert_streaming(pdf_source())
        .expect("stream starts");
    let items: Vec<_> = stream.collect();
    let last = items.last().expect("at least the timeout item");
    assert!(
        matches!(last, Err(ConversionError::Timeout(_))),
        "last item: {last:?}"
    );
    assert!(
        items[..items.len() - 1].iter().all(|i| i.is_ok()),
        "every item before the timeout is a chunk"
    );
}

/// Declarative formats have no pages to stop between: the budget never
/// touches them (docling applies `document_timeout` to its paginated
/// pipeline only).
#[test]
fn declarative_formats_ignore_the_budget() {
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tests/data/html/sources/hyperlink_03.html");
    let result = DocumentConverter::new()
        .document_timeout(Some(Duration::from_nanos(1)))
        .convert(SourceDocument::from_file(&path).expect("html fixture"))
        .expect("convert");
    assert_eq!(result.status, ConversionStatus::Success);
    assert!(result.errors.is_empty());
}

/// #1260: a [`docling::CancelToken`] stops a warm pipeline's conversion at
/// the next page boundary — checked where the budget is — and the
/// conversion fails with `PdfError::Cancelled` instead of assembling a
/// document nobody waits for. Text-layer path: no models.
#[cfg(feature = "pdf")] // a warm `Pipeline` (#1428)
mod cancel {
    use super::pdf_source;
    use docling::{CancelToken, PageProgress, PdfError, Pipeline};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn pipeline() -> Pipeline {
        Pipeline::new().expect("pipeline").no_ocr(true)
    }

    #[test]
    fn a_cancelled_token_fails_the_conversion() {
        let bytes = pdf_source().bytes;
        let mut p = pipeline();
        let token = CancelToken::new();
        token.cancel();
        p.set_cancel(Some(token));
        assert!(matches!(
            p.convert_outcome(&bytes, None, "doc"),
            Err(PdfError::Cancelled)
        ));
        let mut emitted = 0;
        let streamed = p.convert_streaming_outcome(&bytes, None, "doc", |nodes, _| {
            emitted += nodes.len();
            Ok(())
        });
        assert!(matches!(streamed, Err(PdfError::Cancelled)), "{streamed:?}");
        assert_eq!(emitted, 0, "no page's nodes are emitted after the cancel");
        // Cleared, the same warm pipeline converts the whole document.
        p.set_cancel(None);
        let whole = p.convert_outcome(&bytes, None, "doc").expect("convert");
        assert!(!whole.completion.timed_out());
        assert!(!whole.document.nodes().is_empty());
    }

    /// Cancelled mid-walk (from the progress hook, after the first page):
    /// the remaining pages are never processed.
    #[test]
    fn a_cancel_mid_conversion_stops_at_the_next_page() {
        let bytes = pdf_source().bytes;
        let mut p = pipeline();
        let token = CancelToken::new();
        let pages = Arc::new(AtomicUsize::new(0));
        let (seen, cancel) = (pages.clone(), token.clone());
        p.set_progress(Some(Arc::new(move |_: PageProgress| {
            seen.fetch_add(1, Ordering::Relaxed);
            cancel.cancel();
        })));
        p.set_cancel(Some(token));
        assert!(matches!(
            p.convert_outcome(&bytes, None, "doc"),
            Err(PdfError::Cancelled)
        ));
        assert_eq!(pages.load(Ordering::Relaxed), 1, "of 9 pages");
    }
}
