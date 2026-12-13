//! Where a search's time goes (#1362 follow-up: the web app shows it under
//! each answer): the query's embedding, the vector and keyword searches,
//! the LLM calls. A request runs its search inside [`measure`]; the stages
//! record into that scope with [`add`], a no-op outside one (ingestion, the
//! CLI), so the retrieval code needs no extra parameter.

use serde::Serialize;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

tokio::task_local! {
    static STAGES: Arc<Mutex<Stages>>;
}

/// Milliseconds per stage of one search, summed over its calls (a
/// multi-query search embeds and searches several times).
#[derive(Debug, Clone, Default, Serialize)]
pub struct Stages {
    /// Embedding the query (the model call; 0 when every embedding came
    /// from the query cache).
    pub embed_ms: f64,
    /// Query embeddings answered from the cache.
    pub embed_cached: usize,
    /// Nearest-neighbour search in the vector index.
    pub vector_ms: f64,
    /// Keyword search (the database's full-text index, or BM25 in memory).
    pub keyword_ms: f64,
    /// LLM calls that shape the query: a chat follow-up's rewrite, the
    /// multi-query variants, HyDE's hypothetical passage.
    pub llm_query_ms: f64,
    /// The LLM reranking the candidates.
    pub rerank_ms: f64,
    /// The LLM writing the answer.
    pub llm_answer_ms: f64,
    /// The whole request.
    pub total_ms: f64,
}

/// A stage of a search.
#[derive(Debug, Clone, Copy)]
pub enum Stage {
    Embed,
    Vector,
    Keyword,
    LlmQuery,
    Rerank,
    LlmAnswer,
}

/// Add `d` to a stage of the search being measured, if any.
pub fn add(stage: Stage, d: Duration) {
    let ms = d.as_secs_f64() * 1000.0;
    let _ = STAGES.try_with(|s| {
        let mut s = s.lock().unwrap();
        match stage {
            Stage::Embed => s.embed_ms += ms,
            Stage::Vector => s.vector_ms += ms,
            Stage::Keyword => s.keyword_ms += ms,
            Stage::LlmQuery => s.llm_query_ms += ms,
            Stage::Rerank => s.rerank_ms += ms,
            Stage::LlmAnswer => s.llm_answer_ms += ms,
        }
    });
}

/// Count a query embedding the cache answered.
pub fn cached_embedding() {
    let _ = STAGES.try_with(|s| s.lock().unwrap().embed_cached += 1);
}

/// Time `f` as one stage.
pub async fn timed<T>(stage: Stage, f: impl Future<Output = T>) -> T {
    let t = Instant::now();
    let out = f.await;
    add(stage, t.elapsed());
    out
}

/// Run a search, collecting its stages.
pub async fn measure<T>(f: impl Future<Output = T>) -> (T, Stages) {
    let stages = Arc::new(Mutex::new(Stages::default()));
    let t = Instant::now();
    let out = STAGES.scope(stages.clone(), f).await;
    let mut s = stages.lock().unwrap().clone();
    s.total_ms = t.elapsed().as_secs_f64() * 1000.0;
    (out, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stages_add_up_inside_a_measured_search_only() {
        add(Stage::Vector, Duration::from_millis(5)); // outside: ignored
        let ((), s) = measure(async {
            add(Stage::Vector, Duration::from_millis(2));
            add(Stage::Vector, Duration::from_millis(3));
            timed(Stage::Keyword, async {}).await;
            cached_embedding();
        })
        .await;
        assert!((s.vector_ms - 5.0).abs() < 0.01, "{s:?}");
        assert_eq!(s.embed_cached, 1);
        assert!(s.total_ms >= 0.0);
    }
}
