//! Scanned-page assembly facade for the browser build (#157 stage 2).
//!
//! The native `Worker::process` chain, re-exposed without the `ml` feature so
//! `docling-wasm` can run it around JS-delegated inference: refine the raw
//! layout detections exactly like the native pipeline, then assemble the page
//! with the geometric table fallback (the lite profile — TableFormer is
//! stage 3) and no enrichments. One shared implementation, one behavior.

use docling_core::{DoclingDocument, Node};

/// One assembled page: its nodes and `(anchor, href)` hyperlink pairs.
#[doc(hidden)]
pub type AssembledPage = (Vec<Node>, Vec<(String, String)>);

use crate::layout::{label_threshold, Region};
use crate::pdfium_backend::{PdfPage, TextCell};

/// The native worker's region refinement before OCR, in its order: per-label
/// score thresholds → full-page picture drop → same-label picture dedup →
/// overlap resolution → orphan text regions for detector-missed cells →
/// false-picture drops → contained-regular drops → heading-body footers → and,
/// on a page without a text layer (`cells` empty: a scan, OCR'd region by
/// region), the merge of regular regions over the same ink, so no line is
/// recognized twice. The first step of [`crate::page_plan::PagePlan`].
pub(crate) fn refine_before_ocr(
    mut regions: Vec<Region>,
    cells: &[TextCell],
    page_w: f32,
    page_h: f32,
) -> Vec<Region> {
    // docling's LayoutPostprocessor drops each detection below its label's
    // confidence threshold (stricter than the 0.3 base the predictor keeps),
    // before any overlap resolution. This removes the low-confidence tables /
    // pictures / list-items that otherwise double-emit or mis-classify.
    regions.retain(|r| r.score >= label_threshold(r.label));
    // docling's full-page picture filter and same-label picture dedup run on
    // the thresholded detections, before overlap resolution: a picture that
    // is the whole page goes (its text reads out as text), and a figure
    // proposed both whole and as sub-panels collapses to one box.
    crate::assemble::drop_full_page_pictures(&mut regions, page_w, page_h);
    crate::assemble::dedup_pictures(&mut regions);
    let mut regions = crate::assemble::resolve(regions);
    // Text the detector missed becomes orphan text regions (docling parity).
    crate::assemble::add_orphan_regions(&mut regions, cells);
    // Phantom empty low-confidence picture boxes go (docling parity).
    crate::assemble::drop_false_pictures(&mut regions, cells, page_w, page_h);
    // A regular region fully inside a surviving table/index/picture is that
    // special's child (a cell / in-figure label), not a separate block —
    // removed so it isn't emitted twice (docling parity).
    crate::assemble::drop_contained_regulars(&mut regions);
    // A one-line paragraph in the bottom margin under a body-less heading is
    // that heading's text, not furniture (deliberate deviation).
    crate::assemble::reclaim_heading_body_footers(&mut regions, page_w);
    // Region-scoped OCR recognizes each region's crop, so two regular regions
    // over the same ink would read it twice — a low-score paragraph box over
    // the high-score line boxes `resolve` keeps. Collapse such groups to one
    // region first; a digital page resolves the same overlap through cell
    // ownership in `fit_regions_to_cells` and needs nothing here.
    if cells.is_empty() {
        crate::assemble::merge_overlapping_regulars(&mut regions);
    }
    regions
}

/// The region refinement alone, for a page that is assembled without OCR: the
/// native worker's chain before its OCR, then the text-panel recovery and the
/// fit of the regions to their cells (both no-ops without cells).
///
/// A program that also runs OCR wants [`crate::page_plan::PagePlan`], which
/// does this and says what to read, in the worker's order (#1624).
///
/// `cells` is the page's text-cell set.
pub fn refine_regions(
    regions: Vec<Region>,
    cells: &[TextCell],
    page_w: f32,
    page_h: f32,
) -> Vec<Region> {
    let mut regions = refine_before_ocr(regions, cells, page_w, page_h);
    // A "picture" that is really a colored text panel reads out as paragraphs
    // instead of shipping as pixels.
    crate::assemble::recover_text_panels(&mut regions, cells);
    crate::assemble::fit_regions_to_cells(&mut regions, cells);
    regions
}

/// Drop text regions that would read the same cells twice.
///
/// The layout model can emit overlapping detections — typically one region
/// covering a whole block *and* smaller ones covering its parts, when the
/// raster is noisier than the model likes (the browser's pdf.js render, where
/// this was observed as a paragraph printed twice; pdfium's render of the same
/// page did not trigger it). Assembly assigns each region the cells >50%
/// inside it without consuming them, so every such overlap duplicates text.
///
/// The rule is deliberately narrow: a *text-like* region is dropped only when
/// every cell it claims is also claimed by one *single* other region — i.e. it
/// is a strict re-reader of part of a larger region. The larger region
/// survives, which is also what the native raster produces on the observed
/// page (one merged paragraph). Ties (two regions claiming identical sets)
/// keep the higher-scoring one.
pub fn drop_duplicate_text_claims(regions: Vec<Region>, cells: &[TextCell]) -> Vec<Region> {
    let claimed: Vec<Vec<usize>> = regions
        .iter()
        .map(|r| {
            cells
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    let ca = ((c.r - c.l) * (c.b - c.t)).max(1.0);
                    let iw = (c.r.min(r.r) - c.l.max(r.l)).max(0.0);
                    let ih = (c.b.min(r.b) - c.t.max(r.t)).max(0.0);
                    iw * ih / ca > 0.5
                })
                .map(|(i, _)| i)
                .collect()
        })
        .collect();
    let text_like = |label: &str| matches!(label, "text" | "list_item" | "section_header");
    let mut drop = vec![false; regions.len()];
    for a in 0..regions.len() {
        if !text_like(regions[a].label) || claimed[a].is_empty() {
            continue;
        }
        for b in 0..regions.len() {
            if a == b || drop[b] || !text_like(regions[b].label) {
                continue;
            }
            let subset = claimed[a].iter().all(|i| claimed[b].contains(i));
            if !subset {
                continue;
            }
            // Identical sets: keep the higher score (stable on ties by index).
            let identical = claimed[a].len() == claimed[b].len();
            if identical && (regions[a].score, b) > (regions[b].score, a) {
                continue;
            }
            drop[a] = true;
            break;
        }
    }
    regions
        .into_iter()
        .zip(drop)
        .filter(|(_, d)| !d)
        .map(|(r, _)| r)
        .collect()
}

/// Assemble one refined page — geometric tables (no TableFormer), no
/// enrichments — into its nodes and hyperlink pairs.
pub fn assemble_page(page: &PdfPage, regions: Vec<Region>) -> AssembledPage {
    assemble_page_with_tables(page, regions, vec![None; 0].into_iter().collect())
}

/// Like [`assemble_page`] but with pre-computed table rows per region:
/// `table_rows[i] = Some(rows)` for a table region whose structure the browser
/// TableFormer path (#157 stage 3) resolved, `None` for the geometric fallback.
/// An empty `table_rows` means "all geometric" (what [`assemble_page`] passes).
/// Same assembly as the native pipeline.
pub fn assemble_page_with_tables(
    page: &PdfPage,
    regions: Vec<Region>,
    mut table_rows: Vec<Option<crate::tf_core::TableGrid>>,
) -> AssembledPage {
    table_rows.resize(regions.len(), None);
    let enrich = vec![None; regions.len()];
    crate::assemble::assemble_page(page, regions, &table_rows, &enrich, None)
}

/// Stitch per-page results into a document: cross-page paragraph
/// continuations merge exactly like the native pipeline's final pass.
pub fn finish_document(name: &str, pages: Vec<AssembledPage>) -> DoclingDocument {
    let mut doc = DoclingDocument::new(name);
    for (i, (mut nodes, links)) in pages.into_iter().enumerate() {
        crate::assemble::stamp_page_no(&mut nodes, i + 1);
        doc.nodes_mut().extend(nodes);
        doc.links.extend(links);
    }
    crate::assemble::merge_continuations(
        doc.nodes_mut(),
        crate::assemble::Continuations::AcrossPages,
    );
    doc
}

#[cfg(test)]
mod duplicate_claims {
    use crate::layout::Region;
    use crate::pdfium_backend::TextCell;

    fn cell(l: f32, t: f32, r: f32, b: f32) -> TextCell {
        TextCell {
            text: "x".into(),
            l,
            t,
            r,
            b,
        }
    }
    fn region(label: &'static str, score: f32, l: f32, t: f32, r: f32, b: f32) -> Region {
        Region {
            label,
            score,
            l,
            t,
            r,
            b,
        }
    }

    /// The observed browser failure: the model detects a block *and* its two
    /// halves, so both halves re-read cells the block already claims and a
    /// paragraph prints twice. The parts must go, the block must stay — that
    /// matches what the native raster produced (one merged paragraph).
    #[test]
    fn part_regions_of_a_block_are_dropped() {
        let cells = vec![cell(10.0, 10.0, 90.0, 20.0), cell(10.0, 30.0, 90.0, 40.0)];
        let regions = vec![
            region("text", 0.9, 5.0, 5.0, 95.0, 45.0),  // the block
            region("text", 0.8, 5.0, 5.0, 95.0, 25.0),  // its top half
            region("text", 0.8, 5.0, 25.0, 95.0, 45.0), // its bottom half
        ];
        let kept = super::drop_duplicate_text_claims(regions, &cells);
        assert_eq!(kept.len(), 1, "kept: {kept:?}");
        assert_eq!((kept[0].t, kept[0].b), (5.0, 45.0), "the block survives");
    }

    /// Disjoint regions — the normal page shape — are untouched, and so are
    /// non-text labels even when they overlap text (a table region legitimately
    /// contains the same cells its caption/text neighbours touch).
    #[test]
    fn disjoint_and_non_text_regions_are_kept() {
        let cells = vec![cell(10.0, 10.0, 90.0, 20.0), cell(10.0, 50.0, 90.0, 60.0)];
        let regions = vec![
            region("text", 0.9, 5.0, 5.0, 95.0, 25.0),
            region("text", 0.9, 5.0, 45.0, 95.0, 65.0),
            region("table", 0.9, 5.0, 5.0, 95.0, 65.0), // overlaps both, not text
        ];
        assert_eq!(super::drop_duplicate_text_claims(regions, &cells).len(), 3);
    }

    /// Two identical claims keep exactly one — the higher score.
    #[test]
    fn identical_claims_keep_the_higher_score() {
        let cells = vec![cell(10.0, 10.0, 90.0, 20.0)];
        let regions = vec![
            region("text", 0.7, 5.0, 5.0, 95.0, 25.0),
            region("text", 0.9, 6.0, 6.0, 94.0, 24.0),
        ];
        let kept = super::drop_duplicate_text_claims(regions, &cells);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].score, 0.9);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(label: &'static str, score: f32, l: f32, t: f32, r: f32, b: f32) -> Region {
        Region {
            label,
            score,
            l,
            t,
            r,
            b,
        }
    }

    /// #1624: a scan (no cells) with a low-score paragraph box over the
    /// three line boxes `resolve` keeps — the native worker merges them
    /// before its region OCR, so each line is read once; `refine_regions`
    /// kept all four.
    #[test]
    fn a_scan_merges_a_block_over_its_lines() {
        let regions = vec![
            region("text", 0.84, 60.0, 186.0, 270.0, 198.0),
            region("text", 0.80, 60.0, 160.0, 294.0, 172.0),
            region("text", 0.79, 59.0, 107.0, 272.0, 119.0),
            region("text", 0.52, 59.0, 107.0, 295.0, 200.0),
        ];
        let refined = refine_regions(regions, &[], 595.0, 842.0);
        assert_eq!(refined.len(), 1, "{refined:?}");
        let r = &refined[0];
        assert_eq!((r.l, r.t, r.r, r.b), (59.0, 107.0, 295.0, 200.0));
    }

    /// #1624: a figure proposed whole and as a sub-panel collapses to one
    /// picture before resolution, as `dedup_pictures` does in the worker.
    #[test]
    fn a_figure_and_its_panel_collapse() {
        let whole = region("picture", 0.80, 100.0, 100.0, 400.0, 400.0);
        let panel = region("picture", 0.85, 100.0, 100.0, 250.0, 250.0);
        let mut native = vec![whole.clone(), panel.clone()];
        crate::assemble::dedup_pictures(&mut native);
        let refined = refine_regions(vec![whole, panel], &[], 595.0, 842.0);
        let pictures: Vec<_> = refined.iter().filter(|r| r.label == "picture").collect();
        assert_eq!(pictures.len(), native.len(), "{refined:?}");
        assert_eq!(pictures.len(), 1);
    }
}
