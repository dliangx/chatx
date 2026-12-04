//! Kokoro multilingual (zh+en) int8 text-to-speech backend, via sherpa-onnx.
//!
//! Enabled with the `tts` feature. Loads a **Kokoro int8** model (a single
//! VITS-family acoustic model, no separate vocoder or g2p frontend — text in,
//! waveform out) and synthesizes non-autoregressively, which is far faster
//! than the previous autoregressive Qwen3-TTS.
//!
//! `sherpa-onnx` links against prebuilt sherpa-onnx / onnxruntime binaries, so
//! no C/C++ source build is needed on the host. The engine is `Send + Sync`;
//! the voice app still owns a single instance on a dedicated thread.
//!
//! Input: arbitrary text (Chinese, English, or mixed — the bundled lexicons
//! handle both in one call). Output: linear f32 audio at the engine's sample
//! rate (Kokoro ships 24 kHz).
//!
//! The model directory (resolved by the app from its download catalog) must
//! contain:
//!   `model.int8.onnx`, `voices.bin`, `tokens.txt`,
//!   `lexicon-us-en.txt`, `lexicon-zh.txt`.
//!
//! Speaker selection: the voice is chosen from the app's language setting —
//! a Chinese code routes to a Mandarin voice (`zm_yunjian`, sid 49), otherwise
//! an English voice (`af_alloy`, sid 0). See [`KokoroTts::with_language`].

use std::path::Path;

use crate::{Error, Result, SynthAudio, Tts};

/// Kokoro multi-lang ships 54 voices; `sid` is a 0-based index into
/// `voices.bin` in file order. The voice set is a mix of English (af_/am_/
/// bf_/bm_/ef_/em_/ff_/if_) and Chinese (zf_/zm_) voices. We pick a
/// language-appropriate speaker:
///   * sid 0  = `af_alloy` (American English, female)
///   * sid 49 = `zm_yunjian` (Mandarin Chinese, male)
const SID_ENGLISH: i32 = 0;
const SID_CHINESE: i32 = 49;
/// Synthesis speed multiplier (1.0 = natural pace).
const DEFAULT_SPEED: f32 = 1.0;

/// No-op progress callback. A free `fn` (not a closure) so it satisfies the
/// higher-ranked `for<'a> FnMut(&'a [f32], f32) -> bool` bound the engine
/// requires.
fn ignore_progress(_samples: &[f32], _progress: f32) -> bool {
    true
}

/// Map a language code to the matching speaker index. Any Chinese code
/// (`"zh"`, `"zh_CN"`, `"zh-CN"`, `"zh-cn"`) selects the Mandarin voice;
/// everything else (including an empty / unknown code) falls back to English,
/// matching the app's "no language → English" convention.
fn speaker_for_lang(lang: &str) -> i32 {
    let l = lang.trim().to_ascii_lowercase();
    if l == "zh" || l == "zh_cn" || l == "zh-cn" || l.starts_with("zh") {
        SID_CHINESE
    } else {
        SID_ENGLISH
    }
}

/// Intra-op thread count for the onnxruntime session. Kokoro is a
/// non-autoregressive VITS model, so a single sentence's forward pass benefits
/// from parallelizing its ops across cores. Use all available parallelism but
/// cap it (diminishing returns past a handful of threads, and we don't want to
/// oversubscribe a many-core box); never go below 1.
fn resolve_num_threads() -> i32 {
    let avail = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (avail.min(8).max(1)) as i32
}

pub struct KokoroTts {
    tts: sherpa_onnx::OfflineTts,
    /// The speaker index, derived from the language code at construction time
    /// (see [`KokoroTts::with_language`]).
    sid: i32,
}

impl KokoroTts {
    /// Load the Kokoro int8 model from `model_dir` for a specific language
    /// code (`"zh"` / `"zh_CN"` / `"en"` / …). A Chinese code selects the
    /// Mandarin voice; anything else (including an empty / unknown code)
    /// selects English. The speaker is fixed for the engine's lifetime.
    pub fn with_language(model_dir: impl AsRef<Path>, lang: &str) -> Result<Self> {
        let sid = speaker_for_lang(lang);
        let dir = model_dir.as_ref();
        let model = dir.join("model.int8.onnx");
        let voices = dir.join("voices.bin");
        let tokens = dir.join("tokens.txt");
        // Two lexicons (English + Chinese) joined with a comma, exactly as the
        // sherpa-onnx `kokoro_tts_zh_en_lexicon` reference does.
        let lexicon = format!(
            "{},{}",
            dir.join("lexicon-us-en.txt").display(),
            dir.join("lexicon-zh.txt").display()
        );

        tracing::info!(
            "[tts] loading Kokoro int8 TTS from {} (lang={lang}, sid={sid})",
            dir.display()
        );
        let kokoro_cfg = sherpa_onnx::OfflineTtsKokoroModelConfig {
            model: Some(model.to_string_lossy().into_owned()),
            voices: Some(voices.to_string_lossy().into_owned()),
            tokens: Some(tokens.to_string_lossy().into_owned()),
            lexicon: Some(lexicon),
            ..Default::default()
        };
        let num_threads = resolve_num_threads();

        // CPU only. CoreML (the Apple GPU/ANE EP) was tried first but is
        // UNRELIABLE for Kokoro: it is faster on some short sentences but
        // slower on others, can fail outright mid-sentence ("Kokoro generate
        // failed"), and produced pathological runtimes on long input (126 s for
        // one ~60-char reply vs. ~15 s on CPU). It offers no dependable win, so
        // stay on CPU and instead parallelize across cores via `num_threads`.
        let cfg = sherpa_onnx::OfflineTtsConfig {
            model: sherpa_onnx::OfflineTtsModelConfig {
                kokoro: kokoro_cfg,
                num_threads,
                debug: false,
                provider: Some("cpu".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let tts = sherpa_onnx::OfflineTts::create(&cfg)
            .ok_or_else(|| Error::Model("Kokoro TTS create failed (cpu)".to_string()))?;

        tracing::info!(
            "[tts] Kokoro TTS ready (provider=cpu, num_threads={num_threads}): {} Hz, {} speakers",
            tts.sample_rate(),
            tts.num_speakers()
        );
        Ok(Self { tts, sid })
    }

    /// Synthesize `text` into linear f32 audio at the engine's sample rate.
    /// The speaker is the one fixed at construction (see
    /// [`KokoroTts::with_language`]).
    pub fn synth(&self, text: &str) -> Result<SynthAudio> {
        let cfg = sherpa_onnx::GenerationConfig {
            sid: self.sid,
            speed: DEFAULT_SPEED,
            ..Default::default()
        };
        let audio = self
            .tts
            .generate_with_config(text, &cfg, Some(ignore_progress))
            .ok_or_else(|| Error::Inference("Kokoro generate failed".to_string()))?;

        let samples = audio.samples().to_vec();
        if samples.is_empty() {
            return Err(Error::Empty);
        }
        let rate = (audio.sample_rate().max(1)) as u32;
        Ok(SynthAudio {
            samples,
            sample_rate: rate,
        })
    }
}

impl Tts for KokoroTts {
    fn synthesize(&self, text: &str) -> Result<SynthAudio> {
        self.synth(text)
    }

    fn name(&self) -> &str {
        "Kokoro-int8 (sherpa-onnx)"
    }
}
