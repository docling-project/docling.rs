//! Fuzzes standalone image decoding, DPI/EXIF parsing, HEIF (`heifer`), `fast_image_resize`
//! (CatmullRom + Bilinear), and `ocr_prep` using the default limits from `crates/docling-pdf/src/lib.rs`
//! (`30_000` px per side, `256 MiB` alloc cap). Raw payload (no selector byte).

#![no_main]

use std::io::Cursor;

use docling_fuzz::MAX_INPUT_BYTES;
use fast_image_resize as fir;
use image::{ImageDecoder, ImageReader};
use libfuzzer_sys::{fuzz_target, Corpus};

/// Exact default limits from `crates/docling-pdf/src/lib.rs` (`DOCLING_RS_MAX_IMAGE_PIXELS` unset).
const DEFAULT_MAX_IMAGE_SIDE: u32 = 30_000;
const DEFAULT_MAX_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
/// Per-input pixel bounds so valid huge images stay within libFuzzer's `-timeout=5` under ASan.
const FUZZ_RESIZE_MAX_PIXELS: u64 = 4_000_000;
const FUZZ_OCR_PREP_MAX_PIXELS: u64 = 500_000;

fuzz_target!(|data: &[u8]| -> Corpus {
    if data.is_empty() || data.len() > MAX_INPUT_BYTES {
        return Corpus::Reject;
    }
    fuzz_standalone_image(data);
    Corpus::Keep
});

fn fuzz_standalone_image(payload: &[u8]) {
    // 1. Header DPI / EXIF resolution parser (`docling_core::image_dpi`).
    let _ = docling_core::image_dpi::resolution(payload);

    // 2. HEIC/HEIF check with the exact default per-side pixel cap.
    if docling_pdf::is_heif(payload) {
        let _ = docling_pdf::heif::decode(payload, DEFAULT_MAX_IMAGE_SIDE);
        return;
    }

    // 3. Mirror `docling_pdf::decode_image_with_max_side` with exact default limits
    // (exercises `image`, `moxcms` ICC profiles, `tiff`, JPEG/PNG/GIF/BMP/WebP decoders).
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(DEFAULT_MAX_IMAGE_SIDE);
    limits.max_image_height = Some(DEFAULT_MAX_IMAGE_SIDE);
    limits.max_alloc = Some(DEFAULT_MAX_ALLOC_BYTES);

    let Ok(mut reader) = ImageReader::new(Cursor::new(payload)).with_guessed_format() else {
        return;
    };
    reader.limits(limits.clone());
    let Ok(mut decoder) = reader.into_decoder() else {
        return;
    };
    if limits.reserve(decoder.total_bytes()).is_err() {
        return;
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let _ = decoder.icc_profile();
    let Ok(mut img) = image::DynamicImage::from_decoder(decoder) else {
        return;
    };
    img.apply_orientation(orientation);
    let rgb = docling_pdf::ocr_prep::flatten_onto_white(img);

    let (w, h) = (rgb.width(), rgb.height());
    let pixels = u64::from(w) * u64::from(h);
    if w == 0 || h == 0 || pixels > FUZZ_RESIZE_MAX_PIXELS {
        return;
    }

    // 4. Exercise `fast_image_resize` using the exact algorithms from
    // `pdfium_backend::fast_downscale` (CatmullRom) and `ocr_det` (Bilinear).
    if let Ok(src) = fir::images::ImageRef::new(w, h, rgb.as_raw(), fir::PixelType::U8x3) {
        let mut resizer = fir::Resizer::new();

        let (dw, dh) = (
            (w.saturating_mul(2) / 3).clamp(1, 640),
            (h.saturating_mul(2) / 3).clamp(1, 640),
        );
        let mut dst_cr = fir::images::Image::new(dw, dh, fir::PixelType::U8x3);
        let _ = resizer.resize(
            &src,
            &mut dst_cr,
            &fir::ResizeOptions::new()
                .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::CatmullRom)),
        );

        let (bw, bh) = (w.min(320), h.min(320));
        let mut dst_bl = fir::images::Image::new(bw, bh, fir::PixelType::U8x3);
        let _ = resizer.resize(
            &src,
            &mut dst_bl,
            &fir::ResizeOptions::new()
                .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Bilinear)),
        );
    }

    // 5. Exercise `ocr_prep` line segmentation / polarity normalization on modest images.
    if pixels <= FUZZ_OCR_PREP_MAX_PIXELS {
        let norm = docling_pdf::ocr_prep::normalize_polarity(rgb);
        let _ = docling_pdf::ocr_prep::prep_page_lines(&norm);
    }
}
