//! Local ONNX embedding provider (feature `onnx-embed`).
//!
//! Reuses the same `ort` pattern as `docling-pdf` (build a `Session`, feed
//! tensors, extract the output) plus a Hugging Face `tokenizers` tokenizer.
//! Adapts to the graph at load time: only the inputs the model declares are
//! fed (`token_type_ids` is optional — XLM-R-family exports don't take it),
//! and the output is either an already-pooled sentence embedding
//! (`dense_vecs [batch, dim]`, as in the bge-m3 export
//! `scripts/install/download_dependencies.sh --embed` fetches) or a raw
//! encoder's `last_hidden_state [batch, seq, hidden]`, which is mean-pooled
//! over the attention mask. Either way the result is L2-normalized.
//!
//! This backend is compile-checked here but exercised only where the model files
//! and native ONNX Runtime are present; see the crate README.

use super::Embedder;
use crate::{math, RagConfig, RagError, Result};
use async_trait::async_trait;
use ort::session::Session;
use ort::value::Tensor;
use std::sync::{Arc, Mutex};
use tokenizers::Tokenizer;

/// Texts per model run while ingesting: between two runs, a waiting search
/// query takes the session first.
const INGEST_STEP: usize = 4;

/// Embedder backed by a local ONNX transformer encoder.
///
/// One session serves ingestion and search. A query must not wait behind an
/// ingest's batch (bge-m3 on a CPU spends seconds on sixteen long chunks):
/// ingestion runs [`INGEST_STEP`] texts at a time and, before each run,
/// lets every waiting query go first (`queries_waiting`).
pub struct OnnxEmbedder {
    session: Arc<Mutex<Session>>,
    queries_waiting: Arc<std::sync::atomic::AtomicUsize>,
    tokenizer: Arc<Tokenizer>,
    dim: usize,
    id: String,
    /// Feed `token_type_ids` only when the graph declares it.
    needs_token_type_ids: bool,
    /// The output to read; its rank decides pooled-vs-hidden at run time.
    output_name: String,
}

impl OnnxEmbedder {
    /// Load the ONNX model and tokenizer from the paths in `cfg`.
    pub fn from_config(cfg: &RagConfig) -> Result<Self> {
        let builder = docling_onnx::session_builder()
            .map_err(|e| RagError::Embedding(format!("ONNX session builder: {e}")))?;
        // Same execution-provider selection as the PDF pipeline (#74): one
        // DOCLING_RS_EP switch covers the embedder too — a `--features cuda`
        // build embeds on the GPU with per-session CPU fallback.
        let builder = docling_onnx::apply(builder)
            .map_err(|e| RagError::Embedding(format!("embedder {e}")))?;
        // Under the GPU creation lock (#452), like every other session.
        let session = docling_onnx::commit_uncached(
            builder,
            docling_core::assets::resolve(&cfg.embed_onnx_path),
        )
        .map_err(|e| RagError::Embedding(format!("loading ONNX model: {e}")))?;
        let needs_token_type_ids = session
            .inputs()
            .iter()
            .any(|o| o.name() == "token_type_ids");
        // Prefer a pooled dense output (the bge-m3 export), then a raw
        // encoder's hidden state, else whatever the graph's first output is.
        let output_names: Vec<&str> = session.outputs().iter().map(|o| o.name()).collect();
        let output_name = ["dense_vecs", "last_hidden_state"]
            .into_iter()
            .find(|n| output_names.contains(n))
            .or(output_names.first().copied())
            .ok_or_else(|| RagError::Embedding("embedding model has no outputs".into()))?
            .to_string();
        let tokenizer =
            Tokenizer::from_file(docling_core::assets::resolve(&cfg.embed_tokenizer_path))
                .map_err(|e| RagError::Embedding(format!("loading tokenizer: {e}")))?;
        Ok(OnnxEmbedder {
            session: Arc::new(Mutex::new(session)),
            queries_waiting: Arc::default(),
            tokenizer: Arc::new(tokenizer),
            dim: cfg.embed_dim,
            id: format!("onnx:{}", cfg.embed_model),
            needs_token_type_ids,
            output_name,
        })
    }

    fn run(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let encodings = self
            .tokenizer
            .encode_batch(texts.to_vec(), true)
            .map_err(|e| RagError::Embedding(format!("tokenize: {e}")))?;
        let batch = encodings.len();
        let seq = encodings
            .iter()
            .map(|e| e.get_ids().len())
            .max()
            .unwrap_or(0)
            .max(1);

        // Right-pad ids / mask / type-ids to a uniform sequence length.
        let mut ids = vec![0i64; batch * seq];
        let mut mask = vec![0i64; batch * seq];
        let types = vec![0i64; batch * seq];
        for (b, enc) in encodings.iter().enumerate() {
            for (t, (&id, &m)) in enc
                .get_ids()
                .iter()
                .zip(enc.get_attention_mask())
                .enumerate()
            {
                ids[b * seq + t] = id as i64;
                mask[b * seq + t] = m as i64;
            }
        }

        let id_tensor = Tensor::from_array(([batch, seq], ids))
            .map_err(|e| RagError::Embedding(e.to_string()))?;
        let mask_tensor = Tensor::from_array(([batch, seq], mask.clone()))
            .map_err(|e| RagError::Embedding(e.to_string()))?;

        let mut session = self.session.lock().expect("onnx session mutex poisoned");
        let outputs = if self.needs_token_type_ids {
            let type_tensor = Tensor::from_array(([batch, seq], types))
                .map_err(|e| RagError::Embedding(e.to_string()))?;
            docling_onnx::run(
                &mut session,
                ort::inputs![
                    "input_ids" => id_tensor,
                    "attention_mask" => mask_tensor,
                    "token_type_ids" => type_tensor,
                ],
            )
        } else {
            docling_onnx::run(
                &mut session,
                ort::inputs![
                    "input_ids" => id_tensor,
                    "attention_mask" => mask_tensor,
                ],
            )
        }
        .map_err(|e| RagError::Embedding(format!("onnx run: {e}")))?;

        let (shape, data) = outputs[self.output_name.as_str()]
            .try_extract_tensor::<f32>()
            .map_err(|e| RagError::Embedding(e.to_string()))?;
        let hidden = *shape.last().unwrap_or(&0) as usize;

        let mut out = Vec::with_capacity(batch);
        for b in 0..batch {
            let mut pooled = vec![0.0f32; hidden];
            if shape.len() == 2 {
                // Already a sentence embedding ([batch, dim], e.g. bge-m3's
                // dense_vecs) — take the row as-is.
                pooled.copy_from_slice(&data[b * hidden..(b + 1) * hidden]);
            } else {
                // Raw encoder output [batch, seq, hidden]: mean-pool over the
                // attention mask.
                let mut count = 0.0f32;
                for t in 0..seq {
                    if mask[b * seq + t] == 0 {
                        continue;
                    }
                    let base = (b * seq + t) * hidden;
                    for (h, p) in pooled.iter_mut().enumerate() {
                        *p += data[base + h];
                    }
                    count += 1.0;
                }
                if count > 0.0 {
                    for p in pooled.iter_mut() {
                        *p /= count;
                    }
                }
            }
            math::normalize(&mut pooled);
            out.push(pooled);
        }
        Ok(out)
    }
}

impl OnnxEmbedder {
    /// A handle for a blocking task (the session and tokenizer are shared).
    fn handle(&self) -> OnnxEmbedder {
        OnnxEmbedder {
            session: self.session.clone(),
            queries_waiting: self.queries_waiting.clone(),
            tokenizer: self.tokenizer.clone(),
            dim: self.dim,
            id: self.id.clone(),
            needs_token_type_ids: self.needs_token_type_ids,
            output_name: self.output_name.clone(),
        }
    }
}

/// Counts a query as waiting for the session until it is answered.
struct Waiting(Arc<std::sync::atomic::AtomicUsize>);

impl Waiting {
    fn new(counter: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Waiting(counter.clone())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl Embedder for OnnxEmbedder {
    /// Ingestion: [`INGEST_STEP`] texts per run, yielding to queries.
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let e = self.handle();
        let texts = texts.to_vec();
        // ONNX inference is blocking CPU work; keep it off the async runtime.
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(texts.len());
            for step in texts.chunks(INGEST_STEP) {
                while e.queries_waiting.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                out.extend(e.run(step)?);
            }
            Ok(out)
        })
        .await
        .map_err(|e| RagError::Embedding(format!("join: {e}")))?
    }

    /// A search query: ahead of the ingest's next run.
    async fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        let e = self.handle();
        let text = text.to_string();
        let waiting = Waiting::new(&self.queries_waiting);
        let out = tokio::task::spawn_blocking(move || {
            let _waiting = waiting;
            e.run(std::slice::from_ref(&text))
        })
        .await
        .map_err(|e| RagError::Embedding(format!("join: {e}")))??;
        out.into_iter()
            .next()
            .ok_or_else(|| RagError::Embedding("the model returned no vector".into()))
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn id(&self) -> &str {
        &self.id
    }
}
