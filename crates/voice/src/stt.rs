//! Qwen3-ASR (sherpa-onnx) speech-to-text backend.
//!
//! Enabled with the `stt` feature. Runs the Qwen3-ASR model (0.6B / 1.7B)
//! fully on-device — no network — so transcribed speech never leaves the
//! machine.
//!
//! The engine is the **int8-quantized ONNX export** of Qwen3-ASR, loaded
//! through sherpa-onnx's [`sherpa_onnx::OfflineRecognizer`] with the
//! `qwen3_asr` model family (the same ONNX runtime the Matcha TTS backend
//! already uses). This unifies the STT + TTS runtimes and gets us int8
//! weights for free (the old Candle `qwen3-asr` path loaded bf16 safetensors
//! and had no quantization knob; on CPU it upcast to fp32).
//!
//! Thread-confined-safe: `OfflineRecognizer` is `Send + Sync` (it guards its
//! C handle), so it can be owned by the voice loop thread and called through
//! `&self` — no `Mutex` needed here (the C library is thread-safe for
//! single-object use).
//!
//! Input contract: **16 kHz mono f32 in `[-1, 1]`** (see [`crate::to_16k_mono_f32`]).
//!
//! ## Model directory layout
//!
//! The directory (resolved by the app from its download catalog) must contain
//! the sherpa-onnx int8 Qwen3-ASR export (e.g. `csukuangfj2/sherpa-onnx-
//! qwen3-asr-0.6B-int8-2026-03-25`):
//!   * `conv_frontend.onnx` — mel/conv feature frontend (fp32)
//!   * `encoder.int8.onnx`  — audio encoder (int8)
//!   * `decoder.int8.onnx`  — LM decoder (int8)
//!   * `tokenizer/`         — a **directory** holding `vocab.json`,
//!     `merges.txt`, `tokenizer_config.json` (the Qwen3 tokenizer; passed as a
//!     dir, not a single `tokens.txt`)
//!
//! Qwen3-ASR is multilingual and auto-detects the language (Chinese / English /
//! mixed), so no speaker/language selection is required — unlike the TTS path.

use std::path::Path;

use crate::{Error, Result, Stt};

pub struct QwenStt {
    recognizer: sherpa_onnx::OfflineRecognizer,
}

impl QwenStt {
    /// Load the sherpa-onnx int8 Qwen3-ASR model from `model_dir` (see the
    /// module docs for the expected file layout).
    pub fn load(model_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = model_dir.as_ref();
        let conv_frontend = dir.join("conv_frontend.onnx");
        let encoder = dir.join("encoder.int8.onnx");
        let decoder = dir.join("decoder.int8.onnx");
        let tokenizer = dir.join("tokenizer");

        tracing::info!(
            "[stt] loading Qwen3-ASR (sherpa-onnx int8) from {}",
            dir.display()
        );

        // CPU only, matching the TTS backend: CoreML was unreliable for the TTS
        // and sherpa-onnx's default ONNX-runtime CPU provider (with
        // `num_threads` parallelism) is the dependable, portable path across
        // Windows / macOS / Linux / iOS / Android.
        let mut cfg = sherpa_onnx::OfflineRecognizerConfig::default();
        // Default `feat_config` (16 kHz, 80-dim) is correct for this export —
        // the conv frontend consumes raw 16 kHz waveforms.
        cfg.model_config.qwen3_asr = sherpa_onnx::OfflineQwen3ASRModelConfig {
            conv_frontend: Some(conv_frontend.to_string_lossy().into_owned()),
            encoder: Some(encoder.to_string_lossy().into_owned()),
            decoder: Some(decoder.to_string_lossy().into_owned()),
            tokenizer: Some(tokenizer.to_string_lossy().into_owned()),
            ..Default::default()
        };
        // `tokens` is unused by the qwen3_asr family (it reads `tokenizer`);
        // set an empty string so the C layer sees a valid (non-null) pointer.
        cfg.model_config.tokens = Some(String::new());
        cfg.model_config.provider = Some("cpu".to_string());
        let num_threads = resolve_num_threads();
        cfg.model_config.num_threads = num_threads;
        cfg.model_config.debug = false;

        let recognizer = sherpa_onnx::OfflineRecognizer::create(&cfg)
            .ok_or_else(|| Error::Model("Qwen3-ASR (sherpa-onnx) create failed".to_string()))?;

        tracing::info!("[stt] Qwen3-ASR ready (provider=cpu, num_threads={num_threads})");
        Ok(Self { recognizer })
    }

    /// Transcribe 16 kHz mono f32 audio into text.
    pub fn transcribe(&self, samples_16k: &[f32]) -> Result<String> {
        if samples_16k.is_empty() {
            return Err(Error::Empty);
        }
        let stream = self.recognizer.create_stream();
        stream.accept_waveform(16_000, samples_16k);
        self.recognizer.decode(&stream);
        let result = stream
            .get_result()
            .ok_or_else(|| Error::Inference("no Qwen3-ASR result".to_string()))?;
        let text = result.text.trim().to_string();
        if text.is_empty() {
            tracing::warn!(
                "[stt] empty transcript (len={} samples, {:.2}s) lang={:?}",
                samples_16k.len(),
                samples_16k.len() as f32 / 16000.0,
                result.lang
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

    fn name(&self) -> &str {
        "Qwen3-ASR (sherpa-onnx int8)"
    }
}

/// Intra-op thread count for the onnxruntime session — same policy as the TTS
/// backend (parallelize across cores, capped, never below 1).
fn resolve_num_threads() -> i32 {
    let avail = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (avail.min(8).max(1)) as i32
}
