//! End-to-end pipeline test, fully offline: memory store + hashing embedder + a
//! temp folder of Markdown files. Exercises ingest → dedup → query across modes.

use docling_rag::config::{ChunkUnit, DbBackend, EmbedProvider, QueueKind, SourceKind};
use docling_rag::model::RetrievalMode;
use docling_rag::{Pipeline, RagConfig};

fn offline_config(dir: &std::path::Path) -> RagConfig {
    RagConfig {
        db_backend: DbBackend::Memory,
        embed_provider: EmbedProvider::Hash,
        embed_dim: 512,
        source: SourceKind::Folder,
        source_path: dir.display().to_string(),
        queue: QueueKind::Memory,
        chunk_size: 40,
        chunk_overlap: 0.1,
        chunk_unit: ChunkUnit::Word,
        ..RagConfig::default()
    }
}

#[tokio::test]
async fn ingest_then_retrieve_offline() {
    let dir = std::env::temp_dir().join(format!("rag-it-{}", uuid_like()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("vectors.md"),
        "# Vector Search\n\nA vector database stores embeddings so that semantic \
         search can find passages by meaning rather than exact keywords.",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("recipes")).unwrap();
    std::fs::write(
        dir.join("recipes/smoothie.md"),
        "# Smoothie\n\nBlend a banana with yogurt and honey for a quick breakfast smoothie.",
    )
    .unwrap();

    let out_dir = std::env::temp_dir().join(format!("rag-out-{}", uuid_like()));
    let mut cfg = offline_config(&dir);
    cfg.documents_output = Some(out_dir.display().to_string());
    let pipeline = Pipeline::from_config(&cfg).await.unwrap();

    // First ingest stores both documents.
    let report = pipeline.ingest_all().await.unwrap();
    assert_eq!(report.documents_ingested, 2, "both docs ingested");
    assert!(report.chunks_added >= 2);

    // RAG_DOCUMENTS_OUTPUT mirrors the source structure with `.md` appended
    // (also for original .md inputs, which may be reformatted).
    assert!(
        out_dir.join("vectors.md.md").exists(),
        "markdown dump written with .md appended"
    );
    assert!(
        std::fs::read_to_string(out_dir.join("recipes/smoothie.md.md"))
            .unwrap()
            .contains("banana"),
        "subdirectory structure mirrored"
    );
    assert_eq!(pipeline.store().count_documents().await.unwrap(), 2);

    // Processing metrics are recorded in each document's JSON metadata.
    let docs = pipeline.store().list_documents().await.unwrap();
    assert_eq!(docs.len(), 2);
    for d in &docs {
        let m = &d.metadata["metrics"];
        assert!(
            m["file_bytes"].as_u64().unwrap() > 0,
            "file_bytes for {}",
            d.title
        );
        assert!(m["words"].as_u64().unwrap() > 0, "words for {}", d.title);
        assert!(m["chunks"].as_u64().unwrap() > 0, "chunks for {}", d.title);
        assert!(m["embedded_words"].as_u64().unwrap() > 0);
        // All three phases have timings; rates exist when the phase was measurable.
        for phase in ["parsing", "chunking", "embedding"] {
            assert!(
                m[phase]["seconds"].is_number(),
                "{phase} seconds for {}",
                d.title
            );
        }
        // Markdown has no page notion, so no pages / pages_per_sec keys.
        assert!(m.get("pages").is_none());
    }

    // Re-ingest is a no-op thanks to content-hash dedup.
    let again = pipeline.ingest_all().await.unwrap();
    assert_eq!(again.documents_ingested, 0);
    assert_eq!(again.documents_skipped, 2);

    // Every offline retrieval mode surfaces the vector-search passage first.
    for mode in RetrievalMode::OFFLINE {
        let hits = pipeline
            .query(
                mode,
                "semantic search over embeddings in a vector database",
                3,
            )
            .await
            .unwrap();
        assert!(!hits.is_empty(), "{mode} returned no hits");
        assert!(
            hits[0]
                .chunk
                .text
                .to_lowercase()
                .contains("vector database"),
            "{mode} ranked wrong chunk: {}",
            hits[0].chunk.text
        );
    }

    // LLM-backed answering errors cleanly without a key.
    assert!(pipeline
        .answer("q", RetrievalMode::Vector, 3)
        .await
        .is_err());

    std::fs::remove_dir_all(&dir).ok();
}

/// A cheap unique-ish suffix without pulling uuid into the test.
fn uuid_like() -> u128 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// An ingest reports its stages as they advance (#1362 follow-up): parsing,
/// chunking, embedding, with the chunks stored of how many, and a percentage
/// that only grows and stays under 100 (the `document.indexed` event says
/// done).
#[tokio::test]
async fn an_ingest_reports_stages_and_a_rising_percentage() {
    use std::sync::{Arc, Mutex};
    let dir = std::env::temp_dir().join(format!("rag-progress-{}", uuid_like()));
    std::fs::create_dir_all(&dir).unwrap();
    let pipeline = Pipeline::from_config(&offline_config(&dir)).await.unwrap();
    let seen: Arc<Mutex<Vec<docling_rag::pipeline::Progress>>> = Arc::default();
    // The Markdown converted so far, read while the ingest runs.
    let partial_seen: Arc<Mutex<usize>> = Arc::default();
    let sink = seen.clone();
    let (watcher, partial_sink) = (pipeline.clone(), partial_seen.clone());
    let ctx = docling_rag::pipeline::IngestContext {
        progress: Some(Arc::new(move |p: docling_rag::pipeline::Progress| {
            if let Some(id) = &p.doc_id {
                if let Some(md) = watcher.partial_markdown(id) {
                    let mut n = partial_sink.lock().unwrap();
                    *n = (*n).max(md.len());
                }
            }
            sink.lock().unwrap().push(p)
        })),
        ..Default::default()
    };
    let text = (0..60)
        .map(|i| format!("## Part {i}\n\nPassage {i} about turbines, glaciers and orchards."))
        .collect::<Vec<_>>()
        .join("\n\n");
    let r = docling_rag::source::SourceRef {
        uri: "mem:///long.md".into(),
        name: "long.md".into(),
        rel_path: "long.md".into(),
    };
    let done = pipeline
        .ingest_document(
            &r,
            text.into_bytes(),
            docling_rag::pipeline::ConvertOptions::default(),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        *partial_seen.lock().unwrap() > 0,
        "the content was readable while it indexed"
    );
    assert!(
        pipeline
            .partial_markdown(done.doc_id.as_deref().unwrap())
            .is_none(),
        "and is the stored document's once done"
    );
    let seen = seen.lock().unwrap().clone();
    let stages: Vec<&str> = seen.iter().map(|p| p.stage).collect();
    assert_eq!(stages.first(), Some(&"parsing"), "{stages:?}");
    assert!(
        stages.contains(&"chunking") || stages.contains(&"embedding"),
        "{stages:?}"
    );
    let last = seen.last().unwrap();
    assert_eq!(last.stage, "embedding");
    assert_eq!(
        Some(last.chunks),
        last.chunks_total,
        "every chunk stored: {last:?}"
    );
    assert!(last.percent >= 50 && last.percent < 100, "{last:?}");
    assert!(
        seen.windows(2).all(|w| w[0].percent <= w[1].percent),
        "the percentage only grows: {:?}",
        seen.iter().map(|p| p.percent).collect::<Vec<_>>()
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A settings change that leaves the embedding configuration alone keeps
/// the embedder (a local model is not loaded again); one that changes it
/// builds another.
#[tokio::test]
async fn reconfiguring_keeps_the_embedder_unless_its_settings_change() {
    let dir = std::env::temp_dir().join(format!("rag-reconf-{}", uuid_like()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = offline_config(&dir);
    let pipeline = Pipeline::from_config(&cfg).await.unwrap();
    let llm_only = RagConfig {
        llm_model: "another/model".into(),
        top_k: 9,
        ..cfg.clone()
    };
    let same = pipeline.reconfigured(&llm_only).unwrap();
    assert!(std::sync::Arc::ptr_eq(pipeline.embedder(), same.embedder()));
    let other = RagConfig {
        embed_model: "another-embedder".into(),
        ..cfg
    };
    let rebuilt = pipeline.reconfigured(&other).unwrap();
    assert!(!std::sync::Arc::ptr_eq(
        pipeline.embedder(),
        rebuilt.embedder()
    ));
    std::fs::remove_dir_all(&dir).ok();
}

/// A PDF ingest cut off by a restart resumes from its last checkpoint and
/// ends with exactly the chunks an uninterrupted ingest stores.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_pdf_ingest_resumes_from_its_checkpoint() {
    use docling_rag::pipeline::{ConvertOptions, IngestContext, Progress};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // The PDF pipeline needs the layout model; CI without models skips.
    let models = root.join(".models");
    if !models.join("layout_heron.onnx").exists() {
        eprintln!("skipping: no .models/layout_heron.onnx");
        return;
    }
    std::env::set_var("DOCLING_RS_MODELS_DIR", &models);
    let bytes = std::fs::read(root.join("tests/data/pdf/sources/normal_4pages.pdf")).unwrap();
    let dir = std::env::temp_dir().join(format!("rag-resume-{}", uuid_like()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = RagConfig {
        pdf_window_pages: 1,
        chunk_size: 20,
        ..offline_config(&dir)
    };
    let r = docling_rag::source::SourceRef {
        uri: "mem:///book.pdf".into(),
        name: "book.pdf".into(),
        rel_path: "book.pdf".into(),
    };
    let chunks_of = |p: Pipeline, id: String| async move {
        let mut c: Vec<_> = p
            .store()
            .all_chunks()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.doc_id == id)
            .map(|c| (c.ordinal, c.text))
            .collect();
        c.sort();
        c
    };

    // The reference: one uninterrupted ingest.
    let whole = Pipeline::from_config(&cfg).await.unwrap();
    let done = whole
        .ingest_document(
            &r,
            bytes.clone(),
            ConvertOptions::default(),
            &IngestContext::default(),
        )
        .await
        .unwrap();
    let expected = chunks_of(whole, done.doc_id.unwrap()).await;
    assert!(!expected.is_empty());

    // The interrupted one: the conversion of page 3 never returns (its
    // page event parks the converting thread) while the worker stores the
    // first two windows and their checkpoint; then the task is dropped,
    // as a restart drops it.
    let pipeline = Pipeline::from_config(&cfg).await.unwrap();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let parked = Arc::new(AtomicBool::new(false));
    let (g, once) = (gate.clone(), parked.clone());
    let ctx = IngestContext {
        progress: Some(Arc::new(move |p: Progress| {
            if p.pages_done == Some(3) && p.stage == "parsing" && !once.swap(true, Ordering::SeqCst)
            {
                let (lock, cv) = &*g;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
            }
        })),
        ..Default::default()
    };
    let task = {
        let (p, r, b) = (pipeline.clone(), r.clone(), bytes.clone());
        tokio::spawn(async move {
            p.ingest_document(&r, b, ConvertOptions::default(), &ctx)
                .await
        })
    };
    let checkpointed = async {
        loop {
            let docs = pipeline.store().list_documents().await.unwrap();
            let at = docs.iter().find_map(|d| {
                d.metadata
                    .get("checkpoint")
                    .and_then(|c| c.get("pages_done"))
                    .and_then(|n| n.as_u64())
            });
            if at == Some(2) {
                return docs;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    let docs = tokio::time::timeout(std::time::Duration::from_secs(300), checkpointed)
        .await
        .expect("the second window's checkpoint is written");
    task.abort();
    let _ = task.await;
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let pending = docs
        .iter()
        .find(|d| d.hash.starts_with("pending:"))
        .unwrap();
    assert!(pending.metadata["markdown"]
        .as_str()
        .is_some_and(|m| !m.is_empty()));

    // The restart: the same bytes again resume after page 2 into the same
    // document and end with the same chunks.
    // A fresh pipeline on the same store, as after a restart.
    let restarted = Pipeline::with_store(&cfg, pipeline.store().clone()).unwrap();
    let again = restarted
        .ingest_document(
            &r,
            bytes,
            ConvertOptions::default(),
            &IngestContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        again.doc_id.as_deref(),
        Some(pending.id.as_str()),
        "same document"
    );
    let got = chunks_of(pipeline.clone(), pending.id.clone()).await;
    assert_eq!(got, expected);
    let doc = pipeline
        .store()
        .get_document(&pending.id)
        .await
        .unwrap()
        .unwrap();
    assert!(!doc.hash.starts_with("pending:"));
    assert!(doc.metadata.get("checkpoint").is_none());
    assert_eq!(doc.metadata["metrics"]["pages"], 4);
    std::fs::remove_dir_all(&dir).ok();
}
