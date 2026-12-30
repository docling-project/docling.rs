//! The page plan's pure decisions (#1624): which layout regions of a page
//! with a text layer the OCR reads, and the rectangle the text detector
//! reads around each — the steps of `Worker::prepare_page` that sit between
//! the models and need none of them.
//!
//! Public under `ocr-prep` (without `ml`) so a program that runs the ONNX
//! models itself — `docling-wasm`, a host with its own inference runtime —
//! takes the native worker's decisions instead of a copy of them, which
//! drifts silently when the worker changes. The worker calls these very
//! functions. Hidden from the docs and outside any stability promise: like
//! the rest of the `ocr-prep` surface (`scanned`, `assemble`), it may change
//! in any 2.x release (#1437 — pin an exact version).
//!
//! The region-refinement chain itself is [`crate::scanned::refine_regions`];
//! the merge of a table's native words with its OCR lines is
//! [`uncovered`] / [`words_and_ocr_cells`] (docling's `_uncovered` /
//! `_words_and_ocr_cells`).

use crate::assemble;
use crate::layout::Region;
use crate::ocr_prep;
use crate::pdfium_backend::TextCell;

pub use crate::table_tokens::{uncovered, words_and_ocr_cells};

/// The layout regions of a page with a text layer that no programmatic text
/// touches — docling's "clusters without any visible programmatic text"
/// (`_find_pdf_aware_layout_ocr_rects`: any text cell intersecting the
/// cluster counts), so their text, if any, is drawn as outlines (#931).
/// Text, furniture and table regions only: pictures have their own pass.
/// Furniture is relabeled `text`, the label region OCR reads.
pub fn text_less_regions(regions: &[Region], cells: &[TextCell]) -> Vec<Region> {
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
        .map(|r| Region {
            label: match r.label {
                "page_header" | "page_footer" => "text",
                l => l,
            },
            ..r.clone()
        })
        .collect()
}

/// docling's `THIN_SHAPE_LINE_HEIGHTS`: a band no thicker than this many
/// text lines is accounted for by any text on it.
pub const THIN_BAND_LINES: f32 = 2.0;
/// docling's `TEXT_BACKED_MIN_COVERAGE`: a thicker area is accounted for
/// when text covers this share of it.
pub const TEXT_BACKED_MIN_COVERAGE: f32 = 0.1;
/// The share of a region a bitmap must cover for [`bitmap_regions`] to OCR
/// it.
pub const BITMAP_REGION_COVER: f32 = 0.5;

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
pub fn bitmap_regions(regions: &[Region], cells: &[TextCell], bitmaps: &[[f32; 4]]) -> Vec<Region> {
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
        .map(|r| Region {
            label: match r.label {
                "page_header" | "page_footer" => "text",
                l => l,
            },
            ..r.clone()
        })
        .collect()
}
/// The detector's rectangle around a region to OCR, in the pixels of an
/// OCR input at `scale` px/pt: the region grown by half its height, clamped
/// to 4–24 pt, so the DB net keeps its context at the edges (#945 — a page
/// with a text layer detects on these crops, not on the whole page).
/// `(left, top, right, bottom)`, clipped at zero on the top-left; the
/// detector clips the rest to the image.
pub fn detector_rect(region: &Region, scale: f32) -> (u32, u32, u32, u32) {
    let m = (0.5 * (region.b - region.t)).clamp(4.0, 24.0) * scale;
    (
        ((region.l * scale - m).max(0.0)) as u32,
        ((region.t * scale - m).max(0.0)) as u32,
        (region.r * scale + m).ceil() as u32,
        (region.b * scale + m).ceil() as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
