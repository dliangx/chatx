//! Qwen3-ASR (Candle) speech-to-text backend.
//!
//! Enabled with the `stt` feature. Runs the Qwen3-ASR model (0.6B / 1.7B)
//! fully on-device — no network — so transcribed speech never leaves the
//! machine.
//!
//! Thread-confined: the engine holds GPU-resident state, so it is owned by a
//! single thread (the voice loop) and used from there. The underlying
//! `qwen3_asr::AsrInference` is `Send + Sync` (it guards its inner state with a
//! `Mutex`), so holding it behind `&self` on one thread is fine.
//!
//! Input contract: **16 kHz mono f32 in `[-1, 1]`** (see [`crate::to_16k_mono_f32`]).
//!
//! ## Tokenizer reconstruction
//!
//! The Qwen3-ASR Hugging Face repo ships `vocab.json` + `merges.txt` +
//! `tokenizer_config.json` but **not** `tokenizer.json`, which is what the
//! `tokenizers` crate needs. The upstream `hub` path reconstructs it; since we
//! download the files through the app's own manager (not the `hub` feature),
//! [`QwenStt::load`] does the same reconstruction on demand so a plain model
//! directory works regardless of how the files arrived.

use std::path::Path;

use crate::{Error, Result, Stt};

pub struct QwenStt {
    engine: qwen3_asr::AsrInference,
}

impl QwenStt {
    /// Load Qwen3-ASR from `model_dir` (must contain `config.json`,
    /// `model.safetensors`, and the tokenizer parts — see the module docs).
    pub fn load(model_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = model_dir.as_ref();
        ensure_tokenizer(dir)?;
        let device = crate::best_device();
        tracing::info!("[stt] loading Qwen3-ASR from {}", dir.display());
        let engine = qwen3_asr::AsrInference::load(dir, device)
            .map_err(|e| Error::Model(format!("load Qwen3-ASR: {e}")))?;
        tracing::info!("[stt] Qwen3-ASR ready");
        Ok(Self { engine })
    }

    /// Transcribe 16 kHz mono f32 audio into text.
    pub fn transcribe(&self, samples_16k: &[f32]) -> Result<String> {
        if samples_16k.is_empty() {
            return Err(Error::Empty);
        }
        let opts = qwen3_asr::TranscribeOptions::default();
        let res = self
            .engine
            .transcribe_samples(samples_16k, opts)
            .map_err(|e| Error::Inference(e.to_string()))?;
        let text = res.text.trim().to_string();
        if text.is_empty() {
            tracing::warn!(
                "[stt] empty transcript (len={} samples, {:.2}s) raw_output={:?} language={:?}",
                samples_16k.len(),
                samples_16k.len() as f32 / 16000.0,
                res.raw_output,
                res.language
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
        "Qwen3-ASR"
    }
}

/// Ensure `model_dir/tokenizer.json` exists, reconstructing it from
/// `vocab.json` + `merges.txt` + `tokenizer_config.json` when missing (the
/// upstream Qwen3-ASR repo layout). No-op when a tokenizer is already present.
fn ensure_tokenizer(dir: &Path) -> Result<()> {
    use serde_json::json;

    let tok = dir.join("tokenizer.json");
    if tok.exists() {
        return Ok(());
    }

    let vocab = dir.join("vocab.json");
    let merges = dir.join("merges.txt");
    let tok_cfg = dir.join("tokenizer_config.json");
    if !(vocab.exists() && merges.exists() && tok_cfg.exists()) {
        return Err(Error::Model(format!(
            "missing tokenizer files in {} (need tokenizer.json, or vocab.json + \
             merges.txt + tokenizer_config.json)",
            dir.display()
        )));
    }

    let vocab_s = std::fs::read_to_string(&vocab).map_err(|e| Error::Model(e.to_string()))?;
    let merges_s = std::fs::read_to_string(&merges).map_err(|e| Error::Model(e.to_string()))?;
    let cfg_s = std::fs::read_to_string(&tok_cfg).map_err(|e| Error::Model(e.to_string()))?;

    let vocab_val: serde_json::Value =
        serde_json::from_str(&vocab_s).map_err(|e| Error::Model(format!("vocab.json: {e}")))?;
    let merges_vec: Vec<String> = merges_s
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| l.to_string())
        .collect();

    let cfg: serde_json::Value =
        serde_json::from_str(&cfg_s).map_err(|e| Error::Model(format!("tokenizer_config: {e}")))?;
    let mut added_tokens = Vec::new();
    if let Some(decoder_map) = cfg.get("added_tokens_decoder").and_then(|v| v.as_object()) {
        let mut entries: Vec<(u64, &serde_json::Value)> = decoder_map
            .iter()
            .filter_map(|(k, v)| k.parse::<u64>().ok().map(|id| (id, v)))
            .collect();
        entries.sort_by_key(|(id, _)| *id);
        for (id, v) in entries {
            added_tokens.push(json!({
                "id": id,
                "content": v.get("content").cloned().unwrap_or(json!("")),
                "single_word": false,
                "lstrip": false,
                "rstrip": false,
                "normalized": false,
                "special": v.get("special").cloned().unwrap_or(json!(false))
            }));
        }
    }

    let tokenizer_json = json!({
        "version": "1.0",
        "truncation": null,
        "padding": null,
        "added_tokens": added_tokens,
        "normalizer": {"type": "NFC"},
        "pre_tokenizer": {
            "type": "Sequence",
            "pretokenizers": [
                {
                    "type": "Split",
                    "pattern": {"Regex": "(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\\r\\n\\p{L}\\p{N}]?\\p{L}+|\\p{N}| ?[^\\s\\p{L}\\p{N}]+[\\r\\n]*|\\s*[\\r\\n]+|\\s+(?!\\S)|\\s+"},
                    "behavior": "Isolated",
                    "invert": false
                },
                {
                    "type": "ByteLevel",
                    "add_prefix_space": false,
                    "trim_offsets": false,
                    "use_regex": false
                }
            ]
        },
        "post_processor": {
            "type": "ByteLevel",
            "add_prefix_space": false,
            "trim_offsets": false,
            "use_regex": false
        },
        "decoder": {
            "type": "ByteLevel",
            "add_prefix_space": false,
            "trim_offsets": false,
            "use_regex": false
        },
        "model": {
            "type": "BPE",
            "dropout": null,
            "unk_token": null,
            "continuing_subword_prefix": "",
            "end_of_word_suffix": "",
            "fuse_unk": false,
            "byte_fallback": false,
            "ignore_merges": false,
            "vocab": vocab_val,
            "merges": merges_vec
        }
    });

    std::fs::write(&tok, tokenizer_json.to_string())
        .map_err(|e| Error::Model(format!("write tokenizer.json: {e}")))?;
    tracing::debug!("[stt] reconstructed tokenizer.json at {}", tok.display());
    Ok(())
}
