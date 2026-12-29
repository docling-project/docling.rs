//! REST API integration test, fully offline: memory store + hashing embedder,
//! server bound to an ephemeral port, exercised with a real HTTP client.

use docling_rag::config::{DbBackend, EmbedProvider, SourceKind};
use docling_rag::{api, Pipeline, RagConfig};

async fn spawn_server() -> (String, reqwest::Client) {
    let dir = std::env::temp_dir().join(format!(
        "rag-api-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("vectors.md"),
        "# Vector Search\n\nA vector database stores embeddings so that semantic \
         search can find passages by meaning rather than exact keywords.",
    )
    .unwrap();
    std::fs::write(
        dir.join("smoothie.md"),
        "# Smoothie\n\nBlend a banana with yogurt and honey for a quick breakfast smoothie.",
    )
    .unwrap();

    let cfg = RagConfig {
        db_backend: DbBackend::Memory,
        embed_provider: EmbedProvider::Hash,
        embed_dim: 256,
        source: SourceKind::Folder,
        source_path: dir.display().to_string(),
        ..RagConfig::default()
    };
    let pipeline = Pipeline::from_config(&cfg).await.unwrap();
    pipeline.ingest_all().await.unwrap();

    let app = api::router(pipeline, vec!["test-key".into(), "other-key".into()]).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), reqwest::Client::new())
}

#[tokio::test]
async fn rest_api_end_to_end() {
    let (base, client) = spawn_server().await;

    // /health is public, and tells the UI whether answers are possible.
    let r = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let h: serde_json::Value = r.json().await.unwrap();
    assert_eq!(h["status"], "ok");
    assert!(
        h["llm"].is_boolean(),
        "health reports llm availability: {h}"
    );
    assert_eq!(h["llm_model"].is_null(), !h["llm"].as_bool().unwrap());

    // Everything under /api requires a key.
    let r = client
        .get(format!("{base}/api/documents"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = client
        .get(format!("{base}/api/documents"))
        .header("X-Api-Key", "wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // X-Api-Key works; documents carry their processing metrics.
    let r = client
        .get(format!("{base}/api/documents"))
        .header("X-Api-Key", "test-key")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = r.json().await.unwrap();
    let docs = body["documents"].as_array().unwrap();
    assert_eq!(docs.len(), 2);
    assert!(docs[0]["metadata"]["metrics"]["words"].as_u64().unwrap() > 0);

    // Bearer auth works too; single-document lookup and 404.
    let id = docs[0]["id"].as_str().unwrap();
    let r = client
        .get(format!("{base}/api/documents/{id}"))
        .header("Authorization", "Bearer other-key")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = client
        .get(format!("{base}/api/documents/nope"))
        .header("X-Api-Key", "test-key")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Stats.
    let r = client
        .get(format!("{base}/api/stats"))
        .header("X-Api-Key", "test-key")
        .send()
        .await
        .unwrap();
    let stats: serde_json::Value = r.json().await.unwrap();
    assert_eq!(stats["documents"], 2);

    // GET search in each offline mode finds the vector-database passage.
    for mode in ["vector", "bm25", "hybrid"] {
        let r = client
            .get(format!("{base}/api/search"))
            .query(&[
                ("q", "semantic search in a vector database"),
                ("mode", mode),
                ("k", "3"),
            ])
            .header("X-Api-Key", "test-key")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "mode {mode}");
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(body["mode"], mode);
        let results = body["results"].as_array().unwrap();
        assert!(!results.is_empty(), "mode {mode} returned nothing");
        assert!(
            results[0]["chunk"]["text"]
                .as_str()
                .unwrap()
                .contains("vector database"),
            "mode {mode} ranked the wrong chunk"
        );
    }

    // POST body form.
    let r = client
        .post(format!("{base}/api/search"))
        .header("X-Api-Key", "test-key")
        .json(&serde_json::json!({"query": "banana breakfast", "mode": "bm25", "top_k": 2}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = r.json().await.unwrap();
    assert!(body["results"][0]["chunk"]["text"]
        .as_str()
        .unwrap()
        .contains("banana"));

    // Bad inputs: unknown mode and LLM mode without a key are 400s.
    let r = client
        .get(format!("{base}/api/search"))
        .query(&[("q", "x"), ("mode", "warp-drive")])
        .header("X-Api-Key", "test-key")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = client
        .get(format!("{base}/api/search"))
        .query(&[("q", "x"), ("mode", "hyde")])
        .header("X-Api-Key", "test-key")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn router_refuses_empty_key_list() {
    let cfg = RagConfig {
        db_backend: DbBackend::Memory,
        embed_provider: EmbedProvider::Hash,
        ..RagConfig::default()
    };
    let pipeline = Pipeline::from_config(&cfg).await.unwrap();
    assert!(api::router(pipeline, vec![]).is_err());
}

#[tokio::test]
async fn ui_page_is_public_and_self_contained() {
    let (base, client) = spawn_server().await;

    // No auth: the page itself carries no data.
    let r = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    // The browser may load nothing from elsewhere, and a document's
    // Markdown cannot make it (no remote images).
    let csp = r.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        csp.contains("default-src 'self'") && csp.contains("img-src 'self' data:"),
        "{csp}"
    );
    let body = r.text().await.unwrap();
    // The page's typeface is inlined like its script and style: the policy
    // admits a `data:` font, and the page names no font on another host.
    assert!(csp.contains("font-src 'self' data:"), "{csp}");
    assert!(
        body.contains("data:font/woff2;base64,"),
        "the font is inlined"
    );
    for other_host in ["fonts.googleapis.com", "fonts.gstatic.com"] {
        assert!(!body.contains(other_host), "{other_host}");
    }
    // The icon browsers ask for by themselves, without the key.
    let icon = client
        .get(format!("{base}/favicon.ico"))
        .send()
        .await
        .unwrap();
    assert_eq!(icon.status(), 200);
    assert!(body.contains("docling-rag"), "page identifies itself");
    assert!(body.contains("/api/search"), "page talks to the search API");
    assert!(body.contains("/api/chat"), "and the chat API");
    assert!(body.contains("localStorage"), "token persists client-side");
    // Self-contained (#1362: one built file): no script, style or font is
    // fetched from another origin. (The bundled libraries name URLs in
    // strings — XML namespaces — which load nothing.)
    let lower = body.to_lowercase();
    for tag in ["<script src", "@import", "url(http"] {
        assert!(!lower.contains(tag), "no external assets: found {tag}");
    }
    // A <link> only for the inlined icon (a data: URL).
    for (i, _) in lower.match_indices("<link") {
        let tag = &lower[i..lower[i..].find('>').map_or(lower.len(), |e| i + e)];
        assert!(tag.contains("href=\"data:"), "no external assets: {tag}");
    }
}

#[tokio::test]
async fn upload_and_delete_document() {
    let (base, client) = spawn_server().await;
    let auth = ("X-Api-Key", "test-key");

    // Upload needs auth like every /api route.
    let r = client
        .post(format!("{base}/api/documents?name=note.md"))
        .body("# Note\n\nUploaded through the API.")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // Upload -> ingested with chunks; stats grow by one document.
    let before: serde_json::Value = client
        .get(format!("{base}/api/stats"))
        .header(auth.0, auth.1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r: serde_json::Value = client
        .post(format!("{base}/api/documents?name=note.md"))
        .header(auth.0, auth.1)
        .body("# Note\n\nUploaded through the API.")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["outcome"], "ingested");
    assert!(r["chunks"].as_u64().unwrap() >= 1);
    // The response carries the stored row's id and per-phase metrics.
    let uploaded_id = r["id"].as_str().unwrap().to_string();
    assert!(r["metrics"]["parsing"]["seconds"].is_number());
    assert!(r["metrics"]["embedding"]["seconds"].is_number());

    // GET one document: augmented with the live chunk count + progress flag.
    let one: serde_json::Value = client
        .get(format!("{base}/api/documents/{uploaded_id}"))
        .header(auth.0, auth.1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(one["chunks"].as_u64().unwrap() >= 1);
    assert_eq!(one["processing"], false);

    // Same bytes again -> deduplicated.
    let r: serde_json::Value = client
        .post(format!("{base}/api/documents?name=note.md"))
        .header(auth.0, auth.1)
        .body("# Note\n\nUploaded through the API.")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["outcome"], "skipped");

    // Find the uploaded doc, delete it, stats return to the baseline.
    let docs: serde_json::Value = client
        .get(format!("{base}/api/documents"))
        .header(auth.0, auth.1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = docs["documents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["source_uri"] == "upload:///note.md")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = client
        .delete(format!("{base}/api/documents/{id}"))
        .header(auth.0, auth.1)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let after: serde_json::Value = client
        .get(format!("{base}/api/stats"))
        .header(auth.0, auth.1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after["documents"], before["documents"]);

    // Deleting again -> 404; empty upload name -> 400.
    let r = client
        .delete(format!("{base}/api/documents/{id}"))
        .header(auth.0, auth.1)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let r = client
        .post(format!("{base}/api/documents?name="))
        .header(auth.0, auth.1)
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn markdown_view_and_query_param_auth() {
    let (base, client) = spawn_server().await;
    let auth = ("X-Api-Key", "test-key");

    // Upload a doc whose parsed Markdown we can fetch back.
    let r: serde_json::Value = client
        .post(format!(
            "{base}/api/documents?name=view.md&enrich_pictures=false"
        ))
        .header(auth.0, auth.1)
        .body("# Viewable\n\nBody that should come back as markdown.")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["outcome"], "ingested");
    let id = r["id"].as_str().unwrap().to_string();

    // List/get responses must NOT inline the stored markdown (it can be
    // megabytes and the UI polls the list) — only a has_markdown flag.
    let docs: serde_json::Value = client
        .get(format!("{base}/api/documents"))
        .header(auth.0, auth.1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = docs["documents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == id.as_str())
        .unwrap();
    assert!(row["metadata"].get("markdown").is_none());
    assert_eq!(row["metadata"]["has_markdown"], true);

    // The markdown endpoint serves it as text/markdown — with header auth…
    let r = client
        .get(format!("{base}/api/documents/{id}/markdown"))
        .header(auth.0, auth.1)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/markdown"));
    let md = r.text().await.unwrap();
    assert!(md.contains("Viewable"));

    // …and with ?api_key= (what the UI's target=_blank link sends; a browser
    // link can't set headers).
    let r = client
        .get(format!(
            "{base}/api/documents/{id}/markdown?api_key=test-key"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // A wrong or missing query key is still rejected.
    let r = client
        .get(format!("{base}/api/documents/{id}/markdown?api_key=wrong"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = client
        .get(format!("{base}/api/documents/{id}/markdown"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // Unknown id -> 404.
    let r = client
        .get(format!(
            "{base}/api/documents/nope/markdown?api_key=test-key"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
}

#[tokio::test]
async fn extend_context_widens_hits_with_neighbors() {
    // Own server with a tiny chunk window so one document yields several
    // ordinal-adjacent chunks.
    let dir = std::env::temp_dir().join(format!(
        "rag-ext-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("guide.md"),
        "# Guide\n\nAlpha section text that fills the first window with parrots. \
         Bravo section text about semantic vector retrieval quality here. \
         Charlie section text closing the document with more words after.",
    )
    .unwrap();
    let cfg = RagConfig {
        db_backend: DbBackend::Memory,
        embed_provider: EmbedProvider::Hash,
        embed_dim: 128,
        source: SourceKind::Folder,
        source_path: dir.display().to_string(),
        chunk_size: 10,
        chunk_overlap: 0.0,
        ..RagConfig::default()
    };
    let pipeline = docling_rag::Pipeline::from_config(&cfg).await.unwrap();
    pipeline.ingest_all().await.unwrap();
    let app = api::router(pipeline, vec!["test-key".into()]).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    let body: serde_json::Value = client
        .post(format!("{base}/api/search"))
        .header("X-Api-Key", "test-key")
        .json(&serde_json::json!({
            "query": "semantic vector retrieval",
            "mode": "bm25",
            "top_k": 1,
            "extend": true,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hit = &body["results"][0];
    let own = hit["chunk"]["text"].as_str().unwrap();
    let ctx = hit["context"].as_str().unwrap();
    assert!(ctx.contains(own), "context contains the hit itself");
    assert!(ctx.len() > own.len(), "context is wider than the hit");
    // The middle chunk's context must pull text from a neighbor window.
    assert!(
        ctx.contains("parrots") || ctx.contains("closing the document"),
        "context should include a neighboring chunk: {ctx}"
    );

    // Without extend there is no context field.
    let body: serde_json::Value = client
        .get(format!("{base}/api/search?q=retrieval&mode=bm25&k=1"))
        .header("X-Api-Key", "test-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(body["results"][0].get("context").is_none());
}
