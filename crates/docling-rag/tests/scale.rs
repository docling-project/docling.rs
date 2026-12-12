//! A large corpus through the whole watched-folder path (#1360): write
//! `RAG_SCALE_DOCS` Markdown files (default 100 000), index them as one
//! collection, then time searches. Prints the ingest rate, the process's
//! resident memory as the sync goes, and search p50 / p95 per mode.
//!
//! Ignored by default (minutes, ~1 GB of disk):
//!
//! ```text
//! cargo test --release -p docling-rag --test scale -- --ignored --nocapture
//! RAG_SCALE_DB=postgres://… cargo test --release -p docling-rag --features postgres \
//!     --test scale -- --ignored --nocapture
//! ```
//!
//! The embedder is the hashing one (256 dimensions): this measures the
//! storage, the sync and the search, not an embedding model.

use docling_rag::app::App;
use docling_rag::config::{DbBackend, EmbedProvider, RagConfig};
use docling_rag::model::RetrievalMode;
use std::time::{Duration, Instant};

const TOPICS: &[&str] = &[
    "invoice",
    "contract",
    "warranty",
    "pipeline",
    "turbine",
    "glacier",
    "orchard",
    "ledger",
    "antenna",
    "harbor",
    "vaccine",
    "satellite",
    "mortgage",
    "festival",
    "compiler",
    "lighthouse",
];
const WORDS: &[&str] = &[
    "the", "of", "and", "report", "system", "value", "period", "section", "data", "process",
    "result", "change", "review", "service", "level", "number", "policy", "market", "team",
    "project", "quality", "support", "account", "energy", "design", "region", "model", "risk",
];

/// A deterministic pseudo-random sequence (xorshift), so runs compare.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 as usize
    }
}

fn rss_mb() -> (f64, f64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
            / 1024.0
    };
    (field("VmRSS:"), field("VmHWM:"))
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i].as_secs_f64() * 1000.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "minutes and ~1 GB of disk; run with --ignored"]
async fn a_hundred_thousand_documents() {
    let n: usize = docling_core::env::parse("RAG_SCALE_DOCS").unwrap_or(100_000);
    let root = std::env::temp_dir().join(format!("rag-scale-{}", std::process::id()));
    let docs_dir = root.join("docs");
    std::fs::create_dir_all(&docs_dir).unwrap();

    // The corpus: ~120 words each, two topic words per document.
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let t = Instant::now();
    for i in 0..n {
        let dir = docs_dir.join(format!("{:03}", i % 1000));
        if i < 1000 {
            std::fs::create_dir_all(&dir).unwrap();
        }
        let (a, b) = (
            TOPICS[rng.next() % TOPICS.len()],
            TOPICS[rng.next() % TOPICS.len()],
        );
        let mut body = format!("# Document {i} on {a}\n\n");
        for w in 0..120 {
            body.push_str(if w % 30 == 7 {
                b
            } else {
                WORDS[rng.next() % WORDS.len()]
            });
            body.push(' ');
        }
        std::fs::write(dir.join(format!("doc-{i}.md")), body).unwrap();
    }
    println!("wrote {n} files in {:.1}s", t.elapsed().as_secs_f64());

    let (db, url) = match docling_core::env::nonempty("RAG_SCALE_DB") {
        Some(u) if u.starts_with("postgres") => (DbBackend::Postgres, u),
        _ => (
            DbBackend::Sqlite,
            format!("sqlite://{}", root.join("rag.db").display()),
        ),
    };
    let cfg = RagConfig {
        db_backend: db,
        database_url: url,
        embed_provider: EmbedProvider::Hash,
        embed_dim: 256,
        ..RagConfig::default()
    };
    let app = App::open_with(cfg, None).await.unwrap();
    app.pipeline().store().clear().await.unwrap();
    let c =
        docling_rag::collections::Collection::create(docling_rag::collections::CollectionInput {
            root: Some(docs_dir.display().to_string()),
            poll_secs: Some(86_400),
            enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
    docling_rag::collections::put(app.meta.as_ref(), &c)
        .await
        .unwrap();

    // Memory while the sync runs, sampled every 2 s.
    let sampler = tokio::spawn(async {
        let mut samples = Vec::new();
        let start = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            samples.push((start.elapsed().as_secs(), rss_mb().0));
            if samples.len() > 100_000 {
                break samples;
            }
        }
    });
    let (rss_before, _) = rss_mb();
    let t = Instant::now();
    let report = docling_rag::watch::sync(&app, &c.id, "scale")
        .await
        .unwrap();
    let ingest = t.elapsed().as_secs_f64();
    sampler.abort();
    let (rss_after, hwm) = rss_mb();
    let store = app.pipeline().store().clone();
    println!(
        "indexed {} documents ({} chunks) in {ingest:.1}s = {:.0} docs/s; failed {}",
        report.indexed,
        store.count_chunks().await.unwrap(),
        report.indexed as f64 / ingest,
        report.failed
    );
    println!("RSS before {rss_before:.0} MB, after {rss_after:.0} MB, peak {hwm:.0} MB");
    assert_eq!(report.indexed, n);

    // A second sync with nothing changed: the listing diff alone.
    let t = Instant::now();
    let again = docling_rag::watch::sync(&app, &c.id, "scale")
        .await
        .unwrap();
    println!(
        "no-change resync of {n} files: {:.1}s (indexed {})",
        t.elapsed().as_secs_f64(),
        again.indexed
    );

    // Search latency: 200 queries per mode, top 10.
    let pipeline = app.pipeline();
    let collection = [c.id.clone()];
    for (label, mode, filter) in [
        ("vector", RetrievalMode::Vector, false),
        ("keyword", RetrievalMode::Bm25, false),
        ("hybrid", RetrievalMode::Hybrid, false),
        ("vector, collection filter", RetrievalMode::Vector, true),
        ("keyword, collection filter", RetrievalMode::Bm25, true),
        ("hybrid, collection filter", RetrievalMode::Hybrid, true),
    ] {
        let mut times = Vec::with_capacity(200);
        for q in 0..200 {
            let query = format!(
                "{} {} {}",
                TOPICS[q % TOPICS.len()],
                WORDS[(q * 7) % WORDS.len()],
                TOPICS[(q * 5 + 3) % TOPICS.len()]
            );
            let t = Instant::now();
            let hits = pipeline
                .query_in(mode, &query, 10, filter.then_some(&collection[..]))
                .await
                .unwrap();
            times.push(t.elapsed());
            assert!(!hits.is_empty(), "{label}: no hits for {query}");
        }
        times.sort();
        println!(
            "{label:>26}: p50 {:.1} ms, p95 {:.1} ms",
            percentile(&times, 0.5),
            percentile(&times, 0.95)
        );
    }
    let (rss, hwm) = rss_mb();
    println!("after searches: RSS {rss:.0} MB, peak {hwm:.0} MB");

    // A page of the document list stays small whatever the corpus.
    let t = Instant::now();
    let (page, total) = store
        .list_documents_page(n / 2, 100, &docling_rag::store::DocFilter::default())
        .await
        .unwrap();
    println!(
        "document page at offset {}: {} of {total} in {:.1} ms",
        n / 2,
        page.len(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    store.clear().await.unwrap();
    std::fs::remove_dir_all(&root).ok();
}
