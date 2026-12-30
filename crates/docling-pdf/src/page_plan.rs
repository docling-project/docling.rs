//! The OCR plan of a page, written once (#1624): which passes read what, in
//! which order, and what their lines do to the page's regions and cells — the
//! part of `Worker::prepare_page` that sits between the models and needs none
//! of them.
//!
//! Public under `ocr-prep` (without `ml`) so a program that runs the ONNX
//! models itself — `docling-wasm`, a host with its own inference runtime —
//! follows the native worker's plan instead of a copy of it, which drifts
//! silently when the worker changes. The worker runs this very plan. Hidden
//! from the docs and outside any stability promise: like the rest of the
//! `ocr-prep` surface (`scanned`, `assemble`), it may change in any 2.x
//! release (#1437 — pin an exact version).
//!
//! [`PagePlan`] takes the raw layout detections and the page's text layer,
//! asks for one reading at a time and folds the answer in, because each pass
//! depends on what the previous one read (the detected lines nothing covers,
//! the pictures still without text, the tables inside a picture that stayed
//! one):
//!
//! ```
//! # use docling_pdf::layout::Region;
//! # use docling_pdf::ocr_det::DetBox;
//! # use docling_pdf::page_plan::{Detect, PageInput, PagePlan, PlanOptions, Read};
//! # use docling_pdf::pdfium_backend::TextCell;
//! # let raw: Vec<Region> = Vec::new();
//! # let (cells, words): (Vec<TextCell>, Vec<TextCell>) = Default::default();
//! # let detect = |_: &Detect| -> Vec<DetBox> { Vec::new() };
//! # let recognize = |_: &Read| -> Vec<(TextCell, f32)> { Vec::new() };
//! let page = PageInput::new(612.0, 792.0, cells).word_cells(words);
//! let mut plan = PagePlan::new(raw, page, PlanOptions::default());
//! if let Some(what) = plan.detect() {
//!     let boxes = detect(&what); // the text detector, when there is one
//!     plan.detected(&boxes, 2.0); // in pixels, at 2 px per point
//! }
//! while let Some(read) = plan.next_read() {
//!     plan.lines_read(recognize(&read));
//! }
//! let page = plan.finish(); // final regions, cells and word cells
//! # assert!(page.scanned);
//! ```
//!
//! [`Read::prep`] cuts a reading's line crops, and [`ocr_input`] at
//! [`page_ocr_scale`] is the bitmap they are cut from. Before the plan, two
//! more of the worker's decisions: [`is_broken_text_layer`] (a page read as a scan
//! after all — hand the plan no cells) and [`LayoutRetry`] (a page the int8
//! layout model did badly on, detected again with the fp32 one).

use crate::assemble;
use crate::layout::{label_threshold, Region};
use crate::ocr_det::{self, DetBox};
use crate::ocr_prep::{self, LineBox, PrepLine};
use crate::pdfium_backend::TextCell;

pub use crate::broken_layer::is_broken_text_layer;
pub use crate::table_tokens::{uncovered, words_and_ocr_cells};

/// Whether more than half of the box `[l, t, r, b]` lies in `r` — the
/// containment every "has text" / "in a picture" test of the plan uses.
fn mostly_in([l, t, rr, b]: [f32; 4], r: &Region) -> bool {
    let area = ((rr - l) * (b - t)).max(1.0);
    let ix = (r.r.min(rr) - r.l.max(l)).max(0.0);
    let iy = (r.b.min(b) - r.t.max(t)).max(0.0);
    ix * iy / area > 0.5
}

/// Whether some text cell lies in `r`.
fn has_text(r: &Region, cells: &[TextCell]) -> bool {
    cells
        .iter()
        .any(|c| !c.text.trim().is_empty() && mostly_in([c.l, c.t, c.r, c.b], r))
}

/// Whether a caption sits right above or below `r` (within 25 pt).
fn captioned(r: &Region, regions: &[Region]) -> bool {
    regions.iter().any(|c| {
        c.label == "caption"
            && c.r.min(r.r) - c.l.max(r.l) > 0.0
            && ((c.t >= r.b && c.t - r.b <= 25.0) || (r.t >= c.b && r.t - c.b <= 25.0))
    })
}

/// docling's `bitmap_area_threshold`: the share of the page a picture must
/// cover for its bitmap to be OCR'd.
pub const PICTURE_READ_MIN_AREA: f32 = 0.05;

/// The pictures the plan reads although nothing says they hold text: python
/// docling OCRs the bitmap-covered areas of *every* page — even digital ones
/// — past [`PICTURE_READ_MIN_AREA`], and a figure that is really a text box
/// (terms and conditions exported as an image) has its words nowhere else.
/// Only pictures without text; relabeled `text`, the label region OCR reads.
/// On a digital page a captioned picture is left out: it can never demote to
/// a text panel (see [`assemble::recover_text_panels`]), so what is read in
/// it would be discarded.
pub fn unread_pictures(
    regions: &[Region],
    cells: &[TextCell],
    page_w: f32,
    page_h: f32,
    scanned: bool,
) -> Vec<Region> {
    let page_area = (page_w * page_h).max(1.0);
    regions
        .iter()
        .filter(|r| {
            r.label == "picture"
                && (r.r - r.l) * (r.b - r.t) / page_area >= PICTURE_READ_MIN_AREA
                && !has_text(r, cells)
                && (scanned || !captioned(r, regions))
        })
        .map(|r| Region {
            label: "text",
            ..r.clone()
        })
        .collect()
}

/// The text-less tables inside a picture of a digital page — a screenshot of
/// a table (2203's Figure 10): no text layer and no scanned-page OCR feeds
/// them, so the grid used to serialize empty and the whole element vanished.
/// docling OCRs bitmap-covered areas on every page kind and its table cluster
/// collects those cells.
pub fn picture_tables(regions: &[Region], cells: &[TextCell]) -> Vec<Region> {
    regions
        .iter()
        .filter(|t| {
            assemble::is_table_like(t.label)
                && !has_text(t, cells)
                && regions
                    .iter()
                    .any(|r| r.label == "picture" && mostly_in([t.l, t.t, t.r, t.b], r))
        })
        .cloned()
        .collect()
}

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

/// RapidOCR's longest side (`Global.max_side_len`, 2000): docling renders the
/// OCR input at `OcrOptions.scale` = 3 and RapidOCR then shrinks what exceeds
/// this before detecting and recognizing, so that is the resolution its
/// models actually see.
pub const RAPIDOCR_MAX_SIDE: f32 = 2000.0;

/// The px/pt the OCR reads a page at: the caller's `ocr_scale` when set; else,
/// for a standalone bitmap input — its own scale-1.0 page, a resolution the
/// pipeline did not choose — docling's rule (#570): three pixels per point
/// (`OcrOptions.scale`), shrunk so the longer side stays within RapidOCR's
/// 2000 px (a 754 × 1000 scanned form reads at 2.0; a 3000 px photo at 0.67,
/// as RapidOCR would downsample it). `None` for a rendered page (PDF, hOCR),
/// which keeps its own render — the 2.0 px/pt the conformance baselines are
/// pinned to. Measured on FUNSD at 1.0 / 2.0 / 3.0 px/pt: 0.825 / 0.856 /
/// 0.836 word recall — the recognizer likes its crops at the resolution
/// RapidOCR hands it, no more.
pub fn page_ocr_scale(ocr_scale: Option<f32>, width: f32, height: f32, scale: f32) -> Option<f32> {
    if ocr_scale.is_some() || scale != 1.0 {
        return ocr_scale;
    }
    let longest = width.max(height);
    if longest <= 0.0 {
        return None;
    }
    let s = 3.0f32.min(RAPIDOCR_MAX_SIDE / longest);
    ((s - 1.0).abs() > 1e-3).then_some(s)
}

/// The bitmap + px/pt scale the OCR reads (#254, docling#3877's
/// `OcrOptions.scale`): the page's own render unless `ocr_scale` asks for a
/// different resolution, where a PIL-bicubic resample of that render is built
/// once per page (cached in `cache`) and shared by every OCR pass. Resampling
/// — rather than a second native pdfium render — keeps one code path across
/// PDF, image, and hOCR inputs and leaves the layout/TableFormer pixels (and
/// with them the conformance baseline) untouched; the 144-dpi base render is
/// itself supersampled down from 216 dpi, so an upscaled OCR view loses
/// little against a native render.
pub fn ocr_input<'a>(
    cache: &'a mut Option<image::RgbImage>,
    image: &'a image::RgbImage,
    scale: f32,
    ocr_scale: Option<f32>,
) -> (&'a image::RgbImage, f32) {
    match ocr_scale {
        Some(s) if (s - scale).abs() > 1e-3 && image.width() > 1 => {
            let f = s / scale;
            let img = cache.get_or_insert_with(|| {
                let dw = ((image.width() as f32 * f).round() as u32).max(1);
                let dh = ((image.height() as f32 * f).round() as u32).max(1);
                crate::resample::pil_resize(image, dw, dh, crate::resample::PilFilter::Bicubic)
            });
            (img, s)
        }
        _ => (image, scale),
    }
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

/// A page as the plan takes it.
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct PageInput {
    /// Page size in points.
    pub width: f32,
    pub height: f32,
    /// The text layer's line cells, in page points. Empty = a scan: the page
    /// is read whole.
    pub cells: Vec<TextCell>,
    /// The text layer's word cells, TableFormer's tokens.
    pub word_cells: Vec<TextCell>,
    /// The page's image placements ([`crate::pdfium_backend::PdfPage::bitmaps`]).
    pub bitmaps: Vec<[f32; 4]>,
}

impl PageInput {
    /// A page of `width` × `height` points and its text-layer line cells
    /// (none on a scan).
    pub fn new(width: f32, height: f32, cells: Vec<TextCell>) -> Self {
        Self {
            width,
            height,
            cells,
            ..Self::default()
        }
    }

    /// The text layer's word cells ([`Self::word_cells`]).
    pub fn word_cells(mut self, words: Vec<TextCell>) -> Self {
        self.word_cells = words;
        self
    }

    /// The page's image placements ([`Self::bitmaps`]).
    pub fn bitmaps(mut self, bitmaps: Vec<[f32; 4]>) -> Self {
        self.bitmaps = bitmaps;
        self
    }
}

/// The conversion's options the plan depends on.
#[non_exhaustive]
#[derive(Debug, Clone, Copy)]
pub struct PlanOptions {
    /// Turn a picture that is really a dense text panel into paragraphs
    /// (default on; off = `no_text_panels`, #173).
    pub text_panels: bool,
    /// Whether table regions get a structure — the model's or the geometric
    /// one (default on). Off = docling's `do_table_structure=False`: their
    /// words are released as text once OCR has read them.
    pub table_structure: bool,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self {
            text_panels: true,
            table_structure: true,
        }
    }
}

impl PlanOptions {
    /// Set [`Self::text_panels`].
    pub fn text_panels(mut self, on: bool) -> Self {
        self.text_panels = on;
        self
    }

    /// Set [`Self::table_structure`].
    pub fn table_structure(mut self, on: bool) -> Self {
        self.table_structure = on;
        self
    }
}

/// What the text detector reads on a page ([`PagePlan::detect`]).
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum Detect {
    /// The whole page bitmap, a scan's, at the size
    /// [`ocr_det::scan_input_size`] budgets for it.
    Page,
    /// Only the surroundings of these regions — the crops
    /// [`ocr_det::region_inputs`] cuts for [`Self::rects`]. A page with a
    /// text layer has a caption's worth of lines to find, and the whole page
    /// at the 2000 px budget cost ~2.3 s and ~250 MB for them (#945).
    Regions(Vec<Region>),
}

impl Detect {
    /// The rectangles to detect in, in the pixels of an OCR input at `scale`
    /// px/pt ([`detector_rect`]); empty for [`Self::Page`].
    pub fn rects(&self, scale: f32) -> Vec<(u32, u32, u32, u32)> {
        match self {
            Self::Page => Vec::new(),
            Self::Regions(regions) => regions.iter().map(|r| detector_rect(r, scale)).collect(),
        }
    }
}

/// One of the plan's OCR passes.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    /// The lines of the page's text regions: all of them on a scan, those
    /// the text layer does not account for on a digital page.
    Regions,
    /// The words of the same regions' tables — [`Self::Regions`] skips table
    /// labels, and a table whose matcher gets no word dissolves (#173).
    TableWords,
    /// A scan's detected lines outside everything read so far (#429).
    DetectedLines,
    /// The big pictures without text ([`unread_pictures`]).
    Pictures,
    /// The words of a digital page's tables inside a picture
    /// ([`picture_tables`]).
    PictureTables,
}

impl Pass {
    /// Whether the pass reads word crops of table regions rather than line
    /// crops of text regions.
    pub fn is_words(self) -> bool {
        matches!(self, Self::TableWords | Self::PictureTables)
    }

    /// Whether the text detector's boxes are the crops (#570); the other
    /// passes cut theirs from the ink projection.
    pub fn uses_detected(self) -> bool {
        matches!(self, Self::Regions | Self::TableWords)
    }
}

/// One reading the plan asks for ([`PagePlan::next_read`]).
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct Read {
    pub pass: Pass,
    pub regions: Vec<Region>,
}

impl Read {
    /// The line (or word) crops of the reading, ready for the recognizer,
    /// with their boxes in page points. `img` is the OCR input at `scale`
    /// px/pt, `detected` the text detector's boxes on it (empty = none).
    pub fn prep(
        &self,
        img: &image::RgbImage,
        scale: f32,
        detected: &[DetBox],
    ) -> (Vec<LineBox>, Vec<PrepLine>) {
        let det = self.pass.uses_detected() && !detected.is_empty();
        match (self.pass.is_words(), det) {
            (false, false) => ocr_prep::prep_region_lines(img, &self.regions, scale),
            (false, true) => ocr_prep::prep_region_lines_det(img, &self.regions, scale, detected),
            (true, false) => ocr_prep::prep_table_words(img, &self.regions, scale),
            (true, true) => ocr_prep::prep_table_words_det(img, &self.regions, scale, detected),
        }
    }
}

/// What the plan made of a page ([`PagePlan::finish`]).
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct PlannedPage {
    /// The final regions, fitted to their cells: what the table structure
    /// model and the assembly take.
    pub regions: Vec<Region>,
    /// The text layer's line cells with the OCR's merged in.
    pub cells: Vec<TextCell>,
    /// The table matcher's tokens, likewise.
    pub word_cells: Vec<TextCell>,
    /// The OCR lines that count toward the page's OCR confidence, in reading
    /// order: all that joined [`Self::cells`] but a digital page's
    /// speculative picture lines.
    pub ocr_lines: Vec<(TextCell, f32)>,
    /// The table regions released as text ([`PlanOptions::table_structure`]
    /// off).
    pub released_tables: Vec<Region>,
    /// The page had no text layer and was read whole.
    pub scanned: bool,
}

/// The next step of a [`PagePlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Read(Pass),
    Done,
}

/// The OCR plan of one page; see the [module docs](self).
///
/// A reading the host cannot do is one it answers with no lines — or not at
/// all: [`finish`](Self::finish) takes every reading left as empty, so a host
/// without a recognizer calls it right away and the page keeps its regions.
#[derive(Debug)]
pub struct PagePlan {
    opts: PlanOptions,
    width: f32,
    height: f32,
    scanned: bool,
    regions: Vec<Region>,
    cells: Vec<TextCell>,
    word_cells: Vec<TextCell>,
    /// A digital page's regions the text layer does not account for, and the
    /// text layer as it was before any OCR cell joined it.
    unread: Vec<Region>,
    native: Vec<TextCell>,
    /// A scan's detected lines, and the px/pt they are measured in.
    detected: Vec<DetBox>,
    det_scale: f32,
    /// The lines [`Pass::DetectedLines`] and [`Pass::Pictures`] added.
    det_cells: Vec<TextCell>,
    pic_cells: Vec<TextCell>,
    ocr_lines: Vec<(TextCell, f32)>,
    step: Step,
    /// The pass handed out and not answered yet.
    pending: Option<Pass>,
}

impl PagePlan {
    /// The plan of a page from the layout model's raw detections: refines the
    /// regions ([`crate::scanned`]'s chain) and settles what a digital page
    /// has to read.
    pub fn new(raw: Vec<Region>, page: PageInput, opts: PlanOptions) -> Self {
        let PageInput {
            width,
            height,
            cells,
            word_cells,
            bitmaps,
        } = page;
        let scanned = cells.is_empty();
        let regions = crate::scanned::refine_before_ocr(raw, &cells, width, height);
        // A page with a text layer can still draw part of its text as vector
        // outlines (`gs -dNoOutputFonts`, flattened print PDFs): the layout
        // model finds the paragraph, the text layer holds nothing there, and
        // the region dropped empty — one native `Page 1` footer was enough
        // to switch the page's OCR off (#931). docling's default
        // `pdf_aware_layout_regions` OCRs every layout cluster without any
        // programmatic text in it (`_find_pdf_aware_layout_ocr_rects`), and
        // the clusters over a bitmap (#999).
        let mut unread = Vec::new();
        if !scanned {
            unread = text_less_regions(&regions, &cells);
            unread.extend(bitmap_regions(&regions, &cells, &bitmaps));
        }
        let native = match unread.is_empty() {
            true => Vec::new(),
            false => cells.clone(),
        };
        Self {
            opts,
            width,
            height,
            scanned,
            regions,
            cells,
            word_cells,
            unread,
            native,
            detected: Vec::new(),
            det_scale: 1.0,
            det_cells: Vec::new(),
            pic_cells: Vec::new(),
            ocr_lines: Vec::new(),
            step: Step::Read(Pass::Regions),
            pending: None,
        }
    }

    /// Whether the page has no text layer and is read whole.
    pub fn scanned(&self) -> bool {
        self.scanned
    }

    /// The regions as they stand — refined, and final up to the fit to their
    /// cells once [`next_read`](Self::next_read) returned `None`.
    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    /// What the text detector should read, `None` when the page needs no
    /// detection. Ask before the first [`next_read`](Self::next_read), hand
    /// the boxes to [`detected`](Self::detected) and use them as the crops of
    /// the passes that take them ([`Read::prep`]). Without a detector, skip
    /// it: the recognizer reads the ink-projection lines of the regions.
    pub fn detect(&self) -> Option<Detect> {
        if self.scanned {
            return Some(Detect::Page);
        }
        (!self.unread.is_empty()).then(|| Detect::Regions(self.unread.clone()))
    }

    /// The detector's boxes, in the pixels of the OCR input at `scale` px/pt.
    /// On a scan the lines no region covers are read too (#429); a digital
    /// page's lie inside the regions that are read anyway.
    pub fn detected(&mut self, boxes: &[DetBox], scale: f32) {
        if self.scanned {
            self.detected = boxes.to_vec();
            self.det_scale = scale;
        }
    }

    /// The next reading, or `None` when there is nothing left to read. A
    /// reading not answered with [`lines_read`](Self::lines_read) counts as
    /// one that found nothing.
    ///
    /// A scan's first reading comes whatever the layout model found: the page
    /// needs OCR even when no region is there to scope it.
    pub fn next_read(&mut self) -> Option<Read> {
        if self.pending.is_some() {
            self.lines_read(Vec::new());
        }
        while let Step::Read(pass) = self.step {
            let (regions, wanted) = self.targets(pass);
            if wanted {
                self.pending = Some(pass);
                return Some(Read { pass, regions });
            }
            self.after(pass);
        }
        None
    }

    /// The regions `pass` reads, and whether it is worth a reading.
    fn targets(&self, pass: Pass) -> (Vec<Region>, bool) {
        let own = |scanned: bool| match scanned {
            true => self.regions.clone(),
            false => self.unread.clone(),
        };
        let regions = match pass {
            Pass::Regions => {
                let regions = own(self.scanned);
                let wanted = self.scanned || !regions.is_empty();
                return (regions, wanted);
            }
            Pass::TableWords => {
                let regions = own(self.scanned);
                let wanted = regions.iter().any(|r| assemble::is_table_like(r.label));
                return (regions, wanted);
            }
            // docling's OCR engines detect text lines over the whole bitmap
            // and every line becomes a cell, so text the layout model gave no
            // region — a diagram's labels, a stamp, a margin note — still
            // reads out as orphan text. The region pass stays the source
            // inside the regions; the detector adds only the lines no
            // recognized cell already covers.
            Pass::DetectedLines => {
                ocr_det::uncovered_lines(&self.detected, self.det_scale, &self.regions, &self.cells)
            }
            Pass::Pictures => unread_pictures(
                &self.regions,
                &self.cells,
                self.width,
                self.height,
                self.scanned,
            ),
            Pass::PictureTables if self.scanned => Vec::new(),
            Pass::PictureTables => picture_tables(&self.regions, &self.cells),
        };
        let wanted = !regions.is_empty();
        (regions, wanted)
    }

    /// The answer to the last [`next_read`](Self::next_read): the recognized
    /// lines (page points) with their confidences, empty and rejected ones
    /// left out. Ignored when no reading is open.
    pub fn lines_read(&mut self, mut lines: Vec<(TextCell, f32)>) {
        let Some(pass) = self.pending.take() else {
            return;
        };
        if !self.scanned && matches!(pass, Pass::Regions | Pass::TableWords) {
            // docling's merge for this mode (`PDF_FIRST`): every native cell
            // is kept, and an OCR cell only where it touches none — a
            // typed-in value over its own scanned pixels is read once.
            lines.retain(|(c, _)| uncovered([c], &self.native).len() == 1);
        }
        let cells: Vec<TextCell> = lines.iter().map(|(c, _)| c.clone()).collect();
        self.cells.extend(cells.iter().cloned());
        match pass {
            Pass::Regions => {}
            // A scan's table words are the matcher's tokens; on a digital
            // page they join the native words beside them (#999, docling's
            // `_words_and_ocr_cells`): the matcher saw the natives alone, and
            // one typed-in value made the whole table.
            Pass::TableWords if self.scanned => self.word_cells = cells,
            Pass::TableWords => {
                self.word_cells = words_and_ocr_cells(&self.word_cells, &[], &cells);
            }
            Pass::DetectedLines => self.det_cells = cells,
            Pass::Pictures => self.pic_cells = cells,
            Pass::PictureTables => self.word_cells.extend(cells),
        }
        // Speculative in-picture OCR counts only on a scan, where the lines
        // join the output; a digital page may discard them below.
        if self.scanned || pass != Pass::Pictures {
            self.ocr_lines.extend(lines);
        }
        self.after(pass);
    }

    /// Move past `pass`, read or not.
    fn after(&mut self, pass: Pass) {
        self.step = match pass {
            Pass::Regions => Step::Read(Pass::TableWords),
            Pass::TableWords => Step::Read(Pass::DetectedLines),
            Pass::DetectedLines => Step::Read(Pass::Pictures),
            Pass::Pictures => {
                self.settle_pictures();
                Step::Read(Pass::PictureTables)
            }
            Pass::PictureTables => Step::Done,
        };
    }

    /// What the lines read in pictures and in the open do to the regions.
    fn settle_pictures(&mut self) {
        let regions = &mut self.regions;
        // A "picture" that is really a colored text panel — dense, wide,
        // multi-line — reads out as paragraphs instead of shipping as pixels;
        // sparse in-picture text (a chart's labels) keeps the crop and stays
        // inside it as the picture's silent children (docling parity, #200).
        if self.opts.text_panels {
            assemble::recover_text_panels(regions, &self.cells);
        }
        // On a scan, in-picture text that did NOT demote its picture mostly
        // stays silent, exactly as in docling: its postprocess step "Remove
        // regular clusters that are included in wrappers" walks SPECIAL_TYPES
        // — which includes PICTURE — so an orphan text cluster >80 %
        // contained in a kept picture becomes that picture's child and never
        // reaches the serializer. Only border-straddlers (≤80 % containment)
        // survive as text. Emitting *everything* here used to splice a
        // chart's OCR'd axis ticks into the body text right next to the image
        // chunk (#200) — so the orphan pass places the recognized lines, the
        // containment drop re-runs for the in-table ones, and `assemble_page`
        // nests the in-picture ones under their picture (JSON-only children,
        // `assemble::picture_parents`).
        if self.scanned {
            if !self.pic_cells.is_empty() || !self.det_cells.is_empty() {
                // Pictures (and wrappers) no longer count as claimers (#165),
                // so the plain orphan pass places the lines directly.
                assemble::add_orphan_regions(regions, &self.pic_cells);
                assemble::add_orphan_regions(regions, &self.det_cells);
                assemble::drop_contained_regulars(regions);
            }
        } else if !self.pic_cells.is_empty() {
            // Digital page, picture kept: its speculative lines must not
            // linger in the text cells (they were appended at the tail).
            let tail = self.cells.len() - self.pic_cells.len();
            let speculative = self.cells.split_off(tail);
            self.cells.extend(speculative.into_iter().filter(|c| {
                !regions
                    .iter()
                    .any(|r| r.label == "picture" && mostly_in([c.l, c.t, c.r, c.b], r))
            }));
        }
    }

    /// The page as planned. Readings still open are taken as empty.
    pub fn finish(mut self) -> PlannedPage {
        while self.next_read().is_some() {}
        let mut regions = self.regions;
        let mut released_tables = Vec::new();
        if !self.opts.table_structure {
            // `do_table_structure=False`: OCR has already read any table
            // crops. A scan has no text layer, so dropping the region earlier
            // loses those words when the text detector is absent. docling
            // emits an empty table here; the words stay text.
            released_tables = regions
                .iter()
                .filter(|r| assemble::is_table_like(r.label))
                .cloned()
                .collect();
            assemble::release_unstructured_tables_after_ocr(&mut regions, &self.cells);
        }
        // The cells are final: fit every regular region to the cells it
        // claims and fold the orphans it now surrounds (#419), before
        // the table structure and the reading order see the boxes.
        assemble::fit_regions_to_cells(&mut regions, &self.cells);
        PlannedPage {
            regions,
            cells: self.cells,
            word_cells: self.word_cells,
            ocr_lines: self.ocr_lines,
            released_tables,
            scanned: self.scanned,
        }
    }
}

/// Whether a page's layout is worth a second run on the fp32 model, and which
/// of the two results to keep.
///
/// The default int8 layout graph keeps its confidences near the 0.5 label
/// thresholds, and a different CPU's quantized kernels can flip a whole
/// page's detections under them — tables and paragraphs then dissolve into
/// orphan one-liners while the same build converts the page perfectly
/// elsewhere. Two signatures: a dense digital page whose detections cover
/// almost none of its text cells, and pictures burying the page's figures
/// (#1370) — a page whose numeric cells are mostly picture children (a
/// spreadsheet printed to PDF the int8 graph reads as pictures, its tables
/// tipped under the threshold). Only a picture the model also proposed as a
/// table counts (see [`assemble::picture_silenced_cells`]), so a chart's tick
/// labels don't.
///
/// All detections are the model's raw ones, below-threshold included.
#[derive(Debug, Clone, Copy)]
pub struct LayoutRetry {
    first: LayoutFit,
    buried: bool,
}

/// How a page's detections sit on its text.
#[derive(Debug, Clone, Copy)]
struct LayoutFit {
    /// The share of the text cells the kept detections cover.
    covered: f32,
    /// The cells — and the numeric ones, of `numeric` on the page — inside a
    /// picture.
    silenced: usize,
    silenced_numeric: usize,
    numeric: usize,
}

impl LayoutFit {
    fn of(raw: &[Region], cells: &[TextCell], page_w: f32, page_h: f32) -> Self {
        let kept: Vec<Region> = raw
            .iter()
            .filter(|r| r.score >= label_threshold(r.label))
            .cloned()
            .collect();
        let (silenced, silenced_numeric, numeric) =
            assemble::picture_silenced_cells(&kept, raw, cells, page_w, page_h);
        Self {
            covered: assemble::layout_cell_coverage(&kept, cells),
            silenced,
            silenced_numeric,
            numeric,
        }
    }
}

impl LayoutRetry {
    /// `Some` when the page should be detected again; `cells` is its text
    /// layer (a scan never asks).
    pub fn wanted(raw: &[Region], cells: &[TextCell], page_w: f32, page_h: f32) -> Option<Self> {
        if cells.is_empty() {
            return None;
        }
        let first = LayoutFit::of(raw, cells, page_w, page_h);
        let text_cells = cells.iter().filter(|c| !c.text.trim().is_empty()).count();
        let buried =
            first.silenced_numeric >= 8 && first.silenced_numeric * 10 >= first.numeric * 3;
        let sparse = text_cells >= 15 && first.covered < 0.5;
        (sparse || buried).then_some(Self { first, buried })
    }

    /// Whether the second run's detections replace the first's. Each trigger
    /// judges them by its own measure: a buried page whose fp32 pass covers
    /// more cells but buries more of them (pictures over every block) keeps
    /// the first detections.
    pub fn is_better(
        &self,
        retry: &[Region],
        cells: &[TextCell],
        page_w: f32,
        page_h: f32,
    ) -> bool {
        let second = LayoutFit::of(retry, cells, page_w, page_h);
        let better = match self.buried {
            true => second.silenced < self.first.silenced && second.covered >= self.first.covered,
            false => second.covered > self.first.covered,
        };
        if better {
            docling_core::debug_log!(
                "docling-pdf: the first layout covered {:.0}% of the text cells ({} in \
                 pictures); the retry covers {:.0}% ({} in pictures) — using it",
                self.first.covered * 100.0,
                self.first.silenced,
                second.covered * 100.0,
                second.silenced
            );
        }
        better
    }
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

    /// Drive a plan with `answer` for a recognizer; returns the passes asked
    /// for and the page.
    fn run(
        mut plan: PagePlan,
        answer: impl Fn(&Read) -> Vec<(TextCell, f32)>,
    ) -> (Vec<Pass>, PlannedPage) {
        let mut passes = Vec::new();
        while let Some(read) = plan.next_read() {
            passes.push(read.pass);
            plan.lines_read(answer(&read));
        }
        (passes, plan.finish())
    }

    fn texts(cells: &[TextCell]) -> Vec<&str> {
        cells.iter().map(|c| c.text.as_str()).collect()
    }

    /// A born-digital page asks for nothing: no detection, no reading.
    #[test]
    fn a_digital_page_with_its_text_reads_nothing() {
        let page = PageInput::new(612.0, 792.0, vec![cell("Body.", 72.0, 100.0, 300.0, 112.0)]);
        let raw = vec![region("text", 70.0, 98.0, 310.0, 114.0)];
        let mut plan = PagePlan::new(raw, page, PlanOptions::default());
        assert!(!plan.scanned() && plan.detect().is_none());
        assert!(plan.next_read().is_none());
        let page = plan.finish();
        assert_eq!(texts(&page.cells), ["Body."]);
        assert_eq!((page.regions.len(), page.ocr_lines.len()), (1, 0));
    }

    /// A scan's passes in the worker's order — regions, table words, the
    /// detected lines nothing covers, big pictures — and what they leave: the
    /// table's words are the matcher's tokens, the stray line is a region.
    #[test]
    fn a_scan_is_read_in_the_workers_order() {
        let raw = vec![
            region("text", 72.0, 100.0, 540.0, 130.0),
            region("table", 72.0, 200.0, 540.0, 300.0),
            region("picture", 72.0, 400.0, 540.0, 600.0),
        ];
        let page = PageInput::new(612.0, 792.0, Vec::new());
        let mut plan = PagePlan::new(raw, page, PlanOptions::default());
        assert!(matches!(plan.detect(), Some(Detect::Page)));
        // At 2 px/pt: the paragraph's line, and one in the bottom margin.
        let boxes = [
            DetBox::rect(150.0, 210.0, 1000.0, 230.0, 0.9),
            DetBox::rect(150.0, 1400.0, 400.0, 1424.0, 0.9),
        ];
        plan.detected(&boxes, 2.0);
        let (passes, page) = run(plan, |read| match read.pass {
            Pass::Regions => vec![(cell("Paragraph.", 75.0, 105.0, 500.0, 115.0), 0.9)],
            Pass::TableWords => vec![(cell("420", 80.0, 210.0, 100.0, 220.0), 0.8)],
            Pass::DetectedLines => {
                assert_eq!(read.regions.len(), 1, "the covered line is not read twice");
                vec![(cell("Margin note", 75.0, 700.0, 200.0, 712.0), 0.7)]
            }
            Pass::Pictures => vec![(cell("axis", 90.0, 500.0, 110.0, 510.0), 0.6)],
            Pass::PictureTables => unreachable!("a digital page's pass"),
        });
        use Pass::*;
        assert_eq!(passes, [Regions, TableWords, DetectedLines, Pictures]);
        assert!(page.scanned);
        assert_eq!(
            texts(&page.cells),
            ["Paragraph.", "420", "Margin note", "axis"]
        );
        assert_eq!(texts(&page.word_cells), ["420"]);
        assert_eq!(page.ocr_lines.len(), 4, "all of them count on a scan");
        assert!(page
            .regions
            .iter()
            .any(|r| r.label == "text" && r.t >= 690.0));
        // The paragraph is fitted to what was read in it (#419), which a
        // refinement before OCR cannot do.
        let para = page.regions.iter().find(|r| r.t < 150.0).unwrap();
        assert!(para.b <= 116.0, "{para:?}");
    }

    /// A scan is read even when the layout model found nothing on it; a host
    /// that reads nothing keeps the page's regions.
    #[test]
    fn a_scan_without_regions_still_asks_and_unanswered_readings_are_empty() {
        let page = || PageInput::new(612.0, 792.0, Vec::new());
        let mut plan = PagePlan::new(Vec::new(), page(), PlanOptions::default());
        assert_eq!(plan.next_read().map(|r| r.pass), Some(Pass::Regions));
        assert!(plan.next_read().is_none());
        let raw = vec![region("table", 72.0, 200.0, 540.0, 300.0)];
        let page = PagePlan::new(raw, page(), PlanOptions::default()).finish();
        assert_eq!(page.regions.len(), 1);
        assert!(page.cells.is_empty());
    }

    /// A digital page's OCR joins the text layer under it, `PDF_FIRST`
    /// (#931, #999): outlined text is read, the scanned table's lines join
    /// the typed-in value — which is not read a second time.
    #[test]
    fn a_digital_pages_ocr_yields_to_its_text_layer() {
        let typed = cell("420", 226.0, 444.0, 251.0, 458.0);
        let page = PageInput::new(612.0, 792.0, vec![typed.clone()])
            .word_cells(vec![typed])
            .bitmaps(vec![[90.0, 290.0, 520.0, 510.0]]);
        let raw = vec![
            region("text", 72.0, 100.0, 540.0, 120.0),
            region("table", 100.0, 300.0, 500.0, 500.0),
        ];
        let plan = PagePlan::new(raw, page, PlanOptions::default());
        let Some(Detect::Regions(around)) = plan.detect() else {
            panic!("the unread regions are detected in");
        };
        assert_eq!(around.len(), 2);
        let (passes, page) = run(plan, |read| match read.pass {
            Pass::Regions => vec![(cell("Outlined", 75.0, 102.0, 200.0, 116.0), 0.9)],
            _ => vec![
                (cell("420", 225.0, 443.0, 252.0, 459.0), 0.9),
                (cell("Total", 110.0, 444.0, 150.0, 458.0), 0.9),
            ],
        });
        assert_eq!(passes, [Pass::Regions, Pass::TableWords]);
        assert_eq!(texts(&page.cells), ["420", "Outlined", "Total"]);
        assert_eq!(texts(&page.word_cells), ["420", "Total"]);
        assert_eq!(page.ocr_lines.len(), 2);
    }

    /// The pictures of a digital page: a big one without text is read, and
    /// its lines go again when it stays a picture; a captioned or a small one
    /// is not. On a scan the caption changes nothing.
    #[test]
    fn a_kept_pictures_speculative_lines_do_not_linger() {
        let body = cell("Body.", 72.0, 700.0, 300.0, 712.0);
        let regions = [
            region("picture", 72.0, 100.0, 540.0, 300.0),
            region("picture", 72.0, 400.0, 540.0, 600.0),
            region("caption", 72.0, 610.0, 540.0, 622.0),
            region("picture", 72.0, 320.0, 110.0, 340.0),
        ];
        let cells = std::slice::from_ref(&body);
        let bare = unread_pictures(&regions, cells, 612.0, 792.0, false);
        assert_eq!(bare.iter().map(|r| r.t).collect::<Vec<_>>(), [100.0]);
        assert_eq!(unread_pictures(&regions, &[], 612.0, 792.0, true).len(), 2);

        let page = PageInput::new(612.0, 792.0, vec![body.clone()]);
        let raw = vec![
            regions[0].clone(),
            region("text", 70.0, 698.0, 310.0, 714.0),
        ];
        let plan = PagePlan::new(raw, page, PlanOptions::default());
        let (passes, page) = run(plan, |_| {
            vec![(cell("tick", 90.0, 200.0, 110.0, 210.0), 0.9)]
        });
        assert_eq!(passes, [Pass::Pictures]);
        assert_eq!(texts(&page.cells), ["Body."]);
        assert!(page.ocr_lines.is_empty(), "not counted either");
        assert!(page.regions.iter().any(|r| r.label == "picture"));
    }

    /// A screenshot of a table: the table without text inside a picture is
    /// read word by word, one beside it (its text drawn some other way) is
    /// the text-less pass's.
    #[test]
    fn a_table_inside_a_picture_is_read() {
        let picture = region("picture", 72.0, 100.0, 540.0, 400.0);
        let inside = region("table", 80.0, 110.0, 530.0, 390.0);
        let outside = region("table", 72.0, 500.0, 540.0, 600.0);
        let got = picture_tables(&[picture.clone(), inside.clone(), outside], &[]);
        assert_eq!(got.iter().map(|r| r.t).collect::<Vec<_>>(), [110.0]);
        let read = cell("cell", 90.0, 120.0, 120.0, 130.0);
        assert!(picture_tables(&[picture, inside], &[read]).is_empty());
    }

    /// Table structure off: the words read in a scan's table become text and
    /// the region is handed back beside them (#1371).
    #[test]
    fn unstructured_tables_are_released_as_text() {
        let raw = vec![region("table", 72.0, 200.0, 540.0, 300.0)];
        let page = PageInput::new(612.0, 792.0, Vec::new());
        let opts = PlanOptions::default().table_structure(false);
        let (_, page) = run(PagePlan::new(raw, page, opts), |read| {
            match read.pass.is_words() {
                true => vec![(cell("420", 80.0, 210.0, 100.0, 220.0), 0.8)],
                false => Vec::new(),
            }
        });
        assert_eq!(page.released_tables.len(), 1);
        let labels: Vec<&str> = page.regions.iter().map(|r| r.label).collect();
        assert_eq!(labels, ["text"]);
    }

    /// The fp32 retry: asked for when a dense page's detections cover almost
    /// none of its text, taken when the second run covers more; a covered
    /// page, a scan and a page of a few lines never ask.
    #[test]
    fn a_page_the_layout_missed_is_detected_again() {
        let cells: Vec<TextCell> = (0..20)
            .map(|i| {
                let t = 100.0 + 15.0 * i as f32;
                cell("body text", 72.0, t, 540.0, t + 12.0)
            })
            .collect();
        let wanted =
            |raw: &[Region], cells: &[TextCell]| LayoutRetry::wanted(raw, cells, 612.0, 792.0);
        let whole = region("text", 70.0, 98.0, 542.0, 400.0);
        let heading = region("text", 70.0, 98.0, 542.0, 114.0);
        assert!(wanted(std::slice::from_ref(&whole), &cells).is_none());
        assert!(wanted(&[], &[]).is_none());
        assert!(wanted(&[], &cells[..5]).is_none());
        let first = wanted(std::slice::from_ref(&heading), &cells).expect("one line of twenty");
        assert!(first.is_better(std::slice::from_ref(&whole), &cells, 612.0, 792.0));
        assert!(!first.is_better(&[heading], &cells, 612.0, 792.0));
        // Below its label's threshold a detection covers nothing.
        let faint = Region {
            score: 0.1,
            ..whole
        };
        assert!(!first.is_better(&[faint], &cells, 612.0, 792.0));
    }

    /// #254: without an `ocr_scale` (or with one equal to the render scale)
    /// the OCR reads the page render untouched and the cache stays cold; a
    /// different scale builds one resampled view, reuses it across calls, and
    /// reports the requested px/pt so cell geometry divides back to points.
    #[test]
    fn ocr_input_resamples_only_on_a_real_scale_change() {
        let img = image::RgbImage::new(200, 100);
        let mut cache = None;
        let (v, s) = ocr_input(&mut cache, &img, 2.0, None);
        assert!(std::ptr::eq(v, &img) && s == 2.0 && cache.is_none());
        let (v, s) = ocr_input(&mut cache, &img, 2.0, Some(2.0));
        assert!(std::ptr::eq(v, &img) && s == 2.0 && cache.is_none());

        let (v, s) = ocr_input(&mut cache, &img, 2.0, Some(3.0));
        assert_eq!((v.width(), v.height(), s), (300, 150, 3.0));
        let first = cache.as_ref().map(|c| c as *const image::RgbImage);
        let (v, _) = ocr_input(&mut cache, &img, 2.0, Some(3.0));
        assert_eq!(
            Some(v as *const image::RgbImage),
            first,
            "cached, not rebuilt"
        );

        let mut down = None;
        let (v, s) = ocr_input(&mut down, &img, 2.0, Some(1.0));
        assert_eq!((v.width(), v.height(), s), (100, 50, 1.0));
    }
}
