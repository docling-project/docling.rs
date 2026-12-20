//! Upstream docling-serve's API (#615): the routes and shapes Open WebUI,
//! n8n, Dify and LangChain's docling-serve client are written against, on
//! top of this server's own `/v1/convert`.
//!
//! - `POST /v1/convert/file` — multipart `files` (repeatable) plus option
//!   fields; `POST /v1/convert/source` — JSON `{"sources": […], "options":
//!   {…}, "target": {…}}` (also the older `http_sources` / `file_sources`
//!   shape). One document answers docling's `ConvertDocumentResponse`
//!   (`document.md_content` & co., `status`, `errors`, `processing_time`,
//!   `timings`); several, or `target_type=zip` / `{"kind": "zip"}`, a zip of
//!   `<stem>.<ext>` outputs. `/v1alpha/…` aliases serve docling-serve 0.x
//!   clients.
//! - `POST /v1/convert/{file,source}/async` → docling's `TaskStatusResponse`,
//!   `GET /v1/status/poll/{task_id}` the same shape, and the shared
//!   `GET /v1/result/{task_id}` the `ConvertDocumentResponse`.
//!
//! - `POST /v1/chunk/{hybrid,hierarchical}/{file,source}` (+ `/async`,
//!   #1259) — upstream's chunk routes: `convert_*` / `chunking_*` form
//!   fields (or `convert_options` / `chunking_options` objects), answered
//!   with docling's `ChunkDocumentResponse` (`chunks`, `documents`,
//!   `processing_time`) over the same chunkers as `/v1/convert?to=chunks`.
//!
//! A document that fails to convert is a `200` envelope with `status:
//! "failure"` and its `errors` — what these clients read — not a 4xx. The
//! options are upstream's names and value types, mapped onto
//! [`docling::ConvertOptions`] ([`parse_fields`]); what has no equivalent
//! here (`pdf_backend`, `table_mode`, `abort_on_error`, the picture
//! description and preset knobs, an OCR engine or language this build does
//! not have) is accepted and ignored, so a client's `DOCLING_PARAMS` never
//! turns a conversion into an error.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{FromRequest, Multipart, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use docling::{DoclingDocument, ImageMode};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    api_error_message, body_error, convert_document, html_string, markdown_string, multipart_error,
    parse_source_specs, passthrough, require_outbound, sources_from_named_bytes, submit_job,
    text_string, trim_heap, ApiError, AppState, CancelOnDrop, CancelScope, ConvertOptions,
    Converted, JobState, SourceItem, StoredResponse,
};

/// One of upstream's `to_formats` this server fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Md,
    Json,
    Html,
    Text,
    Doctags,
    Doclang,
    /// docling-serve#815: the DCLX package — binary, so an entry of a zip
    /// answer only; no `ExportDocumentResponse` field carries it.
    Dclx,
}

impl Format {
    /// Upstream's `OutputFormat` value; formats this compatibility layer
    /// does not render (`yaml`, `vtt` — `/v1/convert?to=vtt` does, #614 — …)
    /// are `None` and ignored.
    fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "md" | "markdown" => Self::Md,
            "json" => Self::Json,
            "html" | "html_split_page" => Self::Html,
            "text" | "txt" => Self::Text,
            "doctags" => Self::Doctags,
            "doclang" => Self::Doclang,
            "dclx" => Self::Dclx,
            _ => return None,
        })
    }

    /// The `ExportDocumentResponse` field it fills (none for `dclx`).
    fn key(self) -> Option<&'static str> {
        Some(match self {
            Self::Md => "md_content",
            Self::Json => "json_content",
            Self::Html => "html_content",
            Self::Text => "text_content",
            Self::Doctags => "doctags_content",
            Self::Doclang => "doclang_content",
            Self::Dclx => return None,
        })
    }

    /// The file extension of its entry in a zip answer (docling-serve's).
    fn ext(self) -> &'static str {
        match self {
            Self::Md => "md",
            Self::Json => "json",
            Self::Html => "html",
            Self::Text => "txt",
            Self::Doctags => "doctags",
            Self::Doclang => "dclg.xml",
            Self::Dclx => "dclx",
        }
    }
}

/// What a compat request asks for beyond the shared conversion options.
#[derive(Clone, Debug)]
pub(crate) struct Ask {
    formats: Vec<Format>,
    /// `target_type=zip` / `{"kind": "zip"}` — a zip even for one document.
    zip: bool,
    image_mode: ImageMode,
}

fn truthy(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// docling-serve's 422 for a request registering callbacks when its
/// `DOCLING_SERVE_ENABLE_CALLBACKS` is off (docling-serve#780/#795).
pub(crate) const CALLBACKS_DISABLED: &str = "Callbacks are disabled by server policy.";

fn bad_value(name: &str, v: &str) -> ApiError {
    ApiError::Bad(format!("{name}: cannot read {v:?}"))
}

/// Map upstream's option fields — repeated `(name, value)` pairs, a list
/// option sending one pair per item, as multipart forms and the JSON options
/// object (flattened by [`json_fields`]) both arrive — onto this server's
/// options. docling's names are read first (`do_ocr` → `no_ocr`,
/// `force_ocr`, `do_table_structure`, `page_range`, `image_export_mode`,
/// `md_page_break_placeholder`, `do_pdf_heading_hierarchy`,
/// `md_compact_tables`, the enrichment switches, `pipeline`,
/// `ocr_engine` / `ocr_lang`); any other name this server knows as an option
/// of its own is set as on `/v1/convert` (`strict`, `password`, …); the
/// rest is ignored.
pub(crate) fn parse_fields(fields: &[(String, String)]) -> Result<(ConvertOptions, Ask), ApiError> {
    let mut opts = ConvertOptions::default();
    let mut formats: Vec<Format> = Vec::new();
    let mut zip = false;
    // docling-serve's form default (`ImageRefMode.EMBEDDED`).
    let mut image_mode = ImageMode::Embedded;
    let mut ocr_langs: Vec<String> = Vec::new();
    let mut page_range: Vec<String> = Vec::new();
    for (name, value) in fields {
        let flag = || truthy(value).ok_or_else(|| bad_value(name, value));
        let c = &mut opts.convert;
        match name.as_str() {
            "to_formats" => formats.extend(value.split(',').filter_map(Format::parse)),
            "image_export_mode" => {
                image_mode = match value.trim() {
                    "embedded" => ImageMode::Embedded,
                    // `referenced` writes image files next to the export —
                    // there is no such place in a response body.
                    "placeholder" | "referenced" => ImageMode::Placeholder,
                    _ => return Err(bad_value(name, value)),
                }
            }
            // Raw: a `\f` (Open WebUI's marker) is whitespace, not a value
            // to trim away.
            "md_page_break_placeholder" => c.page_break_placeholder = Some(value.clone()),
            "do_ocr" => c.no_ocr = Some(!flag()?),
            "force_ocr" => c.force_full_page_ocr = Some(flag()?),
            "do_table_structure" => c.no_table_former = Some(!flag()?),
            "do_pdf_heading_hierarchy" => c.heading_hierarchy = Some(flag()?),
            "md_compact_tables" => c.compact_tables = Some(flag()?),
            "do_code_enrichment" => c.do_code_enrichment = Some(flag()?),
            "do_formula_enrichment" => c.do_formula_enrichment = Some(flag()?),
            "do_picture_classification" => c.do_picture_classification = Some(flag()?),
            "document_timeout" => {
                c.document_timeout = Some(value.trim().parse().map_err(|_| bad_value(name, value))?)
            }
            "images_scale" => {
                c.images_scale = Some(value.trim().parse().map_err(|_| bad_value(name, value))?)
            }
            "page_range" => page_range.push(value.clone()),
            // EasyOCR/RapidOCR/macOS engines map onto the built-in PP-OCR;
            // the Tesseract spellings onto Tesseract.
            "ocr_engine" => {
                c.ocr_engine = matches!(value.trim(), "tesseract" | "tesserocr" | "tesseract_cli")
                    .then(|| "tesseract".to_string())
            }
            "ocr_lang" => ocr_langs.extend(
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_string),
            ),
            // Only the two pipelines this server has; docling's `asr` /
            // `legacy` select by input format here.
            "pipeline" => {
                // Named either way, so the operator's policy (docling-serve
                // #715) tells an explicit `standard` from none.
                c.pipeline = Some(match value.trim() {
                    "vlm" => "vlm".into(),
                    _ => "standard".into(),
                })
            }
            "target_type" => zip = target_is_zip(value)?,
            // This server sends no callbacks; dropping the field silently
            // would leave the client waiting for a webhook that never comes,
            // so it answers as docling-serve does with
            // `DOCLING_SERVE_ENABLE_CALLBACKS=false`.
            "callbacks" if !value.trim().is_empty() => {
                return Err(ApiError::Unsupported(CALLBACKS_DISABLED.into()))
            }
            // docling's `PictureDescriptionApiOptions` as JSON (#670): its
            // `url` is the endpoint, `params.model` the model, an
            // `Authorization: Bearer …` header the key, `prompt` and
            // `concurrency` theirs. `do_picture_description` switches the
            // pass on, as upstream.
            "picture_description_api" => picture_description_api(c, value)?,
            // `picture_description_local` names a model to run in-process
            // (SmolVLM, granite-vision); there is no in-process VLM here, so
            // it is accepted and ignored — `do_picture_description` then
            // describes through the server's DOCLING_RS_VLM_* endpoint, if
            // any, as it would without it.
            "picture_description_local" => {}
            other if is_own_option(other) => opts.set_text(other, value)?,
            _ => {}
        }
    }
    if let Some(pages) = pages_from(&page_range) {
        opts.convert.pages = Some(pages);
    }
    pick_ocr_lang(&mut opts.convert, &ocr_langs);
    opts.convert.validate().map_err(crate::bad)?;
    if formats.is_empty() {
        formats.push(Format::Md);
    }
    // A format named twice (`to_formats=md` twice) is filled once.
    let mut seen = Vec::new();
    formats.retain(|f| {
        let new = !seen.contains(f);
        seen.push(*f);
        new
    });
    Ok((
        opts,
        Ask {
            formats,
            zip,
            image_mode,
        },
    ))
}

/// Upstream's `target_type` field / `target.kind`: `inbody` (or unset) and
/// `zip` are served here. Anything else — above all `presigned_url`, which
/// docling's `DoclingServiceClient` asks for first — is refused with a 422
/// before anything is fetched or queued, worded as upstream's enum
/// validation error (`Unsupported target enum …`, carried in the body's
/// `detail`) so that client retries with `inbody` (#1267) instead of
/// receiving an in-body answer it cannot read as a presigned one.
fn target_is_zip(kind: &str) -> Result<bool, ApiError> {
    match kind.trim() {
        "" | "inbody" => Ok(false),
        "zip" => Ok(true),
        other => Err(ApiError::Unsupported(format!(
            "Unsupported target enum '{other}'. Supported values: inbody, zip. \
             (/v1/convert takes the object-store and put targets)"
        ))),
    }
}

/// docling's `PictureDescriptionApiOptions` (a JSON object: `url`,
/// `headers`, `params`, `prompt`, `concurrency`, …) onto the
/// `picture_description_*` options.
fn picture_description_api(c: &mut docling::ConvertOptions, value: &str) -> Result<(), ApiError> {
    let v: Value =
        serde_json::from_str(value).map_err(|_| bad_value("picture_description_api", value))?;
    let Value::Object(map) = v else {
        return Err(bad_value("picture_description_api", value));
    };
    let text = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if let Some(url) = text(map.get("url")) {
        c.picture_description_endpoint = Some(url);
    }
    if let Some(model) = map.get("params").and_then(|p| text(p.get("model"))) {
        c.picture_description_model = Some(model);
    }
    if let Some(Value::Object(headers)) = map.get("headers") {
        let auth = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .and_then(|(_, v)| v.as_str());
        if let Some(token) = auth.and_then(|a| {
            a.strip_prefix("Bearer ")
                .or_else(|| a.strip_prefix("bearer "))
        }) {
            c.picture_description_api_key = Some(token.trim().to_string());
        }
    }
    if let Some(prompt) = text(map.get("prompt")) {
        c.picture_description_prompt = Some(prompt);
    }
    if let Some(n) = map.get("concurrency").and_then(Value::as_u64) {
        c.picture_description_concurrency = Some(n as usize);
    }
    Ok(())
}

/// Whether `name` is an option of this server's own (`/v1/convert`'s
/// spelling) that the compat routes pass through unchanged.
fn is_own_option(name: &str) -> bool {
    docling::ConvertOptions::field_names()
        .iter()
        .any(|f| f == name)
        || matches!(name, "strict" | "skip_ocr")
}

/// docling's `page_range` — a `[first, last]` pair (repeated field, or a
/// JSON array) or a `"A-B"` string — as this server's `"A-B"`. Upstream's
/// default `(1, sys.maxsize)` and anything starting at 1 that ends past any
/// real document is the whole document: `None`.
fn pages_from(values: &[String]) -> Option<String> {
    let (a, b) = match values {
        [one] if one.contains('-') => {
            let (a, b) = one.split_once('-')?;
            (a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?)
        }
        [one] => {
            let n = one.trim().parse::<u64>().ok()?;
            (n, n)
        }
        [a, b] => (a.trim().parse().ok()?, b.trim().parse().ok()?),
        _ => return None,
    };
    if a <= 1 && b >= 1_000_000 {
        return None;
    }
    Some(format!("{a}-{}", b.min(1_000_000)))
}

/// docling's `ocr_lang` is a list of an engine's language codes (EasyOCR's
/// `en`/`de`, Tesseract's `eng`/`deu`). Under Tesseract the list joins into
/// its `-l` argument when every code is one Tesseract reads; under PP-OCR
/// the first code this build has a recognizer for wins (`en`, `zh`, …). A
/// list nothing here reads leaves the default — the conversion still runs.
fn pick_ocr_lang(c: &mut docling::ConvertOptions, langs: &[String]) {
    if langs.is_empty() {
        return;
    }
    let mut candidates: Vec<String> = Vec::new();
    if c.ocr_engine.as_deref() == Some("tesseract") {
        candidates.push(langs.join("+"));
    }
    candidates.extend(langs.iter().cloned());
    for candidate in candidates {
        c.ocr_lang = Some(candidate);
        if c.ocr_lang().is_ok() {
            return;
        }
    }
    c.ocr_lang = None;
}

/// A JSON options object as upstream's field pairs: a list becomes one pair
/// per item, a scalar one pair, `null` nothing, a nested object its JSON.
pub(crate) fn json_fields(options: &serde_json::Map<String, Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, value) in options {
        let scalar = |v: &Value| match v {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            other => Some(other.to_string()),
        };
        match value {
            Value::Array(items) => {
                out.extend(items.iter().filter_map(scalar).map(|v| (name.clone(), v)))
            }
            other => out.extend(scalar(other).map(|v| (name.clone(), v))),
        }
    }
    out
}

/// One document's `ExportDocumentResponse`: `filename` plus every content
/// field — the requested ones filled, the rest `null` as upstream sends
/// them. `doctags_content` stays `null`: this crate reads DocTags but has
/// no DocTags writer (DocLang, its successor, is `doclang_content`).
fn export_document(
    state: &AppState,
    filename: &str,
    document: Option<&DoclingDocument>,
    ask: &Ask,
    opts: &ConvertOptions,
) -> Value {
    let mut out = json!({
        "filename": filename,
        "md_content": null,
        "json_content": null,
        "html_content": null,
        "text_content": null,
        "doctags_content": null,
        "doclang_content": null,
    });
    let Some(doc) = document else {
        return out;
    };
    for f in &ask.formats {
        let Some(key) = f.key() else { continue };
        out[key] = match f {
            Format::Md => json!(markdown_string(state, doc, ask.image_mode, opts)),
            // #1258: `placeholder` leaves the pictures' bitmaps out.
            Format::Json => doc.export_to_json_value_with_images(ask.image_mode),
            Format::Html => json!(html_string(doc, ask.image_mode)),
            // #613: docling-core's `export_to_text`.
            Format::Text => json!(text_string(state, doc, opts)),
            Format::Doclang => json!(doc.export_to_doclang()),
            Format::Doctags | Format::Dclx => Value::Null,
        };
    }
    out
}

/// docling-serve's `ConvertDocumentResponse` for one conversion outcome. A
/// failed conversion is an envelope too (`status: "failure"`, the reason in
/// `errors[0].error_message`), never an HTTP error — what upstream's clients
/// read failures from.
fn envelope(
    state: &AppState,
    filename: &str,
    outcome: Result<Converted, ApiError>,
    ask: &Ask,
    opts: &ConvertOptions,
    started: Instant,
) -> Value {
    let (document, status, errors, confidence) = match &outcome {
        Ok(c) => (
            export_document(state, filename, Some(&c.document), ask, opts),
            c.status(),
            c.errors_json(),
            c.document.confidence.as_ref().map(|r| r.summary_json()),
        ),
        Err(_) => (
            export_document(state, filename, None, ask, opts),
            "failure",
            Value::Null,
            None,
        ),
    };
    let errors = match outcome {
        Err(e) => json!([{
            "component_type": "user_input",
            "module_name": "docling-rs",
            "error_message": api_error_message(e),
        }]),
        Ok(_) => errors,
    };
    let mut out = json!({
        "document": document,
        "status": status,
        "errors": errors,
        "processing_time": started.elapsed().as_secs_f64(),
        "timings": {},
    });
    if let Some(c) = confidence {
        out["confidence"] = c;
    }
    out
}

/// Convert every item and answer docling-serve's way: one document (and no
/// zip asked) → the `ConvertDocumentResponse` JSON; otherwise a zip of each
/// document's outputs as `<stem>.<ext>` (a failed one as
/// `<stem>.error.txt`), docling-serve's multi-document answer.
pub(crate) fn run(
    state: &AppState,
    items: Vec<(String, SourceItem)>,
    opts: &ConvertOptions,
    ask: &Ask,
) -> StoredResponse {
    let convert = |item: SourceItem| match item {
        Ok(source) => convert_document(state, source, opts),
        Err((_, e)) => Err(e),
    };
    if items.len() == 1 && !ask.zip {
        let (filename, item) = items.into_iter().next().expect("checked len");
        let started = Instant::now();
        let body = envelope(state, &filename, convert(item), ask, opts, started);
        return StoredResponse {
            errors: Vec::new(),
            content_type: "application/json",
            disposition: None,
            confidence: None,
            redaction: None,
            pdf_repairs: None,
            ocr_status: None,
            pages: Vec::new(),
            body: serde_json::to_vec(&body).expect("the envelope serializes"),
        };
    }
    // docling-serve#732: an archive of one document is named after it.
    let archive_name = match items.as_slice() {
        [(filename, _)] => crate::single_document_zip_filename(filename),
        _ => None,
    };
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (filename, item) in items {
        let stem = std::path::Path::new(&filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("document")
            .to_string();
        let mut unique = stem.clone();
        let mut n = 2;
        while !used.insert(unique.clone()) {
            unique = format!("{stem}-{n}");
            n += 1;
        }
        match convert(item) {
            Ok(c) => {
                let doc = export_document(state, &filename, Some(&c.document), ask, opts);
                for f in &ask.formats {
                    let Some(key) = f.key() else {
                        // `dclx`: the package itself.
                        entries.push((
                            format!("{unique}.{}", f.ext()),
                            docling::dclx::to_dclx_bytes(&c.document),
                        ));
                        continue;
                    };
                    let body = match &doc[key] {
                        Value::String(s) => s.clone().into_bytes(),
                        Value::Null => continue,
                        other => serde_json::to_vec_pretty(other).expect("JSON serializes"),
                    };
                    entries.push((format!("{unique}.{}", f.ext()), body));
                }
            }
            Err(e) => entries.push((
                format!("{unique}.error.txt"),
                api_error_message(e).into_bytes(),
            )),
        }
    }
    let refs: Vec<(&str, &[u8])> = entries
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    StoredResponse {
        errors: Vec::new(),
        content_type: "application/zip",
        disposition: Some(crate::content_disposition(
            archive_name
                .as_deref()
                .unwrap_or(crate::DEFAULT_ZIP_FILENAME),
            crate::DEFAULT_ZIP_FILENAME,
        )),
        confidence: None,
        redaction: None,
        pdf_repairs: None,
        ocr_status: None,
        pages: Vec::new(),
        body: docling::dclx::zip_bytes(refs),
    }
}

/// The uploaded files (`files`, repeatable; `file` too) and every other part
/// as an option field. Query parameters count as fields as well.
async fn read_upload(
    body: axum::extract::Request,
    query: HashMap<String, String>,
) -> Result<(Vec<(String, SourceItem)>, Vec<(String, String)>), ApiError> {
    let mut multipart = Multipart::from_request(body, &())
        .await
        .map_err(|e| ApiError::Bad(format!("expected a multipart/form-data upload: {e}")))?;
    let mut fields: Vec<(String, String)> = query.into_iter().collect();
    let mut items: Vec<(String, SourceItem)> = Vec::new();
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| multipart_error("bad multipart field", e))?
    {
        let name = field.name().unwrap_or("").to_string();
        if matches!(name.as_str(), "files" | "file") {
            // Open WebUI names the part after the uploaded file's full path;
            // its last component carries the extension that selects the format.
            let file_name = field
                .file_name()
                .map(|n| n.rsplit(['/', '\\']).next().unwrap_or(n).to_string())
                .ok_or_else(|| ApiError::Bad("a files part needs a filename".into()))?;
            let bytes = field
                .bytes()
                .await
                .map_err(|e| multipart_error("reading upload", e))?;
            items.extend(named_items(&file_name, bytes.to_vec()));
        } else {
            let value = field
                .text()
                .await
                .map_err(|e| multipart_error(&format!("reading field {name}"), e))?;
            fields.push((name, value));
        }
    }
    if items.is_empty() {
        return Err(ApiError::Bad("missing 'files' part".into()));
    }
    Ok((items, fields))
}

/// A named upload's items with their envelope filenames: itself, or a
/// `.zip`'s documents (#557) under their archive labels.
fn named_items(file_name: &str, bytes: Vec<u8>) -> Vec<(String, SourceItem)> {
    let items = sources_from_named_bytes(file_name, bytes);
    if items.len() == 1 {
        return items
            .into_iter()
            .map(|i| (file_name.to_string(), i))
            .collect();
    }
    items
        .into_iter()
        .map(|i| {
            let label = match &i {
                Ok(source) => source.name.clone(),
                Err((label, _)) => label.clone(),
            };
            (label, i)
        })
        .collect()
}

/// `POST /v1/convert/source`'s body: docling-serve's `sources` (`kind`-tagged
/// `http` / `file` / object-store items), or the 0.x `http_sources` /
/// `file_sources` lists; `options`; and a `target` (`inbody` or `zip`).
#[derive(Deserialize)]
struct SourceRequest {
    #[serde(default)]
    sources: Vec<passthrough::SourceSpec>,
    #[serde(default)]
    http_sources: Vec<LegacyHttp>,
    #[serde(default)]
    file_sources: Vec<LegacyFile>,
    #[serde(default)]
    options: serde_json::Map<String, Value>,
    /// The chunk routes' (#1259) conversion options — `options` there.
    #[serde(default)]
    convert_options: serde_json::Map<String, Value>,
    /// The chunk routes' chunker options (`max_tokens`, `tokenizer`, …).
    #[serde(default)]
    chunking_options: serde_json::Map<String, Value>,
    #[serde(default)]
    include_converted_doc: Option<Value>,
    target: Option<Value>,
    /// docling-serve's task callbacks (docling-serve#780) — refused, see
    /// [`CALLBACKS_DISABLED`].
    #[serde(default)]
    callbacks: Vec<Value>,
}

#[derive(Deserialize)]
struct LegacyHttp {
    url: String,
    #[serde(default)]
    headers: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct LegacyFile {
    base64_string: String,
    filename: String,
}

async fn read_source_request(
    state: &Arc<AppState>,
    body: axum::extract::Request,
    chunk: bool,
) -> Result<(Vec<(String, SourceItem)>, Vec<(String, String)>), ApiError> {
    let bytes = axum::body::to_bytes(body.into_body(), state.cfg.max_body_bytes)
        .await
        .map_err(|e| body_error("bad body", e))?;
    let req: SourceRequest =
        serde_json::from_slice(&bytes).map_err(|e| ApiError::Bad(format!("bad JSON body: {e}")))?;
    // The target is read before any source is gated or fetched: a refused one
    // (`presigned_url`, #1267) costs the client one round trip, not a
    // download it then repeats.
    let zip_target = match req
        .target
        .as_ref()
        .and_then(|t| t.get("kind"))
        .and_then(Value::as_str)
    {
        None => false,
        Some(kind) => target_is_zip(kind)?,
    };
    let mut specs = req.sources;
    specs.extend(
        req.http_sources
            .into_iter()
            .map(|h| passthrough::SourceSpec::Http {
                url: h.url,
                headers: h.headers,
            }),
    );
    // Upload names travel with their items so the envelope reports them.
    let mut names: Vec<Option<String>> = specs
        .iter()
        .map(|s| match s {
            passthrough::SourceSpec::File { filename, .. } => Some(filename.clone()),
            _ => None,
        })
        .collect();
    for f in req.file_sources {
        names.push(Some(f.filename.clone()));
        specs.push(passthrough::SourceSpec::File {
            base64_string: f.base64_string,
            filename: f.filename,
        });
    }
    if specs
        .iter()
        .any(|s| matches!(s, passthrough::SourceSpec::Http { .. }))
    {
        require_outbound(state, "URL inputs")?;
    }
    let single_names = names.len() == 1;
    let items = parse_source_specs(state, specs).await?;
    let named = items
        .into_iter()
        .map(|item| {
            let name = match (&item, single_names, names.first()) {
                (_, true, Some(Some(n))) => n.clone(),
                (Ok(source), ..) => source.name.clone(),
                (Err((label, _)), ..) => label.clone(),
            };
            (name, item)
        })
        .collect();
    // The chunk routes' body spells the multipart form's `convert_` /
    // `chunking_` prefixes as two objects; flattened back into the prefixed
    // fields, one reader ([`split_chunk_fields`]) serves both.
    let mut fields = if chunk {
        let mut fields: Vec<(String, String)> = json_fields(&req.convert_options)
            .into_iter()
            .map(|(k, v)| (format!("convert_{k}"), v))
            .collect();
        fields.extend(
            json_fields(&req.chunking_options)
                .into_iter()
                .map(|(k, v)| (format!("chunking_{k}"), v)),
        );
        if let Some(v) = &req.include_converted_doc {
            let mut m = serde_json::Map::new();
            m.insert("include_converted_doc".into(), v.clone());
            fields.extend(json_fields(&m));
        }
        fields
    } else {
        json_fields(&req.options)
    };
    if zip_target {
        fields.push(("target_type".into(), "zip".into()));
    }
    if !req.callbacks.is_empty() {
        fields.push(("callbacks".into(), Value::Array(req.callbacks).to_string()));
    }
    Ok((named, fields))
}

/// Admission control, then convert on the blocking pool under a conversion
/// permit — the sync half every compat route shares.
async fn answer(
    state: Arc<AppState>,
    items: Vec<(String, SourceItem)>,
    fields: Vec<(String, String)>,
) -> Result<Response, ApiError> {
    let (mut opts, ask) = parse_fields(&fields)?;
    state.pipeline_policy.apply(&mut opts.convert.pipeline)?;
    if let Some(msg) = state.overloaded() {
        return Err(ApiError::Overloaded(msg));
    }
    let permit = state
        .permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|e| ApiError::Internal(format!("semaphore: {e}")))?;
    let st = state.clone();
    // A disconnected client stops its conversion (#1260).
    let cancel = docling::CancelToken::new();
    let on_disconnect = CancelOnDrop::new(cancel.clone());
    let stored = tokio::task::spawn_blocking(move || {
        let _cancel = CancelScope::enter(cancel);
        let out = run(&st, items, &opts, &ask);
        trim_heap();
        out
    })
    .await
    .map_err(|e| ApiError::Internal(format!("convert task: {e}")))?;
    on_disconnect.disarm();
    drop(permit);
    Ok(stored.into_response())
}

/// docling's `TaskStatusResponse` for a queued compat task.
fn task_status(id: &str, status: &str) -> Value {
    task_status_of(id, "convert", status)
}

/// [`task_status`] of a `task_type` (`convert`, or `chunk` for #1259's).
fn task_status_of(id: &str, task_type: &str, status: &str) -> Value {
    json!({
        "task_id": id,
        "task_type": task_type,
        "task_status": status,
        "task_position": null,
        "task_meta": null,
    })
}

/// The async half: queue the conversion, answer the task's status.
fn submit(
    state: &Arc<AppState>,
    items: Vec<(String, SourceItem)>,
    fields: Vec<(String, String)>,
) -> Result<Response, ApiError> {
    let (mut opts, ask) = parse_fields(&fields)?;
    state.pipeline_policy.apply(&mut opts.convert.pipeline)?;
    if let Some(msg) = state.overloaded() {
        return Err(ApiError::Overloaded(msg));
    }
    let documents_total = items.len();
    let id = submit_job(state, documents_total, move |st, _rt| {
        Ok(run(st, items, &opts, &ask))
    })?;
    Ok(Json(task_status(&id, "pending")).into_response())
}

/// `POST /v1/convert/file` (and `/v1alpha/convert/file`).
pub(crate) async fn convert_file(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    body: axum::extract::Request,
) -> Result<Response, ApiError> {
    let (items, fields) = read_upload(body, query).await?;
    answer(state, items, fields).await
}

/// `POST /v1/convert/source` (and `/v1alpha/convert/source`).
pub(crate) async fn convert_source(
    State(state): State<Arc<AppState>>,
    body: axum::extract::Request,
) -> Result<Response, ApiError> {
    let (items, fields) = read_source_request(&state, body, false).await?;
    answer(state, items, fields).await
}

/// `POST /v1/convert/file/async`.
pub(crate) async fn convert_file_async(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    body: axum::extract::Request,
) -> Result<Response, ApiError> {
    let (items, fields) = read_upload(body, query).await?;
    submit(&state, items, fields)
}

/// `POST /v1/convert/source/async`.
pub(crate) async fn convert_source_async(
    State(state): State<Arc<AppState>>,
    body: axum::extract::Request,
) -> Result<Response, ApiError> {
    let (items, fields) = read_source_request(&state, body, false).await?;
    submit(&state, items, fields)
}

// ---------------------------------------------------------------------------
// Chunk routes (#1259)
// ---------------------------------------------------------------------------

/// docling's `HybridChunkerOptions.tokenizer` default — the model whose
/// `tokenizer.json` `download_dependencies.sh` puts at
/// `.models/chunk/tokenizer.json`, this server's own default.
const DEFAULT_TOKENIZER_ID: &str = "sentence-transformers/all-MiniLM-L6-v2";

/// What a chunk request asks for beyond the conversion: upstream's
/// `HybridChunkerOptions` / `HierarchicalChunkerOptions` (the chunker from
/// the route) and the export switches.
#[derive(Clone, Debug)]
pub(crate) struct ChunkAsk {
    kind: docling::chunks::ChunkerKind,
    options: docling::chunks::ChunkOptions,
    include_raw_text: bool,
    include_converted_doc: bool,
    zip: bool,
}

/// The route's `{chunker}` segment: `hybrid` | `hierarchical`.
fn chunker_kind(segment: &str) -> Option<docling::chunks::ChunkerKind> {
    docling::chunks::ChunkerKind::parse(segment).ok()
}

/// Upstream's `chunking_tokenizer` — a HuggingFace model id this server
/// cannot download — as a server-local `tokenizer.json`: the default model's
/// id is the server's default tokenizer (`None`); another id reads
/// `.models/chunk/<id>/tokenizer.json`; a `….json` value is a path, as the
/// native route's `chunk_tokenizer` is. Neither may leave the working
/// directory, and an id with no file is a 400, not a silent swap of the
/// tokenizer the chunk budgets are counted with.
fn chunk_tokenizer(value: &str) -> Result<Option<String>, ApiError> {
    let id = value.trim();
    if id.is_empty() || id == DEFAULT_TOKENIZER_ID {
        return Ok(None);
    }
    let safe = std::path::Path::new(id).components().all(|c| {
        matches!(
            c,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    });
    if !safe {
        return Err(ApiError::Bad(format!(
            "chunking_tokenizer must be a model id or a relative path without '..' \
             components, got {id:?}"
        )));
    }
    if id.ends_with(".json") {
        return Ok(Some(id.to_string()));
    }
    let rel = format!(".models/chunk/{id}/tokenizer.json");
    let resolved = docling_core::assets::resolve(&rel);
    if std::path::Path::new(&resolved).exists() {
        return Ok(Some(resolved));
    }
    Err(ApiError::Bad(format!(
        "chunking_tokenizer {id:?}: this server downloads no tokenizers — put the \
         model's tokenizer.json at {rel}, or pass a server-local tokenizer.json path \
         ({DEFAULT_TOKENIZER_ID} is the server's default)"
    )))
}

/// Split a chunk request's fields — the multipart form's, or the JSON body's
/// flattened into the same names — into the conversion options (`convert_*`,
/// read as [`parse_fields`] reads `/v1/convert/file`'s; `to_formats` is not
/// one) and the chunker's (`chunking_*`, `include_converted_doc`,
/// `target_type`). `use_markdown_tables` prints the tables as Markdown
/// tables (#1269), for either chunker as docling-serve's
/// `HierarchicalChunkerOptions` / `HybridChunkerOptions` both carry it; the
/// knobs with no equivalent here (`use_markdown_images`,
/// `image_placeholder`) are accepted and ignored, as the convert routes
/// ignore theirs; `chunker` is the route's.
pub(crate) fn split_chunk_fields(
    kind: docling::chunks::ChunkerKind,
    fields: &[(String, String)],
) -> Result<(ConvertOptions, Ask, ChunkAsk), ApiError> {
    use docling::chunks::ChunkerKind;
    let mut convert: Vec<(String, String)> = Vec::new();
    let mut chunk = ChunkAsk {
        kind,
        options: docling::chunks::ChunkOptions {
            chunker: Some(kind),
            ..Default::default()
        },
        include_raw_text: false,
        include_converted_doc: false,
        zip: false,
    };
    let hybrid = kind == ChunkerKind::Hybrid;
    for (name, value) in fields {
        if let Some(rest) = name.strip_prefix("convert_") {
            if rest != "to_formats" {
                convert.push((rest.to_string(), value.clone()));
            }
            continue;
        }
        let flag = || truthy(value).ok_or_else(|| bad_value(name, value));
        match name.as_str() {
            "chunking_include_raw_text" => chunk.include_raw_text = flag()?,
            "include_converted_doc" => chunk.include_converted_doc = flag()?,
            "target_type" => chunk.zip = target_is_zip(value)?,
            // `HierarchicalChunkerOptions` has no tokenizer fields.
            "chunking_max_tokens" if hybrid => {
                let n: usize = value
                    .trim()
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| bad_value(name, value))?;
                chunk.options.max_tokens = Some(n);
            }
            "chunking_merge_peers" if hybrid => chunk.options.merge_peers = Some(flag()?),
            "chunking_use_markdown_tables" => chunk.options.markdown_tables = Some(flag()?),
            "chunking_tokenizer" if hybrid => chunk.options.tokenizer = chunk_tokenizer(value)?,
            _ => {}
        }
    }
    if hybrid {
        hybrid_ready(&chunk.options)?;
    }
    let (opts, ask) = parse_fields(&convert)?;
    Ok((opts, ask, chunk))
}

/// Fail a hybrid request before converting anything when no tokenizer is
/// there to count with (or the build has no `chunking` feature).
fn hybrid_ready(options: &docling::chunks::ChunkOptions) -> Result<(), ApiError> {
    #[cfg(feature = "chunking")]
    {
        if options.tokenizer.is_none()
            && docling_core::env::nonempty("DOCLING_CHUNK_TOKENIZER").is_none()
        {
            docling_core::chunker::resolve_tokenizer_path(None).map_err(ApiError::Bad)?;
        }
        Ok(())
    }
    #[cfg(not(feature = "chunking"))]
    {
        let _ = options;
        Err(ApiError::Unsupported(
            "the hybrid chunker needs the `chunking` build feature (not enabled)".into(),
        ))
    }
}

/// One chunk as docling-serve's `ChunkedDocumentResultItem`: `text` is the
/// contextualized chunk (`chunker.contextualize`), `raw_text` the bare body
/// when asked for, `page_numbers` the sorted pages of its items'
/// provenance, `metadata` the document's `origin` and `has_image`.
/// `captions` stays `null`, as docling-core's chunkers leave it.
fn chunk_item(
    filename: &str,
    index: usize,
    record: docling::chunks::ChunkRecord,
    doc: &Value,
    include_raw_text: bool,
) -> Value {
    let mut pages = std::collections::BTreeSet::new();
    for item in &record.chunk.doc_items {
        let provs = item
            .self_ref
            .strip_prefix('#')
            .and_then(|pointer| doc.pointer(pointer))
            .and_then(|i| i.get("prov"))
            .and_then(Value::as_array);
        for p in provs.into_iter().flatten() {
            if let Some(n) = p.get("page_no").and_then(Value::as_u64) {
                pages.insert(n);
            }
        }
    }
    let refs: Vec<&str> = record
        .chunk
        .doc_items
        .iter()
        .map(|i| i.self_ref.as_str())
        .collect();
    let mut metadata = serde_json::Map::new();
    if let Some(origin) = doc.get("origin").filter(|o| !o.is_null()) {
        metadata.insert("origin".into(), origin.clone());
    }
    metadata.insert(
        "has_image".into(),
        json!(refs.iter().any(|r| r.starts_with("#/pictures/"))),
    );
    json!({
        "filename": filename,
        "chunk_index": index,
        "text": record.contextualized,
        "raw_text": if include_raw_text { json!(record.chunk.text) } else { Value::Null },
        "num_tokens": record.num_tokens,
        "headings": record.chunk.headings,
        "captions": null,
        "doc_items": refs,
        "page_numbers": pages,
        "metadata": metadata,
    })
}

/// docling-serve's `ExportResult` for a chunked document: its
/// `ExportDocumentResponse` carries the docling JSON only under
/// `include_converted_doc`.
fn export_result(
    filename: &str,
    json_content: Option<Value>,
    status: &str,
    errors: Value,
) -> Value {
    json!({
        "kind": "ExportResult",
        "content": {
            "filename": filename,
            "md_content": null,
            "json_content": json_content,
            "html_content": null,
            "text_content": null,
            "doctags_content": null,
            "doclang_content": null,
        },
        "status": status,
        "errors": errors,
        "timings": {},
    })
}

/// Convert and chunk every item: docling-serve's `ChunkDocumentResponse`
/// (`chunks`, `documents`, `processing_time`), or under `target_type=zip`
/// a zip holding it as `chunked_result.json`, as upstream writes it. A
/// document that fails to convert or chunk is a `failure` entry in
/// `documents` with no chunks, the others still answer.
pub(crate) fn run_chunks(
    state: &AppState,
    items: Vec<(String, SourceItem)>,
    opts: &ConvertOptions,
    chunk: &ChunkAsk,
) -> StoredResponse {
    let started = Instant::now();
    let mut chunks: Vec<Value> = Vec::new();
    let mut documents: Vec<Value> = Vec::new();
    let failure = |component: &str, message: String| {
        json!([{
            "component_type": component,
            "module_name": "docling-rs",
            "error_message": message,
        }])
    };
    for (filename, item) in items {
        let converted = match item {
            Ok(source) => convert_document(state, source, opts),
            Err((_, e)) => Err(e),
        };
        let c = match converted {
            Ok(c) => c,
            Err(e) => {
                documents.push(export_result(
                    &filename,
                    None,
                    "failure",
                    failure("user_input", api_error_message(e)),
                ));
                continue;
            }
        };
        match docling::chunks::chunk_list(&c.document, chunk.kind, &chunk.options) {
            Ok(records) => {
                // The provenance and origin the items report come from the
                // document's JSON, which the response may carry as well.
                let doc = c.document.export_to_json_value();
                chunks.extend(
                    records
                        .into_iter()
                        .enumerate()
                        .map(|(i, r)| chunk_item(&filename, i, r, &doc, chunk.include_raw_text)),
                );
                let json_content = chunk.include_converted_doc.then_some(doc);
                documents.push(export_result(
                    &filename,
                    json_content,
                    c.status(),
                    c.errors_json(),
                ));
            }
            Err(e) => documents.push(export_result(
                &filename,
                None,
                "failure",
                failure("chunking", e),
            )),
        }
    }
    let mut body = json!({
        "chunks": chunks,
        "documents": documents,
        "processing_time": started.elapsed().as_secs_f64(),
    });
    if chunk.zip {
        body["kind"] = json!("ChunkedDocumentResponse");
        let bytes = serde_json::to_vec(&body).expect("the chunk result serializes");
        return StoredResponse {
            errors: Vec::new(),
            content_type: "application/zip",
            disposition: Some(crate::content_disposition(
                crate::DEFAULT_ZIP_FILENAME,
                crate::DEFAULT_ZIP_FILENAME,
            )),
            confidence: None,
            redaction: None,
            pdf_repairs: None,
            ocr_status: None,
            pages: Vec::new(),
            body: docling::dclx::zip_bytes([("chunked_result.json", bytes.as_slice())]),
        };
    }
    StoredResponse {
        errors: Vec::new(),
        content_type: "application/json",
        disposition: None,
        confidence: None,
        redaction: None,
        pdf_repairs: None,
        ocr_status: None,
        pages: Vec::new(),
        body: serde_json::to_vec(&body).expect("the chunk response serializes"),
    }
}

/// An unknown `{chunker}` segment: upstream serves only its two chunkers.
fn chunk_not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response()
}

/// The sync chunk half: admission control, then convert and chunk on the
/// blocking pool under a conversion permit, as [`answer`] does.
async fn chunk_answer(
    state: Arc<AppState>,
    kind: docling::chunks::ChunkerKind,
    items: Vec<(String, SourceItem)>,
    fields: Vec<(String, String)>,
) -> Result<Response, ApiError> {
    let (mut opts, _, chunk) = split_chunk_fields(kind, &fields)?;
    state.pipeline_policy.apply(&mut opts.convert.pipeline)?;
    if let Some(msg) = state.overloaded() {
        return Err(ApiError::Overloaded(msg));
    }
    let permit = state
        .permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|e| ApiError::Internal(format!("semaphore: {e}")))?;
    let st = state.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let out = run_chunks(&st, items, &opts, &chunk);
        trim_heap();
        out
    })
    .await
    .map_err(|e| ApiError::Internal(format!("chunk task: {e}")))?;
    drop(permit);
    Ok(stored.into_response())
}

/// The async chunk half: queue it, answer a `chunk` task's status.
fn chunk_submit(
    state: &Arc<AppState>,
    kind: docling::chunks::ChunkerKind,
    items: Vec<(String, SourceItem)>,
    fields: Vec<(String, String)>,
) -> Result<Response, ApiError> {
    let (mut opts, _, chunk) = split_chunk_fields(kind, &fields)?;
    state.pipeline_policy.apply(&mut opts.convert.pipeline)?;
    if let Some(msg) = state.overloaded() {
        return Err(ApiError::Overloaded(msg));
    }
    let id = submit_job(state, items.len(), move |st, _rt| {
        Ok(run_chunks(st, items, &opts, &chunk))
    })?;
    Ok(Json(task_status_of(&id, "chunk", "pending")).into_response())
}

/// `POST /v1/chunk/{hybrid,hierarchical}/file` — multipart `files` plus
/// `convert_*` / `chunking_*` fields.
pub(crate) async fn chunk_file(
    State(state): State<Arc<AppState>>,
    Path(chunker): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    body: axum::extract::Request,
) -> Result<Response, ApiError> {
    let Some(kind) = chunker_kind(&chunker) else {
        return Ok(chunk_not_found());
    };
    let (items, fields) = read_upload(body, query).await?;
    chunk_answer(state, kind, items, fields).await
}

/// `POST /v1/chunk/{hybrid,hierarchical}/source` — JSON `sources`,
/// `convert_options`, `chunking_options`, `include_converted_doc`, `target`.
pub(crate) async fn chunk_source(
    State(state): State<Arc<AppState>>,
    Path(chunker): Path<String>,
    body: axum::extract::Request,
) -> Result<Response, ApiError> {
    let Some(kind) = chunker_kind(&chunker) else {
        return Ok(chunk_not_found());
    };
    let (items, fields) = read_source_request(&state, body, true).await?;
    chunk_answer(state, kind, items, fields).await
}

/// `POST /v1/chunk/{hybrid,hierarchical}/file/async`.
pub(crate) async fn chunk_file_async(
    State(state): State<Arc<AppState>>,
    Path(chunker): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    body: axum::extract::Request,
) -> Result<Response, ApiError> {
    let Some(kind) = chunker_kind(&chunker) else {
        return Ok(chunk_not_found());
    };
    let (items, fields) = read_upload(body, query).await?;
    chunk_submit(&state, kind, items, fields)
}

/// `POST /v1/chunk/{hybrid,hierarchical}/source/async`.
pub(crate) async fn chunk_source_async(
    State(state): State<Arc<AppState>>,
    Path(chunker): Path<String>,
    body: axum::extract::Request,
) -> Result<Response, ApiError> {
    let Some(kind) = chunker_kind(&chunker) else {
        return Ok(chunk_not_found());
    };
    let (items, fields) = read_source_request(&state, body, true).await?;
    chunk_submit(&state, kind, items, fields)
}

/// `GET /v1/status/poll/{task_id}`: docling's `TaskStatusResponse` for any
/// task (compat or `/v1/convert/async`); an unknown or expired id is a 404
/// with upstream's `detail`.
pub(crate) async fn status_poll(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let mut jobs = state.jobs.lock().unwrap();
    crate::purge_expired(&mut jobs, state.cfg.result_ttl_secs);
    match jobs.get(&id) {
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Task not found."})),
        )
            .into_response(),
        Some(job) => {
            let mut body = task_status(&id, job.state.as_str());
            if let JobState::Failure(_, msg, _) = &job.state {
                body["error_message"] = json!(msg);
            }
            Json(body).into_response()
        }
    }
}

/// `X-Api-Key` (docling-serve's `DOCLING_SERVE_API_KEY`): when a key is
/// configured, every `/v1` and `/v1alpha` request must carry it; the
/// health, readiness, metrics and docs routes stay open, as upstream's do.
pub(crate) async fn require_api_key(
    State(key): State<Option<Arc<str>>>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(key) = key else {
        return next.run(request).await;
    };
    let path = request.uri().path();
    let guarded = path.starts_with("/v1/") || path.starts_with("/v1alpha/");
    let given = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    if guarded && given != Some(&*key) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "X-Api-Key")],
            Json(json!({"detail": "Api key is required as X-Api-Key header."})),
        )
            .into_response();
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    /// Open WebUI's fields plus a typical `DOCLING_PARAMS`: docling's names
    /// map onto ours, what has no equivalent is ignored, nothing fails.
    #[test]
    fn upstream_fields_map_and_unknown_ones_are_ignored() {
        let (opts, ask) = parse_fields(&pairs(&[
            ("image_export_mode", "placeholder"),
            ("md_page_break_placeholder", "\u{c}"),
            ("to_formats", "md"),
            ("to_formats", "json"),
            ("do_ocr", "false"),
            ("ocr_engine", "easyocr"),
            ("ocr_lang", "fr"),
            ("ocr_lang", "en"),
            ("pdf_backend", "dlparse_v4"),
            ("table_mode", "accurate"),
            ("do_table_structure", "true"),
            ("abort_on_error", "false"),
            ("page_range", "2"),
            ("page_range", "5"),
            ("do_picture_description", "true"),
            (
                "picture_description_api",
                r#"{"url": "http://x/v1", "headers": {"Authorization": "Bearer sk-1"}, "params": {"model": "gpt-4o-mini", "max_tokens": 200}, "prompt": "Describe.", "concurrency": 3, "timeout": 20}"#,
            ),
            ("picture_description_local", r#"{"repo_id": "HuggingFaceTB/SmolVLM-256M-Instruct"}"#),
        ]))
        .expect("parses");
        {
            let c = &opts.convert;
            assert_eq!(c.do_picture_description, Some(true));
            assert_eq!(
                c.picture_description_endpoint.as_deref(),
                Some("http://x/v1")
            );
            assert_eq!(c.picture_description_model.as_deref(), Some("gpt-4o-mini"));
            assert_eq!(c.picture_description_api_key.as_deref(), Some("sk-1"));
            assert_eq!(c.picture_description_prompt.as_deref(), Some("Describe."));
            assert_eq!(c.picture_description_concurrency, Some(3));
        }
        assert_eq!(ask.formats, [Format::Md, Format::Json]);
        assert_eq!(ask.image_mode, ImageMode::Placeholder);
        let c = &opts.convert;
        assert_eq!(c.page_break_placeholder.as_deref(), Some("\u{c}"));
        assert_eq!(c.no_ocr, Some(true));
        assert_eq!(c.no_table_former, Some(false));
        assert_eq!(c.ocr_engine, None, "EasyOCR maps onto the built-in engine");
        assert_eq!(
            c.ocr_lang.as_deref(),
            Some("en"),
            "the first code PP-OCR reads"
        );
        assert_eq!(c.pages.as_deref(), Some("2-5"));
    }

    #[test]
    fn defaults_and_whole_document_ranges() {
        let (opts, ask) = parse_fields(&[]).expect("empty is fine");
        assert_eq!(ask.formats, [Format::Md]);
        assert_eq!(
            ask.image_mode,
            ImageMode::Embedded,
            "docling-serve's default"
        );
        assert!(!ask.zip);
        assert_eq!(opts.convert.pages, None);
        assert_eq!(
            pages_from(&["1".into(), "9223372036854775807".into()]),
            None
        );
        assert_eq!(pages_from(&["3-4".into()]).as_deref(), Some("3-4"));
        let (_, ask) = parse_fields(&pairs(&[("target_type", "zip")])).unwrap();
        assert!(ask.zip);
    }

    #[test]
    fn json_options_flatten_like_form_fields() {
        let v: Value = serde_json::from_str(
            r#"{"to_formats": ["md", "text"], "do_ocr": false, "page_range": [1, 3],
                "ocr_lang": null, "pdf_backend": "dlparse_v4"}"#,
        )
        .unwrap();
        let fields = json_fields(v.as_object().unwrap());
        let (opts, ask) = parse_fields(&fields).unwrap();
        assert_eq!(ask.formats, [Format::Md, Format::Text]);
        assert_eq!(opts.convert.no_ocr, Some(true));
        assert_eq!(opts.convert.pages.as_deref(), Some("1-3"));
    }
}
