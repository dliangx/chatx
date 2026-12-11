//! Matcha text-to-speech backend (sherpa-onnx).
//!
//! Enabled with the `tts` feature. Matcha is a **non-autoregressive** two-stage
//! TTS: an acoustic model produces a mel spectrogram, then a Vocos vocoder
//! renders the waveform. This is ~25× faster than the autoregressive Kokoro
//! model it replaced.
//!
//! `sherpa-onnx` links against prebuilt sherpa-onnx / onnxruntime binaries, so
//! no C/C++ source build is needed. The engine is `Send + Sync`.
//!
//! Two known single-speaker builds (both female):
//!   * **baker-zh** (`matcha-icefall-zh-baker`) — 22.05 kHz, jieba `dict/`
//!   * **zh-en** (`matcha-icefall-zh-en`) — 16 kHz, lexicon-only front-end
//!
//! The loader auto-detects the layout (vocoder rate, FST names, dict presence).

use std::sync::atomic::{AtomicBool, Ordering};

use std::path::Path;

use crate::{Error, Result, SynthAudio, Tts};

/// Synthesis speed multiplier (1.0 = natural pace).
const DEFAULT_SPEED: f32 = 1.0;

/// Process-wide "cancel the in-flight Matcha synthesis" flag (barge-in). A
/// global because the progress callback must be a free `fn` (no captures);
/// the app flips it via [`cancel_matcha_synth`] / [`reset_matcha_synth`].
static MATCHA_SYNTH_CANCEL: AtomicBool = AtomicBool::new(false);

/// Request cancellation of any in-flight Matcha synthesis (barge-in).
/// Non-blocking; takes effect at the next generation checkpoint.
pub fn cancel_matcha_synth() {
    MATCHA_SYNTH_CANCEL.store(true, Ordering::SeqCst);
}

/// Clear the cancel flag before starting a fresh synthesis.
pub fn reset_matcha_synth() {
    MATCHA_SYNTH_CANCEL.store(false, Ordering::SeqCst);
}

/// No-op progress callback. A free `fn` (not a closure) so it satisfies the
/// higher-ranked `for<'a> FnMut(&'a [f32], f32) -> bool` bound the engine
/// requires.
fn ignore_progress(_samples: &[f32], _progress: f32) -> bool {
    true
}

/// Progress callback that aborts generation when the barge-in flag is set.
/// Like [`ignore_progress`] it is a free `fn` (higher-ranked), reading the
/// shared [`MATCHA_SYNTH_CANCEL`] global.
fn synth_cancel_cb(_samples: &[f32], _progress: f32) -> bool {
    !MATCHA_SYNTH_CANCEL.load(Ordering::Relaxed)
}

/// Intra-op thread count for the onnxruntime session.
fn resolve_num_threads() -> i32 {
    let avail = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (avail.max(1)) as i32
}

/// Best onnxruntime execution provider for the current platform (GPU).
///
/// The `sherpa-onnx` prebuilt onnxruntime bundles a GPU EP per platform
/// (CoreML on Apple, DirectML on Windows, CUDA on Linux). `None` = let
/// onnxruntime use its CPU default. The chosen provider is passed as the
/// onnxruntime `provider`; ops the EP can't run silently fall back to CPU
/// (onnxruntime default), so setting it is always safe.
fn best_tts_provider() -> Option<&'static str> {
    if cfg!(any(target_os = "macos", target_os = "ios")) {
        Some("CoreML")
    } else if cfg!(target_os = "windows") {
        Some("Dml")
    } else if cfg!(target_os = "linux") {
        Some("CUDA")
    } else {
        None
    }
}

/// Matcha Chinese/bilingual text-to-speech backend, via sherpa-onnx.
///
/// `model_dir` must contain:
///   `model-steps-3.onnx`   (acoustic model — required)
///   `vocos-16khz-univ.onnx` or `vocos-22khz-univ.onnx` (vocoder — required)
///   `lexicon.txt`, `tokens.txt`
///   `phone.fst`, `date.fst`, `number.fst` (or `*-zh.fst` variants)
///   `dict/` (jieba — optional, for baker-zh)
pub struct MatchaTts {
    tts: sherpa_onnx::OfflineTts,
}

impl MatchaTts {
    /// Load a Matcha model from `model_dir`, auto-detecting the layout
    /// (baker-zh vs zh-en) by which files exist on disk.
    pub fn load(model_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = model_dir.as_ref();

        // Try the GPU execution provider first (CoreML / DML / CUDA per
        // platform); if onnxruntime can't create the session with it (EP not
        // in the prebuilt, no driver, etc.), retry once on the CPU provider
        // so TTS always comes up when the model files are valid.
        if let Some(gpu) = best_tts_provider() {
            match Self::load_with_provider(dir, gpu) {
                Ok(tts) => return Ok(tts),
                Err(e) => tracing::warn!(
                    "[tts] Matcha GPU load failed ({e}); retrying on CPU"
                ),
            }
        }
        Self::load_with_provider(dir, "CPU")
    }

    fn load_with_provider(dir: &Path, provider: &str) -> Result<Self> {
        let has = |p: &str| dir.join(p).exists();
        let f = |p: &str| dir.join(p).to_string_lossy().into_owned();

        if !has("model-steps-3.onnx") {
            return Err(Error::Model(format!(
                "Matcha acoustic model not found in {}",
                dir.display()
            )));
        }

        let vocoder = ["vocos-16khz-univ.onnx", "vocos-22khz-univ.onnx"]
            .iter()
            .find(|v| has(v))
            .map(|v| f(v))
            .ok_or_else(|| {
                Error::Model(format!(
                    "no Vocos vocoder in {}",
                    dir.display()
                ))
            })?;

        let mut rule_fsts: Vec<String> = Vec::new();
        for (ph, da, nu) in [
            ("phone.fst", "date.fst", "number.fst"),
            ("phone-zh.fst", "date-zh.fst", "number-zh.fst"),
        ] {
            if has(ph) && has(da) && has(nu) {
                rule_fsts.push(f(ph));
                rule_fsts.push(f(da));
                rule_fsts.push(f(nu));
                break;
            }
        }

        let has_dict = has("dict");
        let dict_dir = if has_dict { Some(f("dict")) } else { None };

        // Collect every lexicon that exists, in the model dir and its parent
        // (the app keeps the shared English lexicon one level up). v2.0.3's
        // `InitLexicon` splits the `lexicon` field on ',' and loads each file,
        // so passing a comma-joined list loads Chinese (space-format pinyin →
        // `lexicon_str_`) and English (`word || IPA phones` → `lexicon_`) into
        // one model; `TokenizeFromLexiconStr` then serves CJK from the pinyin
        // map and English words from the IPA map.
        let mut lexicons: Vec<String> = Vec::new();
        let add_lex = |out: &mut Vec<String>, d: &Path| {
            for name in ["lexicon.txt", "lexicon-en-us.txt"] {
                let p = d.join(name);
                let s = p.to_string_lossy().into_owned();
                if p.exists() && !out.iter().any(|x| x == &s) {
                    out.push(s);
                }
            }
        };
        add_lex(&mut lexicons, dir);
        if let Some(parent) = dir.parent() {
            add_lex(&mut lexicons, parent);
        }
        let lexicon = if lexicons.is_empty() {
            return Err(Error::Model(format!(
                "no lexicon.txt (or lexicon-en-us.txt) found in {} or its parent",
                dir.display()
            )));
        } else {
            lexicons.join(",")
        };

        let cfg = sherpa_onnx::OfflineTtsConfig {
            model: sherpa_onnx::OfflineTtsModelConfig {
                matcha: sherpa_onnx::OfflineTtsMatchaModelConfig {
                    acoustic_model: Some(f("model-steps-3.onnx")),
                    vocoder: Some(vocoder.clone()),
                    lexicon: Some(lexicon.clone()),
                    tokens: Some(f("tokens.txt")),
                    dict_dir,
                    noise_scale: 0.667,
                    length_scale: 1.0,
                    ..Default::default()
                },
                num_threads: resolve_num_threads(),
                debug: false,
                provider: Some(provider.to_string()),
                ..Default::default()
            },
            rule_fsts: (!rule_fsts.is_empty()).then(|| rule_fsts.join(",")),
            ..Default::default()
        };

        tracing::info!(
            "[tts] loading Matcha TTS from {} (vocoder={}, {} rule FST, {} lexicon, dict={}, provider={})",
            dir.display(),
            vocoder,
            rule_fsts.len(),
            lexicons.len(),
            if has_dict { "jieba" } else { "none" },
            provider
        );
        let tts = sherpa_onnx::OfflineTts::create(&cfg).ok_or_else(|| {
            Error::Model(format!("Matcha TTS create failed (provider={provider})"))
        })?;
        tracing::info!(
            "[tts] Matcha TTS ready: {} Hz, {} speaker(s)",
            tts.sample_rate(),
            tts.num_speakers()
        );
        Ok(Self { tts })
    }

    pub fn synth(&self, text: &str) -> Result<SynthAudio> {
        let cfg = sherpa_onnx::GenerationConfig {
            sid: 0,
            speed: DEFAULT_SPEED,
            ..Default::default()
        };
        let audio = self
            .tts
            .generate_with_config(text, &cfg, Some(ignore_progress))
            .ok_or_else(|| Error::Inference("Matcha generate failed".to_string()))?;

        let samples = audio.samples().to_vec();
        if samples.is_empty() {
            return Err(Error::Empty);
        }
        Ok(SynthAudio {
            samples,
            sample_rate: (audio.sample_rate().max(1)) as u32,
        })
    }

    /// Synthesize with barge-in support. The progress callback
    /// ([`synth_cancel_cb`]) checks the process-wide [`MATCHA_SYNTH_CANCEL`]
    /// flag and returns `false` to stop generation at the next checkpoint
    /// when it is set (see [`cancel_matcha_synth`]). Call
    /// [`reset_matcha_synth`] before starting so a prior barge-in doesn't
    /// abort this run.
    pub fn synth_with_cancel(&self, text: &str) -> Result<SynthAudio> {
        let cfg = sherpa_onnx::GenerationConfig {
            sid: 0,
            speed: DEFAULT_SPEED,
            ..Default::default()
        };
        let audio = self
            .tts
            .generate_with_config(text, &cfg, Some(synth_cancel_cb))
            .ok_or_else(|| Error::Inference("Matcha generate failed or cancelled".to_string()))?;
        let samples = audio.samples().to_vec();
        if samples.is_empty() {
            return Err(Error::Empty);
        }
        Ok(SynthAudio {
            samples,
            sample_rate: (audio.sample_rate().max(1)) as u32,
        })
    }
}

impl Tts for MatchaTts {
    fn synthesize(&self, text: &str) -> Result<SynthAudio> {
        self.synth(text)
    }

    fn name(&self) -> &str {
        "Matcha (sherpa-onnx)"
    }
}
