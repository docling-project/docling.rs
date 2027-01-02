//! Browser scanned-document pipeline — stage 2 of #157 (the *lite profile*):
//! RT-DETR layout detection + PP-OCRv3 recognition, both via ONNX Runtime Web
//! on the JS side; region refinement, region-cropped OCR, geometric table
//! reconstruction and reading-order assembly in Rust — the same code as the
//! native pipeline (`docling_pdf::{layout, ocr_prep, scanned}`). TableFormer
//! and the enrichment models are stage 3; this build has no TableFormer, so
//! table regions take the geometric reconstruction. The native
//! `--no-table-former` flag does not: it leaves those words as text. Picture
//! regions are cropped out of the page bitmap, like the native pipeline, so
//! `images = "embedded"` inlines real figure bytes.
//!
//! Pages arrive as raw RGBA bitmaps: for a scanned PDF the host page renders
//! them with pdf.js (`page.getViewport({scale: 2})` — 2 px per PDF point,
//! matching the native pipeline's `RENDER_SCALE`); a standalone image is its
//! own page at scale 1, exactly like the native image path.
//!
//! ```js
//! const conv = new ScannedConverter(dictText);
//! for (const bitmap of pages) {
//!   await conv.add_page(bitmap.data, bitmap.width, bitmap.height, 2.0, layout, rec);
//! }
//! const markdown = conv.finish("scan.pdf", "md", "embedded");
//! ```
//! (`www/index.html` is the complete wiring.)

use docling_pdf::assemble::{geometric_table_is_reliable, reconstruct_table};
use docling_pdf::layout::{decode_layout, layout_input, Region, SIDE};
use docling_pdf::ocr_det;
use docling_pdf::ocr_prep::{
    batch_input, decode_row_scored, dict_chars, normalize_polarity, text_score, width_batches,
    PrepLine, REC_HEIGHT,
};
use docling_pdf::page_plan::{
    ocr_input, page_ocr_scale, Detect, LayoutRetry, PageInput, PagePlan, PlanOptions, PlannedPage,
};
use docling_pdf::pdfium_backend::{PdfPage, TextCell};
use docling_pdf::scanned::{assemble_page_with_tables, finish_document};
use image::RgbImage;
use wasm_bindgen::prelude::*;

use crate::ocr::{tensor_parts, RecSession};
use crate::tableformer::TfSession;

#[wasm_bindgen]
extern "C" {
    /// The JS-side layout session: a wrapper around an `ort.InferenceSession`
    /// over the RT-DETR layout model exposing `run(data)` — feed the
    /// `(1, 3, 640, 640)` CHW float buffer, resolve to
    /// `{ logits: {data, dims: [1, q, c]}, boxes: {data, dims: [1, q, 4]} }`.
    pub type LayoutSession;

    #[wasm_bindgen(method, catch)]
    pub async fn run(this: &LayoutSession, data: js_sys::Float32Array) -> Result<JsValue, JsValue>;

    /// Optional: the same call on the fp32 graph, for a host whose `run` is
    /// the int8 one. Asked only for a digital page the int8 detections fit
    /// badly (`docling_pdf::page_plan::LayoutRetry`, the native worker's
    /// retry), so the host can load that model on the first call; `null` =
    /// not available, the int8 detections stay.
    #[wasm_bindgen(method, catch, js_name = runFp32)]
    async fn run_fp32(this: &LayoutSession, data: js_sys::Float32Array)
        -> Result<JsValue, JsValue>;

    /// The JS-side text-detection session (#429): a wrapper around an
    /// `ort.InferenceSession` over `ocr_det.onnx` exposing `run(h, w, data)` —
    /// feed a `(1, 3, h, w)` CHW float buffer `docling_pdf::ocr_det::
    /// prep_det_input_to` produced, resolve to `{ data, dims: [1, 1, h, w] }`,
    /// the DB probability map. Optional: without one the browser pipeline is
    /// recognition-only, like a native install without the model.
    pub type DetSession;

    #[wasm_bindgen(method, catch)]
    pub async fn run(
        this: &DetSession,
        h: u32,
        w: u32,
        data: js_sys::Float32Array,
    ) -> Result<JsValue, JsValue>;
}

/// Multi-page scanned-document converter (lite profile). Feed pages in
/// order, then [`finish`](Self::finish) — cross-page paragraph continuations
/// merge exactly like the native pipeline.
#[wasm_bindgen]
pub struct ScannedConverter {
    chars: Vec<String>,
    pages: Vec<docling_pdf::scanned::AssembledPage>,
    det: Option<DetSession>,
}

#[wasm_bindgen]
impl ScannedConverter {
    /// `dict` is the recognition dictionary text (`en_dict.txt` for the
    /// default English model).
    #[wasm_bindgen(constructor)]
    pub fn new(dict: &str) -> Self {
        Self {
            chars: dict_chars(dict),
            pages: Vec::new(),
            det: None,
        }
    }

    /// Attach a text-detection session (#429): detected lines no layout region
    /// or recognized cell covers — a diagram's labels, a margin note — get
    /// recognized and placed as orphan text, as the native pipeline and
    /// docling's OCR engines do. Call once before the first `add_page`.
    #[wasm_bindgen(js_name = setDetector)]
    pub fn set_detector(&mut self, det: DetSession) {
        self.det = Some(det);
    }

    /// Convert one page (lite profile — geometric tables): `rgba` is the
    /// rendered bitmap (canvas ImageData), `scale` its pixels-per-PDF-point
    /// (2.0 for pdf.js `{scale: 2}`; 1.0 for a standalone image).
    pub async fn add_page(
        &mut self,
        rgba: &[u8],
        px_w: u32,
        px_h: u32,
        scale: f32,
        layout: &LayoutSession,
        rec: &RecSession,
    ) -> Result<(), JsError> {
        self.add_page_impl(rgba, px_w, px_h, scale, layout, rec, None)
            .await
    }

    /// Convert one page with TableFormer (#157 stage 3): table regions get the
    /// ONNX table-structure model + docling's cell matcher instead of the
    /// geometric reconstruction. `tf` is the JS-side session over the encoder /
    /// decoder / bbox graphs.
    #[wasm_bindgen(js_name = addPageTf)]
    #[allow(clippy::too_many_arguments)] // wasm-bindgen entry: page bitmap + 3 sessions
    pub async fn add_page_tf(
        &mut self,
        rgba: &[u8],
        px_w: u32,
        px_h: u32,
        scale: f32,
        layout: &LayoutSession,
        rec: &RecSession,
        tf: &TfSession,
    ) -> Result<(), JsError> {
        self.add_page_impl(rgba, px_w, px_h, scale, layout, rec, Some(tf))
            .await
    }
}

/// Recognize a set of prepared line/word crops: width-batch them and run
/// each batch through the JS recognition session, greedy-CTC-decoding the
/// probabilities. Returns one `(text, confidence)` per input crop, in order.
async fn ocr_lines(
    chars: &[String],
    rec: &RecSession,
    lines: &[PrepLine],
) -> Result<Vec<(String, f32)>, JsError> {
    let mut texts = vec![(String::new(), 0.0); lines.len()];
    for (w, chunk) in width_batches(lines) {
        let data = batch_input(w, &chunk, lines);
        let out = rec
            .run(
                chunk.len() as u32,
                REC_HEIGHT,
                w as u32,
                js_sys::Float32Array::from(data.as_slice()),
            )
            .await
            .map_err(|e| JsError::new(&format!("rec session.run: {e:?}")))?;
        let (probs, t_len, nc) = tensor_parts(&out)?;
        if probs.len() < chunk.len() * t_len * nc {
            return Err(JsError::new("rec session.run returned a short tensor"));
        }
        for (i, &ix) in chunk.iter().enumerate() {
            texts[ix] = decode_row_scored(chars, &probs[i * t_len * nc..(i + 1) * t_len * nc], nc);
        }
    }
    Ok(texts)
}

/// One layout inference's raw detections, in page points.
fn layout_regions(
    out: Result<JsValue, JsValue>,
    page_w: f32,
    page_h: f32,
) -> Result<Vec<Region>, JsError> {
    let out = out.map_err(|e| JsError::new(&format!("layout session.run: {e:?}")))?;
    let get = |k: &str| {
        js_sys::Reflect::get(&out, &JsValue::from_str(k))
            .map_err(|_| JsError::new(&format!("layout result has no `{k}`")))
    };
    let (logits, q, c) = tensor_parts(&get("logits")?)?;
    let (boxes, bq, four) = tensor_parts(&get("boxes")?)?;
    if bq != q || four != 4 {
        return Err(JsError::new("layout boxes dims must be [1, q, 4]"));
    }
    Ok(decode_layout(&logits, &boxes, q, c, page_w, page_h))
}

/// The page's raw layout detections: Rust preprocessing → JS inference → Rust
/// decoding. `cells` is the page's text layer (empty on a scan); where the
/// detections fit it badly and the host has the fp32 graph, that one page is
/// detected again and the better result kept, as in the native worker.
pub(crate) async fn detect_layout(
    layout: &LayoutSession,
    img: &RgbImage,
    cells: &[TextCell],
    page_w: f32,
    page_h: f32,
) -> Result<Vec<Region>, JsError> {
    let input = js_sys::Float32Array::from(layout_input(img).as_slice());
    let first = layout_regions(layout.run(input.clone()).await, page_w, page_h)?;
    let Some(retry) = LayoutRetry::wanted(&first, cells, page_w, page_h) else {
        return Ok(first);
    };
    let session: &JsValue = layout.as_ref();
    let has_fp32 =
        js_sys::Reflect::get(session, &JsValue::from_str("runFp32")).is_ok_and(|f| f.is_function());
    if !has_fp32 {
        return Ok(first);
    }
    // A retry that cannot run costs nothing: the page has its detections.
    let out = match layout.run_fp32(input).await {
        Ok(out) if !out.is_null() && !out.is_undefined() => out,
        _ => return Ok(first),
    };
    let second = layout_regions(Ok(out), page_w, page_h)?;
    let better = retry.is_better(&second, cells, page_w, page_h);
    Ok(if better { second } else { first })
}

/// The text detector's boxes for what the plan asks for, in `img` pixels: a
/// scan's whole page under the native worker's size budget, or the crops
/// around a digital page's unread regions.
async fn detect_lines(
    det: &DetSession,
    what: &Detect,
    img: &RgbImage,
    scale: f32,
    budget: bool,
) -> Result<Vec<ocr_det::DetBox>, JsError> {
    let run = |img: RgbImage, size: (u32, u32)| async move {
        let (input, w, h) = ocr_det::prep_det_input_to(&img, size);
        let out = det
            .run(h, w, js_sys::Float32Array::from(input.as_slice()))
            .await
            .map_err(|e| JsError::new(&format!("det session.run: {e:?}")))?;
        let (prob, ph, pw) = tensor_parts(&out)?;
        Ok::<_, JsError>(ocr_det::db_boxes(&prob, pw, ph, img.width(), img.height()))
    };
    if matches!(what, Detect::Page) {
        return match ocr_det::scan_input_size(img, budget) {
            Some(size) => run(img.clone(), size).await,
            None => Ok(Vec::new()),
        };
    }
    let rects = what.rects(scale);
    let mut crops = Vec::with_capacity(rects.len());
    for (rect, crop, size) in ocr_det::region_inputs(img, &rects) {
        let boxes = run(crop, size).await?;
        crops.push((
            rect,
            ocr_det::offset_boxes(boxes, rect.0 as f32, rect.1 as f32),
        ));
    }
    Ok(ocr_det::merge_crop_boxes(crops, img.dimensions()))
}

/// Run a page's OCR plan — the native worker's own (`PagePlan`, #1624) — with
/// the JS sessions. The detector is optional: without it the recognizer reads
/// the ink-projection lines of the regions, like a native install without the
/// model.
pub(crate) async fn run_plan(
    mut plan: PagePlan,
    img: &RgbImage,
    scale: f32,
    chars: &[String],
    rec: &RecSession,
    det: Option<&DetSession>,
) -> Result<PlannedPage, JsError> {
    let mut boxes = Vec::new();
    let (width, height) = (img.width() as f32 / scale, img.height() as f32 / scale);
    // The bitmap the OCR reads: the page's render, or — an image input, which
    // is its own scale-1 page — docling's 3 px/pt within 2000 px (#570).
    let ocr_scale = page_ocr_scale(None, width, height, scale);
    // A page render is detected at a size budgeted to its own text (#945), an
    // image input at the full cap.
    let budget = ocr_scale.is_none() && scale != 1.0;
    let mut view = None;
    let (img, scale) = ocr_input(&mut view, img, scale, ocr_scale);
    if let (Some(det), Some(what)) = (det, plan.detect()) {
        boxes = detect_lines(det, &what, img, scale, budget).await?;
        plan.detected(&boxes, scale);
    }
    // RapidOCR's `text_score` (#570): less certain lines are dropped, as on
    // the native path.
    let min_conf = text_score();
    while let Some(read) = plan.next_read() {
        let (bboxes, lines) = read.prep(img, scale, &boxes);
        let texts = ocr_lines(chars, rec, &lines).await?;
        let read = bboxes.into_iter().zip(texts);
        let cells = read.filter_map(|((l, t, r, b), (text, conf))| {
            let text = text.trim().to_string();
            (!text.is_empty() && conf >= min_conf).then_some((TextCell { text, l, t, r, b }, conf))
        });
        plan.lines_read(cells.collect());
    }
    Ok(plan.finish())
}

impl ScannedConverter {
    #[allow(clippy::too_many_arguments)]
    async fn add_page_impl(
        &mut self,
        rgba: &[u8],
        px_w: u32,
        px_h: u32,
        scale: f32,
        layout: &LayoutSession,
        rec: &RecSession,
        tf: Option<&TfSession>,
    ) -> Result<(), JsError> {
        let img = rgba_image(rgba, px_w, px_h)?;
        let page = scan_page(&self.chars, self.det.as_ref(), img, scale, layout, rec, tf).await?;
        self.pages.push(page);
        Ok(())
    }
}

/// The page bitmap out of a canvas `ImageData` buffer (RGBA, alpha dropped).
pub(crate) fn rgba_image(rgba: &[u8], px_w: u32, px_h: u32) -> Result<RgbImage, JsError> {
    if rgba.len() != (px_w as usize) * (px_h as usize) * 4 {
        return Err(JsError::new("rgba buffer size does not match dimensions"));
    }
    let mut img = RgbImage::new(px_w, px_h);
    for (i, px) in img.pixels_mut().enumerate() {
        px.0 = [rgba[i * 4], rgba[i * 4 + 1], rgba[i * 4 + 2]];
    }
    Ok(img)
}

/// One scanned page through the lite profile — layout, OCR of its regions,
/// the detector's supplement, tables — assembled. The scanned converter's
/// every page, and a digital PDF's page without a text layer
/// ([`crate::digital::DigitalConverter`]: a photographed page bound into a
/// document that starts with typed text), as the native pipeline OCRs a page
/// whose `cells` are empty.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn scan_page(
    chars: &[String],
    det: Option<&DetSession>,
    img: RgbImage,
    scale: f32,
    layout: &LayoutSession,
    rec: &RecSession,
    tf: Option<&TfSession>,
) -> Result<docling_pdf::scanned::AssembledPage, JsError> {
    {
        let (px_w, px_h) = img.dimensions();
        // Dark-mode screenshots invert scan polarity; normalize before both
        // layout and OCR (each assumes dark ink on light paper).
        let img = normalize_polarity(img);
        let (page_w, page_h) = (px_w as f32 / scale, px_h as f32 / scale);

        let raw = detect_layout(layout, &img, &[], page_w, page_h).await?;
        let page = PageInput::new(page_w, page_h, Vec::new());
        let plan = PagePlan::new(raw, page, PlanOptions::default());
        let PlannedPage {
            regions,
            cells,
            word_cells,
            ..
        } = run_plan(plan, &img, scale, chars, rec, det).await?;

        // TableFormer (opt-in): resolve each table region's structure through
        // the ONNX graphs + shared matcher; other regions stay `None` (geometric
        // fallback). The lite path passes no session → all geometric.
        let table_rows: Vec<Option<docling_pdf::tf_core::TableGrid>> = if let Some(tf) = tf {
            let mut rows = Vec::with_capacity(regions.len());
            for r in &regions {
                if r.label != "table" {
                    rows.push(None);
                    continue;
                }
                // TableFormer costs seconds per region (the fp32 encoder runs
                // once per table), so spend it only where it buys something:
                // when the free geometric reconstruction already yields a dense,
                // well-formed grid it is what TableFormer would agree with, and
                // `None` tells assemble to keep it.
                let geometric = reconstruct_table(r, &cells);
                if geometric_table_is_reliable(&geometric) {
                    rows.push(None);
                    continue;
                }
                rows.push(
                    crate::tableformer::predict_table_rows(
                        tf,
                        &img,
                        [r.l, r.t, r.r, r.b],
                        &word_cells,
                    )
                    .await,
                );
            }
            rows
        } else {
            Vec::new() // assemble_page_with_tables resizes to all-None
        };

        // Hand the page bitmap over: assemble crops each `picture` region out
        // of it, so the browser pipeline produces the same figure bytes the
        // native one does (`images=embedded` then inlines them).
        let mut page = PdfPage::from_cells_with_image(page_w, page_h, scale, cells, img);
        page.ocr_read = true;
        Ok(assemble_page_with_tables(&page, regions, table_rows))
    }
}

#[wasm_bindgen]
impl ScannedConverter {
    /// Number of pages converted so far (progress display).
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Assemble the accumulated pages into the final document and render it
    /// as `"md"` (default), `"json"`, `"doclang"` or `"latex"` — the same four the
    /// declarative [`crate::convert`] entry point offers. `images` picks how
    /// cropped figures render in Markdown (`"placeholder"` | `"embedded"`),
    /// like [`crate::convert`]. Resets the converter.
    pub fn finish(
        &mut self,
        name: &str,
        to: Option<String>,
        images: Option<String>,
    ) -> Result<String, JsError> {
        let doc = finish_document(name, std::mem::take(&mut self.pages));
        render(&doc, to.as_deref(), images.as_deref())
    }
}

/// Render an assembled document in one of the output grammars, with the
/// same `images` choice the declarative path offers — picture regions are
/// cropped out of the rendered page, so `embedded` has real bytes to inline.
pub(crate) fn render(
    doc: &docling_core::DoclingDocument,
    to: Option<&str>,
    images: Option<&str>,
) -> Result<String, JsError> {
    match to.unwrap_or("md") {
        "md" | "markdown" => {
            let mode = crate::image_mode(images, "md").map_err(|e| JsError::new(&e))?;
            Ok(doc.export_to_markdown_with_images(mode, "artifacts").0)
        }
        "json" => Ok(doc.export_to_json()),
        "doclang" => Ok(doc.export_to_doclang()),
        "latex" => Ok(doc.export_to_latex()),
        "typst" => Ok(doc.export_to_typst()),
        "pandoc" => {
            let mode = crate::image_mode(images, "pandoc").map_err(|e| JsError::new(&e))?;
            crate::pandoc_json(doc, mode).map_err(|e| JsError::new(&e))
        }
        other => Err(JsError::new(&format!(
            "unknown output format {other:?} (expected \"md\", \"json\", \"doclang\", \"latex\", \"pandoc\" or \"typst\")"
        ))),
    }
}

/// One-shot scanned-image conversion through the full lite profile (layout +
/// OCR + assembly) — the browser counterpart of the native image path
/// (a standalone image is its own page at scale 1).
#[wasm_bindgen]
pub async fn convert_scanned_image(
    bytes: &[u8],
    name: &str,
    dict: &str,
    layout: &LayoutSession,
    rec: &RecSession,
    to: Option<String>,
    images: Option<String>,
) -> Result<String, JsError> {
    let img = crate::ocr::decode_input_image(bytes)?.to_rgba8();
    let (w, h) = img.dimensions();
    let mut conv = ScannedConverter::new(dict);
    conv.add_page(img.as_raw(), w, h, 1.0, layout, rec).await?;
    // A UI screenshot (a chat window, an app view) reads as wall-to-wall
    // `picture` to the document layout model, so region-scoped OCR never fires
    // and the "conversion" is just the embedded bitmap. Degrade to what stage 1
    // always did for plain images: line-segment the whole bitmap and recognize
    // every line — text out beats a faithful picture of the text.
    if !conv.pages.iter().any(|(nodes, _)| nodes_have_text(nodes)) {
        return crate::ocr::ocr_image(bytes, dict, rec, to).await;
    }
    conv.finish(name, to, images)
}

/// Does any node carry text? Pictures (and the JSON-only text nested under
/// them), page breaks and their `Located` wrappers do not; everything else
/// (paragraphs, headings, tables, …) does.
fn nodes_have_text(nodes: &[docling_core::Node]) -> bool {
    use docling_core::Node;
    nodes.iter().any(|n| match n {
        Node::Located { inner, .. } => nodes_have_text(std::slice::from_ref(inner)),
        Node::Picture { .. }
        | Node::PictureChildren(_)
        | Node::PageBreak
        | Node::PageInfo { .. }
        | Node::ProvContinuation { .. } => false,
        _ => true,
    })
}

// Silence the unused warning for SIDE re-export path (the JS side sizes its
// tensor from the buffer length, but the constant documents the contract).
const _: u32 = SIDE;

#[cfg(test)]
mod picture_only {
    use docling_core::Node;

    /// The regression's shape: a chat screenshot assembles into pictures only
    /// (wrapped in `Located`), which must read as "no text" so the image
    /// converter falls back to whole-image line OCR. Any text-bearing node —
    /// even next to pictures — keeps the layout result.
    #[test]
    fn picture_only_pages_read_as_textless() {
        let pic = Node::Located {
            location: [1, 2, 3, 4],
            inner: Box::new(Node::Picture {
                caption: None,
                caption_href: None,
                image: None,
                classification: None,
                description: None,
                caption_parent: Default::default(),
                caption_location: None,
            }),
        };
        assert!(!super::nodes_have_text(std::slice::from_ref(&pic)));
        assert!(!super::nodes_have_text(&[Node::PageBreak]));
        let with_text = [
            pic,
            Node::Paragraph {
                text: "hello".into(),
            },
        ];
        assert!(super::nodes_have_text(&with_text));
    }
}
