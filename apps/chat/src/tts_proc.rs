//! In-process Matcha TTS (sherpa-onnx) + a small client API.
//!
//! A single **Matcha** engine (non-autoregressive, ~25× faster than the
//! autoregressive Kokoro model it replaced) is loaded **once** and held
//! process-wide in a static; each synthesis call runs against that shared
//! engine. Synthesis is serialized by a dedicated lock so concurrent callers
//! (the live voice loop and the typed-reply path) get the same one-at-a-time,
//! ordered behavior the old separate-server model provided.
//!
//! Why in-process (not a separate `chatx-tts` binary + Unix socket):
//!   * `std::os::unix` doesn't exist on Windows;
//!   * iOS / Android apps are sandboxed to a **single** process.
//! An in-process engine works uniformly on all five platforms.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

// ── Global enabled flag ──────────────────────────────────────────────────────

static TTS_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn tts_enabled() -> bool {
    TTS_ENABLED.load(Ordering::SeqCst)
}

pub fn tts_set_enabled(v: bool) {
    TTS_ENABLED.store(v, Ordering::SeqCst);
}

// ── Shared engine + serialization ────────────────────────────────────────────

/// The Matcha engine. Lazy: created on first use by [`matcha_engine`] if its
/// files are present.
static MATCHA_ENGINE: Mutex<Option<Arc<voice::tts::MatchaTts>>> = Mutex::new(None);

/// The resolved TTS model root directory (set by [`tts_start`]).
static TTS_DIR: Mutex<Option<String>> = Mutex::new(None);

/// Serializes synthesis so calls run one at a time. Separate from the engine
/// lock so a long in-flight synth doesn't block `tts_start`/`tts_stop`.
static TTS_LOCK: Mutex<()> = Mutex::new(());

/// Matcha engine for the current model dir (lazily loaded, cached). `None` if
/// its files aren't present (e.g. not downloaded).
fn matcha_engine() -> Option<Arc<voice::tts::MatchaTts>> {
    if let Some(e) = MATCHA_ENGINE.lock().unwrap().clone() {
        return Some(e);
    }
    let dir = TTS_DIR.lock().unwrap().clone()?;
    let root = std::path::Path::new(&dir);
    // Try the zh-en (bilingual) layout first, then the baker-zh layout.
    for sub in ["matcha_zh_en", "matcha"] {
        let matcha_dir = root.join(sub);
        if matcha_dir.join("model-steps-3.onnx").exists() {
            if let Ok(tts) = voice::tts::MatchaTts::load(&matcha_dir) {
                let arc = Arc::new(tts);
                *MATCHA_ENGINE.lock().unwrap() = Some(arc.clone());
                tracing::info!(
                    "[tts-proc] Matcha engine ready ({})",
                    matcha_dir.display()
                );
                return Some(arc);
            }
        }
    }
    None
}

/// Synthesize one sentence and return audio as [`voice::SynthAudio`].
///
/// Matcha is the only TTS engine. Blocks until synthesis finishes (~0.1–0.5 s
/// for a short sentence).
pub fn tts_synth(text: &str) -> Result<voice::SynthAudio, String> {
    let _serial = TTS_LOCK.lock().unwrap();

    match matcha_engine() {
        Some(engine) => engine
            .synth(text)
            .map_err(|e| format!("TTS synth (Matcha) failed: {e}")),
        None => Err("TTS engine not loaded (call tts_start first)".into()),
    }
}

/// Remember the model dir for the lazily-loaded engine. Non-blocking (the
/// engine itself is loaded on first use, not here). Idempotent.
///
/// `model_dir` is the TTS model **root** (the catalog's `<org>--<repo>` dir).
/// Matcha files live under `<model_dir>/matcha_zh_en/` or `<model_dir>/matcha/`.
/// Call this off the UI thread; `lib.rs` already does.
pub fn tts_start(model_dir: &str, lang: &str) -> Result<(), String> {
    *TTS_DIR.lock().unwrap() = Some(model_dir.to_string());
    TTS_ENABLED.store(true, Ordering::SeqCst);
    tracing::info!(
        "[tts-proc] TTS configured (dir={model_dir}, lang={lang}; engine loads on first use)"
    );
    Ok(())
}

/// Drop the shared engine (no-op if not loaded). Frees the onnxruntime session
/// and weights so nothing lingers after the app exits.
pub fn tts_stop() {
    *MATCHA_ENGINE.lock().unwrap() = None;
    TTS_ENABLED.store(false, Ordering::SeqCst);
    tracing::info!("[tts-proc] TTS engine stopped");
}
