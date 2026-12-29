//! REST API over the server ([`App`]): documents, search in every retrieval
//! mode, settings, watched collections, webhooks and the event stream.
//!
//! Authentication is a static API-key list from config (`RAG_API_KEYS`), accepted
//! as `X-Api-Key: <key>`, `Authorization: Bearer <key>`, or — for links a browser
//! opens directly and WebSockets, where no header can be set — `?api_key=<key>`.
//! Auth is fail-closed: [`router`] errors when the key list is empty. `GET /`
//! and `GET /health` are public.
//!
//! | Method | Path | Description |
//! |---|---|---|
//! | GET | `/` | the web app (public; one self-contained page, `web/`) |
//! | GET | `/health` | liveness probe (public); `llm`: answers configured |
//! | GET | `/api/stats` | document / chunk counts |
//! | GET | `/api/documents` | all documents; with `offset`/`limit` a page, filtered by `collection`, `folder`, `ext`, `since`, `until`, `q` |
//! | POST | `/api/documents` | `?name=file.pdf` + enrich flags, raw bytes body → ingest |
//! | GET | `/api/documents/{id}` | one document by id |
//! | GET | `/api/documents/{id}/markdown` | the parsed Markdown (`text/markdown`) |
//! | DELETE | `/api/documents/{id}` | remove the document and all its chunks |
//! | GET, POST | `/api/search` | `{"query", "mode?", "top_k?", "answer?", "extend?", "collection?"}` |
//! | GET, PUT | `/api/settings` | settings with their source; PUT `{key: value|null}`, `?reindex=true` |
//! | POST | `/api/settings/test` | `{"target": "store"|"embed"|"llm", "changes": {…}}`: try a configuration without storing it |
//! | POST | `/api/chat` | `{"messages": [{role, content}], "mode?", "top_k?", "collection?", "answer?", "rerank?"}`: answer with citations |
//! | GET | `/api/files` | file entries across collections (`?status=failed`, `collection`, `q`, `offset`, `limit`) |
//! | GET | `/api/sources/folder/dirs` | the server-side folder picker (`?path=`) |
//! | POST | `/api/webhooks/{id}/test` | send one `webhook.test` delivery now |
//! | GET, POST | `/api/collections` | watched collections with status; create |
//! | GET, PUT, DELETE | `/api/collections/{id}` | one collection; update; delete with its documents |
//! | POST | `/api/collections/{id}/sync` | sync now (`?wait=true` returns the report) |
//! | POST | `/api/collections/{id}/pause`, `/resume` | stop / restart watching |
//! | GET | `/api/collections/{id}/files` | the file index: each file's state |
//! | GET, POST | `/api/webhooks` | webhooks; create (the secret is returned once) |
//! | GET, PUT, DELETE | `/api/webhooks/{id}` | one webhook; update; delete |
//! | GET | `/api/webhooks/{id}/deliveries` | its recent deliveries |
//! | GET | `/api/events` | WebSocket: the event stream (`?collection=`, `?types=`) |
//! | GET, POST | `/api/connections` | accounts collections read through; POST a service account |
//! | GET, DELETE | `/api/connections/{id}` | one connection; delete (refused while a collection uses it) |
//! | GET | `/api/oauth/google/start` | `?name=`: the Google consent URL to open (`auth_url`) |
//! | GET | `/oauth/callback` | Google's redirect back (public; the `state` authorizes it) |
//! | GET | `/api/sources/gdrive/{connection}/folders` | the folder picker (`?parent=`; top: folders + shared drives) |
//!
//! Search modes: `vector`, `bm25`, `hybrid`, `multi-query`, `hyde`. With
//! `answer=true` the LLM synthesizes a grounded answer (needs an LLM:
//! `llm.base_url` / `llm.api_key`).

use crate::app::{App, SettingsUpdate};
use crate::collections::{self, Collection, CollectionInput};
use crate::events;
use crate::model::RetrievalMode;
use crate::pipeline::{ConvertOptions, IngestOutcome, Pipeline};
use crate::source::SourceRef;
use crate::webhooks::WebhookInput;
use crate::{RagError, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;

struct AppState {
    app: Arc<App>,
    keys: HashSet<String>,
}

/// Build the router around an existing pipeline, with the server state in
/// memory (no stored settings, collections or webhooks survive a restart).
/// Errors if `keys` is empty (auth is fail-closed). The server binary uses
/// [`router_for`] over an [`App`] opened on the database.
pub fn router(pipeline: Pipeline, keys: Vec<String>) -> Result<Router> {
    let app = App::from_pipeline(pipeline);
    app.webhooks.spawn_dispatcher(&app.bus);
    router_for(app, keys)
}

/// Build the router over a server. Errors if `keys` is empty.
pub fn router_for(app: Arc<App>, keys: Vec<String>) -> Result<Router> {
    if keys.is_empty() {
        return Err(RagError::config(
            "RAG_API_KEYS must contain at least one key to start the REST API",
        ));
    }
    let state = Arc::new(AppState {
        app,
        keys: keys.into_iter().collect(),
    });

    let protected = Router::new()
        .route("/api/stats", get(stats))
        .route("/api/documents", get(list_documents).post(upload_document))
        .route(
            "/api/documents/{id}",
            get(get_document).delete(delete_document),
        )
        .route("/api/documents/{id}/markdown", get(document_markdown))
        .route("/api/search", get(search_get).post(search_post))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/settings/test", post(test_settings))
        .route("/api/chat", post(chat))
        .route("/api/files", get(list_files))
        .route("/api/sources/folder/dirs", get(folder_dirs))
        .route(
            "/api/collections",
            get(list_collections).post(create_collection),
        )
        .route(
            "/api/collections/{id}",
            get(get_collection)
                .put(update_collection)
                .delete(delete_collection),
        )
        .route("/api/collections/{id}/sync", post(sync_collection))
        .route("/api/collections/{id}/pause", post(pause_collection))
        .route("/api/collections/{id}/resume", post(resume_collection))
        .route("/api/collections/{id}/files", get(collection_files))
        .route("/api/webhooks", get(list_webhooks).post(create_webhook))
        .route(
            "/api/webhooks/{id}",
            get(get_webhook).put(update_webhook).delete(delete_webhook),
        )
        .route("/api/webhooks/{id}/deliveries", get(webhook_deliveries))
        .route("/api/webhooks/{id}/test", post(test_webhook))
        .route("/api/events", get(events_ws))
        .route(
            "/api/connections",
            get(list_connections).post(create_connection),
        )
        .route(
            "/api/connections/{id}",
            get(get_connection).delete(delete_connection),
        )
        .route("/api/oauth/google/start", get(oauth_google_start))
        .route(
            "/api/sources/gdrive/{connection}/folders",
            get(gdrive_folders),
        )
        // Uploads are raw document bytes; axum's 2 MB default would reject
        // any real PDF. 256 MiB comfortably covers the corpus' heaviest docs.
        .layer(DefaultBodyLimit::max(256 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), auth));

    Ok(Router::new()
        // The web app (#1362): one self-contained page built from `web/`
        // (Vite, everything inlined), no external assets. Public like
        // /health — the page holds no data; every API call it makes carries
        // the key the user stored in localStorage.
        .route("/", get(web_app))
        // Browsers ask for it on their own, without the key: answered here,
        // not by the key check.
        .route("/favicon.ico", get(favicon))
        .route("/health", get(health))
        // Google's redirect after consent: a browser navigation that carries
        // no API key; the one-time `state` of a started authorization is
        // what admits it.
        .route("/oauth/callback", get(oauth_callback))
        .merge(protected)
        .with_state(state))
}

/// Liveness probe, plus what the deployment can do: `llm` says whether
/// answer synthesis is configured (`OPENROUTER_API_KEY`), so the UI can grey
/// out "LLM answer" with the reason instead of surfacing a 400 after the
/// fact. Holds no data, so it stays public like `/`.
async fn health(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let pipeline = state.app.pipeline();
    let llm = pipeline.has_llm();
    Json(json!({
        "status": "ok",
        "llm": llm,
        "llm_model": llm.then(|| pipeline.config().llm_model.clone()),
    }))
}

/// Bind `addr` and serve an in-memory server around `pipeline` until the
/// process is stopped ([`router`]).
pub async fn serve(pipeline: Pipeline, addr: &str, keys: Vec<String>) -> Result<()> {
    serve_router(router(pipeline, keys)?, addr).await
}

/// Bind `addr` and serve `app` until the process is stopped.
pub async fn serve_app(app: Arc<App>, addr: &str, keys: Vec<String>) -> Result<()> {
    serve_router(router_for(app, keys)?, addr).await
}

async fn serve_router(app: Router, addr: &str) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| RagError::config(format!("cannot bind {addr}: {e}")))?;
    tracing::info!(%addr, "REST API listening");
    axum::serve(listener, app)
        .await
        .map_err(|e| RagError::config(format!("server error: {e}")))
}

async fn auth(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let provided = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::to_string)
        })
        // Links the browser opens directly (e.g. the UI's "md" view) cannot
        // set headers, so the key is also accepted as a query parameter.
        .or_else(|| query_param(req.uri().query(), "api_key"));
    match provided {
        Some(key) if state.keys.contains(&key) => next.run(req).await,
        _ => err(StatusCode::UNAUTHORIZED, "invalid or missing API key").into_response(),
    }
}

/// One value out of a raw query string, percent-decoded (`+` is a space).
fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = [bytes[i + 1], bytes[i + 2]];
                match std::str::from_utf8(&hex)
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

type ApiResult = std::result::Result<Response, (StatusCode, Json<serde_json::Value>)>;

fn err(code: StatusCode, msg: impl std::fmt::Display) -> (StatusCode, Json<serde_json::Value>) {
    (code, Json(json!({"error": msg.to_string()})))
}

fn internal(e: RagError) -> (StatusCode, Json<serde_json::Value>) {
    err(StatusCode::INTERNAL_SERVER_ERROR, e)
}

async fn stats(State(state): State<Arc<AppState>>) -> ApiResult {
    let pipeline = state.app.pipeline();
    let store = pipeline.store();
    let documents = store.count_documents().await.map_err(internal)?;
    let chunks = store.count_chunks().await.map_err(internal)?;
    Ok(Json(json!({"documents": documents, "chunks": chunks})).into_response())
}

/// Paging for `GET /api/documents`.
#[derive(Debug, Default, Deserialize)]
struct PageParams {
    offset: Option<usize>,
    limit: Option<usize>,
    collection: Option<String>,
    folder: Option<String>,
    ext: Option<String>,
    since: Option<String>,
    until: Option<String>,
    q: Option<String>,
}

impl PageParams {
    fn is_paged(&self) -> bool {
        self.offset.is_some()
            || self.limit.is_some()
            || self.collection.is_some()
            || self.folder.is_some()
            || self.ext.is_some()
            || self.since.is_some()
            || self.until.is_some()
            || self.q.is_some()
    }

    fn filter(&self) -> crate::store::DocFilter {
        crate::store::DocFilter {
            collection: self.collection.clone(),
            folder: self.folder.clone(),
            ext: self.ext.clone(),
            since: self.since.clone(),
            until: self.until.clone(),
            q: self.q.clone(),
        }
    }
}

/// The largest page `GET /api/documents` returns.
const MAX_PAGE: usize = 1000;

/// `GET /api/documents`: with `offset`, `limit` or `collection`, one page
/// (newest first, at most [`MAX_PAGE`]) and the `total` — the parsed
/// Markdown never leaves the database for it, so a corpus of any size pages
/// in constant memory. Without them, every document (the pre-#1360 shape,
/// for small stores).
async fn list_documents(
    State(state): State<Arc<AppState>>,
    Query(page): Query<PageParams>,
) -> ApiResult {
    let pipeline = state.app.pipeline();
    if !page.is_paged() {
        let docs = pipeline.store().list_documents().await.map_err(internal)?;
        let docs: Vec<serde_json::Value> = docs.iter().map(doc_json).collect();
        return Ok(Json(json!({"documents": docs})).into_response());
    }
    let (offset, limit) = (
        page.offset.unwrap_or(0),
        page.limit.unwrap_or(100).clamp(1, MAX_PAGE),
    );
    let (docs, total) = pipeline
        .store()
        .list_documents_page(offset, limit, &page.filter())
        .await
        .map_err(internal)?;
    let docs: Vec<serde_json::Value> = docs.iter().map(doc_json).collect();
    Ok(Json(json!({
        "documents": docs,
        "total": total,
        "offset": offset,
        "limit": limit,
    }))
    .into_response())
}

/// A document as the JSON API exposes it: metadata minus the full parsed
/// Markdown, which can be megabytes — the UI polls the document list, and
/// the text has its own endpoint (`…/{id}/markdown`).
fn doc_json(doc: &crate::model::Document) -> serde_json::Value {
    let mut v = serde_json::to_value(doc).unwrap_or_default();
    if let Some(meta) = v.get_mut("metadata").and_then(|m| m.as_object_mut()) {
        if meta.remove("markdown").is_some() {
            meta.insert("has_markdown".into(), json!(true));
        }
    }
    v
}

/// Upload parameters: the file name (drives format detection) as `?name=`,
/// plus optional enrichment switches (`?enrich_pictures=true&…`) mapping to
/// docling's enrichment models — each needs its model files on disk
/// (`download_dependencies.sh`; code/formula need `--enrich`).
#[derive(Debug, Deserialize)]
struct UploadParams {
    name: String,
    #[serde(default)]
    enrich_pictures: bool,
    #[serde(default)]
    enrich_code: bool,
    #[serde(default)]
    enrich_formulas: bool,
}

/// `POST /api/documents?name=report.pdf` with the raw file bytes as the body:
/// convert → chunk → embed → store, exactly the ingest pipeline. Responds
/// with the outcome (`ingested` + chunk count, or `skipped` when an identical
/// document is already stored).
async fn upload_document(
    State(state): State<Arc<AppState>>,
    Query(params): Query<UploadParams>,
    body: axum::body::Bytes,
) -> ApiResult {
    // Keep only the final path segment: the name is caller-supplied and only
    // needed for format detection + display, never as a filesystem path.
    let name = params
        .name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    if name.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "name must not be empty"));
    }
    if body.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "empty body"));
    }
    let r = SourceRef {
        uri: format!("upload:///{name}"),
        name: name.clone(),
        rel_path: name.clone(),
    };
    let opts = ConvertOptions {
        enrich_pictures: params.enrich_pictures,
        enrich_code: params.enrich_code,
        enrich_formulas: params.enrich_formulas,
        ..Default::default()
    };
    let pipeline = state.app.pipeline();
    match pipeline
        .ingest_document(&r, body.to_vec(), opts, &Default::default())
        .await
    {
        Ok(crate::pipeline::Ingested {
            outcome: IngestOutcome::Ingested(chunks),
            doc_id,
        }) => {
            // Include the stored row's id + per-phase processing metrics so
            // the caller (the UI) can show where the time went.
            let metrics = match &doc_id {
                Some(id) => pipeline
                    .store()
                    .get_document(id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|d| d.metadata.get("metrics").cloned()),
                None => None,
            };
            Ok(Json(json!({
                "outcome": "ingested",
                "name": name,
                "chunks": chunks,
                "id": doc_id,
                "metrics": metrics,
            }))
            .into_response())
        }
        Ok(_) => Ok(Json(json!({
            "outcome": "skipped",
            "name": name,
        }))
        .into_response()),
        // A document the converter rejects is the caller's input, not ours.
        Err(e @ RagError::Conversion(_)) => Err(err(StatusCode::BAD_REQUEST, e)),
        Err(other) => Err(internal(other)),
    }
}

/// `DELETE /api/documents/{id}`: remove the document and all its chunks.
async fn delete_document(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    let pipeline = state.app.pipeline();
    if pipeline
        .store()
        .get_document(&id)
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(err(
            StatusCode::NOT_FOUND,
            format!("no document with id '{id}'"),
        ));
    }
    pipeline
        .store()
        .delete_document(&id)
        .await
        .map_err(internal)?;
    // The keyword index still holds this document's chunks.
    pipeline.invalidate_keyword_index();
    Ok(Json(json!({"deleted": id})).into_response())
}

async fn get_document(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    let pipeline = state.app.pipeline();
    match pipeline.store().get_document(&id).await.map_err(internal)? {
        Some(doc) => {
            // Augment with the live chunk count and an in-progress marker
            // (the document row exists with a `pending:` hash while its
            // ingest is still running) — the UI polls this during uploads.
            let chunks = pipeline
                .store()
                .count_chunks_for(&doc.id)
                .await
                .map_err(internal)?;
            let processing = doc.hash.starts_with("pending:");
            let mut body = doc_json(&doc);
            if let Some(obj) = body.as_object_mut() {
                obj.insert("chunks".into(), json!(chunks));
                obj.insert("processing".into(), json!(processing));
                // A watched file being converted: its live progress.
                let live = doc
                    .collection_id
                    .as_deref()
                    .and_then(|c| state.app.live(c))
                    .and_then(|l| l.files.get(&doc.source_uri).cloned());
                if let Some(f) = live {
                    obj.insert("live".into(), json!(f));
                }
            }
            Ok(Json(body).into_response())
        }
        None => Err(err(
            StatusCode::NOT_FOUND,
            format!("no document with id '{id}'"),
        )),
    }
}

/// `GET /api/documents/{id}/markdown`: the parsed Markdown as stored at
/// ingest, served as `text/markdown` so a browser tab renders/downloads it
/// directly. 404 for unknown ids and for documents ingested before the
/// Markdown was persisted (re-upload to backfill).
async fn document_markdown(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult {
    let doc = state
        .app
        .pipeline()
        .store()
        .get_document(&id)
        .await
        .map_err(internal)?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, format!("no document with id '{id}'")))?;
    match doc.metadata.get("markdown").and_then(|m| m.as_str()) {
        Some(md) => Ok((
            [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
            md.to_string(),
        )
            .into_response()),
        // Still converting: what is converted so far, marked partial.
        None => match state.app.pipeline().partial_markdown(&doc.id) {
            Some(md) => Ok((
                [
                    (header::CONTENT_TYPE, "text/markdown; charset=utf-8"),
                    (header::HeaderName::from_static("x-docling-partial"), "true"),
                ],
                md,
            )
                .into_response()),
            None => Err(err(
                StatusCode::NOT_FOUND,
                "no stored markdown for this document (ingested before markdown was persisted — re-upload to backfill)",
            )),
        },
    }
}

/// Search parameters, shared by the GET (query-string) and POST (JSON) forms.
#[derive(Debug, Deserialize)]
struct SearchParams {
    /// The search query (`q` also accepted on GET).
    #[serde(alias = "q")]
    query: String,
    /// vector | bm25 | hybrid | multi-query | hyde. Defaults to the configured mode.
    mode: Option<String>,
    /// Number of results (default: configured top_k).
    #[serde(alias = "k")]
    top_k: Option<usize>,
    /// Also synthesize an LLM answer grounded in the results.
    #[serde(default)]
    answer: bool,
    /// Extend every hit with its ordinal neighbors (one chunk before, one
    /// after, same document) — each result gains a `context` string. Purely
    /// presentational: scoring and the LLM answer see the original chunks.
    #[serde(default)]
    extend: bool,
    /// Search only these collections: an id, comma-separated ids, or (JSON)
    /// a list of ids.
    #[serde(default, alias = "collections")]
    collection: Option<OneOrMany>,
    /// Reorder the hits with the LLM (it reads three times `top_k`
    /// candidates and keeps `top_k`).
    #[serde(default)]
    rerank: bool,
}

/// A string (comma-separated) or a list of strings.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        let items = match self {
            OneOrMany::One(s) => s.split(',').map(str::to_string).collect(),
            OneOrMany::Many(v) => v,
        };
        items
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

/// Serialize hits, optionally widening each one to `prev + hit + next` from
/// the store (adjacent window chunks may repeat their small overlap — that's
/// inherent to the chunker, not stitched away here).
async fn results_json(
    state: &Arc<AppState>,
    hits: &[crate::model::Scored],
    extend: bool,
) -> serde_json::Value {
    // Each hit names its document (title, path, the link to the source),
    // so a result or a citation can say where it comes from without a
    // request per hit.
    let store = state.app.pipeline().store().clone();
    let mut docs: HashMap<String, serde_json::Value> = HashMap::new();
    for hit in hits {
        if docs.contains_key(&hit.chunk.doc_id) {
            continue;
        }
        let doc = match store.get_document(&hit.chunk.doc_id).await {
            Ok(Some(d)) => json!({
                "id": d.id,
                "title": d.title,
                "source_uri": d.source_uri,
                "collection_id": d.collection_id,
                "path": d.metadata.get("path"),
                "source_url": d.metadata.get("source_url"),
            }),
            _ => serde_json::Value::Null,
        };
        docs.insert(hit.chunk.doc_id.clone(), doc);
    }
    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        let mut v = json!(hit);
        if let Some(obj) = v.as_object_mut() {
            obj.insert("document".into(), docs[&hit.chunk.doc_id].clone());
        }
        if !extend {
            out.push(v);
            continue;
        }
        let context = state
            .app
            .pipeline()
            .store()
            .chunk_neighborhood(&hit.chunk.doc_id, hit.chunk.ordinal)
            .await
            .map(|n| {
                n.iter()
                    .map(|c| c.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_else(|_| hit.chunk.text.clone());
        if let Some(obj) = v.as_object_mut() {
            obj.insert("context".into(), json!(context));
        }
        out.push(v);
    }
    json!(out)
}

async fn search_get(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchParams>,
) -> ApiResult {
    run_search(state, params).await
}

async fn search_post(
    State(state): State<Arc<AppState>>,
    Json(params): Json<SearchParams>,
) -> ApiResult {
    run_search(state, params).await
}

async fn run_search(state: Arc<AppState>, params: SearchParams) -> ApiResult {
    if params.query.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "query must not be empty"));
    }
    let mode = match &params.mode {
        Some(m) => RetrievalMode::from_str(m).map_err(|e| err(StatusCode::BAD_REQUEST, e))?,
        None => state.app.pipeline().config().retrieval_mode,
    };
    let k = params
        .top_k
        .unwrap_or(state.app.pipeline().config().top_k)
        .clamp(1, 100);
    let collections = params
        .collection
        .map(OneOrMany::into_vec)
        .filter(|c| !c.is_empty());
    let collections = collections.as_deref();

    // One question, no history: the chat path retrieves (and reranks, and
    // answers) exactly like a search.
    let history = [crate::llm::Message::user(params.query.clone())];
    let opts = crate::pipeline::ChatOptions {
        mode,
        k,
        collections,
        rerank: params.rerank,
        answer: params.answer,
    };
    let pipeline = state.app.pipeline();
    let (outcome, timings) = crate::timing::measure(pipeline.chat_in(&history, opts)).await;
    let (_, answer, hits) = outcome.map_err(llm_or_internal)?;
    let results = results_json(&state, &hits, params.extend).await;
    let mut out = json!({
        "query": params.query,
        "mode": mode.to_string(),
        "results": results,
        "timings": timings,
    });
    if let Some(a) = answer {
        out["answer"] = json!(a);
    }
    Ok(Json(out).into_response())
}

/// 400 for an LLM that is missing or refused (the caller asked for a mode
/// it cannot have), 500 for the rest.
fn llm_or_internal(e: RagError) -> (StatusCode, Json<serde_json::Value>) {
    match e {
        RagError::Llm(_) | RagError::Config(_) => err(StatusCode::BAD_REQUEST, e),
        other => internal(other),
    }
}

/// A request error: 400 for what the caller sent (bad settings, an invalid
/// collection or webhook), 500 otherwise.
fn bad_or_internal(e: RagError) -> (StatusCode, Json<serde_json::Value>) {
    match e {
        RagError::Config(_) | RagError::Llm(_) => err(StatusCode::BAD_REQUEST, e),
        other => internal(other),
    }
}

fn not_found(what: &str, id: &str) -> (StatusCode, Json<serde_json::Value>) {
    err(StatusCode::NOT_FOUND, format!("no {what} with id '{id}'"))
}

// ---------------------------------------------------------------- settings

async fn get_settings(State(state): State<Arc<AppState>>) -> ApiResult {
    Ok(Json(settings_view(&state)).into_response())
}

/// The settings view with the storage in force (#1360).
fn settings_view(state: &AppState) -> serde_json::Value {
    let mut view = state.app.settings.view();
    let pipeline = state.app.pipeline();
    let store = pipeline.store();
    let (docs, vectors) = store.backends();
    view["read_only"]["store.documents"] = json!(docs);
    view["read_only"]["store.vectors"] = json!(vectors);
    // Where conversion and a local embedder run, and what this build could
    // use (a CUDA build reports `cpu (…why)` when the GPU did not start).
    view["read_only"]["ml.execution_provider"] = json!(docling_onnx::effective_provider());
    view["read_only"]["ml.compiled_providers"] =
        json!(docling_onnx::compiled_providers().join(", "));
    view["read_only"]["keyword_search"] = json!(if store.has_db_keyword_search() {
        "database"
    } else {
        "memory"
    });
    view
}

#[derive(Debug, Default, Deserialize)]
struct ReindexParam {
    #[serde(default)]
    reindex: bool,
}

/// `PUT /api/settings` with `{key: value | null}`: store the overrides and
/// put them in force. Changing the embedding model of a non-empty index
/// answers 409 unless `?reindex=true`, which clears the index and resyncs
/// every collection.
async fn put_settings(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ReindexParam>,
    Json(body): Json<serde_json::Value>,
) -> ApiResult {
    let changes = body.as_object().ok_or_else(|| {
        err(
            StatusCode::BAD_REQUEST,
            "expected a JSON object of settings",
        )
    })?;
    match state
        .app
        .update_settings(changes, q.reindex)
        .await
        .map_err(bad_or_internal)?
    {
        SettingsUpdate::Applied { keys, reindexed } => Ok(Json(json!({
            "updated": keys,
            "reindexed": reindexed,
            "settings": settings_view(&state),
        }))
        .into_response()),
        SettingsUpdate::NeedsReindex { keys, chunks } => Err(err(
            StatusCode::CONFLICT,
            format!(
                "{} change the embedding model or where the index lives, and the index \
                 holds {chunks} chunks: its vectors would no longer match queries (or stay \
                 behind in the old store). Send ?reindex=true to rebuild the index from \
                 every collection.",
                keys.join(", ")
            ),
        )),
    }
}

// ------------------------------------------------------------- collections

async fn list_collections(State(state): State<Arc<AppState>>) -> ApiResult {
    let mut out = Vec::new();
    for c in collections::list(state.app.meta.as_ref())
        .await
        .map_err(internal)?
    {
        out.push(
            crate::watch::with_status(&state.app, &c)
                .await
                .map_err(internal)?,
        );
    }
    Ok(Json(json!({ "collections": out })).into_response())
}

async fn load_collection(
    state: &AppState,
    id: &str,
) -> std::result::Result<Collection, (StatusCode, Json<serde_json::Value>)> {
    collections::get(state.app.meta.as_ref(), id)
        .await
        .map_err(internal)?
        .ok_or_else(|| not_found("collection", id))
}

/// A `gdrive` collection's connection must exist and be a Drive one.
async fn check_connection(
    state: &AppState,
    c: &Collection,
) -> std::result::Result<(), (StatusCode, Json<serde_json::Value>)> {
    if c.kind != "gdrive" {
        return Ok(());
    }
    let id = c.connection.as_deref().unwrap_or_default();
    match crate::connections::get(state.app.meta.as_ref(), id)
        .await
        .map_err(internal)?
    {
        Some(conn) if conn.kind == "gdrive" => Ok(()),
        Some(_) => Err(err(
            StatusCode::BAD_REQUEST,
            format!("connection '{id}' is not a Google Drive connection"),
        )),
        None => Err(err(
            StatusCode::BAD_REQUEST,
            format!("no connection '{id}'"),
        )),
    }
}

async fn create_collection(
    State(state): State<Arc<AppState>>,
    Json(input): Json<CollectionInput>,
) -> ApiResult {
    let c = Collection::create(input).map_err(bad_or_internal)?;
    check_connection(&state, &c).await?;
    collections::put(state.app.meta.as_ref(), &c)
        .await
        .map_err(internal)?;
    state.app.scheduler.start(&state.app, &c);
    let mut body = crate::watch::with_status(&state.app, &c)
        .await
        .map_err(internal)?;
    with_conversion_warning(&mut body, &c).await;
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

async fn get_collection(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    let c = load_collection(&state, &id).await?;
    Ok(Json(
        crate::watch::with_status(&state.app, &c)
            .await
            .map_err(internal)?,
    )
    .into_response())
}

/// `PUT /api/collections/{id}`; `?reindex=true` also converts every file
/// again (after its conversion settings changed).
async fn update_collection(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<ReindexParam>,
    Json(input): Json<CollectionInput>,
) -> ApiResult {
    let mut c = load_collection(&state, &id).await?;
    c.update(input).map_err(bad_or_internal)?;
    check_connection(&state, &c).await?;
    collections::put(state.app.meta.as_ref(), &c)
        .await
        .map_err(internal)?;
    // Restart its watcher: new root, filters or interval take effect now.
    state.app.scheduler.start(&state.app, &c);
    if q.reindex {
        // Every file converted again under the new settings: marked once
        // a running sync is done (in the background — that may take a
        // while), then a sync is queued.
        let (app, cid) = (state.app.clone(), c.id.clone());
        tokio::spawn(async move {
            match crate::watch::mark_for_reindex(&app, &cid).await {
                Ok(n) => {
                    tracing::info!(collection = %cid, files = n, "re-indexing the collection");
                    if !app.scheduler.trigger(&cid) {
                        if let Err(e) = crate::watch::sync(&app, &cid, "reindex").await {
                            tracing::warn!(collection = %cid, error = %e, "re-index sync failed");
                        }
                    }
                }
                Err(e) => tracing::warn!(collection = %cid, error = %e, "re-index failed"),
            }
        });
    }
    let mut body = crate::watch::with_status(&state.app, &c)
        .await
        .map_err(internal)?;
    with_conversion_warning(&mut body, &c).await;
    Ok(Json(body).into_response())
}

/// A saved collection's response names what its conversion settings need
/// and this server lacks (`warning`), so the web app can say so.
async fn with_conversion_warning(body: &mut serde_json::Value, c: &Collection) {
    let conversion = c.conversion.clone();
    let problem = tokio::task::spawn_blocking(move || conversion.problem())
        .await
        .ok()
        .flatten();
    if let Some(problem) = problem {
        tracing::warn!(collection = %c.id, "{problem}");
        if let Some(obj) = body.as_object_mut() {
            obj.insert("warning".into(), json!(problem));
        }
    }
}

/// `DELETE /api/collections/{id}`: stop watching and remove every document
/// indexed from it, chunks and vectors included.
async fn delete_collection(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult {
    match state.app.delete_collection(&id).await.map_err(internal)? {
        Some(n) => Ok(Json(json!({ "deleted": id, "documents_removed": n })).into_response()),
        None => Err(not_found("collection", &id)),
    }
}

#[derive(Debug, Default, Deserialize)]
struct WaitParam {
    #[serde(default)]
    wait: bool,
}

/// `POST /api/collections/{id}/sync`: sync now. With `?wait=true` the sync
/// runs within the request and its report is the answer; otherwise the
/// collection's watcher is woken and the answer is 202.
async fn sync_collection(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<WaitParam>,
) -> ApiResult {
    let c = load_collection(&state, &id).await?;
    // The counters right away, from the file index — also while a sync
    // runs (the requested one waits for it).
    crate::watch::recount(&state.app, &c.id)
        .await
        .map_err(internal)?;
    if q.wait || !state.app.scheduler.trigger(&c.id) {
        let report = crate::watch::sync(&state.app, &c.id, "manual")
            .await
            .map_err(bad_or_internal)?;
        return Ok(Json(json!({ "synced": c.id, "report": report })).into_response());
    }
    Ok((StatusCode::ACCEPTED, Json(json!({ "queued": c.id }))).into_response())
}

async fn set_enabled(state: &AppState, id: &str, enabled: bool) -> ApiResult {
    let mut c = load_collection(state, id).await?;
    c.update(CollectionInput {
        enabled: Some(enabled),
        ..Default::default()
    })
    .map_err(bad_or_internal)?;
    collections::put(state.app.meta.as_ref(), &c)
        .await
        .map_err(internal)?;
    state.app.scheduler.start(&state.app, &c);
    if !enabled {
        let mut s = collections::status(state.app.meta.as_ref(), id)
            .await
            .map_err(internal)?;
        s.state = "paused".into();
        collections::put_status(state.app.meta.as_ref(), id, &s)
            .await
            .map_err(internal)?;
    }
    Ok(Json(
        crate::watch::with_status(&state.app, &c)
            .await
            .map_err(internal)?,
    )
    .into_response())
}

async fn pause_collection(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    set_enabled(&state, &id, false).await
}

async fn resume_collection(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult {
    set_enabled(&state, &id, true).await
}

/// `GET /api/collections/{id}/files`: every file the collection tracks,
/// with its state (`indexed` / `failed`, the error, the document id).
async fn collection_files(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    load_collection(&state, &id).await?;
    let files: Vec<serde_json::Value> = state
        .app
        .meta
        .meta_list(&crate::watch::files_kind(&id))
        .await
        .map_err(internal)?
        .into_iter()
        .map(|(uri, mut v)| {
            v["uri"] = json!(uri);
            v
        })
        .collect();
    Ok(Json(json!({ "files": files })).into_response())
}

// ---------------------------------------------------------------- webhooks

async fn list_webhooks(State(state): State<Arc<AppState>>) -> ApiResult {
    let hooks = state.app.webhooks.list().await.map_err(internal)?;
    Ok(Json(json!({ "webhooks": hooks })).into_response())
}

/// `POST /api/webhooks`: the answer carries the signing secret — the only
/// time it is shown.
async fn create_webhook(
    State(state): State<Arc<AppState>>,
    Json(input): Json<WebhookInput>,
) -> ApiResult {
    let (hook, secret) = state
        .app
        .webhooks
        .create(input)
        .await
        .map_err(bad_or_internal)?;
    let mut body = json!(hook);
    body["secret"] = json!(secret);
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

async fn get_webhook(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    match state.app.webhooks.get(&id).await.map_err(internal)? {
        Some(h) => Ok(Json(h).into_response()),
        None => Err(not_found("webhook", &id)),
    }
}

async fn update_webhook(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(input): Json<WebhookInput>,
) -> ApiResult {
    match state
        .app
        .webhooks
        .update(&id, input)
        .await
        .map_err(bad_or_internal)?
    {
        Some(h) => Ok(Json(h).into_response()),
        None => Err(not_found("webhook", &id)),
    }
}

async fn delete_webhook(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    if state.app.webhooks.delete(&id).await.map_err(internal)? {
        Ok(Json(json!({ "deleted": id })).into_response())
    } else {
        Err(not_found("webhook", &id))
    }
}

async fn webhook_deliveries(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult {
    if state
        .app
        .webhooks
        .get(&id)
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(not_found("webhook", &id));
    }
    let list = state.app.webhooks.deliveries(&id).await.map_err(internal)?;
    Ok(Json(json!({ "deliveries": list })).into_response())
}

// ------------------------------------------------------------------ events

#[derive(Debug, Default, Deserialize)]
struct EventsParams {
    /// Only events of these collections (comma-separated ids).
    collection: Option<String>,
    /// Only events of these types (comma-separated patterns, `document.*`).
    types: Option<String>,
}

fn split_list(s: Option<String>) -> Vec<String> {
    s.map(|s| {
        s.split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

/// `GET /api/events`: a WebSocket of the event stream, one JSON text frame
/// per event. It opens with a `stream.ready` frame; a client too slow to
/// keep up gets `stream.lagged` with the number of events it missed.
async fn events_ws(
    State(state): State<Arc<AppState>>,
    Query(q): Query<EventsParams>,
    ws: WebSocketUpgrade,
) -> Response {
    // Subscribe before the upgrade, so nothing published in between is lost.
    let rx = state.app.bus.subscribe();
    let collections = split_list(q.collection);
    let types = split_list(q.types);
    ws.on_upgrade(move |socket| stream_events(socket, rx, collections, types))
}

async fn stream_events(
    mut socket: WebSocket,
    mut rx: tokio::sync::broadcast::Receiver<events::Event>,
    collections: Vec<String>,
    types: Vec<String>,
) {
    let send = |v: serde_json::Value| Message::Text(v.to_string().into());
    if socket
        .send(send(
            json!({"type": "stream.ready", "ts": crate::model::now_rfc3339()}),
        ))
        .await
        .is_err()
    {
        return;
    }
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Ok(e) => {
                    let wanted_collection = collections.is_empty()
                        || e.collection_id.as_ref().is_some_and(|c| collections.contains(c));
                    let wanted_type =
                        types.is_empty() || types.iter().any(|p| events::matches(p, &e.kind));
                    if wanted_collection && wanted_type {
                        let text = serde_json::to_string(&e).unwrap_or_default();
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    let frame = send(json!({"type": "stream.lagged", "data": {"missed": n}}));
                    if socket.send(frame).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            msg = socket.recv() => match msg {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {} // pings are answered by axum; other frames ignored
            },
        }
    }
}

// ------------------------------------------------------------- connections

async fn list_connections(State(state): State<Arc<AppState>>) -> ApiResult {
    let list = crate::connections::list(state.app.meta.as_ref())
        .await
        .map_err(internal)?;
    Ok(Json(json!({ "connections": list })).into_response())
}

async fn get_connection(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    match crate::connections::get(state.app.meta.as_ref(), &id)
        .await
        .map_err(internal)?
    {
        Some(c) => Ok(Json(c).into_response()),
        None => Err(not_found("connection", &id)),
    }
}

#[derive(Debug, Deserialize)]
struct ConnectionInput {
    name: String,
    #[serde(default = "gdrive_kind")]
    kind: String,
    /// A service account's JSON key, as downloaded.
    service_account: serde_json::Value,
    /// Domain-wide delegation: the user the service account acts as.
    #[serde(default)]
    subject: Option<String>,
}

fn gdrive_kind() -> String {
    "gdrive".into()
}

/// `POST /api/connections`: a service-account connection. Its key is tried
/// (a token and the account it gets) before it is stored.
async fn create_connection(
    State(state): State<Arc<AppState>>,
    Json(input): Json<ConnectionInput>,
) -> ApiResult {
    if input.kind != "gdrive" {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!(
                "unknown connection kind '{}' (expected one of: {})",
                input.kind,
                crate::connections::KINDS.join(", ")
            ),
        ));
    }
    if input.name.trim().is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "connection name must not be empty",
        ));
    }
    if state.app.settings.cipher().is_none() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "RAG_MASTER_KEY is not set: connection credentials are stored sealed under it",
        ));
    }
    let creds =
        crate::gdrive::auth::Credentials::service_account(&input.service_account, input.subject)
            .map_err(bad_or_internal)?;
    let cfg = state.app.pipeline().config().clone();
    let client = crate::gdrive::DriveClient::new(
        creds.clone(),
        crate::gdrive::auth::OAuthClient::from_config(&cfg),
        &cfg.google_api_url,
    )
    .map_err(internal)?;
    let account = match client.about().await {
        Ok((email, _)) => email,
        Err(e @ RagError::Auth(_)) => return Err(err(StatusCode::BAD_REQUEST, e)),
        Err(e) => return Err(err(StatusCode::BAD_GATEWAY, e)),
    };
    let conn = crate::connections::Connection::new(&input.name, &creds, account);
    crate::connections::create(
        state.app.meta.as_ref(),
        state.app.settings.cipher(),
        &conn,
        &creds,
    )
    .await
    .map_err(bad_or_internal)?;
    state.app.bus.publish(events::Event::new(
        "connection.created",
        json!({ "connection": conn.id, "auth": conn.auth, "account": conn.account }),
    ));
    Ok((StatusCode::CREATED, Json(conn)).into_response())
}

/// `DELETE /api/connections/{id}`: refused (409) while a collection reads
/// through it — delete or move those first.
async fn delete_connection(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult {
    let meta = state.app.meta.as_ref();
    if crate::connections::get(meta, &id)
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(not_found("connection", &id));
    }
    let users: Vec<String> = collections::list(meta)
        .await
        .map_err(internal)?
        .into_iter()
        .filter(|c| c.connection.as_deref() == Some(id.as_str()))
        .map(|c| c.id)
        .collect();
    if !users.is_empty() {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "collections still read through this connection",
                "collections": users,
            })),
        ));
    }
    crate::connections::delete(meta, &id)
        .await
        .map_err(internal)?;
    state.app.bus.publish(events::Event::new(
        "connection.deleted",
        json!({ "connection": id }),
    ));
    Ok(Json(json!({ "deleted": id })).into_response())
}

#[derive(Debug, Default, Deserialize)]
struct OAuthStartParams {
    #[serde(default)]
    name: Option<String>,
}

/// `GET /api/oauth/google/start?name=…`: begin connecting a Google account.
/// The answer's `auth_url` is Google's consent page (open it in the
/// browser); Google sends the browser back to `/oauth/callback`, which
/// stores the connection.
async fn oauth_google_start(
    State(state): State<Arc<AppState>>,
    Query(q): Query<OAuthStartParams>,
) -> ApiResult {
    if state.app.settings.cipher().is_none() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "RAG_MASTER_KEY is not set: connection credentials are stored sealed under it",
        ));
    }
    let cfg = state.app.pipeline().config().clone();
    let client = crate::gdrive::auth::OAuthClient::from_config(&cfg);
    let name = q
        .name
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Google Drive".into());
    let (st, challenge) = state.app.oauth.start(name);
    let url = client
        .consent_url(&st, &challenge)
        .map_err(bad_or_internal)?;
    Ok(Json(json!({ "auth_url": url, "redirect_uri": client.redirect_uri })).into_response())
}

#[derive(Debug, Default, Deserialize)]
struct OAuthCallback {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// A small page for the browser tab the consent flow ends in.
fn callback_page(code: StatusCode, title: &str, detail: &str) -> Response {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>{t}</title>\
         <body style=\"font-family:system-ui,sans-serif;max-width:36em;margin:4em auto;padding:0 1em\">\
         <h1>{t}</h1><p>{d}</p><p><a href=\"/\">Back to docling-rag</a></p>",
        t = esc(title),
        d = esc(detail)
    );
    (code, Html(html)).into_response()
}

/// `GET /oauth/callback`: Google's redirect after consent. Exchanges the
/// code (with the PKCE verifier of the authorization its `state` names),
/// asks Drive which account it is, and stores the connection.
async fn oauth_callback(
    State(state): State<Arc<AppState>>,
    Query(q): Query<OAuthCallback>,
) -> Response {
    let Some(pending) = q.state.as_deref().and_then(|s| state.app.oauth.take(s)) else {
        return callback_page(
            StatusCode::BAD_REQUEST,
            "Unknown or expired authorization",
            "Start connecting Google Drive again from docling-rag.",
        );
    };
    if let Some(e) = q.error {
        return callback_page(
            StatusCode::BAD_REQUEST,
            "Google Drive was not connected",
            &format!("Google answered: {e}."),
        );
    }
    let Some(code) = q.code else {
        return callback_page(StatusCode::BAD_REQUEST, "No authorization code", "");
    };
    let cfg = state.app.pipeline().config().clone();
    let client = crate::gdrive::auth::OAuthClient::from_config(&cfg);
    let http = reqwest::Client::new();
    let creds = match client.exchange(&http, &code, &pending.verifier).await {
        Ok(c) => c,
        Err(e) => {
            return callback_page(
                StatusCode::BAD_GATEWAY,
                "Google Drive was not connected",
                &e.to_string(),
            )
        }
    };
    let account =
        match crate::gdrive::DriveClient::new(creds.clone(), client.clone(), &cfg.google_api_url) {
            Ok(d) => d.about().await.ok().and_then(|(email, _)| email),
            Err(_) => None,
        };
    let conn = crate::connections::Connection::new(&pending.name, &creds, account);
    if let Err(e) = crate::connections::create(
        state.app.meta.as_ref(),
        state.app.settings.cipher(),
        &conn,
        &creds,
    )
    .await
    {
        return callback_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Google Drive was not connected",
            &e.to_string(),
        );
    }
    state.app.bus.publish(events::Event::new(
        "connection.created",
        json!({ "connection": conn.id, "auth": conn.auth, "account": conn.account }),
    ));
    callback_page(
        StatusCode::OK,
        "Google Drive connected",
        &format!(
            "{} is connected as \u{201c}{}\u{201d} (connection {}). You can close this tab.",
            conn.account.as_deref().unwrap_or("The account"),
            conn.name,
            conn.id
        ),
    )
}

#[derive(Debug, Default, Deserialize)]
struct FolderParams {
    #[serde(default)]
    parent: Option<String>,
}

/// `GET /api/sources/gdrive/{connection}/folders?parent=…`: the folder
/// picker. Without `parent`: My Drive's folders and the shared drives.
async fn gdrive_folders(
    State(state): State<Arc<AppState>>,
    Path(connection): Path<String>,
    Query(q): Query<FolderParams>,
) -> ApiResult {
    if crate::connections::get(state.app.meta.as_ref(), &connection)
        .await
        .map_err(internal)?
        .is_none()
    {
        return Err(not_found("connection", &connection));
    }
    let client = crate::connections::drive_client(&state.app, &connection)
        .await
        .map_err(bad_or_internal)?;
    let parent = q.parent.as_deref().filter(|p| !p.is_empty());
    let r = client.folders(parent).await;
    crate::connections::record(&state.app, &connection, &r).await;
    match r {
        Ok(folders) => Ok(Json(json!({ "parent": parent, "folders": folders })).into_response()),
        Err(e @ RagError::Auth(_)) => Err(err(StatusCode::UNAUTHORIZED, e)),
        Err(e) => Err(err(StatusCode::BAD_GATEWAY, e)),
    }
}

// ------------------------------------------------------------------ web app

/// The web app's page: built from `web/` (`npm run build` → one file,
/// committed), so the server needs no Node and no asset routes. The CSP
/// keeps the page's own inline code and nothing else: no remote script,
/// style, image or font — a converted document's Markdown cannot make the
/// browser call out — and the API on the same origin. `font-src data:`
/// is for the page's own typeface, inlined into it like everything else.
async fn web_app() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'self' 'unsafe-inline'; \
                 style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
                 font-src 'self' data:; \
                 connect-src 'self' ws: wss:; frame-ancestors 'none'; base-uri 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        include_str!("../web/dist/index.html"),
    )
        .into_response()
}

/// The app's icon (the page also inlines it).
async fn favicon() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'><rect width='32' height='32' rx='7' fill='#2563eb'/><path d='M9 8h8a7 7 0 0 1 0 14h-3v4H9z M14 13v4h3a2 2 0 0 0 0-4z' fill='white'/></svg>",
    )
        .into_response()
}

// -------------------------------------------------------- settings / tests

#[derive(Debug, Deserialize)]
struct TestRequest {
    /// `store`, `embed` or `llm`.
    target: String,
    /// Settings to try on top of those in force (as for `PUT`); nothing is
    /// stored.
    #[serde(default)]
    changes: serde_json::Map<String, serde_json::Value>,
}

/// `POST /api/settings/test`: try a configuration — open the document
/// store and vector index (their tables are created if missing), embed a
/// sentence, or ask the LLM for one word — and say how it went. Always 200
/// with `ok`; a malformed setting is a 400.
async fn test_settings(
    State(state): State<Arc<AppState>>,
    Json(req): Json<TestRequest>,
) -> ApiResult {
    let proposal = state
        .app
        .settings
        .preview(&req.changes)
        .map_err(bad_or_internal)?;
    let cfg = proposal.config;
    let started = std::time::Instant::now();
    let current = state.app.pipeline();
    let run = async {
        match req.target.as_str() {
            "store" => {
                let store = if crate::settings::store_signature(&cfg)
                    == crate::settings::store_signature(current.config())
                {
                    current.store().clone()
                } else {
                    crate::app::open_index(&cfg).await?
                };
                let (docs, vectors) = store.backends();
                let n = store.count_documents().await?;
                let chunks = store.count_chunks().await?;
                Ok(format!(
                    "{docs} + {vectors}: {n} documents, {chunks} chunks"
                ))
            }
            "embed" => {
                // The embedder in force when the test changes nothing about
                // it: a local model is not loaded a second time.
                let e =
                    if crate::embed::signature(&cfg) == crate::embed::signature(current.config()) {
                        current.embedder().clone()
                    } else {
                        crate::embed::from_config(&cfg)?
                    };
                let v = e.embed_one("docling-rag connection test").await?;
                if v.len() == cfg.embed_dim {
                    Ok(format!("{}: {} dimensions", e.id(), v.len()))
                } else {
                    Err(RagError::Embedding(format!(
                        "{} answers {} dimensions, RAG_EMBED_DIM is {}",
                        e.id(),
                        v.len(),
                        cfg.embed_dim
                    )))
                }
            }
            "llm" => {
                if !cfg.llm_configured() {
                    return Err(RagError::Llm(
                        "no LLM configured (llm.base_url / llm.api_key)".into(),
                    ));
                }
                let chat = crate::llm::from_config(&cfg)?;
                let reply = chat
                    .complete(&[crate::llm::Message::user("Reply with the single word OK.")])
                    .await?;
                let reply: String = reply.trim().chars().take(80).collect();
                Ok(format!("{}: \u{201c}{reply}\u{201d}", cfg.llm_model))
            }
            other => Err(RagError::config(format!(
                "unknown test target '{other}' (store, embed, llm)"
            ))),
        }
    };
    let outcome = match tokio::time::timeout(std::time::Duration::from_secs(60), run).await {
        Ok(r) => r,
        Err(_) => Err(RagError::Http("no answer within 60 s".into())),
    };
    if let Err(RagError::Config(msg)) = &outcome {
        if msg.starts_with("unknown test target") {
            return Err(err(StatusCode::BAD_REQUEST, msg));
        }
    }
    let ms = started.elapsed().as_millis() as u64;
    Ok(Json(match outcome {
        Ok(detail) => json!({ "target": req.target, "ok": true, "detail": detail, "ms": ms }),
        Err(e) => json!({ "target": req.target, "ok": false, "detail": e.to_string(), "ms": ms }),
    })
    .into_response())
}

async fn test_webhook(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    match state.app.webhooks.test(&id).await.map_err(internal)? {
        Some(d) => Ok(Json(d).into_response()),
        None => Err(not_found("webhook", &id)),
    }
}

// --------------------------------------------------------------------- chat

#[derive(Debug, Deserialize)]
struct ChatRequest {
    messages: Vec<crate::llm::Message>,
    mode: Option<String>,
    #[serde(alias = "k")]
    top_k: Option<usize>,
    #[serde(default, alias = "collections")]
    collection: Option<OneOrMany>,
    /// `false`: search only (the citations without an answer).
    #[serde(default = "yes")]
    answer: bool,
    #[serde(default)]
    rerank: bool,
    #[serde(default)]
    extend: bool,
}

fn yes() -> bool {
    true
}

/// The longest conversation a chat request carries, in messages.
const MAX_CHAT_MESSAGES: usize = 40;
/// The longest message, in characters.
const MAX_CHAT_MESSAGE: usize = 16_000;

/// `POST /api/chat`: answer the conversation's last question from the
/// documents, citing them. `citations[n-1]` is the passage `[n]` refers to.
/// The conversation lives with the client; the server keeps none.
async fn chat(State(state): State<Arc<AppState>>, Json(req): Json<ChatRequest>) -> ApiResult {
    if req.messages.is_empty() || req.messages.len() > MAX_CHAT_MESSAGES {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!("send 1..={MAX_CHAT_MESSAGES} messages"),
        ));
    }
    if req
        .messages
        .iter()
        .any(|m| m.content.chars().count() > MAX_CHAT_MESSAGE)
    {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!("a message is longer than {MAX_CHAT_MESSAGE} characters"),
        ));
    }
    let pipeline = state.app.pipeline();
    let mode = match &req.mode {
        Some(m) => RetrievalMode::from_str(m).map_err(|e| err(StatusCode::BAD_REQUEST, e))?,
        None => pipeline.config().retrieval_mode,
    };
    let k = req.top_k.unwrap_or(pipeline.config().top_k).clamp(1, 50);
    let collections = req
        .collection
        .map(OneOrMany::into_vec)
        .filter(|c| !c.is_empty());
    let opts = crate::pipeline::ChatOptions {
        mode,
        k,
        collections: collections.as_deref(),
        rerank: req.rerank,
        answer: req.answer,
    };
    let (outcome, timings) = crate::timing::measure(pipeline.chat_in(&req.messages, opts)).await;
    let (query, answer, hits) = outcome.map_err(llm_or_internal)?;
    let citations = results_json(&state, &hits, req.extend).await;
    Ok(Json(json!({
        "query": query,
        "mode": mode.to_string(),
        "answer": answer,
        "citations": citations,
        "timings": timings,
    }))
    .into_response())
}

// -------------------------------------------------------------------- files

#[derive(Debug, Default, Deserialize)]
struct FilesParams {
    status: Option<String>,
    collection: Option<String>,
    q: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// `GET /api/files`: the file entries of every collection (or one) — each
/// file a watcher saw, `indexed` or `failed` with its error — filtered and
/// paged; how the UI lists what did not index.
async fn list_files(State(state): State<Arc<AppState>>, Query(p): Query<FilesParams>) -> ApiResult {
    let meta = state.app.meta.as_ref();
    let mut all = collections::list(meta).await.map_err(internal)?;
    if let Some(c) = p.collection.as_deref().filter(|c| !c.is_empty()) {
        all.retain(|x| x.id == c);
    }
    let q =
        p.q.as_deref()
            .map(str::to_lowercase)
            .filter(|q| !q.is_empty());
    let mut out: Vec<serde_json::Value> = Vec::new();
    for c in &all {
        for (uri, mut v) in meta
            .meta_list(&crate::watch::files_kind(&c.id))
            .await
            .map_err(internal)?
        {
            if p.status.as_deref().is_some_and(|s| v["status"] != s) {
                continue;
            }
            if let Some(q) = &q {
                let hay = format!(
                    "{} {}",
                    v["rel_path"].as_str().unwrap_or_default(),
                    v["error"].as_str().unwrap_or_default()
                )
                .to_lowercase();
                if !hay.contains(q) {
                    continue;
                }
            }
            v["uri"] = json!(uri);
            v["collection_id"] = json!(c.id);
            v["collection"] = json!(c.name);
            out.push(v);
        }
    }
    let total = out.len();
    let offset = p.offset.unwrap_or(0);
    let limit = p.limit.unwrap_or(100).clamp(1, MAX_PAGE);
    let page: Vec<_> = out.into_iter().skip(offset).take(limit).collect();
    Ok(
        Json(json!({ "files": page, "total": total, "offset": offset, "limit": limit }))
            .into_response(),
    )
}

// ---------------------------------------------------------- folder picker

#[derive(Debug, Default, Deserialize)]
struct DirParams {
    #[serde(default)]
    path: Option<String>,
}

/// The directories folder collections may be rooted in: `RAG_FOLDER_ROOTS`,
/// or the whole filesystem.
fn picker_roots() -> Vec<std::path::PathBuf> {
    match docling_core::env::nonempty("RAG_FOLDER_ROOTS") {
        Some(v) => v
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| s.into()))
            .collect(),
        None => vec![std::path::PathBuf::from("/")],
    }
}

/// `GET /api/sources/folder/dirs?path=…`: the subdirectories of a server
/// directory, for the folder collection picker. Without `path`, the roots
/// (`RAG_FOLDER_ROOTS`, else `/`). Only directories inside the roots are
/// listed; symbolic links are not followed (as the watcher does not).
async fn folder_dirs(Query(p): Query<DirParams>) -> ApiResult {
    let roots = picker_roots();
    let Some(path) = p.path.as_deref().map(str::trim).filter(|p| !p.is_empty()) else {
        let dirs: Vec<_> = roots
            .iter()
            .map(|r| json!({ "name": r.display().to_string(), "path": r.display().to_string() }))
            .collect();
        return Ok(Json(json!({ "path": null, "parent": null, "dirs": dirs })).into_response());
    };
    // Resolved and confined before anything about it is answered: one
    // refusal, one status, whether the path is missing, a file or outside
    // the roots (no oracle for what exists outside RAG_FOLDER_ROOTS).
    let canonical = collections::resolve_server_dir(path, collections::allowed_roots().as_deref())
        .map_err(|e| err(StatusCode::BAD_REQUEST, e.to_string()))?;
    let parent = canonical
        .parent()
        .filter(|p| roots.iter().any(|r| p.starts_with(r)))
        .map(|p| p.display().to_string());
    let listing = tokio::task::spawn_blocking(
        move || -> std::io::Result<(String, Vec<(String, String)>)> {
            let mut dirs = Vec::new();
            for entry in std::fs::read_dir(&canonical)? {
                let Ok(entry) = entry else { continue };
                let Ok(ft) = entry.file_type() else { continue };
                if ft.is_dir() {
                    dirs.push((
                        entry.file_name().to_string_lossy().into_owned(),
                        entry.path().display().to_string(),
                    ));
                }
                if dirs.len() >= 5000 {
                    break;
                }
            }
            dirs.sort_by_key(|d| d.0.to_lowercase());
            Ok((canonical.display().to_string(), dirs))
        },
    )
    .await
    .map_err(|e| internal(RagError::Io(std::io::Error::other(e.to_string()))))?
    .map_err(|e| err(StatusCode::BAD_REQUEST, format!("{path}: {e}")))?;
    let (path, dirs) = listing;
    let dirs: Vec<_> = dirs
        .into_iter()
        .map(|(name, path)| json!({ "name": name, "path": path }))
        .collect();
    Ok(Json(json!({ "path": path, "parent": parent, "dirs": dirs })).into_response())
}
