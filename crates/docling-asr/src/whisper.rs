//! Whisper inference: ONNX encoder + autoregressive decoder with greedy
//! sampling and OpenAI's timestamp rules — a port of the `temperature=0` path
//! of `whisper/transcribe.py` + `whisper/decoding.py` (docling's ASR defaults:
//! greedy, timestamps on).
//!
//! The decoder is the plain (cache-less) export: each step re-runs the whole
//! prefix. For the tiny model and conversation-length audio that is a few
//! seconds of compute — simplicity over KV-cache plumbing (the same trade the
//! TableFormer port started with).

use ort::session::Session;
use ort::value::{Tensor, TensorRef};

use crate::mel::{log_mel_spectrogram, N_FRAMES, N_SAMPLES};
use crate::tokenizer::Tokenizer;

// Multilingual Whisper special tokens (vocab 51865) — the fallback when the
// vocabulary can't be resolved. English-only exports shift every id down by
// one (no language tokens), so the real ids come from the vocab at load time.
const EOT: u32 = 50_257;
const SOT: u32 = 50_258;
const LANG_EN: u32 = 50_259;
const TRANSCRIBE: u32 = 50_359;
const NO_SPEECH: u32 = 50_362;
const TS_BEGIN: u32 = 50_364;

/// The Whisper model presets the loader accepts (docling PR #3741's
/// English-only and Distil-Whisper additions, limited to the variants with
/// public ONNX exports). Each maps to a `.models/asr/<preset>/` directory; the
/// unnamed default (Whisper tiny multilingual) stays at `.models/asr/` itself.
/// [`crate::PRESETS`] adds the Parakeet ones.
pub const PRESETS: &[&str] = &[
    "whisper_tiny",
    "whisper_tiny_en",
    "whisper_base_en",
    "whisper_small_en",
    "whisper_distil_small_en",
];

/// The special-token ids of the loaded model, resolved from its vocabulary —
/// English-only exports have no language tokens and every id past
/// `<|endoftext|>` sits one lower than the multilingual layout.
#[derive(Clone, Copy)]
pub(crate) struct Specials {
    pub eot: u32,
    pub sot: u32,
    /// `None` for English-only models (their prompt is just `<|startoftranscript|>`).
    pub lang: Option<u32>,
    pub transcribe: Option<u32>,
    pub no_speech: u32,
    pub ts_begin: u32,
}

impl Specials {
    fn multilingual_default() -> Self {
        Self {
            eot: EOT,
            sot: SOT,
            lang: Some(LANG_EN),
            transcribe: Some(TRANSCRIBE),
            no_speech: NO_SPEECH,
            ts_begin: TS_BEGIN,
        }
    }

    /// Resolve from the merged vocab + added-tokens map. Falls back to the
    /// multilingual constants when the anchor tokens are missing. `lang`
    /// resolves to the model's `<|en|>` id — the baseline the loader then
    /// overrides from `DOCLING_RS_ASR_LANG` / the `asr_lang` option, or
    /// replaces per file when the language is auto-detected.
    ///
    /// `english_only` comes from the preset name (`*_en`), not the vocabulary:
    /// modern HF exports ship the full unified token set even for
    /// English-only weights, so the presence of `<|en|>` proves nothing —
    /// but prompting an English-only model with language/task tokens it was
    /// never trained on yields empty transcripts. English-only models prompt
    /// with `<|startoftranscript|>` alone (OpenAI's `sot_sequence`).
    fn resolve(map: &std::collections::HashMap<String, u32>, english_only: bool) -> Self {
        let get = |name: &str| map.get(name).copied();
        let (Some(eot), Some(sot), Some(ts_begin)) = (
            get("<|endoftext|>"),
            get("<|startoftranscript|>"),
            get("<|0.00|>"),
        ) else {
            return Self::multilingual_default();
        };
        let (lang, transcribe) = if english_only {
            (None, None)
        } else {
            (get("<|en|>"), get("<|transcribe|>"))
        };
        Self {
            eot,
            sot,
            lang,
            transcribe,
            no_speech: get("<|nospeech|>")
                .or_else(|| get("<|nocaptions|>"))
                .unwrap_or(ts_begin - 2),
            ts_begin,
        }
    }
}
/// Space token (`Ġ`), suppressed as the first sampled token (`suppress_blank`).
const SPACE: u32 = 220;
/// Max new tokens per window (docling's `max_new_tokens=256` capped by
/// Whisper's own `n_text_ctx / 2 = 224`).
const SAMPLE_LEN: usize = 224;
/// `max_initial_timestamp` = 1.0 s → 50 timestamp steps of 0.02 s.
const MAX_INITIAL_TS: u32 = 50;
/// Seconds per timestamp token step.
const TIME_PRECISION: f64 = 0.02;
/// Mel frames per second (hop 160 at 16 kHz).
const FRAMES_PER_SECOND: f64 = 100.0;

/// One transcribed segment, in seconds from the start of the audio.
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

pub struct Transcriber {
    encoder: Session,
    decoder: Session,
    tokenizer: Tokenizer,
    specials: Specials,
    /// OpenAI's default `suppress_tokens="-1"` non-speech symbol set.
    suppress: Vec<u32>,
    /// The vocabulary's language tokens as `(id, code)`, sorted by id — the
    /// candidate set for auto-detection. Empty for English-only presets.
    lang_tokens: Vec<(u32, String)>,
    /// Pick the language from the first window's decoder probabilities
    /// (Whisper's `language=None` default; docling 2.116 parity). Explicit
    /// `DOCLING_RS_ASR_LANG` / [`set_language`](Self::set_language) turn it off.
    auto_lang: bool,
    /// Code the last auto-detection resolved to (`None` until a detection ran
    /// or when the language is pinned explicitly).
    detected: Option<String>,
}

fn model_path(var: &str, default: &str) -> std::path::PathBuf {
    if let Some(p) = docling_core::env::nonempty(var) {
        return p.into();
    }
    // CWD-relative with an exe-dir fallback — the shared asset-resolution
    // chain (see `docling_core::assets`).
    docling_core::assets::resolve(default).into()
}

/// The model directory for a preset: the unnamed default lives at
/// `.models/asr/`, a named preset in its own `.models/asr/<preset>/`
/// subdirectory (matching `download_dependencies.sh --asr-model`).
fn preset_dir(preset: Option<&str>) -> String {
    match preset {
        None | Some("whisper_tiny") | Some("") => ".models/asr".to_string(),
        Some(p) => format!(".models/asr/{p}"),
    }
}

/// Whether the Whisper model files are present (so callers can fail with a
/// clear "models missing" message instead of an opaque load error).
pub fn models_available() -> bool {
    models_available_for(None)
}

/// [`models_available`] for a specific preset directory.
pub fn models_available_for(preset: Option<&str>) -> bool {
    model_files(preset).iter().all(|p| p.exists())
}

/// The encoder, the decoder and the vocabulary a preset loads.
pub(crate) fn model_files(preset: Option<&str>) -> [std::path::PathBuf; 3] {
    let dir = preset_dir(preset);
    [
        model_path("DOCLING_ASR_ENCODER", &format!("{dir}/encoder_model.onnx")),
        model_path("DOCLING_ASR_DECODER", &format!("{dir}/decoder_model.onnx")),
        model_path("DOCLING_ASR_VOCAB", &format!("{dir}/vocab.json")),
    ]
}

impl Transcriber {
    /// Load the encoder/decoder ONNX graphs and the vocabulary. Paths come from
    /// `DOCLING_ASR_{ENCODER,DECODER,VOCAB}`, defaulting to `.models/asr/…`
    /// relative to the working directory (mirroring the PDF models).
    pub fn load() -> Result<Self, String> {
        Self::load_preset(None)
    }

    /// [`load`](Self::load) for a named model preset (see [`PRESETS`]):
    /// English-only and Distil-Whisper variants live in their own
    /// `.models/asr/<preset>/` directories, and their special-token ids are
    /// resolved from the vocabulary (English-only exports carry no language
    /// tokens and shift the id layout).
    pub fn load_preset(preset: Option<&str>) -> Result<Self, String> {
        if let Some(p) = preset {
            if !p.is_empty() && !PRESETS.contains(&p) {
                return Err(format!(
                    "asr: unknown model preset '{p}' (available: {})",
                    crate::PRESETS.join(", ")
                ));
            }
        }
        let dir = preset_dir(preset);
        let session = |path: std::path::PathBuf| crate::session(&path);
        let encoder = session(model_path(
            "DOCLING_ASR_ENCODER",
            &format!("{dir}/encoder_model.onnx"),
        ))?;
        let decoder = session(model_path(
            "DOCLING_ASR_DECODER",
            &format!("{dir}/decoder_model.onnx"),
        ))?;
        let vocab_path = model_path("DOCLING_ASR_VOCAB", &format!("{dir}/vocab.json"));
        let tokenizer = Tokenizer::load(&vocab_path)?;
        // Specials resolve from vocab.json merged with added_tokens.json
        // (Whisper keeps the special tokens in the latter).
        let added_path = format!("{dir}/added_tokens.json");
        let mut merged: std::collections::HashMap<String, u32> =
            std::fs::read_to_string(&vocab_path)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default();
        if let Ok(raw) =
            std::fs::read_to_string(model_path("DOCLING_ASR_ADDED_TOKENS", &added_path))
        {
            if let Ok(extra) = serde_json::from_str::<std::collections::HashMap<String, u32>>(&raw)
            {
                merged.extend(extra);
            }
        }
        let english_only = preset.is_some_and(|p| p.ends_with("_en"));
        let mut specials = Specials::resolve(&merged, english_only);
        let lang_tokens = if english_only {
            Vec::new()
        } else {
            collect_lang_tokens(&merged)
        };
        // Language selection (docling 2.116 / Whisper `language=None` parity):
        // auto-detect by default, an explicit `DOCLING_RS_ASR_LANG` wins. The
        // `asr_lang` option overrides both via `set_language` after load.
        let mut auto_lang = false;
        if specials.lang.is_some() {
            match docling_core::env::nonempty("DOCLING_RS_ASR_LANG") {
                None => auto_lang = true,
                Some(v) if v == "auto" => auto_lang = true,
                Some(v) => {
                    if let Some(id) = lookup_lang(&lang_tokens, &v) {
                        specials.lang = Some(id);
                    } else if v != "en" {
                        eprintln!(
                            "docling.rs: asr: unknown DOCLING_RS_ASR_LANG '{v}'; \
                             falling back to 'en'"
                        );
                    }
                }
            }
        }
        let suppress = tokenizer.non_speech_tokens();
        Ok(Self {
            encoder,
            decoder,
            tokenizer,
            specials,
            suppress,
            lang_tokens,
            auto_lang,
            detected: None,
        })
    }

    /// Select the transcription language: a Whisper code (`en`, `de`, `zh`, …)
    /// or `auto` to re-enable detection. Takes precedence over
    /// `DOCLING_RS_ASR_LANG`. English-only presets have no language tokens —
    /// a non-`en` request there warns and is ignored (degradation over
    /// failure, like a missing enrichment model); an unknown code on a
    /// multilingual model is a hard error so typos don't silently transcribe
    /// the wrong language.
    pub fn set_language(&mut self, lang: &str) -> Result<(), String> {
        if lang == "auto" {
            self.auto_lang = self.specials.lang.is_some();
            return Ok(());
        }
        if self.specials.lang.is_none() {
            if lang != "en" {
                eprintln!(
                    "docling.rs: asr: language '{lang}' requested but the loaded preset is \
                     English-only; transcribing as English"
                );
            }
            return Ok(());
        }
        match lookup_lang(&self.lang_tokens, lang) {
            Some(id) => {
                self.specials.lang = Some(id);
                self.auto_lang = false;
                Ok(())
            }
            None => Err(format!(
                "asr: unknown language '{lang}' (a Whisper code like 'en', 'de', 'zh', or 'auto')"
            )),
        }
    }

    /// Whisper's `detect_language`: one decoder step on
    /// `<|startoftranscript|>` alone, softmax restricted to the language
    /// tokens (decoding.py masks everything else to `-inf`), argmax. Sets the
    /// prompt's language token for the rest of the file.
    fn detect_language(&mut self, hidden: &(Vec<f32>, Vec<usize>)) -> Result<(), String> {
        let logits = self.decoder_logits(&[self.specials.sot], hidden)?;
        let Some((id, code, p)) = pick_language(&logits, &self.lang_tokens) else {
            return Ok(()); // no language tokens resolved: keep the en baseline
        };
        self.specials.lang = Some(id);
        self.detected = Some(code.to_string());
        eprintln!("docling.rs: asr: detected language '{code}' (p={p:.2})");
        Ok(())
    }

    /// The code the last auto-detection resolved to — `None` before any
    /// [`transcribe`](Self::transcribe) call, when the language is pinned
    /// explicitly, or on English-only presets (which never detect).
    pub fn detected_language(&self) -> Option<&str> {
        self.detected.as_deref()
    }

    /// Transcribe 16 kHz mono samples into timed segments, windowing the audio
    /// in 30-second chunks the way `whisper/transcribe.py` does (seek advances
    /// to the last emitted timestamp).
    pub fn transcribe(&mut self, samples: &[f32]) -> Result<Vec<Segment>, String> {
        // Pad a full extra window so the tail still sees 30 s of context.
        let (mel, total_frames) = log_mel_spectrogram(samples, N_SAMPLES);
        let content_frames = total_frames.saturating_sub(N_FRAMES);
        let content_duration = samples.len() as f64 / crate::audio::SAMPLE_RATE as f64;

        let mut segments = Vec::new();
        let mut seek = 0usize;
        let mut lang_pending = self.auto_lang;
        while seek < content_frames.max(1) {
            let window = window_mel(&mel, total_frames, seek);
            let hidden = self.encode(&window)?;
            // Detect once, on the first window (transcribe.py's
            // `language=None` path), reusing its encoder output.
            if lang_pending {
                self.detect_language(&hidden)?;
                lang_pending = false;
            }
            let out = self.decode_window(&hidden)?;

            let time_offset = seek as f64 / FRAMES_PER_SECOND;
            let segment_duration =
                (content_duration - time_offset).min(N_FRAMES as f64 / FRAMES_PER_SECOND);

            // transcribe.py's silence gate: skip the window when the model is
            // confident it is non-speech AND the transcription scores poorly.
            if out.no_speech_prob > 0.6 && out.avg_logprob < -1.0 {
                seek += N_FRAMES;
                continue;
            }

            let advance =
                self.emit_segments(&out.tokens, time_offset, segment_duration, &mut segments);
            seek += advance;
            if content_frames == 0 {
                break; // sub-window clip: single pass
            }
        }
        Ok(segments)
    }

    /// Split a window's sampled tokens into `[ts … text … ts]` segments
    /// (`whisper/transcribe.py`), append them, and return how many mel frames
    /// to advance.
    fn emit_segments(
        &self,
        tokens: &[u32],
        time_offset: f64,
        segment_duration: f64,
        segments: &mut Vec<Segment>,
    ) -> usize {
        let ts_begin = self.specials.ts_begin;
        let eot = self.specials.eot;
        let is_ts = |t: u32| t >= ts_begin;
        let ts_sec = |t: u32| (t - ts_begin) as f64 * TIME_PRECISION;
        let push = |segments: &mut Vec<Segment>, start: f64, end: f64, ids: &[u32]| {
            let text = self
                .tokenizer
                .decode(&ids.iter().cloned().filter(|&t| t < eot).collect::<Vec<_>>());
            let text = text.trim();
            if !text.is_empty() {
                segments.push(Segment {
                    start: round2(start),
                    end: round2(end),
                    text: text.to_string(),
                });
            }
        };

        // Boundaries: positions where two timestamp tokens are adjacent.
        let mut slices = Vec::new();
        let mut last = 0usize;
        for i in 1..tokens.len() {
            if is_ts(tokens[i]) && is_ts(tokens[i - 1]) {
                slices.push(&tokens[last..i]);
                last = i;
            }
        }

        if !slices.is_empty() {
            let mut last_end = 0f64;
            for slice in &slices {
                let (Some(&first), Some(&end)) = (slice.first(), slice.last()) else {
                    continue;
                };
                if !is_ts(first) || !is_ts(end) {
                    continue;
                }
                last_end = ts_sec(end);
                push(
                    segments,
                    time_offset + ts_sec(first),
                    time_offset + last_end,
                    &slice[1..slice.len() - 1],
                );
            }
            // Seek to the end of the last complete segment.
            ((last_end * FRAMES_PER_SECOND) as usize).max(1)
        } else {
            // No complete pair: one segment covering the window; a trailing
            // lone timestamp still bounds its duration.
            let ts_tokens: Vec<u32> = tokens.iter().cloned().filter(|&t| is_ts(t)).collect();
            let duration = match ts_tokens.last() {
                Some(&t) if t > ts_begin => ts_sec(t),
                _ => segment_duration,
            };
            push(segments, time_offset, time_offset + duration, tokens);
            N_FRAMES
        }
    }

    fn encode(&mut self, window: &[f32]) -> Result<(Vec<f32>, Vec<usize>), String> {
        let input = Tensor::from_array(([1usize, crate::mel::N_MELS, N_FRAMES], window.to_vec()))
            .map_err(|e| format!("asr: mel tensor: {e}"))?;
        let outputs = docling_onnx::run(&mut self.encoder, ort::inputs!["input_features" => input])
            .map_err(|e| format!("asr: encoder: {e}"))?;
        let (shape, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("asr: encoder output: {e}"))?;
        Ok((data.to_vec(), shape.iter().map(|&d| d as usize).collect()))
    }

    /// Greedy decode of one 30-second window with OpenAI's timestamp rules.
    fn decode_window(&mut self, hidden: &(Vec<f32>, Vec<usize>)) -> Result<WindowOutput, String> {
        // Multilingual prompt: <|sot|><|lang|><|transcribe|>. English-only
        // exports have neither token — their prompt is just <|sot|>.
        let mut tokens: Vec<u32> = vec![self.specials.sot];
        if let (Some(lang), Some(task)) = (self.specials.lang, self.specials.transcribe) {
            tokens.push(lang);
            tokens.push(task);
        }
        let prompt_len = tokens.len();
        let mut sampled: Vec<u32> = Vec::new();
        let mut sum_logprob = 0f64;
        let mut no_speech_prob = 0f64;

        for step in 0..SAMPLE_LEN {
            let logits = self.decoder_logits(&tokens, hidden)?;
            let vocab = logits.len() / tokens.len();
            if step == 0 {
                // p(no-speech) is read at the <|startoftranscript|> position.
                let sot_row = &logits[..vocab];
                no_speech_prob = softmax_prob(sot_row, self.specials.no_speech as usize);
            }
            let mut row: Vec<f32> = logits[(tokens.len() - 1) * vocab..].to_vec();
            apply_rules(&mut row, &sampled, step, &self.suppress, self.specials);

            // Greedy sample from the masked distribution; accumulate log-prob.
            let (next, logprob) = argmax_logprob(&row);
            sum_logprob += logprob;
            if next == self.specials.eot {
                break;
            }
            sampled.push(next);
            tokens.push(next);
            let _ = prompt_len;
        }

        let avg_logprob = sum_logprob / (sampled.len() as f64 + 1.0);
        Ok(WindowOutput {
            tokens: sampled,
            avg_logprob,
            no_speech_prob,
        })
    }

    fn decoder_logits(
        &mut self,
        tokens: &[u32],
        hidden: &(Vec<f32>, Vec<usize>),
    ) -> Result<Vec<f32>, String> {
        let ids: Vec<i64> = tokens.iter().map(|&t| t as i64).collect();
        let ids_t = Tensor::from_array(([1usize, ids.len()], ids))
            .map_err(|e| format!("asr: ids tensor: {e}"))?;
        let hid_t = TensorRef::from_array_view((hidden.1.as_slice(), hidden.0.as_slice()))
            .map_err(|e| format!("asr: hidden tensor: {e}"))?;
        let outputs = docling_onnx::run(
            &mut self.decoder,
            ort::inputs!["input_ids" => ids_t, "encoder_hidden_states" => hid_t],
        )
        .map_err(|e| format!("asr: decoder: {e}"))?;
        let (_, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("asr: decoder output: {e}"))?;
        Ok(data.to_vec())
    }
}

struct WindowOutput {
    tokens: Vec<u32>,
    avg_logprob: f64,
    no_speech_prob: f64,
}

/// Slice one 30-second mel window (row-major `N_MELS × total_frames` → flat
/// `N_MELS × N_FRAMES`), zero-padding past the end.
fn window_mel(mel: &[f32], total_frames: usize, seek: usize) -> Vec<f32> {
    let mut out = vec![0f32; crate::mel::N_MELS * N_FRAMES];
    for m in 0..crate::mel::N_MELS {
        let row = &mel[m * total_frames..(m + 1) * total_frames];
        let take = N_FRAMES.min(row.len().saturating_sub(seek));
        out[m * N_FRAMES..m * N_FRAMES + take].copy_from_slice(&row[seek..seek + take]);
    }
    out
}

/// OpenAI's greedy-decode filters (`whisper/decoding.py`), in application
/// order: special-token + non-speech-symbol suppression, `suppress_blank`, the
/// timestamp pairing/monotonicity rules, and the timestamp-probability-mass
/// rule.
fn apply_rules(row: &mut [f32], sampled: &[u32], step: usize, suppress: &[u32], sp: Specials) {
    let neg_inf = f32::NEG_INFINITY;
    let (eot, ts_begin) = (sp.eot, sp.ts_begin);
    // Suppress every special token between EOT and the timestamps (SOT, task,
    // language, no-speech, no-timestamps, …) — none is ever valid output here.
    for v in row
        .iter_mut()
        .take(ts_begin as usize)
        .skip(eot as usize + 1)
    {
        *v = neg_inf;
    }
    // The default `suppress_tokens="-1"` list: bare annotation symbols (`[`,
    // `(`, `♪`, …) that produce non-speech captions like `[BLANK_AUDIO]`.
    for &t in suppress {
        row[t as usize] = neg_inf;
    }

    if step == 0 {
        // suppress_blank: never start with a space or immediate end.
        row[SPACE as usize] = neg_inf;
        row[eot as usize] = neg_inf;
        // The first token must be a timestamp, capped at max_initial_timestamp.
        for v in row.iter_mut().take(ts_begin as usize) {
            *v = neg_inf;
        }
        for v in row
            .iter_mut()
            .skip((ts_begin + MAX_INITIAL_TS) as usize + 1)
        {
            *v = neg_inf;
        }
        return;
    }

    let is_ts = |t: u32| t >= ts_begin;
    let last_was_ts = sampled.last().is_some_and(|&t| is_ts(t));
    let penultimate_was_ts = match sampled.len() {
        0 | 1 => true,
        n => is_ts(sampled[n - 2]),
    };
    if last_was_ts {
        if penultimate_was_ts {
            // A completed pair: the next token has to be text (or EOT).
            for v in row.iter_mut().skip(ts_begin as usize) {
                *v = neg_inf;
            }
        } else {
            // An opening timestamp: only its closing timestamp (or EOT) may follow.
            for v in row.iter_mut().take(eot as usize) {
                *v = neg_inf;
            }
        }
    }
    // Timestamps must be monotonic across the window.
    if let Some(&last_ts) = sampled.iter().rev().find(|&&t| is_ts(t)) {
        let floor = if last_was_ts && !penultimate_was_ts {
            last_ts // the closing timestamp may repeat the opening one
        } else {
            last_ts + 1
        };
        for v in row.iter_mut().take(floor as usize).skip(ts_begin as usize) {
            *v = neg_inf;
        }
    }

    // If the total probability mass on timestamps exceeds any single text
    // token, a timestamp must be sampled.
    let logprobs = log_softmax(row);
    let ts_mass = logsumexp(&logprobs[ts_begin as usize..]);
    let max_text = logprobs[..ts_begin as usize]
        .iter()
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max);
    if ts_mass > max_text {
        for v in row.iter_mut().take(ts_begin as usize) {
            *v = neg_inf;
        }
    }
}

fn argmax_logprob(row: &[f32]) -> (u32, f64) {
    let mut best = 0usize;
    for (i, &v) in row.iter().enumerate() {
        if v > row[best] {
            best = i;
        }
    }
    let logprobs = log_softmax(row);
    (best as u32, logprobs[best])
}

fn log_softmax(row: &[f32]) -> Vec<f64> {
    let max = row.iter().cloned().fold(f32::NEG_INFINITY, f32::max) as f64;
    let mut sum = 0f64;
    for &v in row {
        let e = (v as f64 - max).exp();
        if e.is_finite() {
            sum += e;
        }
    }
    let log_z = max + sum.ln();
    row.iter().map(|&v| v as f64 - log_z).collect()
}

fn logsumexp(logprobs: &[f64]) -> f64 {
    let max = logprobs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    if !max.is_finite() {
        return max;
    }
    max + logprobs.iter().map(|&v| (v - max).exp()).sum::<f64>().ln()
}

fn softmax_prob(row: &[f32], index: usize) -> f64 {
    let max = row.iter().cloned().fold(f32::NEG_INFINITY, f32::max) as f64;
    let mut sum = 0f64;
    for &v in row {
        sum += (v as f64 - max).exp();
    }
    ((row[index] as f64 - max).exp()) / sum
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// The vocabulary's language tokens: every `<|xx|>` / `<|xxx|>` whose inner
/// name is 2–3 lowercase ASCII letters. In Whisper vocabularies exactly the
/// language codes match that shape (`<|transcribe|>`, `<|nospeech|>`,
/// `<|0.00|>`, … are all longer or non-alphabetic), so no code table is
/// needed and any Whisper language works.
fn collect_lang_tokens(map: &std::collections::HashMap<String, u32>) -> Vec<(u32, String)> {
    let mut tokens: Vec<(u32, String)> = map
        .iter()
        .filter_map(|(name, &id)| {
            let inner = name.strip_prefix("<|")?.strip_suffix("|>")?;
            ((2..=3).contains(&inner.len()) && inner.bytes().all(|b| b.is_ascii_lowercase()))
                .then(|| (id, inner.to_string()))
        })
        .collect();
    tokens.sort_unstable();
    tokens
}

/// The token id for a language code, from the collected language tokens.
fn lookup_lang(lang_tokens: &[(u32, String)], code: &str) -> Option<u32> {
    lang_tokens
        .iter()
        .find(|(_, c)| c == code)
        .map(|&(id, _)| id)
}

/// Argmax + probability over the language tokens of one logits row —
/// Whisper's `detect_language` masks every non-language token to `-inf`
/// before the softmax, which is exactly a softmax restricted to this set.
fn pick_language<'a>(row: &[f32], lang_tokens: &'a [(u32, String)]) -> Option<(u32, &'a str, f64)> {
    let candidates: Vec<(u32, &str)> = lang_tokens
        .iter()
        .filter(|&&(id, _)| (id as usize) < row.len())
        .map(|(id, c)| (*id, c.as_str()))
        .collect();
    let &(best_id, best_code) = candidates
        .iter()
        .max_by(|a, b| row[a.0 as usize].total_cmp(&row[b.0 as usize]))?;
    let max = row[best_id as usize] as f64;
    let sum: f64 = candidates
        .iter()
        .map(|&(id, _)| (row[id as usize] as f64 - max).exp())
        .sum();
    Some((best_id, best_code, 1.0 / sum))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_rules_force_initial_timestamp_and_pairing() {
        let v = 51_865usize;
        let sp = Specials {
            eot: EOT,
            sot: SOT,
            lang: Some(LANG_EN),
            transcribe: Some(TRANSCRIBE),
            no_speech: NO_SPEECH,
            ts_begin: TS_BEGIN,
        };
        // Step 0: only timestamps within the first second survive.
        let mut row = vec![0f32; v];
        apply_rules(&mut row, &[], 0, &[], sp);
        assert!(row[..TS_BEGIN as usize]
            .iter()
            .all(|&x| x == f32::NEG_INFINITY));
        assert!(row[TS_BEGIN as usize].is_finite());
        assert!(row[(TS_BEGIN + MAX_INITIAL_TS) as usize].is_finite());
        assert_eq!(
            row[(TS_BEGIN + MAX_INITIAL_TS) as usize + 1],
            f32::NEG_INFINITY
        );

        // After an opening timestamp + text + closing timestamp pair, the next
        // token must be text again (timestamps masked).
        let mut row = vec![0f32; v];
        apply_rules(
            &mut row,
            &[TS_BEGIN, 1000, TS_BEGIN + 10, TS_BEGIN + 10],
            4,
            &[],
            sp,
        );
        assert!(row[TS_BEGIN as usize..]
            .iter()
            .all(|&x| x == f32::NEG_INFINITY));
        assert!(row[1000].is_finite());
    }

    #[test]
    fn lone_opening_timestamp_only_allows_closing_timestamp() {
        let v = 51_865usize;
        let sp = Specials {
            eot: EOT,
            sot: SOT,
            lang: Some(LANG_EN),
            transcribe: Some(TRANSCRIBE),
            no_speech: NO_SPEECH,
            ts_begin: TS_BEGIN,
        };
        let mut row = vec![0f32; v];
        // "<|5.00|> hello" then an opening ts <|7.00|>: text is masked, earlier
        // timestamps are masked (monotonicity), the closing timestamp — allowed
        // to repeat the opening one — survives. (On this uniform row the
        // timestamp-probability-mass rule also masks EOT, exactly as OpenAI's
        // `logits[:timestamp_begin] = -inf` does.)
        apply_rules(
            &mut row,
            &[TS_BEGIN + 250, 1000, TS_BEGIN + 350],
            3,
            &[],
            sp,
        );
        assert!(row[..EOT as usize].iter().all(|&x| x == f32::NEG_INFINITY));
        assert_eq!(row[(TS_BEGIN + 349) as usize], f32::NEG_INFINITY);
        assert!(row[(TS_BEGIN + 350) as usize].is_finite());
        assert!(row[(TS_BEGIN + 351) as usize].is_finite());
    }

    #[test]
    fn unknown_preset_is_a_clear_error() {
        let err = match Transcriber::load_preset(Some("whisper_mega")) {
            Err(e) => e,
            Ok(_) => panic!("unknown preset must fail"),
        };
        assert!(err.contains("unknown model preset"), "{err}");
        assert!(err.contains("whisper_tiny_en"), "lists the options: {err}");
    }

    #[test]
    fn preset_dirs_resolve() {
        assert_eq!(preset_dir(None), ".models/asr");
        assert_eq!(preset_dir(Some("whisper_tiny")), ".models/asr");
        assert_eq!(
            preset_dir(Some("whisper_tiny_en")),
            ".models/asr/whisper_tiny_en"
        );
    }

    #[test]
    fn specials_resolve_english_only_and_multilingual() {
        // The modern HF export layout: unified token set at the English-only
        // (shifted) ids — <|en|> exists either way, so the preset flag decides.
        let mut map = std::collections::HashMap::new();
        for (tok, id) in [
            ("<|endoftext|>", 50_256u32),
            ("<|startoftranscript|>", 50_257),
            ("<|en|>", 50_258),
            ("<|transcribe|>", 50_358),
            ("<|nocaptions|>", 50_361),
            ("<|0.00|>", 50_363),
        ] {
            map.insert(tok.to_string(), id);
        }
        let en = Specials::resolve(&map, true);
        assert_eq!((en.eot, en.sot, en.ts_begin), (50_256, 50_257, 50_363));
        assert_eq!(en.lang, None, "English-only prompts with <|sot|> alone");
        assert_eq!(en.no_speech, 50_361);
        let multi = Specials::resolve(&map, false);
        assert_eq!(multi.lang, Some(50_258), "the model's own <|en|> id");
        assert_eq!(multi.transcribe, Some(50_358));
    }

    #[test]
    fn language_tokens_collect_and_resolve() {
        let mut map = std::collections::HashMap::new();
        for (tok, id) in [
            ("<|en|>", 50_259u32),
            ("<|de|>", 50_261),
            ("<|yue|>", 50_358),
            // Non-language specials that must NOT be picked up.
            ("<|transcribe|>", 50_359),
            ("<|nospeech|>", 50_362),
            ("<|0.00|>", 50_364),
            ("<|startoftranscript|>", 50_258),
            ("hello", 1_000),
        ] {
            map.insert(tok.to_string(), id);
        }
        let tokens = collect_lang_tokens(&map);
        assert_eq!(
            tokens,
            vec![
                (50_259, "en".to_string()),
                (50_261, "de".to_string()),
                (50_358, "yue".to_string()),
            ]
        );
        assert_eq!(lookup_lang(&tokens, "de"), Some(50_261));
        assert_eq!(lookup_lang(&tokens, "xx"), None);
    }

    #[test]
    fn pick_language_softmaxes_over_language_tokens_only() {
        let tokens = vec![(10u32, "en".to_string()), (11, "de".to_string())];
        let mut row = vec![0f32; 20];
        row[10] = 1.0;
        row[11] = 3.0;
        row[15] = 100.0; // a non-language logit must not influence the pick
        let (id, code, p) = pick_language(&row, &tokens).expect("has candidates");
        assert_eq!((id, code), (11, "de"));
        // softmax over {1.0, 3.0}: e^2 / (1 + e^2)
        let expected = (2f64).exp() / (1.0 + (2f64).exp());
        assert!((p - expected).abs() < 1e-9, "p={p}");
        // Out-of-range ids are skipped rather than panicking.
        let far = vec![(999u32, "xx".to_string())];
        assert!(pick_language(&row, &far).is_none());
    }
}
