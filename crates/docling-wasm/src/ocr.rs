//! Browser OCR — stage 1 of #157 (`#79 phase 2: ML pipeline in the browser`).
//!
//! Scanned **images** convert fully client-side: all pre/post-processing
//! (line segmentation, crop preparation, width-batching, CTC decoding) runs
//! in Rust via `docling_pdf::ocr_prep` — the *same* code the native pipeline
//! uses — and only the PP-OCRv3 recognition inference is delegated to
//! [ONNX Runtime Web](https://onnxruntime.ai/docs/tutorials/web/) on the JS
//! side through the [`RecSession`] interop interface. One shared
//! implementation is what keeps the wasm output comparable to the native CPU
//! path; drift can then only come from the runtime's kernels.
//!
//! Without a layout model (that's stage 2), the whole image is treated as a
//! single text region and split into lines by the ink-projection profile —
//! fine for typical single-column scans, degraded on complex layouts.
//!
//! ```js
//! import * as ort from "onnxruntime-web";
//! import init, { ocr_image } from "./pkg/docling_wasm.js";
//! await init();
//! const session = await ort.InferenceSession.create("ocr_rec_en.onnx");
//! const dict = await (await fetch("en_dict.txt")).text();
//! const md = await ocr_image(imageBytes, dict, {
//!   run: async (n, h, w, data) => {
//!     const out = (await session.run({ x: new ort.Tensor("float32", data, [n, 3, h, w]) })).softmax_2.data
//!       ?? Object.values(await session.run({ x: new ort.Tensor("float32", data, [n, 3, h, w]) }))[0];
//!     // return the output tensor: { data: Float32Array, dims: [n, t, c] }
//!   },
//! });
//! ```
//! (see `www/index.html` for the complete wiring, including output-name
//! discovery and model/dict caching.)

use docling_core::{DoclingDocument, Node};
use docling_pdf::ocr_prep::{
    batch_input, decode_row, dict_chars, normalize_polarity, prep_page_lines, width_batches,
    REC_HEIGHT,
};
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    /// The JS-side recognition session: a wrapper object around an
    /// `ort.InferenceSession` exposing one method,
    /// `run(count, height, width, data)`, which feeds the `(N,3,H,W)` CHW
    /// float buffer to the model and resolves to
    /// `{ data: Float32Array, dims: [n, t, c] }` — the recognition
    /// probabilities tensor.
    pub type RecSession;

    #[wasm_bindgen(method, catch)]
    pub async fn run(
        this: &RecSession,
        count: u32,
        height: u32,
        width: u32,
        data: js_sys::Float32Array,
    ) -> Result<JsValue, JsValue>;
}

/// The per-side cap on a decoded image input, as the native pipeline's
/// `DOCLING_RS_MAX_IMAGE_PIXELS` default (the browser has no environment).
const MAX_IMAGE_SIDE: u32 = 30_000;

/// An image input's pixels: HEIC/HEIF through docling-pdf's heifer decode
/// (#1249, by content — iPhones' photos arrive misnamed `.jpg` too), every
/// other format through the `image` crate.
pub(crate) fn decode_input_image(bytes: &[u8]) -> Result<image::DynamicImage, JsError> {
    if docling_pdf::is_heif(bytes) {
        return docling_pdf::heif::decode(bytes, MAX_IMAGE_SIDE)
            .map(image::DynamicImage::ImageRgb8)
            .map_err(|e| JsError::new(&format!("decode HEIC image: {e}")));
    }
    image::load_from_memory(bytes).map_err(|e| JsError::new(&format!("decode image: {e}")))
}

/// OCR a scanned image entirely in the browser: `bytes` is the image file
/// (PNG/JPEG/…), `dict` the recognition dictionary text (`en_dict.txt` for
/// the default English model), `session` the JS inference wrapper. Returns
/// Markdown (default) or docling JSON per `to`, one paragraph per recognized
/// line.
#[wasm_bindgen]
pub async fn ocr_image(
    bytes: &[u8],
    dict: &str,
    session: &RecSession,
    to: Option<String>,
) -> Result<String, JsError> {
    // Screenshots and dark-mode captures arrive light-on-dark; the whole
    // pipeline assumes scan polarity, so normalize first.
    let img = normalize_polarity(docling_pdf::ocr_prep::flatten_onto_white(
        decode_input_image(bytes)?,
    ));
    let lines = prep_page_lines(&img);
    let chars = dict_chars(dict);
    let mut texts = vec![String::new(); lines.len()];
    for (w, chunk) in width_batches(&lines) {
        let input = batch_input(w, &chunk, &lines);
        let out = session
            .run(
                chunk.len() as u32,
                REC_HEIGHT,
                w as u32,
                js_sys::Float32Array::from(input.as_slice()),
            )
            .await
            .map_err(|e| JsError::new(&format!("session.run: {e:?}")))?;
        let (probs, t_len, nc) = tensor_parts(&out)?;
        if probs.len() < chunk.len() * t_len * nc {
            return Err(JsError::new("session.run returned a short tensor"));
        }
        for (i, &ix) in chunk.iter().enumerate() {
            texts[ix] = decode_row(&chars, &probs[i * t_len * nc..(i + 1) * t_len * nc], nc);
        }
    }
    let mut doc = DoclingDocument::new("image");
    doc.nodes_mut().extend(
        texts
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .map(|text| Node::Paragraph { text }),
    );
    match to.as_deref().unwrap_or("md") {
        "md" | "markdown" => Ok(doc.export_to_markdown()),
        "json" => Ok(doc.export_to_json()),
        "doclang" => Ok(doc.export_to_doclang()),
        "latex" => Ok(doc.export_to_latex()),
        "typst" => Ok(doc.export_to_typst()),
        "pandoc" => crate::pandoc_json(&doc, docling_core::ImageMode::Placeholder).map_err(|e| JsError::new(&e)),
        other => Err(JsError::new(&format!(
            "unknown output format {other:?} (expected \"md\", \"json\", \"doclang\", \"latex\", \"pandoc\" or \"typst\")"
        ))),
    }
}

/// Pull `{ data: Float32Array, dims: [..] }` out of a JS tensor object;
/// returns `(data, dims[len-2], dims[len-1])` — the trailing two dims are
/// what every consumer indexes by.
pub(crate) fn tensor_parts(out: &JsValue) -> Result<(Vec<f32>, usize, usize), JsError> {
    let get = |k: &str| {
        js_sys::Reflect::get(out, &JsValue::from_str(k))
            .map_err(|_| JsError::new(&format!("session.run result has no `{k}`")))
    };
    let data: js_sys::Float32Array = get("data")?
        .dyn_into()
        .map_err(|_| JsError::new("`data` is not a Float32Array"))?;
    let dims: js_sys::Array = get("dims")?
        .dyn_into()
        .map_err(|_| JsError::new("`dims` is not an array"))?;
    let len = dims.length();
    if len < 2 {
        return Err(JsError::new("`dims` must have at least 2 entries"));
    }
    let t_len = dims.get(len - 2).as_f64().unwrap_or(0.0) as usize;
    let nc = dims.get(len - 1).as_f64().unwrap_or(0.0) as usize;
    if t_len == 0 || nc == 0 {
        return Err(JsError::new("trailing `dims` entries must be > 0"));
    }
    Ok((data.to_vec(), t_len, nc))
}
