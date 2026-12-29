//! Fuzzes the pure-Rust PDF page renderer, HEIC/HEIF decoder (`heifer`), and
//! PDF `walk_pages` bitmap rendering path.
//! Selector byte: `0` = `PdfDocument::open` + `render_pages(page 1, scale 0.5)`,
//! `1` = `heif::decode(max_side = 512)`, `2` = `pdfium_backend::walk_pages(page 1)`.

#![no_main]

use docling_fuzz::byte_reader::ByteReader;
use docling_fuzz::MAX_INPUT_BYTES;
use libfuzzer_sys::{fuzz_target, Corpus};

fuzz_target!(|data: &[u8]| -> Corpus {
    if data.len() < 2 || data.len() > MAX_INPUT_BYTES {
        return Corpus::Reject;
    }
    let mut reader = ByteReader::new(data);
    let mode = reader.select(3);
    let payload = reader.remaining();
    if payload.is_empty() {
        return Corpus::Reject;
    }

    match mode {
        0 => {
            // Pure-Rust PDF page renderer (Type1/CFF/skrifa/hayro-jbig2/hayro-jpeg2000).
            // Cap to page 1 at modest scale so single-page fuzzing executes rapidly.
            let _ = docling_pdf::PdfDocument::open(payload, None);
            let _ = docling_pdf::render_pages(payload, None, Some((1, 1)), 0.5);
        }
        1 => {
            // Pure-Rust HEIC/HEIF codec (heifer).
            let _ = docling_pdf::is_heif(payload);
            let _ = docling_pdf::heif::decode(payload, 512);
        }
        _ => fuzz_pdf_walk_pages(payload),
    }
    Corpus::Keep
});

fn fuzz_pdf_walk_pages(payload: &[u8]) {
    // Exercise the default PDF page walk including `fast_downscale` (`fast_image_resize`) on page 1.
    let _ = docling_pdf::pdfium_backend::walk_pages::<docling_pdf::PdfError, _>(
        payload,
        None,
        true,
        docling_pdf::pdfium_backend::TextLayer::Read,
        Some((1, 1)),
        docling_pdf::pdfium_backend::BitmapRender::Eager,
        docling_pdf::pdfium_backend::TextOptions::from_env(),
        |_idx, _total, mut page| {
            let _ = page.resolve_image();
            Ok(())
        },
    );
}
