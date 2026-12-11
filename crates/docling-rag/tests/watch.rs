//! Watched collections end to end (#1359), offline: a folder on disk, the
//! hashing embedder, the server on an ephemeral port, its event stream read
//! over a WebSocket and its webhooks received by a local endpoint that
//! checks their signatures. Run on the memory store and on a SQLite file.

use axum::body::Bytes;
use axum::http::HeaderMap;
use docling_rag::app::App;
use docling_rag::config::{DbBackend, EmbedProvider};
use docling_rag::secrets::Cipher;
use docling_rag::{api, webhooks, RagConfig};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const KEY: &str = "test-key";

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rag-watch-{tag}-{}", uuid_like()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn uuid_like() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

/// Webhook bodies the local receiver accepted, with whether each signature
/// verified.
type Received = Arc<Mutex<Vec<(Value, bool)>>>;

async fn webhook_receiver(secret: Arc<Mutex<String>>) -> (String, Received) {
    let got: Received = Arc::default();
    let sink = got.clone();
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |headers: HeaderMap, body: Bytes| {
            let sink = sink.clone();
            let secret = secret.clone();
            async move {
                let ts: u64 = headers["x-docling-timestamp"]
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                let sig = headers["x-docling-signature"].to_str().unwrap().to_string();
                let ok = sig == webhooks::sign(&secret.lock().unwrap(), ts, &body);
                sink.lock()
                    .unwrap()
                    .push((serde_json::from_slice(&body).unwrap(), ok));
                "ok"
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/hook"), got)
}

async fn spawn(db: DbBackend, url: String) -> (String, reqwest::Client, Arc<App>) {
    let cfg = RagConfig {
        db_backend: db,
        database_url: url,
        embed_provider: EmbedProvider::Hash,
        embed_dim: 256,
        ..RagConfig::default()
    };
    let cipher = Cipher::from_passphrase("integration test master key").unwrap();
    let app = App::open_with(cfg, Some(cipher)).await.unwrap();
    app.start().await.unwrap();
    let router = api::router_for(app.clone(), vec![KEY.into()]).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{addr}"), reqwest::Client::new(), app)
}

async fn call(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: String,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = client.request(method, url).header("X-Api-Key", KEY);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    let v = r.json().await.unwrap_or(Value::Null);
    (status, v)
}

async fn search(client: &reqwest::Client, base: &str, q: &str, collection: &str) -> Vec<Value> {
    let (s, v) = call(
        client,
        reqwest::Method::POST,
        format!("{base}/api/search"),
        Some(json!({"query": q, "mode": "bm25", "top_k": 5, "collection": collection})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    v["results"].as_array().cloned().unwrap_or_default()
}

async fn documents(client: &reqwest::Client, base: &str) -> Vec<Value> {
    let (_, v) = call(
        client,
        reqwest::Method::GET,
        format!("{base}/api/documents"),
        None,
    )
    .await;
    v["documents"].as_array().cloned().unwrap_or_default()
}

async fn sync(client: &reqwest::Client, base: &str, id: &str) -> Value {
    let (s, v) = call(
        client,
        reqwest::Method::POST,
        format!("{base}/api/collections/{id}/sync?wait=true"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    v["report"].clone()
}

async fn scenario(db: DbBackend, url: String) {
    let (base, client, app) = spawn(db, url).await;
    let folder = temp_dir("src");
    std::fs::write(
        folder.join("vectors.md"),
        "# Vectors\n\nA vector database stores embeddings for semantic search.",
    )
    .unwrap();
    std::fs::write(
        folder.join("smoothie.md"),
        "# Smoothie\n\nBlend a banana with yogurt and honey.",
    )
    .unwrap();
    std::fs::write(folder.join("ignored.bin"), b"\x00\x01").unwrap();

    // The event stream, opened before anything happens.
    let ws_url = format!(
        "{}/api/events?api_key={KEY}&types=document.*",
        base.replace("http://", "ws://")
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.unwrap();
    let ready = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(ready.contains("stream.ready"));
    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = events.clone();
    tokio::spawn(async move {
        while let Some(Ok(m)) = ws.next().await {
            if let Ok(t) = m.into_text() {
                sink.lock().unwrap().push(serde_json::from_str(&t).unwrap());
            }
        }
    });

    // A webhook for every document event.
    let secret = Arc::new(Mutex::new(String::new()));
    let (hook_url, received) = webhook_receiver(secret.clone()).await;
    let (s, hook) = call(
        &client,
        reqwest::Method::POST,
        format!("{base}/api/webhooks"),
        Some(json!({"url": hook_url, "events": ["document.*"]})),
    )
    .await;
    assert_eq!(s, 201, "{hook}");
    *secret.lock().unwrap() = hook["secret"].as_str().unwrap().to_string();
    let (_, listed) = call(
        &client,
        reqwest::Method::GET,
        format!("{base}/api/webhooks"),
        None,
    )
    .await;
    assert!(
        !listed.to_string().contains("whsec_"),
        "secrets are never listed"
    );

    // The collection, and its first sync.
    let (s, c) = call(
        &client,
        reqwest::Method::POST,
        format!("{base}/api/collections"),
        Some(json!({"name": "notes", "root": folder.display().to_string(), "poll_secs": 3600})),
    )
    .await;
    assert_eq!(s, 201, "{c}");
    let id = c["id"].as_str().unwrap().to_string();
    sync(&client, &base, &id).await;
    let docs = documents(&client, &base).await;
    assert_eq!(
        docs.len(),
        2,
        "two convertible files, the .bin skipped: {docs:?}"
    );
    assert!(docs.iter().all(|d| d["collection_id"] == id));
    assert!(docs
        .iter()
        .all(|d| d["metadata"]["path"].is_string() && d["metadata"]["size"].is_number()));
    let hits = search(&client, &base, "vector embeddings", &id).await;
    assert!(hits[0]["chunk"]["text"]
        .as_str()
        .unwrap()
        .contains("vector database"));
    assert!(
        search(&client, &base, "vector embeddings", "another-collection")
            .await
            .is_empty()
    );

    // Changed content is re-indexed; unchanged content is not touched.
    std::fs::write(
        folder.join("vectors.md"),
        "# Vectors\n\nApproximate nearest neighbour indexes such as HNSW.",
    )
    .unwrap();
    let r = sync(&client, &base, &id).await;
    if r["indexed"] != 1 {
        // The file entries carry each failure's error.
        let (_, files) = call(
            &client,
            reqwest::Method::GET,
            format!("{base}/api/collections/{id}/files"),
            None,
        )
        .await;
        panic!("re-index of the changed file: {r}\nfiles: {files}");
    }
    assert!(!search(&client, &base, "HNSW neighbour", &id)
        .await
        .is_empty());
    assert!(search(&client, &base, "semantic search", &id)
        .await
        .is_empty());

    // A rename keeps the document (same id, new path).
    let before = documents(&client, &base).await;
    let smoothie_id = before
        .iter()
        .find(|d| d["source_uri"].as_str().unwrap().ends_with("smoothie.md"))
        .unwrap()["id"]
        .clone();
    std::fs::rename(folder.join("smoothie.md"), folder.join("drinks.md")).unwrap();
    let r = sync(&client, &base, &id).await;
    assert_eq!(r["renamed"], 1, "{r}");
    let after = documents(&client, &base).await;
    let moved = after.iter().find(|d| d["id"] == smoothie_id).unwrap();
    assert!(moved["source_uri"].as_str().unwrap().ends_with("drinks.md"));

    // A deleted file takes its document and chunks with it.
    std::fs::remove_file(folder.join("vectors.md")).unwrap();
    let r = sync(&client, &base, &id).await;
    assert_eq!(r["deleted"], 1, "{r}");
    let left = documents(&client, &base).await;
    assert_eq!(left.len(), 1);
    assert!(search(&client, &base, "HNSW neighbour", &id)
        .await
        .is_empty());
    let (_, stats) = call(
        &client,
        reqwest::Method::GET,
        format!("{base}/api/stats"),
        None,
    )
    .await;
    let chunks_left = stats["chunks"].as_u64().unwrap();
    let store_chunks = app.pipeline().store().count_chunks().await.unwrap() as u64;
    assert_eq!(chunks_left, store_chunks);
    let (_, files) = call(
        &client,
        reqwest::Method::GET,
        format!("{base}/api/collections/{id}/files"),
        None,
    )
    .await;
    assert_eq!(files["files"].as_array().unwrap().len(), 1, "{files}");

    // Events reached both the WebSocket and the webhook, signed.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let kinds: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .map(|e| e["type"].as_str().unwrap_or_default().to_string())
        .collect();
    for k in [
        "document.queued",
        "document.started",
        "document.indexed",
        "document.deleted",
    ] {
        assert!(kinds.iter().any(|x| x == k), "no {k} in {kinds:?}");
    }
    let mut waited = 0;
    while !received
        .lock()
        .unwrap()
        .iter()
        .any(|(v, _)| v["type"] == "document.deleted")
        && waited < 50
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
        waited += 1;
    }
    {
        let got = received.lock().unwrap();
        assert!(got.iter().any(|(v, _)| v["type"] == "document.deleted"));
        assert!(got.iter().all(|(_, ok)| *ok), "every signature verifies");
        assert!(got
            .iter()
            .all(|(v, _)| v["type"].as_str().unwrap().starts_with("document.")));
    }
    let (_, d) = call(
        &client,
        reqwest::Method::GET,
        format!(
            "{base}/api/webhooks/{}/deliveries",
            hook["id"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert!(d["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|x| x["status"] == "delivered"));

    // Settings: stored, shown with their source, secrets never echoed.
    let (s, v) = call(
        &client,
        reqwest::Method::PUT,
        format!("{base}/api/settings"),
        Some(json!({"llm.model": "local-model", "llm.api_key": "sk-test-secret"})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert!(!v.to_string().contains("sk-test-secret"));
    assert_eq!(app.pipeline().config().llm_model, "local-model");
    // Changing the embedding model of a non-empty index needs a reindex.
    let (s, v) = call(
        &client,
        reqwest::Method::PUT,
        format!("{base}/api/settings"),
        Some(json!({"embed.provider": "ollama"})),
    )
    .await;
    assert_eq!(s, 409, "{v}");
    let (s, _) = call(
        &client,
        reqwest::Method::PUT,
        format!("{base}/api/settings"),
        Some(json!({"db.url": "x"})),
    )
    .await;
    assert_eq!(s, 400);

    // Deleting the collection removes what it indexed.
    let (s, v) = call(
        &client,
        reqwest::Method::DELETE,
        format!("{base}/api/collections/{id}"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["documents_removed"], 1);
    assert!(documents(&client, &base).await.is_empty());
    assert_eq!(app.pipeline().store().count_chunks().await.unwrap(), 0);

    // Leave a shared database (Postgres) as it was found.
    let (s, _) = call(
        &client,
        reqwest::Method::DELETE,
        format!("{base}/api/webhooks/{}", hook["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(s, 200);
    let (s, _) = call(
        &client,
        reqwest::Method::PUT,
        format!("{base}/api/settings"),
        Some(json!({"llm.model": null, "llm.api_key": null})),
    )
    .await;
    assert_eq!(s, 200);
    std::fs::remove_dir_all(&folder).ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn watched_folder_on_the_memory_store() {
    scenario(DbBackend::Memory, String::new()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn watched_folder_on_sqlite() {
    let dir = temp_dir("db");
    let url = format!("sqlite://{}", dir.join("rag.db").display());
    scenario(DbBackend::Sqlite, url).await;
    std::fs::remove_dir_all(&dir).ok();
}

/// The same on Postgres + pgvector, when `RAG_TEST_POSTGRES_URL` names a
/// database to use (it is migrated, then left with this test's rows
/// removed). Skipped otherwise, so CI without a database stays green.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn watched_folder_on_postgres() {
    let Some(url) = docling_core::env::nonempty("RAG_TEST_POSTGRES_URL") else {
        eprintln!("skipping: RAG_TEST_POSTGRES_URL is not set");
        return;
    };
    scenario(DbBackend::Postgres, url).await;
}
