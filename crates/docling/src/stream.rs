//! Streaming Markdown conversion.
//!
//! [`DocumentConverter::convert_streaming`] produces Markdown in chunks as the
//! document is converted, rather than building the whole string up front. The
//! headline win is PDF: the ML pipeline processes pages in parallel, and this
//! emits each page's Markdown in document order *as it finishes*, so output starts
//! flowing before the last page is done — while staying byte-identical to the
//! buffered `result.document.export_to_markdown()`.
//!
//! Streaming is Markdown-only: JSON serializes docling-core's reference-based tree
//! and needs every node present, so there is nothing to emit incrementally.
//!
//! The chunk API is in every build (#1429): [`MarkdownStream`], [`spawn`] and
//! the buffered producer need nothing of the PDF stack, so a
//! `default-features = false` consumer — the declarative-only configuration,
//! the one that compiles to wasm — streams DOCX / HTML / Markdown through the
//! same interface. Only the page-by-page PDF producer (`pdf.rs`) is behind
//! the `pdf` feature; without it a PDF takes the buffered producer like any
//! other format (the `pdf-text` text layer, or the build's "no PDF support"
//! error as the stream's one item).
//!
//! [`crate::DocumentConverter::convert_streaming`]: crate::DocumentConverter

use std::collections::VecDeque;
use std::sync::mpsc::{sync_channel, Receiver};
use std::thread::JoinHandle;

use docling_core::{ImageMode, MarkdownExportOptions, MarkdownStreamer};

use crate::converter::DocumentConverter;
use crate::error::ConversionError;
#[cfg(feature = "pdf")]
use crate::format::InputFormat;
use crate::source::SourceDocument;

#[cfg(feature = "pdf")]
mod pdf;
#[cfg(feature = "pdf")]
pub(crate) use pdf::StreamSettings;

/// Bounded chunk buffer: the producer blocks once this many chunks are unread, so
/// a slow consumer throttles the conversion (and, for PDF, the whole page
/// pipeline) instead of letting Markdown pile up in memory.
const CHANNEL_DEPTH: usize = 8;

/// Whether the conversion gets a worker thread. `wasm32-unknown-unknown` has
/// none — `std::thread::spawn` compiles there and fails at run time — so on a
/// wasm target without atomics the stream converts on the consumer's own
/// thread, at its first read.
const WORKER_THREAD: bool = cfg!(not(all(
    target_family = "wasm",
    not(target_feature = "atomics")
)));

/// One item of the stream: a Markdown chunk, or the error that ends it.
type Item = Result<String, ConversionError>;

/// A conversion that reports its items through `emit`; `emit` answers
/// `false` once the consumer is gone and the rest need not be produced.
type Job = Box<dyn FnOnce(&mut dyn FnMut(Item) -> bool) + Send>;

/// An iterator over a document's Markdown, yielded in document order as
/// conversion progresses. Each item is a chunk to write as-is; concatenating
/// every `Ok` chunk reproduces the buffered Markdown byte-for-byte.
///
/// A conversion error surfaces as a single `Err` item, after which the iterator
/// ends. Dropping the stream early cancels the background conversion.
pub struct MarkdownStream {
    feed: Feed,
    /// The per-page report (#1405), written by the producer once the
    /// conversion finished.
    pages: PageSlot,
    /// What the conversion survived (#1591), written with it.
    errors: ErrorSlot,
}

/// Where the stream's items come from.
enum Feed {
    /// A worker thread behind the bounded channel.
    Worker {
        /// `None` only transiently inside `Drop`, to disconnect before
        /// joining, and once the stream has ended.
        rx: Option<Receiver<Item>>,
        handle: Option<JoinHandle<()>>,
    },
    /// A target without threads (see [`WORKER_THREAD`]): the conversion runs
    /// on the first read and its items wait here. Nothing is saved by
    /// running it lazily but the cost of a stream that is dropped unread.
    Inline {
        job: Option<Job>,
        ready: VecDeque<Item>,
    },
}

/// Where the producer leaves the stream's page report.
type PageSlot = std::sync::Arc<std::sync::Mutex<Vec<crate::PageReport>>>;

/// Where the producer leaves what the conversion survived.
type ErrorSlot = std::sync::Arc<std::sync::Mutex<Vec<crate::ErrorItem>>>;

impl MarkdownStream {
    /// Each converted page's outcome (#1405) — see
    /// [`ConversionResult::pages`](crate::ConversionResult::pages) — once
    /// the stream has ended (empty before, and for an input that is not
    /// paged). The streamed PDF path emits pages before any confidence
    /// report exists, so its routes are
    /// [`PageRoute::Unknown`](crate::PageRoute::Unknown); the character
    /// counts, and so the empty pages, are exact.
    pub fn pages(&self) -> Vec<crate::PageReport> {
        self.pages
            .lock()
            .map(|p| p.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// The 1-based numbers of the pages that produced no text (#1405),
    /// once the stream has ended.
    pub fn empty_pages(&self) -> Vec<usize> {
        crate::empty_pages(&self.pages())
    }

    /// What the conversion ran into and survived (#1591) — the
    /// [`ConversionResult::errors`](crate::ConversionResult::errors) of a
    /// partial success: a sheet left out, a formula without a value — once
    /// the stream has ended. A chunk stream has no status field, and the
    /// Markdown alone does not say that something is missing from it.
    ///
    /// Empty for a PDF streamed page by page, which reports a spent document
    /// budget as the stream's last item instead.
    pub fn errors(&self) -> Vec<crate::ErrorItem> {
        self.errors
            .lock()
            .map(|e| e.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// The stream over `job`, on a worker thread when `threaded`.
    fn start(job: Job, pages: PageSlot, errors: ErrorSlot, threaded: bool) -> Self {
        let feed = if threaded {
            let (tx, rx) = sync_channel::<Item>(CHANNEL_DEPTH);
            let handle = std::thread::spawn(move || job(&mut |item| tx.send(item).is_ok()));
            Feed::Worker {
                rx: Some(rx),
                handle: Some(handle),
            }
        } else {
            Feed::Inline {
                job: Some(job),
                ready: VecDeque::new(),
            }
        };
        MarkdownStream {
            feed,
            pages,
            errors,
        }
    }
}

fn store<T>(slot: &std::sync::Mutex<Vec<T>>, report: Vec<T>) {
    match slot.lock() {
        Ok(mut r) => *r = report,
        Err(poisoned) => *poisoned.into_inner() = report,
    }
}

impl Iterator for MarkdownStream {
    type Item = Item;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.feed {
            Feed::Worker { rx, handle } => match rx.as_ref()?.recv() {
                Ok(item) => Some(item),
                // Producer finished and dropped its sender: join it and end.
                //
                // A producer that *panicked* also drops its sender, and reading
                // that as a clean end of stream is how a backend bug turned into a
                // silent empty document (#396: a 200 with no body where the panic
                // should have been a 500). Report it as this stream's last item
                // instead; the panic message and backtrace have already gone to
                // stderr from the worker's own unwind.
                Err(_) => {
                    let panicked = handle.take().is_some_and(|h| h.join().is_err());
                    // Nothing more to read either way — a further `next()` ends.
                    *rx = None;
                    panicked.then(|| {
                        Err(ConversionError::Panic(
                            "the conversion worker panicked (its message and backtrace are on stderr)"
                                .into(),
                        ))
                    })
                }
            },
            // A panic here unwinds through the caller, as `convert` would.
            Feed::Inline { job, ready } => {
                if let Some(job) = job.take() {
                    job(&mut |item| {
                        ready.push_back(item);
                        true
                    });
                }
                ready.pop_front()
            }
        }
    }
}

impl Drop for MarkdownStream {
    fn drop(&mut self) {
        // Disconnect first so a producer blocked on a full channel sees its send
        // fail and unwinds, then wait for it so no detached thread keeps working.
        if let Feed::Worker { rx, handle } = &mut self.feed {
            *rx = None;
            if let Some(h) = handle.take() {
                let _ = h.join();
            }
        }
    }
}

/// Start the conversion — in the background where the target has threads —
/// and return the chunk iterator.
///
/// [`ImageMode::Referenced`] is memory-bounded (issue #80): each page's image
/// files are written under `options.artifacts_dir` as that page's chunk is
/// emitted, then dropped, instead of accumulating until export.
pub(crate) fn spawn(
    converter: DocumentConverter,
    source: SourceDocument,
    options: MarkdownExportOptions,
) -> MarkdownStream {
    let pages = PageSlot::default();
    let errors = ErrorSlot::default();
    let (page_slot, error_slot) = (pages.clone(), errors.clone());
    let job: Job =
        Box::new(move |emit| produce(converter, source, &options, emit, &page_slot, &error_slot));
    MarkdownStream::start(job, pages, errors, WORKER_THREAD)
}

/// Convert `source` and report its Markdown through `emit`.
fn produce(
    converter: DocumentConverter,
    source: SourceDocument,
    options: &MarkdownExportOptions,
    emit: &mut dyn FnMut(Item) -> bool,
    pages: &PageSlot,
    errors: &ErrorSlot,
) {
    // PDF is the format with internal page-level parallelism, so it gets the
    // true streaming path: emit each page's Markdown in order as it completes.
    // Exception: the heading-hierarchy stage (#302) rewrites levels across
    // the *whole* assembled document (and the script-position stage,
    // #1005, runs after it on the assembled items), so those conversions run buffered
    // (one chunk) — streamed output stays byte-identical to buffered.
    // A `.pdf` without the PDF header is something else saved under that
    // name: the buffered path converts it, retrying as its content's
    // format (#556). The header check reads the first KiB the PDF parser
    // reads anyway.
    // A registered backend (#680) claiming the source takes it buffered.
    #[cfg(feature = "pdf")]
    if source.format == InputFormat::Pdf
        && !converter.heading_hierarchy_enabled()
        && !converter.script_positions_enabled()
        && !converter.claims(&source)
        && crate::sniff::looks_like_pdf(&source.bytes)
    {
        // The stream's progress events (#783): the converter's
        // callbacks, as document 1, bracketing the page walk below.
        let reporter = std::sync::Arc::new(converter.reporter(1, &source.name, None));
        return pdf::run_pdf(&converter, &source, options, emit, &reporter, pages);
    }
    // Every other backend builds the whole `DoclingDocument` synchronously, so
    // there is no latency to stream away; serialize it through the same chunk
    // API for a uniform interface (one chunk plus the trailing newline).
    run_buffered(converter, source, options, emit, pages, errors)
}

/// The streamer for `options` (#599's layers, picture traversal, escaping,
/// placeholder — byte-identical to the buffered
/// `export_to_markdown_with_options`), with the converter's table style and
/// page-break placeholder.
fn streamer(
    strict: bool,
    compact_tables: bool,
    picture_alt_text: bool,
    page_break_placeholder: Option<String>,
    metadata: Option<&docling_core::DocumentMetadata>,
    options: &MarkdownExportOptions,
) -> MarkdownStreamer {
    let streamer = MarkdownStreamer::with_artifacts(
        strict,
        ImageMode::Placeholder,
        compact_tables,
        &options.artifacts_dir,
    )
    .with_export_options(options)
    .with_page_break_placeholder(page_break_placeholder)
    .with_picture_alt_text(picture_alt_text);
    match metadata {
        Some(m) => streamer.with_metadata(m),
        None => streamer,
    }
}

/// Write one push's referenced-mode images (paths are relative to the process
/// working directory, prefixed with the artifacts dir). No-op on an empty list,
/// so non-referenced modes never touch the filesystem.
fn write_artifacts(artifacts: Vec<(String, Vec<u8>)>) -> Result<(), ConversionError> {
    for (rel, bytes) in artifacts {
        let path = std::path::Path::new(&rel);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| ConversionError::Streaming(format!("creating {parent:?}: {e}")))?;
        }
        std::fs::write(path, bytes)
            .map_err(|e| ConversionError::Streaming(format!("writing image {rel}: {e}")))?;
    }
    Ok(())
}

fn run_buffered(
    converter: DocumentConverter,
    source: SourceDocument,
    options: &MarkdownExportOptions,
    emit: &mut dyn FnMut(Item) -> bool,
    pages: &PageSlot,
    errors: &ErrorSlot,
) {
    let (strict, picture_alt_text) = converter.stream_markdown_style();
    let doc = match converter.convert(source) {
        Ok(result) => {
            store(pages, result.pages);
            store(errors, result.errors);
            result.document
        }
        Err(e) => {
            emit(Err(e));
            return;
        }
    };
    let mut streamer = streamer(
        strict,
        doc.compact_tables,
        picture_alt_text,
        doc.page_break_placeholder.clone(),
        doc.metadata_output.front_matter().then_some(&doc.metadata),
        options,
    )
    .with_sheet_headings(doc.sheet_headings)
    .with_link_anchors(&doc);
    // A run of nodes at a time (#1448): a document that owes its nodes to
    // its tree is streamed as they are lowered — a chunk per run, the list
    // never built — and one that holds them goes out in one chunk, as
    // before. The recovered links ride with the first push; the streamer
    // places them as their anchors come.
    let mut links: &[(String, String)] = &doc.links;
    let mut stopped = false;
    doc.for_each_node_run(&mut |run| {
        if stopped {
            return;
        }
        let chunk = streamer.push(run, std::mem::take(&mut links));
        if let Err(e) = write_artifacts(streamer.take_artifacts()) {
            emit(Err(e));
            stopped = true;
            return;
        }
        if !chunk.is_empty() && !emit(Ok(chunk)) {
            stopped = true;
        }
    });
    if stopped {
        return;
    }
    let tail = streamer.finish();
    if !tail.is_empty() {
        emit(Ok(tail));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_of(job: Job, threaded: bool) -> MarkdownStream {
        MarkdownStream::start(job, PageSlot::default(), ErrorSlot::default(), threaded)
    }

    /// #395/#396: a producer that panics drops its sender exactly like one that
    /// finished, so reading the closed channel as a clean end of stream turned a
    /// backend bug into a silent empty document (an HTTP 200 with no body). The
    /// stream reports it as its own last item instead. The worker's panic
    /// message still goes to stderr — that is the noise this test prints.
    #[test]
    fn a_panicking_producer_ends_the_stream_with_an_error() {
        let mut stream = stream_of(
            Box::new(|emit| {
                assert!(emit(Ok("a chunk".into())));
                panic!("a backend bug");
            }),
            true,
        );
        assert_eq!(stream.next().unwrap().unwrap(), "a chunk");
        let err = stream
            .next()
            .expect("the panic is reported, not swallowed")
            .expect_err("as an error");
        assert!(matches!(err, ConversionError::Panic(_)), "got {err}");
        assert!(
            stream.next().is_none(),
            "the stream ends after reporting the panic"
        );
    }

    /// The ordinary end of a stream stays a plain `None`.
    #[test]
    fn a_finished_producer_just_ends() {
        let mut stream = stream_of(
            Box::new(|emit| {
                emit(Ok("only chunk".into()));
            }),
            true,
        );
        assert_eq!(stream.next().unwrap().unwrap(), "only chunk");
        assert!(stream.next().is_none());
    }

    /// A consumer that drops the stream stops the worker: its next send is
    /// refused, and `Drop` has joined it by the time it returns.
    #[test]
    fn dropping_the_stream_stops_the_worker() {
        let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stopped.clone();
        let mut stream = stream_of(
            Box::new(move |emit| {
                while emit(Ok("chunk".into())) {}
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
            true,
        );
        assert_eq!(stream.next().unwrap().unwrap(), "chunk");
        drop(stream);
        assert!(stopped.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// The thread-less feed (#1429, wasm32): nothing runs until the first
    /// read, then every item comes out in order — more of them than the
    /// worker's channel holds, since nothing is there to block on.
    #[test]
    fn without_a_worker_the_conversion_runs_on_the_first_read() {
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran.clone();
        let count = CHANNEL_DEPTH * 3;
        let mut stream = stream_of(
            Box::new(move |emit| {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                for i in 0..count {
                    assert!(emit(Ok(i.to_string())));
                }
                emit(Err(ConversionError::Streaming("the end".into())));
            }),
            false,
        );
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        for i in 0..count {
            assert_eq!(stream.next().unwrap().unwrap(), i.to_string());
        }
        assert!(stream.next().unwrap().is_err());
        assert!(stream.next().is_none());
        assert!(stream.next().is_none());
    }

    /// Both feeds produce the buffered Markdown, byte for byte, for a
    /// declarative input — the build without `pdf` has this path alone.
    #[test]
    fn a_declarative_stream_matches_the_buffered_markdown() {
        let source = || {
            SourceDocument::from_bytes(
                "a.md",
                crate::InputFormat::Md,
                b"# Title\n\nSome *text*.\n".to_vec(),
            )
        };
        let converter = DocumentConverter::new();
        let buffered = converter
            .convert(source())
            .unwrap()
            .document
            .export_to_markdown();
        for threaded in [true, false] {
            let (converter, source) = (converter.clone(), source());
            let pages = PageSlot::default();
            let slot = pages.clone();
            let job: Job = Box::new(move |emit| {
                produce(
                    converter,
                    source,
                    &MarkdownExportOptions::default(),
                    emit,
                    &slot,
                    &ErrorSlot::default(),
                )
            });
            let streamed: String =
                MarkdownStream::start(job, pages, ErrorSlot::default(), threaded)
                    .map(Result::unwrap)
                    .collect();
            assert_eq!(streamed, buffered, "threaded: {threaded}");
        }
        let streamed: String = converter
            .convert_streaming(source())
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(streamed, buffered);
    }

    /// #1591: a conversion that lost something says so on the stream too —
    /// the CLI's default Markdown path printed a workbook without one of its
    /// sheets and not a word. Here a page past the DOM depth cap.
    #[test]
    fn the_stream_reports_what_the_conversion_survived() {
        let source = |depth: usize| {
            let html = format!(
                "{}<p>x</p>{}",
                "<div>".repeat(depth),
                "</div>".repeat(depth)
            );
            SourceDocument::from_bytes("d.html", crate::InputFormat::Html, html.into_bytes())
        };
        let converter = DocumentConverter::new();
        for (depth, reported) in [(3, 0), (2_500, 1)] {
            let mut stream = converter.convert_streaming(source(depth)).unwrap();
            assert!(stream.by_ref().all(|chunk| chunk.is_ok()));
            let said: Vec<String> = stream.errors().iter().map(|e| e.describe()).collect();
            assert_eq!(said.len(), reported, "{said:?}");
            let converted = converter.convert(source(depth)).unwrap().errors;
            let converted: Vec<String> = converted.iter().map(|e| e.describe()).collect();
            assert_eq!(said, converted);
        }
    }
}
