//! Qwen3-ASR speech-to-text backend (llama.cpp).
//!
//! Uses the vendored `llama-cpp-2` bindings (latest llama.cpp source, in
//! `vendor/` — wired up via the workspace `[patch.crates-io]`) with its MTMD
//! (multimodal) support. Qwen3-ASR ships as a GGUF **pair**:
//!   * `model.gguf`  — the Qwen3 language backbone (`qwen3vl` arch)
//!   * `mmproj.gguf` — the audio encoder (conv2d stem + ViT + projector)
//!
//! 16 kHz mono f32 audio is encoded by the mmproj encoder into embeddings and
//! fed to the backbone as a prompt; the backbone then autoregressively decodes
//! the transcript. GPU backends match the LLM path: Metal (macOS/iOS), Vulkan
//! (Linux/Windows), CPU (Android).
//!
//! Model files (from `ggml-org/Qwen3-ASR-0.6B-GGUF` on HF):
//!   Qwen3-ASR-0.6B-Q8_0.gguf         → `model.gguf`
//!   mmproj-Qwen3-ASR-0.6B-Q8_0.gguf → `mmproj.gguf`
//!
//! Note: Qwen3-ASR does not support real-time streaming (the audio encoder
//! runs over the whole utterance). The `SttStream` implementation buffers
//! audio chunks and runs inference once on `finish_streaming`.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::{LlamaChatMessage, LlamaChatTemplate, LlamaModel};
use llama_cpp_2::mtmd::{
    mtmd_default_marker, MtmdBitmap, MtmdContext, MtmdContextParams, MtmdInputText,
};
use llama_cpp_2::sampling::LlamaSampler;

use crate::{Error, Result, Stt, SttStream};

/// Cap on the streaming STT buffer: Qwen3-ASR runs ONE inference over the
/// whole utterance, so an unbounded buffer (long ramble / accumulating echo)
/// overflows the voice loop thread's 8 MB stack. 20 s bounds it; real
/// utterances are far shorter, so nothing is truncated in practice.
const MAX_STREAM_SECONDS: usize = 20;
const MAX_STREAM_SAMPLES: usize = MAX_STREAM_SECONDS * 16_000;

/// Qwen3-ASR compresses audio to ~13 tokens per second of speech: hop 160 at
/// 16 kHz → 100 mel frames/s → 13 tokens after the 3× stride-2 conv stem
/// (`mtmd_graph_qwen3a::qwen3a_tokens_for_frames`). Used to size the decode
/// context to the utterance length.
const AUDIO_TOKENS_PER_SEC: usize = 13;

/// Upper bound on the decode context (tokens). 16 384 holds ~21 minutes of
/// audio tokens plus prompt + transcript — far beyond any real utterance.
const MAX_N_CTX: u32 = 16_384;

/// Headroom (tokens) reserved in the context for the generated transcript on
/// top of the audio + prompt tokens.
const CTX_HEADROOM: usize = 1024;

/// Hard cap on generated tokens per utterance (guard against runaway output).
const MAX_GEN_TOKENS: usize = 2048;

/// The loaded Qwen3-ASR engine: the Qwen3 backbone + its audio encoder (the
/// MTMD/mmproj context). Shared by `QwenStt` and any streaming session.
struct Engine {
    /// Backend proof token (refcounted in the bindings — the agent's LLM holds
    /// its own; the C `llama_backend_init` is idempotent).
    _backend: LlamaBackend,
    /// The Qwen3 language backbone (`qwen3vl` arch, text path).
    model: LlamaModel,
    /// The audio encoder (mmproj). `eval_chunks` needs `&mut` to encode, so
    /// it lives behind a mutex; the tokenize path only needs `&`.
    mtmd: Mutex<MtmdContext>,
    /// The model's embedded chat template (ChatML-style; marks the transcript
    /// boundary with `<asr_text>`).
    chat_template: LlamaChatTemplate,
}

impl Engine {
    /// Render the ASR prompt: the model's own chat template with a single user
    /// turn whose content is the media marker (the audio). This mirrors what
    /// llama-server does for Qwen3-ASR transcription requests.
    fn render_prompt(&self) -> Result<String> {
        let marker = mtmd_default_marker();
        let msg = LlamaChatMessage::new("user".into(), marker.into())
            .map_err(|e| Error::Model(format!("chat message: {e}")))?;
        self.model
            .apply_chat_template(&self.chat_template, &[msg], true)
            .map_err(|e| Error::Model(format!("apply chat template: {e}")))
    }

    /// Run one inference over `samples_16k` (16 kHz mono f32 in [-1, 1]) and
    /// return the transcript.
    fn run(&self, samples_16k: &[f32]) -> Result<String> {
        if samples_16k.is_empty() {
            return Err(Error::Empty);
        }

        // Size the context to the utterance: ~13 audio tokens/s + prompt +
        // headroom for the transcript, capped at MAX_N_CTX.
        let audio_tokens = samples_16k.len().div_ceil(16_000) * AUDIO_TOKENS_PER_SEC;
        let n_ctx = (audio_tokens + CTX_HEADROOM).clamp(2048, MAX_N_CTX as usize) as u32;

        let mut ctx = self
            .model
            .new_context(
                &self._backend,
                LlamaContextParams::default().with_n_ctx(NonZeroU32::new(n_ctx)),
            )
            .map_err(|e| Error::Inference(format!("new context: {e}")))?;

        // Audio → bitmap → chunks (the media marker in the prompt is replaced
        // by the audio embedding chunk).
        let prompt = self.render_prompt()?;
        let bitmap = MtmdBitmap::from_audio_data(samples_16k)
            .map_err(|e| Error::Inference(format!("audio bitmap: {e}")))?;
        let chunks = {
            let mtmd = lock(&self.mtmd);
            mtmd.tokenize(
                MtmdInputText {
                    text: prompt,
                    add_special: false,
                    parse_special: true,
                },
                &[&bitmap],
            )
            .map_err(|e| Error::Inference(format!("tokenize: {e}")))?
        };

        // Encode the audio + decode the prompt into the context. The helper
        // splits into n_batch-sized decodes internally, so long audio is fine.
        let n_batch = ctx.n_batch() as i32;
        let n_past = {
            let mut mtmd = lock(&self.mtmd);
            chunks
                .eval_chunks(&mut mtmd, &mut ctx, 0, 0, n_batch, true)
                .map_err(|e| Error::Inference(format!("eval chunks: {e}")))?
        };

        // Greedy-decode the transcript until EOG (or the context fills up).
        let mut sampler = LlamaSampler::greedy();
        let mut decoder = encoding_rs::UTF_8.new_decoder();
        let mut out = String::new();
        let mut batch = LlamaBatch::new(1, 1);
        let mut n_cur = n_past;

        for _ in 0..MAX_GEN_TOKENS {
            if n_cur as u32 >= ctx.n_ctx() {
                tracing::warn!("[stt] context full at {n_cur} tokens — stopping");
                break;
            }

            let token = sampler.sample(&ctx, -1);
            sampler.accept(token);
            if self.model.vocab().is_eog(token) {
                break;
            }

            // Append the piece (special=true so boundary markers like
            // `<asr_text>` surface as text for post-processing).
            let mut buffer = Vec::new();
            self.model
                .vocab()
                .token_to_piece_into(token, &mut buffer, true, None);
            let max_len = decoder
                .max_utf8_buffer_length(buffer.len())
                .unwrap_or(buffer.len());
            let mut chunk = String::with_capacity(max_len);
            let (_, _, _) = decoder.decode_to_string(&buffer, &mut chunk, false);
            out.push_str(&chunk);

            batch.clear();
            batch
                .add(token, n_cur, &[0], true)
                .map_err(|e| Error::Inference(format!("batch add: {e}")))?;
            ctx.decode(&mut batch)
                .map_err(|e| Error::Inference(format!("decode: {e}")))?;
            n_cur += 1;
        }

        let text = extract_transcript(&out);
        if text.is_empty() {
            tracing::warn!(
                "[stt] empty transcript ({} samples, {:.2}s)",
                samples_16k.len(),
                samples_16k.len() as f32 / 16000.0
            );
            return Err(Error::Empty);
        }
        Ok(text)
    }
}

/// Lock a mutex, recovering its inner data if a previous holder panicked
/// (same poison-recovery pattern as the voice loop's mic buffer).
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Qwen3-ASR emits the detected language first, then a `<asr_text>` boundary
/// token, then the transcript (the chat template puts the language part in the
/// assistant's reasoning block). Keep only the transcript; fall back to the
/// raw text when the boundary is missing.
fn extract_transcript(raw: &str) -> String {
    const BOUNDARY: &str = "<asr_text>";
    match raw.find(BOUNDARY) {
        Some(pos) => raw[pos + BOUNDARY.len()..].trim().to_string(),
        None => raw.trim().to_string(),
    }
}

pub struct QwenStt {
    engine: Arc<Engine>,
}

impl QwenStt {
    pub fn load(model_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = model_dir.as_ref();
        let gguf = dir.join("model.gguf");
        let mmproj = dir.join("mmproj.gguf");
        tracing::info!(
            "[stt] loading Qwen3-ASR (llama.cpp) from {}",
            gguf.display()
        );

        if !gguf.exists() {
            return Err(Error::Model(format!(
                "model.gguf not found in {}",
                dir.display()
            )));
        }
        if !mmproj.exists() {
            return Err(Error::Model(format!(
                "mmproj.gguf (audio encoder) not found in {}",
                dir.display()
            )));
        }

        let backend = LlamaBackend::init()
            .map_err(|e| Error::Model(format!("llama backend init: {e}")))?;
        let model = LlamaModel::load_from_file(
            &backend,
            &gguf,
            &LlamaModelParams::default(),
        )
        .map_err(|e| Error::Model(format!("model load: {e}")))?;

        let mmproj_str = mmproj
            .to_str()
            .ok_or_else(|| Error::Model("mmproj path is not valid UTF-8".into()))?;
        let mtmd = MtmdContext::init_from_file(mmproj_str, &model, &MtmdContextParams::default())
            .map_err(|e| Error::Model(format!("audio encoder (mmproj) load: {e}")))?;

        let chat_template = model
            .chat_template(None)
            .map_err(|e| Error::Model(format!("chat template: {e}")))?;

        tracing::info!("[stt] Qwen3-ASR ready (llama.cpp + mtmd)");
        Ok(Self {
            engine: Arc::new(Engine {
                _backend: backend,
                model,
                mtmd: Mutex::new(mtmd),
                chat_template,
            }),
        })
    }

    pub fn transcribe(&self, samples_16k: &[f32]) -> Result<String> {
        self.engine.run(samples_16k)
    }
}

impl Stt for QwenStt {
    fn transcribe(&self, samples_16k: &[f32]) -> Result<String> {
        self.transcribe(samples_16k)
    }

    fn init_streaming(&self) -> Result<Box<dyn SttStream>> {
        Ok(Box::new(QwenSttStream {
            engine: Arc::clone(&self.engine),
            buffer: Vec::new(),
        }))
    }

    fn name(&self) -> &str {
        "Qwen3-ASR (llama.cpp)"
    }
}

struct QwenSttStream {
    engine: Arc<Engine>,
    buffer: Vec<f32>,
}

impl SttStream for QwenSttStream {
    fn feed_audio(&mut self, samples_16k: &[f32]) -> Result<Option<String>> {
        self.buffer.extend_from_slice(samples_16k);
        // Keep only the most recent MAX_STREAM_SAMPLES (bounds the single
        // finish_streaming inference — see MAX_STREAM_SECONDS). Dropping the
        // oldest is fine: real utterances are far shorter than the cap.
        if self.buffer.len() > MAX_STREAM_SAMPLES {
            let drop = self.buffer.len() - MAX_STREAM_SAMPLES;
            self.buffer.drain(..drop);
        }
        Ok(None)
    }

    fn finish_streaming(&mut self) -> Result<String> {
        if self.buffer.is_empty() {
            return Err(Error::Empty);
        }
        let buf = std::mem::take(&mut self.buffer);
        self.engine.run(&buf)
    }
}
