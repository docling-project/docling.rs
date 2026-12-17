//! One store test suite, every document-store × vector-index pair (#1360):
//! ingest across collections, vector and keyword search (in the database
//! and in memory), collection filters, paging without the parsed Markdown,
//! deletes leaving no chunk or vector behind, clearing.
//!
//! Always run: memory, SQLite + sqlite-vec, SQLite + memory vectors, and —
//! with the `pinecone` feature — SQLite + Pinecone against a local stand-in
//! of Pinecone's data-plane API. With a database named in the environment:
//! Postgres + pgvector (`RAG_TEST_POSTGRES_URL`), MongoDB + memory vectors /
//! Pinecone (`RAG_TEST_MONGODB_URL`), MongoDB Atlas (`RAG_TEST_ATLAS_URL`).

use docling_rag::config::{DbBackend, EmbedProvider, KeywordSearch, RagConfig, VectorBackend};
use docling_rag::embed::{Embedder, HashEmbedder};
use docling_rag::model::{Chunk, Document, RetrievalMode};
use docling_rag::store::{DocFilter, VectorStore};
use docling_rag::Retriever;
use std::sync::Arc;

/// The dimension tests/watch.rs uses too: the Postgres cases share its database,
/// and an index refuses vectors of another dimension.
const DIM: usize = 256;

/// The Postgres cases share one database: one at a time.
#[allow(dead_code)]
static PG: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A database file of its own: the tests run in parallel, and two of them
/// reading the clock in the same tick used to share one file — and race
/// each other's migration ("duplicate column name: collection_id").
fn temp_db() -> String {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rag-stores-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    format!("sqlite://{}", dir.join("rag.db").display())
}

fn config(db: DbBackend, url: String, vectors: VectorBackend) -> RagConfig {
    RagConfig {
        db_backend: db,
        database_url: url,
        vector_backend: vectors,
        embed_provider: EmbedProvider::Hash,
        embed_dim: DIM,
        mongodb_database: format!("rag_test_{}", std::process::id()),
        ..RagConfig::default()
    }
}

async fn add_doc(
    store: &dyn VectorStore,
    uri: &str,
    collection: Option<&str>,
    texts: &[&str],
) -> String {
    let embedder = HashEmbedder::new(DIM);
    let mut doc = Document::new(uri, uri, format!("hash:{uri}")).with_metadata(serde_json::json!({
        "source": uri,
        "path": match uri {
            "mem://a" => "reports/q4_100%.PDF",
            "mem://b" => "reports/notes/b.md",
            _ => "c.md",
        },
        "markdown": format!("# {uri}\n\n{}", texts.join("\n\n")),
    }));
    doc.collection_id = collection.map(str::to_string);
    store.upsert_document(&doc).await.unwrap();
    let mut chunks = Vec::new();
    for (i, t) in texts.iter().enumerate() {
        let mut c = Chunk::new(&doc.id, i as i64, *t, 0);
        c.embedding = Some(embedder.embed_one(t).await.unwrap());
        chunks.push(c);
    }
    store.insert_chunks(&chunks).await.unwrap();
    doc.id
}

fn texts(hits: &[docling_rag::Scored]) -> Vec<String> {
    hits.iter().map(|h| h.chunk.text.clone()).collect()
}

/// The suite, on a freshly cleared store.
async fn suite(label: &str, cfg: RagConfig) {
    let store = docling_rag::store::from_config(&cfg).await.unwrap();
    store.clear().await.unwrap();
    let a = add_doc(
        store.as_ref(),
        "mem://a",
        Some("A"),
        &[
            "postgres vector database stores embeddings",
            "banana smoothie with honey",
        ],
    )
    .await;
    let b = add_doc(
        store.as_ref(),
        "mem://b",
        Some("B"),
        &["a vector database for collection b"],
    )
    .await;
    add_doc(
        store.as_ref(),
        "mem://c",
        None,
        &["tokio async runtime tasks"],
    )
    .await;
    assert_eq!(store.count_documents().await.unwrap(), 3, "{label}");
    assert_eq!(store.count_chunks().await.unwrap(), 4, "{label}");

    let embedder: Arc<dyn Embedder> = Arc::new(HashEmbedder::new(DIM));
    let q = embedder
        .embed_one("vector database embeddings")
        .await
        .unwrap();

    // Vector search, unfiltered and per collection.
    let all = store.vector_search(&q, 3).await.unwrap();
    assert_eq!(all.len(), 3, "{label}: {:?}", texts(&all));
    assert!(all[0].chunk.text.contains("vector database"), "{label}");
    let only_b = store
        .vector_search_in(&q, 5, Some(&["B".to_string()]))
        .await
        .unwrap();
    assert_eq!(only_b.len(), 1, "{label}: {:?}", texts(&only_b));
    assert_eq!(only_b[0].chunk.doc_id, b, "{label}");
    assert!(store
        .vector_search_in(&q, 5, Some(&[]))
        .await
        .unwrap()
        .is_empty());

    // Keyword search through the retriever: the database's when the store
    // has one, the in-memory BM25 index otherwise; filtered the same way.
    let r = Retriever::new(store.clone(), embedder.clone(), None);
    let kw = r
        .retrieve(RetrievalMode::Bm25, "vector database", 5)
        .await
        .unwrap();
    assert_eq!(kw.len(), 2, "{label}: {:?}", texts(&kw));
    let kw_a = r
        .clone()
        .with_collections(Some(vec!["A".into()]))
        .retrieve(RetrievalMode::Bm25, "vector database", 5)
        .await
        .unwrap();
    assert_eq!(kw_a.len(), 1, "{label}: {:?}", texts(&kw_a));
    assert_eq!(kw_a[0].chunk.doc_id, a, "{label}");
    let hybrid = r
        .clone()
        .with_collections(Some(vec!["A".into(), "B".into()]))
        .retrieve(RetrievalMode::Hybrid, "smoothie honey", 3)
        .await
        .unwrap();
    assert!(hybrid[0].chunk.text.contains("smoothie"), "{label}");
    assert!(hybrid
        .iter()
        .all(|h| h.chunk.doc_id == a || h.chunk.doc_id == b));

    // A page: newest first, the total, no parsed Markdown.
    let (page, total) = store
        .list_documents_page(0, 2, &DocFilter::default())
        .await
        .unwrap();
    assert_eq!(total, 3, "{label}");
    assert_eq!(page.len(), 2, "{label}");
    assert!(
        page.iter().all(|d| d.metadata.get("markdown").is_none()),
        "{label}"
    );
    let (page_a, total_a) = store
        .list_documents_page(0, 10, &DocFilter::collection(Some("A")))
        .await
        .unwrap();
    assert_eq!((page_a.len(), total_a), (1, 1), "{label}");
    // The document browser's filters, in the database: folder, extension
    // (any case), text (LIKE wildcards in it are literal), dates.
    let count = |f: DocFilter| {
        let store = store.clone();
        async move { store.list_documents_page(0, 10, &f).await.unwrap().1 }
    };
    let f = |folder: &str, ext: &str, q: &str| DocFilter {
        folder: Some(folder.into()),
        ext: Some(ext.into()),
        q: Some(q.into()),
        ..Default::default()
    };
    assert_eq!(count(f("reports", "", "")).await, 2, "{label}: folder");
    assert_eq!(
        count(f("/reports/notes/", "", "")).await,
        1,
        "{label}: subfolder"
    );
    assert_eq!(count(f("", "pdf", "")).await, 1, "{label}: extension");
    assert_eq!(count(f("", "", "100%")).await, 1, "{label}: literal %");
    assert_eq!(count(f("", "", "4_1")).await, 1, "{label}: literal _");
    assert_eq!(
        count(f("", "", "q4x1")).await,
        0,
        "{label}: _ is no wildcard"
    );
    assert_eq!(count(f("reports", "md", "B")).await, 1, "{label}: combined");
    let dated = |since: &str, until: &str| DocFilter {
        since: Some(since.into()),
        until: Some(until.into()),
        ..Default::default()
    };
    assert_eq!(
        count(dated("2000-01-01", "9999-01-01")).await,
        3,
        "{label}: dates"
    );
    assert_eq!(count(dated("9999-01-01", "")).await, 0, "{label}: since");
    let full = store.get_document(&a).await.unwrap().unwrap();
    assert!(
        full.metadata["markdown"].is_string(),
        "{label}: the full document keeps it"
    );

    // Deletes take chunks and vectors.
    store.delete_document(&a).await.unwrap();
    assert_eq!(store.count_chunks().await.unwrap(), 2, "{label}");
    let after = store.vector_search(&q, 5).await.unwrap();
    assert!(after.iter().all(|h| h.chunk.doc_id != a), "{label}");
    assert!(r
        .clone()
        .with_collections(Some(vec!["A".into()]))
        .retrieve(RetrievalMode::Vector, "vector database", 5)
        .await
        .unwrap()
        .is_empty());
    store.delete_documents_by_source("mem://b").await.unwrap();
    assert_eq!(store.count_documents().await.unwrap(), 1, "{label}");
    assert!(store
        .vector_search_in(&q, 5, Some(&["B".to_string()]))
        .await
        .unwrap()
        .is_empty());

    store.clear().await.unwrap();
    assert_eq!(store.count_chunks().await.unwrap(), 0, "{label}");
    assert!(
        store.vector_search(&q, 5).await.unwrap().is_empty(),
        "{label}"
    );
}

#[tokio::test]
async fn memory() {
    suite(
        "memory",
        config(DbBackend::Memory, String::new(), VectorBackend::Auto),
    )
    .await;
}

#[tokio::test]
async fn sqlite_with_sqlite_vec() {
    suite(
        "sqlite",
        config(DbBackend::Sqlite, temp_db(), VectorBackend::Auto),
    )
    .await;
}

#[tokio::test]
async fn sqlite_with_memory_vectors_and_memory_keyword_index() {
    let mut cfg = config(DbBackend::Sqlite, temp_db(), VectorBackend::Memory);
    cfg.keyword_search = KeywordSearch::Memory;
    suite("sqlite+memory", cfg).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_with_pgvector() {
    let Some(url) = docling_core::env::nonempty("RAG_TEST_POSTGRES_URL") else {
        eprintln!("skipping: RAG_TEST_POSTGRES_URL is not set");
        return;
    };
    let _one = PG.lock().await;
    suite(
        "postgres",
        config(DbBackend::Postgres, url, VectorBackend::Auto),
    )
    .await;
}

#[cfg(feature = "mongodb")]
#[tokio::test]
async fn mongodb_with_memory_vectors() {
    let Some(url) = docling_core::env::nonempty("RAG_TEST_MONGODB_URL") else {
        eprintln!("skipping: RAG_TEST_MONGODB_URL is not set");
        return;
    };
    suite(
        "mongodb+memory",
        config(DbBackend::Mongodb, url, VectorBackend::Memory),
    )
    .await;
}

#[cfg(feature = "mongodb")]
#[tokio::test]
async fn mongodb_atlas() {
    let Some(url) = docling_core::env::nonempty("RAG_TEST_ATLAS_URL") else {
        eprintln!("skipping: RAG_TEST_ATLAS_URL is not set");
        return;
    };
    suite(
        "atlas",
        config(DbBackend::Mongodb, url, VectorBackend::Auto),
    )
    .await;
}

#[cfg(feature = "pinecone")]
mod pinecone_stand_in {
    //! Pinecone's data-plane endpoints the index uses, in memory: upsert,
    //! query (cosine, `$in` filters), list by prefix (paginated), delete by
    //! ids / filter / all, describe_index_stats.
    use super::*;
    use axum::extract::{Query, State};
    use axum::routing::{get, post};
    use axum::Json;
    use serde_json::{json, Value};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Mutex;

    /// One namespace: id → (values, metadata).
    type Namespace = BTreeMap<String, (Vec<f32>, Value)>;

    #[derive(Default)]
    pub struct Index {
        data: Mutex<HashMap<String, Namespace>>,
    }

    fn cosine(a: &[f32], b: &[f32]) -> f32 {
        let (mut d, mut na, mut nb) = (0.0, 0.0, 0.0);
        for (x, y) in a.iter().zip(b) {
            d += x * y;
            na += x * x;
            nb += y * y;
        }
        if na == 0.0 || nb == 0.0 {
            0.0
        } else {
            d / (na.sqrt() * nb.sqrt())
        }
    }

    fn passes(filter: &Value, meta: &Value) -> bool {
        let Some(f) = filter.as_object() else {
            return true;
        };
        f.iter().all(|(field, cond)| {
            let v = &meta[field];
            if let Some(list) = cond.get("$in").and_then(Value::as_array) {
                list.contains(v)
            } else if let Some(eq) = cond.get("$eq") {
                v == eq
            } else {
                v == cond
            }
        })
    }

    pub async fn serve(api_key: &'static str) -> String {
        let index = Arc::new(Index::default());
        let check = move |h: &axum::http::HeaderMap| h["api-key"] == api_key;
        let app = axum::Router::new()
            .route(
                "/describe_index_stats",
                post(move |State(ix): State<Arc<Index>>, h: axum::http::HeaderMap| async move {
                    assert!(check(&h));
                    let data = ix.data.lock().unwrap();
                    let ns: serde_json::Map<String, Value> = data
                        .iter()
                        .map(|(k, v)| (k.clone(), json!({"vectorCount": v.len()})))
                        .collect();
                    Json(json!({"dimension": DIM, "namespaces": ns}))
                }),
            )
            .route(
                "/vectors/upsert",
                post(|State(ix): State<Arc<Index>>, Json(b): Json<Value>| async move {
                    let ns = b["namespace"].as_str().unwrap().to_string();
                    let mut data = ix.data.lock().unwrap();
                    let space = data.entry(ns).or_default();
                    for v in b["vectors"].as_array().unwrap() {
                        let values: Vec<f32> = v["values"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|x| x.as_f64().unwrap() as f32)
                            .collect();
                        space.insert(
                            v["id"].as_str().unwrap().into(),
                            (values, v["metadata"].clone()),
                        );
                    }
                    Json(json!({"upsertedCount": b["vectors"].as_array().unwrap().len()}))
                }),
            )
            .route(
                "/query",
                post(|State(ix): State<Arc<Index>>, Json(b): Json<Value>| async move {
                    let ns = b["namespace"].as_str().unwrap();
                    let q: Vec<f32> = b["vector"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|x| x.as_f64().unwrap() as f32)
                        .collect();
                    let data = ix.data.lock().unwrap();
                    let mut hits: Vec<(String, f32)> = data
                        .get(ns)
                        .map(|s| {
                            s.iter()
                                .filter(|(_, (_, m))| passes(&b["filter"], m))
                                .map(|(id, (v, _))| (id.clone(), cosine(&q, v)))
                                .collect()
                        })
                        .unwrap_or_default();
                    hits.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
                    hits.truncate(b["topK"].as_u64().unwrap() as usize);
                    let matches: Vec<Value> = hits
                        .into_iter()
                        .map(|(id, score)| json!({"id": id, "score": score}))
                        .collect();
                    Json(json!({"matches": matches}))
                }),
            )
            .route(
                "/vectors/list",
                get(
                    |State(ix): State<Arc<Index>>, Query(q): Query<HashMap<String, String>>| async move {
                        let data = ix.data.lock().unwrap();
                        let prefix = &q["prefix"];
                        let ids: Vec<String> = data
                            .get(&q["namespace"])
                            .map(|s| s.keys().filter(|k| k.starts_with(prefix)).cloned().collect())
                            .unwrap_or_default();
                        // One id per page, to exercise pagination.
                        let start: usize = q
                            .get("paginationToken")
                            .map(|t| t.parse().unwrap())
                            .unwrap_or(0);
                        let page: Vec<Value> = ids
                            .iter()
                            .skip(start)
                            .take(1)
                            .map(|id| json!({"id": id}))
                            .collect();
                        let mut body = json!({"vectors": page});
                        if start + 1 < ids.len() {
                            body["pagination"] = json!({"next": (start + 1).to_string()});
                        }
                        Json(body)
                    },
                ),
            )
            .route(
                "/vectors/delete",
                post(|State(ix): State<Arc<Index>>, Json(b): Json<Value>| async move {
                    let ns = b["namespace"].as_str().unwrap().to_string();
                    let mut data = ix.data.lock().unwrap();
                    if b["deleteAll"] == json!(true) {
                        data.remove(&ns);
                    } else if let Some(space) = data.get_mut(&ns) {
                        if let Some(ids) = b["ids"].as_array() {
                            for id in ids {
                                space.remove(id.as_str().unwrap());
                            }
                        } else {
                            space.retain(|_, (_, m)| !passes(&b["filter"], m));
                        }
                    }
                    Json(json!({}))
                }),
            )
            .with_state(index);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }
}

#[cfg(feature = "pinecone")]
#[tokio::test]
async fn sqlite_with_pinecone() {
    let host = pinecone_stand_in::serve("pc-test-key").await;
    let mut cfg = config(DbBackend::Sqlite, temp_db(), VectorBackend::Pinecone);
    cfg.pinecone_host = Some(host);
    cfg.pinecone_api_key = Some("pc-test-key".into());
    suite("sqlite+pinecone", cfg).await;
}

#[cfg(all(feature = "pinecone", feature = "mongodb"))]
#[tokio::test]
async fn mongodb_with_pinecone() {
    let Some(url) = docling_core::env::nonempty("RAG_TEST_MONGODB_URL") else {
        eprintln!("skipping: RAG_TEST_MONGODB_URL is not set");
        return;
    };
    let host = pinecone_stand_in::serve("pc-test-key").await;
    let mut cfg = config(DbBackend::Mongodb, url, VectorBackend::Pinecone);
    cfg.mongodb_database = format!("rag_test_pc_{}", std::process::id());
    cfg.pinecone_host = Some(host);
    cfg.pinecone_api_key = Some("pc-test-key".into());
    suite("mongodb+pinecone", cfg).await;
}

#[cfg(all(feature = "pinecone", feature = "postgres"))]
#[tokio::test]
async fn postgres_with_pinecone() {
    let Some(url) = docling_core::env::nonempty("RAG_TEST_POSTGRES_URL") else {
        eprintln!("skipping: RAG_TEST_POSTGRES_URL is not set");
        return;
    };
    let _one = PG.lock().await;
    let host = pinecone_stand_in::serve("pc-test-key").await;
    let mut cfg = config(DbBackend::Postgres, url, VectorBackend::Pinecone);
    cfg.pinecone_host = Some(host);
    cfg.pinecone_api_key = Some("pc-test-key".into());
    suite("postgres+pinecone", cfg).await;
}

/// Plain MongoDB has no vector search: asking it for one fails on open
/// with a reason, not at the first query.
#[cfg(feature = "mongodb")]
#[tokio::test]
async fn atlas_on_plain_mongodb_is_refused_with_a_reason() {
    let Some(url) = docling_core::env::nonempty("RAG_TEST_MONGODB_URL") else {
        eprintln!("skipping: RAG_TEST_MONGODB_URL is not set");
        return;
    };
    let mut cfg = config(DbBackend::Mongodb, url, VectorBackend::Auto);
    cfg.mongodb_database = format!("rag_test_atlas_{}", std::process::id());
    let err = docling_rag::store::from_config(&cfg)
        .await
        .err()
        .expect("plain mongod has no $vectorSearch");
    assert!(err.to_string().contains("mongot"), "{err}");
}
