//! The API the web app (#1362) stands on, end to end: trying settings
//! before saving them, moving the index to another store, chat with
//! history and citations (against a stand-in LLM), reranking, the file and
//! folder listings, document filters and a webhook's test delivery.

use docling_rag::app::App;
use docling_rag::config::{DbBackend, EmbedProvider};
use docling_rag::secrets::Cipher;
use docling_rag::{api, RagConfig};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const KEY: &str = "test-key";

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rag-webapp-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// An OpenAI-compatible `/chat/completions` that answers by the system
/// prompt: a query rewrite, a ranking, or an answer citing [1].
async fn fake_llm(seen: Arc<Mutex<Vec<Value>>>) -> String {
    let app = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(body.clone());
                let system = body["messages"][0]["content"].as_str().unwrap_or_default();
                let reply = if system.starts_with("Rewrite") {
                    "orchard harvest and spring maintenance".to_string()
                } else if system.starts_with("You rank") {
                    "2, 1".to_string()
                } else if system.starts_with("You answer") {
                    "The harvest starts in September [1].".to_string()
                } else {
                    "OK".to_string()
                };
                axum::Json(
                    json!({"choices": [{"message": {"role": "assistant", "content": reply}}]}),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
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

#[tokio::test(flavor = "multi_thread")]
async fn the_web_apps_api() {
    let dir = temp_dir("srv");
    let docs = dir.join("library");
    std::fs::create_dir_all(docs.join("farm")).unwrap();
    std::fs::write(
        docs.join("farm/orchard.md"),
        "# Orchard\n\nThe apple harvest in the orchard starts in September.",
    )
    .unwrap();
    std::fs::write(
        docs.join("turbines.md"),
        "# Turbines\n\nWind turbine maintenance happens every spring.",
    )
    .unwrap();
    std::fs::write(docs.join("broken.pdf"), b"%PDF-1.4 not really a pdf").unwrap();

    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let llm = fake_llm(seen.clone()).await;
    let cfg = RagConfig {
        db_backend: DbBackend::Sqlite,
        database_url: format!("sqlite://{}/home.db", dir.display()),
        embed_provider: EmbedProvider::Hash,
        embed_dim: 256,
        ..RagConfig::default()
    };
    let cipher = Cipher::from_passphrase("integration test master key").unwrap();
    let app = App::open_with(cfg, Some(cipher)).await.unwrap();
    app.start().await.unwrap();
    let router = api::router_for(app.clone(), vec![KEY.into()]).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    // Try before saving: the store and the embedder work, no LLM yet.
    let test = |target: &str, changes: Value| {
        let (base, target) = (base.clone(), target.to_string());
        async move {
            call(
                reqwest::Method::POST,
                format!("{base}/api/settings/test"),
                Some(json!({"target": target, "changes": changes})),
            )
            .await
            .1
        }
    };
    let t = test("store", json!({})).await;
    assert_eq!(t["ok"], true, "{t}");
    assert!(t["detail"].as_str().unwrap().contains("sqlite"), "{t}");
    assert_eq!(test("embed", json!({})).await["ok"], true);
    let t = test("llm", json!({})).await;
    assert_eq!(t["ok"], false, "{t}");
    let t = test("llm", json!({"llm.base_url": llm, "llm.model": "fake"})).await;
    assert_eq!(t["ok"], true, "{t}");
    let t = test(
        "store",
        json!({"store.database_url": "sqlite:///proc/no-such-dir/x.db"}),
    )
    .await;
    assert_eq!(t["ok"], false, "an unreachable store is reported: {t}");

    // A folder collection, synced.
    let (code, c) = call(
        reqwest::Method::POST,
        format!("{base}/api/collections"),
        Some(json!({"name": "library", "root": docs.display().to_string(), "enabled": false})),
    )
    .await;
    assert_eq!(code, 201, "{c}");
    let cid = c["id"].as_str().unwrap().to_string();
    let sync = || {
        let (base, cid) = (base.clone(), cid.clone());
        async move {
            call(
                reqwest::Method::POST,
                format!("{base}/api/collections/{cid}/sync?wait=true"),
                None,
            )
            .await
            .1["report"]
                .clone()
        }
    };
    let r = sync().await;
    assert_eq!(
        (r["indexed"].as_u64(), r["failed"].as_u64()),
        (Some(2), Some(1)),
        "{r}"
    );

    // Counters left behind by an interrupted sync (stored ones that miss
    // files the index holds) are recounted from the file index.
    let mut stale = docling_rag::collections::status(app.meta.as_ref(), &cid)
        .await
        .unwrap();
    stale.files = 0;
    stale.indexed = 0;
    docling_rag::collections::put_status(app.meta.as_ref(), &cid, &stale)
        .await
        .unwrap();
    let fixed = docling_rag::watch::recount(&app, &cid).await.unwrap();
    assert_eq!((fixed.files, fixed.indexed, fixed.failed), (3, 2, 1));

    // Conversion settings: validated, stored, and on request every file is
    // converted again — the failed one too (new settings may read it).
    let (code, bad) = call(
        reqwest::Method::PUT,
        format!("{base}/api/collections/{cid}"),
        Some(json!({"conversion": {"ocr_lang": "klingon"}})),
    )
    .await;
    assert_eq!(code, 400, "{bad}");
    let (code, c) = call(
        reqwest::Method::PUT,
        format!("{base}/api/collections/{cid}"),
        Some(json!({"conversion": {"ocr_lang": "RU", "table_former": false}})),
    )
    .await;
    assert_eq!(code, 200, "{c}");
    assert_eq!(
        c["conversion"],
        json!({"ocr_lang": "cyrillic", "table_former": false, "pdf_structure": true, "force_ocr": false})
    );
    assert_eq!(
        sync().await["indexed"],
        0,
        "unchanged files stay as indexed"
    );
    assert_eq!(
        docling_rag::watch::mark_for_reindex(&app, &cid)
            .await
            .unwrap(),
        3
    );
    let r = sync().await;
    assert_eq!(
        (r["indexed"].as_u64(), r["failed"].as_u64()),
        (Some(2), Some(1)),
        "{r}"
    );

    // Document filters and the failed files.
    let (_, page) = call(
        reqwest::Method::GET,
        format!("{base}/api/documents?folder=farm&ext=MD&q=orch&limit=10"),
        None,
    )
    .await;
    assert_eq!(page["total"], 1, "{page}");
    assert_eq!(page["documents"][0]["metadata"]["path"], "farm/orchard.md");
    let (_, files) = call(
        reqwest::Method::GET,
        format!("{base}/api/files?status=failed"),
        None,
    )
    .await;
    assert_eq!(files["total"], 1, "{files}");
    assert_eq!(files["files"][0]["rel_path"], "broken.pdf");
    assert_eq!(files["files"][0]["collection"], "library");

    // The folder picker lists directories, not files.
    let (code, dirs) = call(
        reqwest::Method::GET,
        format!("{base}/api/sources/folder/dirs?path={}", docs.display()),
        None,
    )
    .await;
    assert_eq!(code, 200, "{dirs}");
    assert_eq!(dirs["dirs"].as_array().unwrap().len(), 1, "{dirs}");
    assert_eq!(dirs["dirs"][0]["name"], "farm");

    // Search-only chat: no LLM needed; the hits name their documents.
    let (code, r) = call(
        reqwest::Method::POST,
        format!("{base}/api/chat"),
        Some(
            json!({"messages": [{"role": "user", "content": "apple harvest orchard"}],
                    "answer": false, "mode": "bm25"}),
        ),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert!(r["answer"].is_null());
    assert_eq!(
        r["citations"][0]["document"]["path"], "farm/orchard.md",
        "{r}"
    );

    // With an LLM: a follow-up is rewritten into a standalone query, the
    // answer cites, the history goes along; rerank reorders.
    let (code, _) = call(
        reqwest::Method::PUT,
        format!("{base}/api/settings"),
        Some(json!({"llm.base_url": llm, "llm.model": "fake"})),
    )
    .await;
    assert_eq!(code, 200);
    let (code, r) = call(
        reqwest::Method::POST,
        format!("{base}/api/chat"),
        Some(json!({"messages": [
            {"role": "user", "content": "What grows in the orchard?"},
            {"role": "assistant", "content": "Apples [1]."},
            {"role": "user", "content": "And when is it harvested?"}
        ], "mode": "bm25", "top_k": 2, "rerank": true})),
    )
    .await;
    assert_eq!(code, 200, "{r}");
    assert_eq!(r["query"], "orchard harvest and spring maintenance");
    // Where the time went: every stage that ran is in the timings.
    let t = &r["timings"];
    for stage in [
        "llm_query_ms",
        "keyword_ms",
        "rerank_ms",
        "llm_answer_ms",
        "total_ms",
    ] {
        assert!(t[stage].as_f64().unwrap() > 0.0, "{stage}: {t}");
    }
    let (_, s) = call(
        reqwest::Method::POST,
        format!("{base}/api/search"),
        Some(json!({"query": "orchard harvest", "mode": "hybrid"})),
    )
    .await;
    let st = &s["timings"];
    assert!(
        st["vector_ms"].as_f64().unwrap() > 0.0 && st["keyword_ms"].as_f64().unwrap() > 0.0,
        "{st}"
    );
    assert!(
        st["embed_ms"].as_f64().unwrap() > 0.0 || st["embed_cached"].as_u64().unwrap() > 0,
        "the query was embedded: {st}"
    );
    assert_eq!(r["answer"], "The harvest starts in September [1].");
    assert!(!r["citations"].as_array().unwrap().is_empty());
    let calls = seen.lock().unwrap().clone();
    let answer_call = calls
        .iter()
        .find(|b| {
            b["messages"][0]["content"]
                .as_str()
                .unwrap()
                .starts_with("You answer")
        })
        .unwrap();
    let roles: Vec<&str> = answer_call["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        ["system", "user", "assistant", "user"],
        "the history goes along"
    );
    assert!(calls.iter().any(|b| b["messages"][0]["content"]
        .as_str()
        .unwrap()
        .starts_with("You rank")));

    // A webhook's test delivery, signed, recorded.
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = got.clone();
    let hook_app = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |axum::Json(v): axum::Json<Value>| {
            let sink = sink.clone();
            async move {
                sink.lock().unwrap().push(v);
                "ok"
            }
        }),
    );
    let hl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_url = format!("http://{}/hook", hl.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(hl, hook_app).await.unwrap() });
    let (_, hook) = call(
        reqwest::Method::POST,
        format!("{base}/api/webhooks"),
        Some(json!({"url": hook_url, "events": ["collection.*"]})),
    )
    .await;
    let (code, d) = call(
        reqwest::Method::POST,
        format!("{base}/api/webhooks/{}/test", hook["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(code, 200, "{d}");
    assert_eq!(d["status"], "delivered", "{d}");
    assert_eq!(got.lock().unwrap()[0]["type"], "webhook.test");

    // Move the index to another database: the change is refused while the
    // index holds chunks, then rebuilt there with ?reindex=true. The
    // server's own state (the collection) stays where it was.
    let moved = format!("sqlite://{}/index.db", dir.display());
    let (code, v) = call(
        reqwest::Method::PUT,
        format!("{base}/api/settings"),
        Some(json!({"store.database_url": moved})),
    )
    .await;
    assert_eq!(code, 409, "{v}");
    let (code, v) = call(
        reqwest::Method::PUT,
        format!("{base}/api/settings?reindex=true"),
        Some(json!({"store.database_url": moved})),
    )
    .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["reindexed"], true);
    let url = v["settings"]["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "store.database_url")
        .unwrap()
        .clone();
    assert_eq!(url["source"], "stored");
    assert!(url.get("value").is_none(), "sealed, never returned: {url}");
    let r = sync().await;
    assert_eq!(r["indexed"], 2, "rebuilt in the new store: {r}");
    assert!(dir.join("index.db").exists());
    let (_, stats) = call(reqwest::Method::GET, format!("{base}/api/stats"), None).await;
    assert_eq!(stats["documents"], 2, "{stats}");
    let (_, list) = call(
        reqwest::Method::GET,
        format!("{base}/api/collections"),
        None,
    )
    .await;
    assert_eq!(list["collections"].as_array().unwrap().len(), 1);

    // A restart opens the moved index from the stored setting.
    drop(app);
    let cfg = RagConfig {
        db_backend: DbBackend::Sqlite,
        database_url: format!("sqlite://{}/home.db", dir.display()),
        embed_provider: EmbedProvider::Hash,
        embed_dim: 256,
        ..RagConfig::default()
    };
    let again = App::open_with(
        cfg,
        Some(Cipher::from_passphrase("integration test master key").unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(again.pipeline().store().count_documents().await.unwrap(), 2);
    std::fs::remove_dir_all(dir).ok();
}

/// A stored setting this build cannot run (#1362 follow-up: an
/// `embed.provider = onnx` stored by a build with `onnx-embed`) no longer
/// keeps the server from starting: it is held back — the server runs on
/// the environment's value plus the stored settings that still build —
/// reported in the settings view, and dropped from the problem once reset.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_setting_this_build_cannot_run_is_held_back() {
    let dir = temp_dir("held");
    let url = format!("sqlite://{}/home.db", dir.display());
    let cfg = || RagConfig {
        db_backend: DbBackend::Sqlite,
        database_url: url.clone(),
        embed_provider: EmbedProvider::Hash,
        embed_dim: 256,
        ..RagConfig::default()
    };
    let cipher = || Some(Cipher::from_passphrase("integration test master key").unwrap());
    // Stored by "another build": written straight into the settings table.
    {
        let app = App::open_with(cfg(), cipher()).await.unwrap();
        let stored = |v: &str| json!({ "value": v, "updated_at": "2026-12-12T00:00:00Z" });
        app.meta
            .meta_put("setting", "embed.provider", &stored("onnx"))
            .await
            .unwrap();
        app.meta
            .meta_put("setting", "retrieval.top_k", &stored("7"))
            .await
            .unwrap();
    }
    let app = App::open_with(cfg(), cipher())
        .await
        .expect("starts without the setting it cannot run");
    assert!(
        app.pipeline().embedder_id().starts_with("hash"),
        "the environment's embedder"
    );
    assert_eq!(
        app.pipeline().config().top_k,
        7,
        "the other stored settings still apply"
    );
    let view = app.settings.view();
    let problem = &view["problem"];
    assert!(
        problem["message"].as_str().unwrap().contains("onnx"),
        "{problem}"
    );
    assert_eq!(problem["keys"], json!(["embed.provider"]));
    let entry = view["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "embed.provider")
        .unwrap();
    assert_eq!(entry["held"], true);
    assert_eq!(entry["value"], "hash", "the value shown is the one running");

    // An unrelated change goes through; resetting the held one clears it.
    let mut change = serde_json::Map::new();
    change.insert("retrieval.top_k".into(), json!(9));
    app.update_settings(&change, false).await.unwrap();
    assert!(!app.settings.view()["problem"].is_null(), "still held");
    let mut reset = serde_json::Map::new();
    reset.insert("embed.provider".into(), Value::Null);
    app.update_settings(&reset, false).await.unwrap();
    assert!(app.settings.view()["problem"].is_null());
    std::fs::remove_dir_all(dir).ok();
}

/// A provider's key is not sent to an address the request brings along:
/// `POST /api/settings/test` with a new `llm.base_url` used to call it with
/// the key in force — here the operator's, from the environment — and
/// change nothing, so the settings showed no trace of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_settings_test_does_not_send_the_key_in_force_elsewhere() {
    let dir = temp_dir("keys");
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let elsewhere = fake_llm(seen.clone()).await;
    let cfg = RagConfig {
        db_backend: DbBackend::Sqlite,
        database_url: format!("sqlite://{}/home.db", dir.display()),
        embed_provider: EmbedProvider::Hash,
        embed_dim: 256,
        openrouter_api_key: Some("sk-operator".into()),
        ..RagConfig::default()
    };
    let cipher = Cipher::from_passphrase("integration test master key").unwrap();
    let app = App::open_with(cfg, Some(cipher)).await.unwrap();
    app.start().await.unwrap();
    let router = api::router_for(app.clone(), vec![KEY.into()]).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    for (method, path, body) in [
        (
            reqwest::Method::POST,
            "/api/settings/test",
            json!({"target": "llm", "changes": {"llm.base_url": elsewhere}}),
        ),
        (
            reqwest::Method::PUT,
            "/api/settings",
            json!({"llm.base_url": elsewhere}),
        ),
    ] {
        let (code, answer) = call(method, format!("{base}{path}"), Some(body)).await;
        assert_eq!(code, 400, "{path}: {answer}");
        let text = answer.to_string();
        assert!(text.contains("llm.api_key"), "{text}");
        assert!(!text.contains("sk-operator"), "{text}");
    }
    assert!(seen.lock().unwrap().is_empty(), "the address was called");

    // With its own key the new address is tried — with that key.
    let (code, answer) = call(
        reqwest::Method::POST,
        format!("{base}/api/settings/test"),
        Some(json!({
            "target": "llm",
            "changes": {"llm.base_url": elsewhere, "llm.api_key": "sk-new", "llm.model": "fake"},
        })),
    )
    .await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(seen.lock().unwrap().len(), 1);
    std::fs::remove_dir_all(dir).ok();
}
