//! A Google Drive collection end to end (#1361) against an in-process
//! stand-in for Google's OAuth and Drive v3 endpoints: connect through the
//! consent flow, browse folders, sync, then follow edits, renames, moves in
//! and out, a folder moved in, trashing, throttling, a restart and a revoked
//! grant through the change feed.

use docling_rag::app::App;
use docling_rag::config::{DbBackend, EmbedProvider};
use docling_rag::secrets::Cipher;
use docling_rag::{api, RagConfig};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const KEY: &str = "test-key";
const FOLDER: &str = "application/vnd.google-apps.folder";
const GDOC: &str = "application/vnd.google-apps.document";

/// A throwaway RSA key for the service-account case (generated for this
/// test; it signs nothing anywhere else).
const SA_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCuFhbArnzxIrSR\nrU7bU6jYdyXmWf/65JaInWNwnURSt2li+SWVpKh3mwzfUqt+C6n7qaLNOELqSsMW\n/rXw67vBqeU8YFXvFwVc+pWo+deJpiw/WgM6ReYQlkZcnrx9qjAxZK+PnyokGQVr\n+h5YKeftn4du98EGT8In+TE0tTnWxL61c283osWwzP8nngClkpQsIeaeJjawB8MV\n2urAlQie+kmni1e1Uyac6hhTGyCanB9xLwQ1akRO3Xcqn+x8qjzS5xW4dwp0cPdi\nKohGUm1IJe/KKUAP6r+3SQplkMvo4EXLPR23D5+7V/OV3OIwTXRZDhKz61chdLx1\neQKn2q6LAgMBAAECggEAEZx+dMOyNBrUtaAYyCtwe2WiWelk8hbJ+8wgUTY3wT54\n1OBrovXjbSYsaTNN0hSP/7urkqNMcbNahSsDcPoIJpFvdWoxh1yG2F8pYMzVt0Eu\nXMJYbT7BBZCOUbRlUTk0YurSr+7kLn6xg7jr9PNYWTu4UcuSpXbQJ4cYKULkNQvL\nO3pR30ydLsgYB4JohJBlmLl45LexIb9gJhir6NE5V5bqJpiMbLYtb2RBM7mlTuNj\nLlw1jhNLwgTU3u8+jEK+pm/ASvdVc1p4bNaX+Y0DILO5CQs6DV7jabu1nzB50n6h\nCLfto7b4lvSNEwzhCV1TwObMwRGZla+pkmGQO6eKIQKBgQDx1Z7dRfIqOOy3BCNT\nDtmaRFhg63/+zf0xQ5FP2T9rreh3p7YcI+Y33eHEUKXB2royAQCHvbyaIbj61oRM\nlXFDUcVbtjUHTFO6VAdiUx6laolsonQfM3IwtMzTItWJQjNTUogJBd+iq+tV/f8P\nUnylvnorQjv5TcU2S1Xrxk50gwKBgQC4SJB7pA9rsIJ/6QDQ/1OmsOqW1ZwHyynF\nvKIG9fae10RCEkM9EFwXiZrgtr7ZIVAzpS5piVR6A7owqEdGzhMZbgqveoLdccon\nOjF7C8yBSxVNTMPpxuOP1c5Upgnpzh63psX6rmJABFZL56Q177e+OS0N1HEZH9u5\nq/w4vFWPWQKBgQDawNNtcOH3U3q8ql+RuDMaGoyfTyd+w7IuJ+KAChIWQz+vTOOs\nXMTY8DpSrGjkDAi1RrbGEtlRywNa00TlSaEktgkCRrV9Hov2ViA/ztQ/6TjaLbFA\nr/axHDrTGgVynZFz44nuL4P1z/GW3aUkpQbfnodALi+1+aVU0ZytI7rAJQKBgFlF\nrdh3jZDZnR5hvaeBSQDDS6FuMXwFC2NjEgrVNHeWSNbJChGWz0YHvyOE48dDwBqE\ntoshn+7Lx3Ky0nSWd+Il0L9ZVfP4n7mJE1dMS/GGcfdUbMPfOXYAWUfgd4Tv+Sl2\nfQoHWEky0KtMt9v5GMXp5M2CUJefO04i5riFY91hAoGAN2u9m/MZy+DbNhTaTr0I\nBxxNYGiqgAYkxBAlSo+mmJProDl5N1pu9XtVgHWbsoZbE/YKhMl8Va7D3hU1/YDd\nu9TVOgt9p4wcCifpBZDWt+8FzAGnWcXAJ3ZYrupzt6QgvB/FNPuJr46wifvSUmN2\n0tcgHAXsuNftdudhykfNb6A=\n-----END PRIVATE KEY-----";
/// Its public half, PKCS#1 DER, base64: the stand-in checks the assertion.
const SA_PUB: &str = "MIIBCgKCAQEArhYWwK588SK0ka1O21Oo2Hcl5ln/+uSWiJ1jcJ1EUrdpYvkllaSod5sM31Krfgup+6mizThC6krDFv618Ou7wanlPGBV7xcFXPqVqPnXiaYsP1oDOkXmEJZGXJ68faowMWSvj58qJBkFa/oeWCnn7Z+HbvfBBk/CJ/kxNLU51sS+tXNvN6LFsMz/J54ApZKULCHmniY2sAfDFdrqwJUInvpJp4tXtVMmnOoYUxsgmpwfcS8ENWpETt13Kp/sfKo80ucVuHcKdHD3YiqIRlJtSCXvyilAD+q/t0kKZZDL6OBFyz0dtw+fu1fzldziME10WQ4Ss+tXIXS8dXkCp9quiwIDAQAB";

// ------------------------------------------------------------- the stand-in

#[derive(Clone)]
struct MFile {
    name: String,
    mime: String,
    parents: Vec<String>,
    content: Vec<u8>,
    modified: u64,
    trashed: bool,
}

#[derive(Default)]
struct Drive {
    files: BTreeMap<String, MFile>,
    /// The change feed: the file id each change is about (token = index + 1).
    feed: Vec<String>,
    clock: u64,
    /// The refresh grant is revoked.
    revoked: bool,
    /// Answer this many Drive calls with 429 first.
    throttle: u32,
    /// Grants seen at the token endpoint.
    grants: Vec<String>,
    /// The export of every Google Doc.
    docx: Vec<u8>,
}

impl Drive {
    fn put(&mut self, id: &str, name: &str, mime: &str, parent: &str, content: &[u8]) {
        self.clock += 1;
        self.files.insert(
            id.into(),
            MFile {
                name: name.into(),
                mime: mime.into(),
                parents: vec![parent.into()],
                content: content.to_vec(),
                modified: self.clock,
                trashed: false,
            },
        );
        self.feed.push(id.into());
    }

    fn edit(&mut self, id: &str, f: impl FnOnce(&mut MFile)) {
        self.clock += 1;
        let clock = self.clock;
        let file = self.files.get_mut(id).unwrap();
        f(file);
        file.modified = clock;
        self.feed.push(id.into());
    }

    fn meta(&self, id: &str) -> Value {
        let f = &self.files[id];
        let mut v = json!({
            "id": id,
            "name": f.name,
            "mimeType": f.mime,
            "parents": f.parents,
            "modifiedTime": format!("2026-12-01T00:00:{:02}Z", f.modified % 60),
            "webViewLink": format!("https://drive.example/file/{id}/view"),
            "owners": [{"displayName": "Tess Ter", "emailAddress": "tester@example.com"}],
            "trashed": f.trashed,
        });
        if f.mime != FOLDER && !f.mime.starts_with("application/vnd.google-apps.") {
            v["size"] = json!(f.content.len().to_string());
            v["md5Checksum"] = json!(format!("{:x}", Sha256::digest(&f.content)));
        }
        v
    }
}

type Shared = Arc<Mutex<Drive>>;

async fn google(drive: Shared) -> String {
    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Form, Json};

    type Q = Query<HashMap<String, String>>;

    fn throttled(d: &mut Drive) -> Option<Response> {
        if d.throttle > 0 {
            d.throttle -= 1;
            return Some(
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error": {"message": "Rate Limit Exceeded"}})),
                )
                    .into_response(),
            );
        }
        None
    }

    async fn token(State(d): State<Shared>, Form(f): Form<HashMap<String, String>>) -> Response {
        let mut d = d.lock().unwrap();
        let grant = f.get("grant_type").cloned().unwrap_or_default();
        d.grants.push(grant.clone());
        match grant.as_str() {
            "authorization_code" => {
                assert_eq!(f["code"], "consent-code");
                assert!(f["code_verifier"].len() >= 43);
                assert_eq!(f["client_secret"], "client-secret");
                Json(json!({"access_token": "at-1", "expires_in": 3600, "refresh_token": "rt-1"}))
                    .into_response()
            }
            "refresh_token" if d.revoked => (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "Token has been expired or revoked."})),
            )
                .into_response(),
            "refresh_token" => {
                assert_eq!(f["refresh_token"], "rt-1");
                Json(json!({"access_token": "at-2", "expires_in": 3600})).into_response()
            }
            "urn:ietf:params:oauth:grant-type:jwt-bearer" => {
                use base64::Engine;
                let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
                let jwt = &f["assertion"];
                let (input, sig) = jwt.rsplit_once('.').unwrap();
                let public = base64::engine::general_purpose::STANDARD.decode(SA_PUB).unwrap();
                let ok = ring::signature::UnparsedPublicKey::new(
                    &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                    public,
                )
                .verify(input.as_bytes(), &b64.decode(sig).unwrap())
                .is_ok();
                let claims: Value =
                    serde_json::from_slice(&b64.decode(input.split('.').nth(1).unwrap()).unwrap())
                        .unwrap();
                if !ok || claims["iss"] != "indexer@project.iam.gserviceaccount.com" {
                    return (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant"})))
                        .into_response();
                }
                assert_eq!(claims["scope"], "https://www.googleapis.com/auth/drive.readonly");
                Json(json!({"access_token": "sa-at", "expires_in": 3600})).into_response()
            }
            _ => (StatusCode::BAD_REQUEST, Json(json!({"error": "unsupported_grant_type"})))
                .into_response(),
        }
    }

    async fn about(State(d): State<Shared>) -> Response {
        if let Some(r) = throttled(&mut d.lock().unwrap()) {
            return r;
        }
        Json(json!({"user": {"emailAddress": "tester@example.com", "displayName": "Tess Ter"}}))
            .into_response()
    }

    async fn file(State(d): State<Shared>, Path(id): Path<String>, Query(q): Q) -> Response {
        let mut d = d.lock().unwrap();
        if let Some(r) = throttled(&mut d) {
            return r;
        }
        let id = if id == "root" { "ROOT".to_string() } else { id };
        if !d.files.contains_key(&id) {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"message": "File not found"}})),
            )
                .into_response();
        }
        if q.get("alt").map(String::as_str) == Some("media") {
            return d.files[&id].content.clone().into_response();
        }
        Json(d.meta(&id)).into_response()
    }

    async fn export(State(d): State<Shared>, Path(id): Path<String>, Query(q): Q) -> Response {
        let d = d.lock().unwrap();
        assert_eq!(d.files[&id].mime, GDOC);
        assert!(q["mimeType"].contains("wordprocessingml"));
        d.docx.clone().into_response()
    }

    async fn list(State(d): State<Shared>, Query(q): Q) -> Response {
        let mut d = d.lock().unwrap();
        if let Some(r) = throttled(&mut d) {
            return r;
        }
        let query = &q["q"];
        let parent = query.split('\'').nth(1).unwrap().to_string();
        let parent = if parent == "root" {
            "ROOT".into()
        } else {
            parent
        };
        let folders_only = query.contains("mimeType");
        let files: Vec<Value> = d
            .files
            .iter()
            .filter(|(_, f)| f.parents.contains(&parent) && !f.trashed)
            .filter(|(_, f)| !folders_only || f.mime == FOLDER)
            .map(|(id, _)| d.meta(id))
            .collect();
        Json(json!({ "files": files })).into_response()
    }

    async fn start_token(State(d): State<Shared>) -> Response {
        let d = d.lock().unwrap();
        Json(json!({"startPageToken": (d.feed.len() + 1).to_string()})).into_response()
    }

    /// Two changes a page, so the client follows nextPageToken.
    async fn changes(State(d): State<Shared>, Query(q): Q) -> Response {
        let mut d = d.lock().unwrap();
        if let Some(r) = throttled(&mut d) {
            return r;
        }
        let from: usize = q["pageToken"].parse().unwrap();
        let to = (from - 1 + 2).min(d.feed.len());
        let changes: Vec<Value> = d.feed[from - 1..to]
            .iter()
            .map(|id| match d.files.get(id) {
                Some(_) => json!({"fileId": id, "removed": false, "file": d.meta(id)}),
                None => json!({"fileId": id, "removed": true}),
            })
            .collect();
        let mut page = json!({ "changes": changes });
        if to < d.feed.len() {
            page["nextPageToken"] = json!((to + 1).to_string());
        } else {
            page["newStartPageToken"] = json!((d.feed.len() + 1).to_string());
        }
        Json(page).into_response()
    }

    async fn drives() -> Response {
        Json(json!({"drives": [{"id": "SHARED1", "name": "Team drive"}]})).into_response()
    }

    let app = axum::Router::new()
        .route("/token", post(token))
        .route("/drive/v3/about", get(about))
        .route("/drive/v3/files", get(list))
        .route("/drive/v3/files/{id}", get(file))
        .route("/drive/v3/files/{id}/export", get(export))
        .route("/drive/v3/changes/startPageToken", get(start_token))
        .route("/drive/v3/changes", get(changes))
        .route("/drive/v3/drives", get(drives))
        .with_state(drive);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

// ------------------------------------------------------------------ server

struct Server {
    base: String,
    app: Arc<App>,
}

async fn server(db: &str, google: &str) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let cfg = RagConfig {
        db_backend: DbBackend::Sqlite,
        database_url: db.into(),
        embed_provider: EmbedProvider::Hash,
        embed_dim: 256,
        public_url: Some(base.clone()),
        google_client_id: Some("client-id".into()),
        google_client_secret: Some("client-secret".into()),
        google_api_url: google.into(),
        google_token_url: format!("{google}/token"),
        google_auth_url: format!("{google}/auth"),
        gdrive_max_file_mb: 1,
        ..RagConfig::default()
    };
    let cipher = Cipher::from_passphrase("integration test master key").unwrap();
    let app = App::open_with(cfg, Some(cipher)).await.unwrap();
    app.start().await.unwrap();
    let router = api::router_for(app.clone(), vec![KEY.into()]).unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Server { base, app }
}

async fn call(method: reqwest::Method, url: String, body: Option<Value>) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .request(method, url)
        .header("X-Api-Key", KEY);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn sync(s: &Server, id: &str) -> Value {
    let (code, v) = call(
        reqwest::Method::POST,
        format!("{}/api/collections/{id}/sync?wait=true", s.base),
        None,
    )
    .await;
    assert_eq!(code, 200, "{v}");
    v["report"].clone()
}

async fn documents(s: &Server) -> Vec<Value> {
    let (_, v) = call(
        reqwest::Method::GET,
        format!("{}/api/documents", s.base),
        None,
    )
    .await;
    v["documents"].as_array().cloned().unwrap_or_default()
}

fn paths(docs: &[Value]) -> Vec<String> {
    let mut p: Vec<String> = docs
        .iter()
        .map(|d| {
            d["metadata"]["path"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    p.sort();
    p
}

fn temp_db() -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!(
        "rag-gdrive-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite://{}/rag.db", dir.display());
    (dir, url)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drive_folder_followed_through_the_change_feed() {
    // Backoffs of milliseconds, not seconds (read when a client is made).
    // SAFETY: the only test in this binary; nothing reads the environment
    // concurrently.
    unsafe { std::env::set_var("RAG_GDRIVE_BACKOFF_MS", "5") };
    let docx = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/data/docx/sources/lorem_ipsum.docx"),
    )
    .unwrap();
    let drive: Shared = Arc::default();
    {
        let mut d = drive.lock().unwrap();
        d.docx = docx;
        d.put("ROOT", "My Drive", FOLDER, "", b"");
        d.put("PROJ", "Projects", FOLDER, "ROOT", b"");
        d.put("SPEC", "Specs", FOLDER, "PROJ", b"");
        d.put("OTH", "Elsewhere", FOLDER, "ROOT", b"");
        d.put(
            "n1",
            "notes.md",
            "text/markdown",
            "PROJ",
            b"# Notes\n\nQuarterly turbine maintenance notes.",
        );
        d.put(
            "d1",
            "design.md",
            "text/markdown",
            "SPEC",
            b"# Design\n\nThe glacier sensor design.",
        );
        d.put("g1", "Report", GDOC, "PROJ", b"");
        d.put(
            "big",
            "scan.pdf",
            "application/pdf",
            "PROJ",
            &vec![b'x'; 1_500_000],
        );
        d.put(
            "o1",
            "outside.md",
            "text/markdown",
            "OTH",
            b"# Outside\n\nNot in the collection yet.",
        );
    }
    let g = google(drive.clone()).await;
    let (dir, db) = temp_db();
    let s = server(&db, &g).await;
    let mut events = s.app.bus.subscribe();

    // Connect: the consent URL, then Google's redirect back (no API key).
    let (code, start) = call(
        reqwest::Method::GET,
        format!("{}/api/oauth/google/start?name=Work", s.base),
        None,
    )
    .await;
    assert_eq!(code, 200, "{start}");
    let auth_url = reqwest::Url::parse(start["auth_url"].as_str().unwrap()).unwrap();
    let q: HashMap<_, _> = auth_url.query_pairs().into_owned().collect();
    assert_eq!(q["client_id"], "client-id");
    assert_eq!(q["redirect_uri"], format!("{}/oauth/callback", s.base));
    assert_eq!(q["scope"], "https://www.googleapis.com/auth/drive.readonly");
    assert_eq!(q["code_challenge_method"], "S256");
    let forged = reqwest::get(format!("{}/oauth/callback?code=x&state=forged", s.base))
        .await
        .unwrap();
    assert_eq!(forged.status(), 400);
    let cb = reqwest::get(format!(
        "{}/oauth/callback?code=consent-code&state={}",
        s.base, q["state"]
    ))
    .await
    .unwrap();
    assert_eq!(cb.status(), 200, "{}", cb.text().await.unwrap());
    let (_, list) = call(
        reqwest::Method::GET,
        format!("{}/api/connections", s.base),
        None,
    )
    .await;
    let conn = &list["connections"][0];
    assert_eq!(conn["auth"], "oauth");
    assert_eq!(conn["account"], "tester@example.com");
    assert!(
        !list.to_string().contains("rt-1"),
        "the refresh token stays sealed"
    );
    let conn = conn["id"].as_str().unwrap().to_string();

    // A service account: its key is tried (signed assertion → token →
    // account) before it is stored; a key that is not one is refused.
    let key = json!({
        "type": "service_account",
        "client_email": "indexer@project.iam.gserviceaccount.com",
        "private_key": SA_KEY,
        "token_uri": "https://oauth2.googleapis.com/token",
    });
    let (code, sa) = call(
        reqwest::Method::POST,
        format!("{}/api/connections", s.base),
        Some(json!({"name": "Indexer", "service_account": key})),
    )
    .await;
    assert_eq!(code, 201, "{sa}");
    assert_eq!(sa["auth"], "service_account");
    let (code, _) = call(
        reqwest::Method::POST,
        format!("{}/api/connections", s.base),
        Some(json!({"name": "Bad", "service_account": {"type": "authorized_user"}})),
    )
    .await;
    assert_eq!(code, 400);
    let (code, _) = call(
        reqwest::Method::DELETE,
        format!("{}/api/connections/{}", s.base, sa["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(code, 200, "an unused connection is deleted");

    // The folder picker: My Drive's folders, then the shared drives.
    let (code, top) = call(
        reqwest::Method::GET,
        format!("{}/api/sources/gdrive/{conn}/folders", s.base),
        None,
    )
    .await;
    assert_eq!(code, 200, "{top}");
    let names: Vec<&str> = top["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Elsewhere", "Projects", "Team drive"]);
    let (_, sub) = call(
        reqwest::Method::GET,
        format!("{}/api/sources/gdrive/{conn}/folders?parent=PROJ", s.base),
        None,
    )
    .await;
    assert_eq!(sub["folders"][0]["name"], "Specs");

    // A collection on Projects: everything under it, Google Docs exported,
    // the oversized PDF skipped and reported.
    let (code, c) = call(
        reqwest::Method::POST,
        format!("{}/api/collections", s.base),
        Some(json!({"name": "projects", "kind": "gdrive", "root": "PROJ",
                    "connection": conn, "enabled": false})),
    )
    .await;
    assert_eq!(code, 201, "{c}");
    let cid = c["id"].as_str().unwrap().to_string();
    let r = sync(&s, &cid).await;
    assert_eq!(
        (r["indexed"].as_u64(), r["failed"].as_u64()),
        (Some(3), Some(1)),
        "{r}"
    );
    let docs = documents(&s).await;
    assert_eq!(paths(&docs), ["Report.docx", "Specs/design.md", "notes.md"]);
    let notes = docs
        .iter()
        .find(|d| d["metadata"]["path"] == "notes.md")
        .unwrap();
    assert_eq!(notes["source_uri"], "gdrive://n1");
    assert_eq!(
        notes["metadata"]["source_url"],
        "https://drive.example/file/n1/view"
    );
    assert_eq!(notes["metadata"]["owner"], "tester@example.com");
    assert_eq!(notes["metadata"]["mime_type"], "text/markdown");
    assert!(notes["metadata"]["modified_time"].is_string());
    let (_, files) = call(
        reqwest::Method::GET,
        format!("{}/api/collections/{cid}/files", s.base),
        None,
    )
    .await;
    let big = files["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["rel_path"] == "scan.pdf")
        .unwrap();
    assert!(
        big["error"]
            .as_str()
            .unwrap()
            .contains("RAG_GDRIVE_MAX_FILE_MB"),
        "{big}"
    );

    // Nothing changed: the feed is read, nothing indexed.
    let r = sync(&s, &cid).await;
    assert_eq!(r["indexed"], 0, "{r}");

    // An edit, a rename, a file moved in, a folder moved in (listed once),
    // a file outside the tree changing (ignored).
    {
        let mut d = drive.lock().unwrap();
        d.edit("n1", |f| {
            f.content = b"# Notes\n\nQuarterly orchard harvest notes.".to_vec()
        });
        d.edit("d1", |f| f.name = "plan.md".into());
        d.edit("o1", |f| f.parents = vec!["PROJ".into()]);
        d.put("NEW", "Archive", FOLDER, "OTH", b"");
        d.put(
            "a1",
            "old.md",
            "text/markdown",
            "NEW",
            b"# Old\n\nArchived lighthouse logs.",
        );
        d.edit("NEW", |f| f.parents = vec!["PROJ".into()]);
        d.put("x1", "unrelated.md", "text/markdown", "OTH", b"# Unrelated");
    }
    let r = sync(&s, &cid).await;
    assert_eq!(
        (
            r["indexed"].as_u64(),
            r["renamed"].as_u64(),
            r["deleted"].as_u64()
        ),
        (Some(3), Some(1), Some(0)),
        "edit + moved-in file + moved-in folder's file indexed, the rename kept: {r}"
    );
    let docs = documents(&s).await;
    assert_eq!(
        paths(&docs),
        [
            "Archive/old.md",
            "Report.docx",
            "Specs/plan.md",
            "notes.md",
            "outside.md"
        ]
    );
    let plan = docs
        .iter()
        .find(|d| d["metadata"]["path"] == "Specs/plan.md")
        .unwrap();
    assert_eq!(plan["title"], "Design", "the heading title stays");

    // Moved out of the tree, and trashed: both leave the index. A folder
    // trashed takes its files with it.
    {
        let mut d = drive.lock().unwrap();
        d.edit("n1", |f| f.parents = vec!["OTH".into()]);
        d.edit("d1", |f| f.trashed = true);
        d.edit("NEW", |f| f.trashed = true);
    }
    let r = sync(&s, &cid).await;
    assert_eq!(r["deleted"], 3, "{r}");
    assert_eq!(paths(&documents(&s).await), ["Report.docx", "outside.md"]);

    // Throttled: retried with backoff, announced, the sync still succeeds.
    {
        let mut d = drive.lock().unwrap();
        d.throttle = 2;
        d.edit("o1", |f| {
            f.content = b"# Outside\n\nNow about satellites.".to_vec()
        });
    }
    let r = sync(&s, &cid).await;
    assert_eq!(r["indexed"], 1, "{r}");
    let mut throttled = 0;
    while let Ok(e) = events.try_recv() {
        throttled += usize::from(e.kind == "source.throttled");
    }
    assert!(throttled >= 2, "each backoff is an event");

    // A restart: the stored refresh token is opened and used again.
    drop(s);
    let s = server(&db, &g).await;
    {
        let mut d = drive.lock().unwrap();
        d.grants.clear();
        d.put(
            "n2",
            "fresh.md",
            "text/markdown",
            "PROJ",
            b"# Fresh\n\nAfter the restart.",
        );
    }
    let r = sync(&s, &cid).await;
    assert_eq!(r["indexed"], 1, "{r}");
    assert_eq!(drive.lock().unwrap().grants, ["refresh_token"]);

    // The grant revoked: the sync fails, the connection says why, an event
    // announces it.
    let mut events = s.app.bus.subscribe();
    drive.lock().unwrap().revoked = true;
    let (code, v) = call(
        reqwest::Method::POST,
        format!("{}/api/collections/{cid}/sync?wait=true", s.base),
        None,
    )
    .await;
    assert_ne!(code, 200, "{v}");
    let (_, c) = call(
        reqwest::Method::GET,
        format!("{}/api/connections/{conn}", s.base),
        None,
    )
    .await;
    assert_eq!(c["state"], "error", "{c}");
    assert!(c["last_error"].as_str().unwrap().contains("invalid_grant"));
    let mut announced = false;
    while let Ok(e) = events.try_recv() {
        announced |= e.kind == "connection.error";
    }
    assert!(announced);

    // A connection in use is not deleted.
    let (code, _) = call(
        reqwest::Method::DELETE,
        format!("{}/api/connections/{conn}", s.base),
        None,
    )
    .await;
    assert_eq!(code, 409);
    std::fs::remove_dir_all(dir).ok();
}
