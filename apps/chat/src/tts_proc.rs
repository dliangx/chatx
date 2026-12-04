//! In-process TTS engine (Kokoro / sherpa-onnx) + a small client API.
//!
//! The heavy Kokoro engine (onnxruntime) is loaded **once** and held
//! process-wide in a static; each synthesis call runs against that shared
//! engine. Synthesis is serialized by a dedicated lock so concurrent callers
//! (the live voice loop and the typed-reply path) get the same one-at-a-time,
//! ordered behavior the old separate-server model provided, without ever
//! spawning a second OS process.
//!
//! Why in-process instead of a separate `chatx-tts` binary + Unix socket:
//!   * `std::os::unix` doesn't exist on Windows (the old code didn't compile);
//!   * iOS / Android apps are sandboxed to a **single** process — you cannot
//!     ship a second executable and `exec` it.
//! An in-process engine works uniformly on Windows, macOS, Linux, iOS and
//! Android. (Trade-off: a Kokoro/onnxruntime crash now takes down the app;
//! that isolation only ever mattered on desktop, and mobile never had it.)
//!
//! The [`KokoroTts`] engine is `Send + Sync` and `synth(&self)` is
//! thread-confined-safe, so a single `Arc`-shared instance can serve any
//! thread.

use std::path::Path;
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

/// The process-wide Kokoro engine. `Option` so `tts_start` can (re)load it and
/// `tts_stop` can drop it; `Arc` so a synth call can take a clone out and
/// release the engine lock immediately (letting `tts_start`/`tts_stop` proceed
/// even mid-synthesis).
static TTS_ENGINE: Mutex<Option<Arc<voice::tts::KokoroTts>>> = Mutex::new(None);

/// Serializes synthesis so calls run one at a time (matching the old
/// server's single-connection-at-a-time behavior). Deliberately separate from
/// `TTS_ENGINE` so a long in-flight synth doesn't block `tts_start`/`tts_stop`.
static TTS_LOCK: Mutex<()> = Mutex::new(());

/// Synthesize one sentence on the shared TTS engine and return audio as
/// [`voice::SynthAudio`], or `Err` if the engine isn't loaded yet.
///
/// Blocks until synthesis finishes (typically <2 s for a short sentence).
pub fn tts_synth(text: &str) -> Result<voice::SynthAudio, String> {
    // Grab a handle to the engine, then release the engine lock before the
    // (slow) synth so start/stop aren't wedged behind it.
    let engine = {
        TTS_ENGINE
            .lock()
            .unwrap()
            .clone()
            .ok_or("TTS engine not loaded (call tts_start first)")?
    };
    let _serial = TTS_LOCK.lock().unwrap();
    engine
        .synth(text)
        .map_err(|e| format!("TTS synth failed: {e}"))
}

/// Load the Kokoro TTS engine for `(model_dir, lang)` and hold it
/// process-wide. Non-blocking beyond the one-time model load (~1 s). Idempotent:
/// a second call while already loaded is a no-op.
///
/// Call this off the UI thread (model load is slow); `lib.rs` already does.
pub fn tts_start(model_dir: &str, lang: &str) -> Result<(), String> {
    if TTS_ENGINE.lock().unwrap().is_some() {
        return Ok(()); // already loaded
    }
    let dir = Path::new(model_dir);
    tracing::info!(
        "[tts-proc] loading Kokoro TTS (in-process) from {} (lang={lang})",
        dir.display()
    );
    let tts = voice::tts::KokoroTts::with_language(dir, lang)
        .map_err(|e| format!("load TTS model failed: {e}"))?;
    *TTS_ENGINE.lock().unwrap() = Some(Arc::new(tts));
    TTS_ENABLED.store(true, Ordering::SeqCst);
    tracing::info!("[tts-proc] TTS engine ready");
    Ok(())
}

/// Drop the shared engine (no-op if not loaded). Frees the onnxruntime session
/// and Kokoro weights so nothing lingers after the app exits.
pub fn tts_stop() {
    *TTS_ENGINE.lock().unwrap() = None;
    TTS_ENABLED.store(false, Ordering::SeqCst);
    tracing::info!("[tts-proc] TTS engine stopped");
}
