//! Qwen3-ASR streaming speech-to-text backend (Candle / Metal).
//!
//! Uses the `qwen3-asr` crate (Candle-based) for native Rust inference with
//! Metal (macOS), CUDA (Linux), or CPU fallback. Supports both one-shot
//! transcription and true streaming (feed_audio / finish_streaming).
//!
//! Model format: safetensors. The model directory must contain:
//!   * `config.json`
//!   * `model.safetensors` (or sharded: `model.safetensors.index.json` + shards)
//!   * `tokenizer.json` — auto-built from `vocab.json` + `merges.txt` +
//!     `tokenizer_config.json` if not already present.
//!
//! Download: `huggingface-cli download Qwen/Qwen3-ASR-0.6B --local-dir <dir>`

use std::path::Path;
use std::sync::Arc;

use crate::{Error, Result, Stt, SttStream};

pub struct QwenStt {
    engine: Arc<qwen3_asr::AsrInference>,
}

impl QwenStt {
    pub fn load(model_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = model_dir.as_ref();
        tracing::info!(
            "[stt] loading Qwen3-ASR (qwen3-asr-rs / Candle) from {}",
            dir.display()
        );

        ensure_tokenizer_json(dir)?;

        let device = qwen3_asr::best_device();
        let engine = qwen3_asr::AsrInference::load(dir, device)
            .map_err(|e| Error::Model(format!("Qwen3-ASR load failed: {e}")))?;

        tracing::info!("[stt] Qwen3-ASR ready (Candle)");
        Ok(Self {
            engine: Arc::new(engine),
        })
    }

    pub fn transcribe(&self, samples_16k: &[f32]) -> Result<String> {
        if samples_16k.is_empty() {
            return Err(Error::Empty);
        }
        let result = self
            .engine
            .transcribe_samples(samples_16k, qwen3_asr::TranscribeOptions::default())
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
        let state = self
            .engine
            .init_streaming(qwen3_asr::StreamingOptions::default().with_chunk_size_sec(1.0));
        Ok(Box::new(QwenSttStream {
            engine: Arc::clone(&self.engine),
            state,
        }))
    }

    fn name(&self) -> &str {
        "Qwen3-ASR (Candle)"
    }
}

struct QwenSttStream {
    engine: Arc<qwen3_asr::AsrInference>,
    state: qwen3_asr::StreamingState,
}

impl SttStream for QwenSttStream {
    fn feed_audio(&mut self, samples_16k: &[f32]) -> Result<Option<String>> {
        match self
            .engine
            .feed_audio(&mut self.state, samples_16k)
            .map_err(|e| Error::Inference(e.to_string()))?
        {
            Some(result) => Ok(Some(result.text)),
            None => Ok(None),
        }
    }

    fn finish_streaming(&mut self) -> Result<String> {
        let result = self
            .engine
            .finish_streaming(&mut self.state)
            .map_err(|e| Error::Inference(e.to_string()))?;
        let text = result.text.trim().to_string();
        if text.is_empty() {
            return Err(Error::Empty);
        }
        Ok(text)
    }
}

/// If `tokenizer.json` is missing but `vocab.json`, `merges.txt`, and
/// `tokenizer_config.json` are present, build `tokenizer.json` from them.
fn ensure_tokenizer_json(dir: &Path) -> Result<()> {
    let tok_json = dir.join("tokenizer.json");
    if tok_json.exists() {
        return Ok(());
    }

    let vocab_path = dir.join("vocab.json");
    let merges_path = dir.join("merges.txt");
    let tok_cfg_path = dir.join("tokenizer_config.json");

    if !(vocab_path.exists() && merges_path.exists() && tok_cfg_path.exists()) {
        return Err(Error::Model(format!(
            "tokenizer.json not found in {} and no vocab.json/merges.txt to build it from",
            dir.display()
        )));
    }

    tracing::info!("[stt] building tokenizer.json from vocab.json + merges.txt");

    let vocab = std::fs::read_to_string(&vocab_path)
        .map_err(|e| Error::Model(format!("read vocab.json: {e}")))?;
    let merges = std::fs::read_to_string(&merges_path)
        .map_err(|e| Error::Model(format!("read merges.txt: {e}")))?;
    let tok_config = std::fs::read_to_string(&tok_cfg_path)
        .map_err(|e| Error::Model(format!("read tokenizer_config.json: {e}")))?;

    let vocab_val: serde_json::Value =
        serde_json::from_str(&vocab).map_err(|e| Error::Model(format!("parse vocab.json: {e}")))?;
    let merges_vec: Vec<&str> = merges
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .collect();

    let tok_cfg: serde_json::Value = serde_json::from_str(&tok_config)
        .map_err(|e| Error::Model(format!("parse tokenizer_config: {e}")))?;

    let mut added_tokens: Vec<serde_json::Value> = Vec::new();
    if let Some(decoder_map) = tok_cfg["added_tokens_decoder"].as_object() {
        let mut entries: Vec<(u64, &serde_json::Value)> = decoder_map
            .iter()
            .filter_map(|(k, v)| k.parse::<u64>().ok().map(|id| (id, v)))
            .collect();
        entries.sort_by_key(|(id, _)| *id);
        for (id, v) in &entries {
            added_tokens.push(serde_json::json!({
                "id": id,
                "content": v["content"],
                "single_word": false,
                "lstrip": false,
                "rstrip": false,
                "normalized": false,
                "special": v["special"]
            }));
        }
    }

    let tokenizer_json = serde_json::json!({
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

    let bytes = serde_json::to_vec(&tokenizer_json)
        .map_err(|e| Error::Model(format!("serialize tokenizer.json: {e}")))?;
    std::fs::write(&tok_json, &bytes)
        .map_err(|e| Error::Model(format!("write tokenizer.json: {e}")))?;

    tracing::info!("[stt] tokenizer.json built successfully");
    Ok(())
}
