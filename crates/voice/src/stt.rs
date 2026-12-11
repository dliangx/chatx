//! Qwen3-ASR speech-to-text backend (transcribe.cpp / ggml).
//!
//! Uses the `transcribe-cpp` crate (ggml-based, C++ core with safe Rust
//! bindings) for native inference with Metal (macOS/iOS), Vulkan (Linux/
//! Windows), or CPU (Android).
//!
//! Model format: **GGUF** (single file). The model directory must contain:
//!   * `model.gguf` — e.g. `Qwen3-ASR-0.6B-Q8_0.gguf`
//!
//! Download: `https://hf-mirror.com/handy-computer/Qwen3-ASR-0.6B-gguf/resolve/main/Qwen3-ASR-0.6B-Q8_0.gguf`
//!
//! Note: Qwen3-ASR does not support real-time streaming in transcribe.cpp
//! (confirmed in `src/arch/qwen3_asr/model.cpp`: `stream_validate = nullptr`).
//! The `SttStream` implementation buffers audio chunks and runs inference
//! once on `finish_streaming`.

use std::path::Path;
use std::sync::Arc;

use crate::{Error, Result, Stt, SttStream};

/// Cap on the streaming STT buffer: Qwen3-ASR runs ONE inference over the
/// whole utterance, so an unbounded buffer (long ramble / accumulating echo)
/// overflows the voice loop thread's 8 MB stack. 20 s bounds it; real
/// utterances are far shorter, so nothing is truncated in practice.
const MAX_STREAM_SECONDS: usize = 20;
const MAX_STREAM_SAMPLES: usize = MAX_STREAM_SECONDS * 16_000;

pub struct QwenStt {
    model: Arc<transcribe_cpp::Model>,
}

impl QwenStt {
    pub fn load(model_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = model_dir.as_ref();
        let gguf = dir.join("model.gguf");
        tracing::info!(
            "[stt] loading Qwen3-ASR (transcribe.cpp / ggml) from {}",
            gguf.display()
        );

        if !gguf.exists() {
            return Err(Error::Model(format!(
                "model.gguf not found in {}",
                dir.display()
            )));
        }

        let model = transcribe_cpp::Model::load(&gguf)
            .map_err(|e| Error::Model(format!("transcribe.cpp model load failed: {e}")))?;

        tracing::info!("[stt] Qwen3-ASR ready (transcribe.cpp)");
        Ok(Self { model: Arc::new(model) })
    }

    pub fn transcribe(&self, samples_16k: &[f32]) -> Result<String> {
        if samples_16k.is_empty() {
            return Err(Error::Empty);
        }
        let mut session = self
            .model
            .session()
            .map_err(|e| Error::Inference(format!("session open: {e}")))?;
        let result = session
            .run(samples_16k, &transcribe_cpp::RunOptions::default())
            .map_err(|e| Error::Inference(e.to_string()))?;
        let text = result.text.trim().to_string();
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

impl Stt for QwenStt {
    fn transcribe(&self, samples_16k: &[f32]) -> Result<String> {
        self.transcribe(samples_16k)
    }

    fn init_streaming(&self) -> Result<Box<dyn SttStream>> {
        Ok(Box::new(QwenSttStream {
            model: Arc::clone(&self.model),
            buffer: Vec::new(),
        }))
    }

    fn name(&self) -> &str {
        "Qwen3-ASR (transcribe.cpp)"
    }
}

struct QwenSttStream {
    model: Arc<transcribe_cpp::Model>,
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
        let mut session = self
            .model
            .session()
            .map_err(|e| Error::Inference(format!("session open: {e}")))?;
        let result = session
            .run(&buf, &transcribe_cpp::RunOptions::default())
            .map_err(|e| Error::Inference(e.to_string()))?;
        let text = result.text.trim().to_string();
        if text.is_empty() {
            return Err(Error::Empty);
        }
        Ok(text)
    }
}
