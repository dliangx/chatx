//! Qwen3-TTS (Candle) text-to-speech backend.
//!
//! Enabled with the `tts` feature. Runs the Qwen3-TTS model on-device (Metal
//! / CUDA / CPU) and returns linear f32 audio at the engine's sample rate
//! (typically 24 kHz).
//!
//! Uses the **custom-voice** path (`generate_custom_voice_from_text`) with a
//! model-defined speaker + language. Qwen3-TTS-…-CustomVoice models ship a
//! fixed speaker set in `config.json`; we default to `"default"` and the
//! `language` is chosen by the caller (see [`QwenTts::synthesize_with`]).
//!
//! Thread-confined like the STT backend.

use std::path::Path;

use crate::{Error, Result, SynthAudio, Tts};

/// The speaker name requested when not overridden. Qwen3-TTS CustomVoice
/// models define their own speaker set in `config.json` (`talker_config.spk_id`);
/// Qwen3-TTS-12Hz-…-CustomVoice ships `vivian`, `serena`, `ryan`, `aiden`,
/// `dylan`, `sohee`, `ono_anna`, `uncle_fu`, `eric`. `"vivian"` is the
/// neutral default (the same one the upstream docs use in their examples).
const DEFAULT_SPEAKER: &str = "vivian";
/// Language for synthesis. Qwen3-TTS accepts e.g. `"english"`, `"chinese"`.
const DEFAULT_LANGUAGE: &str = "chinese";

pub struct QwenTts {
    model: qwen_tts::model::Model,
}

impl QwenTts {
    /// Load Qwen3-TTS from `model_dir` (must contain `config.json`,
    /// `model.safetensors`, the `speech_tokenizer/` weights, and the text
    /// tokenizer — `vocab.json`+`merges.txt` or `tokenizer.json`).
    pub fn load(model_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = model_dir.as_ref();
        tracing::info!("[tts] loading Qwen3-TTS from {}", dir.display());
        let loader = qwen_tts::model::loader::ModelLoader::from_local_dir(dir)
            .map_err(|e| Error::Model(format!("ModelLoader::from_local_dir: {e}")))?;
        let device = crate::best_device();
        let cfg = qwen_tts::model::loader::LoaderConfig::default();
        let model = loader
            .load_tts_model(&device, &cfg)
            .map_err(|e| Error::Model(format!("load_tts_model: {e}")))?;
        tracing::info!("[tts] Qwen3-TTS ready");
        Ok(Self { model })
    }

        /// Synthesize with an explicit speaker + language.
    pub fn synthesize_with(&self, text: &str, speaker: &str, language: &str) -> Result<SynthAudio> {
        self.model
            .generate_custom_voice_from_text(text, speaker, language, None, None)
            .map_err(|e| Error::Inference(e.to_string()))
            .and_then(Self::tensor_to_audio)
    }

    /// Synthesize using the default speaker, auto-detecting the language from
    /// the text (CJK → `"chinese"`, otherwise `"english"`).
    pub fn synthesize_auto(&self, text: &str) -> Result<SynthAudio> {
        self.synthesize_with(text, DEFAULT_SPEAKER, guess_language(text))
    }

    /// Synthesize using the default speaker + language.
    pub fn synthesize(&self, text: &str) -> Result<SynthAudio> {
        self.synthesize_auto(text)
    }

    /// Convert the engine's output `Tensor` (f32 waveform) to [`SynthAudio`].
    fn tensor_to_audio(res: qwen_tts::model::types::GenerationResult) -> Result<SynthAudio> {
        let sr = res.sample_rate as u32;
        let t = res.audio;
        // Flatten (handles both `(samples,)` and `(1, samples)`).
        let t = t.flatten_all().map_err(|e| Error::Inference(e.to_string()))?;
        let samples = t
            .to_vec1::<f32>()
            .map_err(|e| Error::Inference(format!("tensor->f32: {e}")))?;
        if samples.is_empty() {
            return Err(Error::Empty);
        }
        Ok(SynthAudio { samples, sample_rate: sr })
    }
}

impl Tts for QwenTts {
    fn synthesize(&self, text: &str) -> Result<SynthAudio> {
        // Route through the explicit-speaker path with an auto-detected
        // language (avoids recursing into the inherent `synthesize`).
        self.synthesize_with(text, DEFAULT_SPEAKER, guess_language(text))
    }

    fn name(&self) -> &str {
        "Qwen3-TTS"
    }
}

/// Pick a TTS language from the text: CJK (Chinese/Japanese/Korean) → the
/// matching language, otherwise a default. Qwen3-TTS accepts `"chinese"`,
/// `"english"`, `"japanese"`, `"korean"`, etc.
fn guess_language(text: &str) -> &'static str {
    let mut has_cjk = false;
    let mut has_kana = false;
    for c in text.chars() {
        let cp = c as u32;
        // CJK Unified + Extension A (Chinese).
        if (0x4E00..=0x9FFF).contains(&cp) || (0x3400..=0x4DBF).contains(&cp) {
            has_cjk = true;
        }
        // Hiragana + Katakana (Japanese).
        if (0x3040..=0x30FF).contains(&cp) {
            has_kana = true;
        }
    }
    if has_kana {
        "japanese"
    } else if has_cjk {
        "chinese"
    } else {
        DEFAULT_LANGUAGE
    }
}
