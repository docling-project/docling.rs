//! Bounds on what a PDF's own values may make the reader allocate or loop
//! over.
//!
//! A PDF is small text around compressed streams, and a few bytes of either
//! can ask for work out of all proportion to the file: a Flate stream that
//! inflates a thousandfold, a `/W [0 4294967295 500]` width range, a
//! `bfrange` over the whole code space, a Form XObject that draws ten more
//! which each draw ten more. The renderer and the scan rasterizer have had an
//! operator budget from the start; the text parser — which every PDF goes
//! through, before any page deadline is looked at — had none of these, and
//! `docs/SECURITY.md` puts all four in scope.
//!
//! The defaults sit far above what real documents do — the busiest page of
//! the test corpus runs 29 thousand operators through 224 forms, against
//! budgets of ten million and two hundred thousand — so hitting one means
//! the input is hostile or broken; the reader then keeps what it has, warns
//! once, and goes on: degradation, never a failure of the whole document.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use docling_core::env;

const MIB: usize = 1024 * 1024;

fn megabytes(key: &str, default: usize) -> usize {
    match env::parse::<usize>(key) {
        // `0` lifts the bound.
        Some(0) => usize::MAX,
        Some(mb) => mb.saturating_mul(MIB),
        None => default * MIB,
    }
}

/// The most one stream may decode to — an image's samples, a font program,
/// an ICC profile, an object stream at load: 512 MiB
/// (`DOCLING_RS_PDF_MAX_STREAM_MB`; `0` = unbounded). A 1200 dpi A4 page of
/// uncompressed RGB is 417 MiB.
pub(crate) fn max_stream_bytes() -> usize {
    static M: OnceLock<usize> = OnceLock::new();
    *M.get_or_init(|| megabytes("DOCLING_RS_PDF_MAX_STREAM_MB", 512))
}

/// The most a page's content streams together, or one Form XObject / Type 3
/// glyph / pattern, may decode to: 128 MiB (`DOCLING_RS_PDF_MAX_CONTENT_MB`;
/// `0` = unbounded). Tighter than [`max_stream_bytes`] because content is
/// parsed into operators, several times its size in memory.
pub(crate) fn max_content_bytes() -> usize {
    static M: OnceLock<usize> = OnceLock::new();
    *M.get_or_init(|| megabytes("DOCLING_RS_PDF_MAX_CONTENT_MB", 128).min(max_stream_bytes()))
}

/// The operators the text parser runs for one page, its Form XObjects
/// included: 10 000 000 (`DOCLING_RS_PDF_MAX_PAGE_OPS`; `0` = unbounded).
/// What stops a form tree that fans out at every level — depth 8 alone
/// allowed fan-out⁸ invocations.
pub(crate) fn max_page_ops() -> u64 {
    static M: OnceLock<u64> = OnceLock::new();
    *M.get_or_init(|| match env::parse::<u64>("DOCLING_RS_PDF_MAX_PAGE_OPS") {
        Some(0) => u64::MAX,
        Some(n) => n,
        None => 10_000_000,
    })
}

/// Form XObject invocations per page. Each one resolves its resources before
/// its first operator, so the operator budget alone does not bound them.
pub(crate) const MAX_PAGE_FORMS: u32 = 200_000;

/// Glyphs kept for one page: a short form shown ten million times is few
/// operators and a great many glyphs.
pub(crate) const MAX_PAGE_GLYPHS: usize = 2_000_000;

/// The largest CID (ISO 32000-1 §9.7.4: a CID is at most 65 535), which
/// bounds a `/W` range whatever it declares.
pub(crate) const MAX_CID: u32 = 0xFFFF;

/// A stream's decoded bytes under [`max_stream_bytes`] — what every
/// `decompressed_content()` of the crate goes through.
pub(crate) trait BoundedStream {
    fn decoded(&self) -> lopdf::Result<Vec<u8>>;
}

impl BoundedStream for lopdf::Stream {
    fn decoded(&self) -> lopdf::Result<Vec<u8>> {
        let decoded = self.decompressed_content_with_limit(max_stream_bytes());
        if is_over_limit(&decoded) {
            warn_stream();
        }
        decoded
    }
}

/// lopdf's load options under the stream bound: the object and
/// cross-reference streams the load itself inflates. An object stream past
/// it is skipped, as a damaged one is.
pub(crate) fn load_options(password: Option<&str>) -> lopdf::LoadOptions {
    lopdf::LoadOptions {
        password: password.map(str::to_string),
        max_decompressed_size: Some(max_stream_bytes()),
        ..lopdf::LoadOptions::default()
    }
}

/// `Document::load_mem` under [`load_options`].
pub(crate) fn load(bytes: &[u8]) -> lopdf::Result<lopdf::Document> {
    lopdf::Document::load_mem_with_options(bytes, load_options(None))
}

/// Whether a decode failed on its size bound (as opposed to a damaged or
/// unsupported stream, which callers treat differently).
pub(crate) fn is_over_limit<T>(result: &lopdf::Result<T>) -> bool {
    matches!(
        result,
        Err(lopdf::Error::Decompress(
            lopdf::DecompressError::MemoryLimitExceeded { .. }
        ))
    )
}

fn once(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::Relaxed)
}

/// A stream was left unread for its size — said once per process, the limit
/// being a property of the deployment rather than of one page.
pub(crate) fn warn_stream() {
    static SAID: AtomicBool = AtomicBool::new(false);
    if once(&SAID) {
        eprintln!(
            "docling: warning: a PDF stream decodes to more than the limit and was not read \
             (DOCLING_RS_PDF_MAX_STREAM_MB / DOCLING_RS_PDF_MAX_CONTENT_MB)"
        );
    }
}

/// A page's text was cut off at one of the per-page budgets.
pub(crate) fn warn_page(what: &str) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if once(&SAID) {
        eprintln!(
            "docling: warning: a PDF page exceeds {what}; the rest of its content was not read \
             (DOCLING_RS_PDF_MAX_PAGE_OPS)"
        );
    }
}
