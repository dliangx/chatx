//! In-process Matcha TTS (sherpa-onnx) + a small client API.
//!
//! Two Matcha engines, routed **per sentence**:
//!   * **Chinese / mixed** (contains a CJK ideograph) → the **bilingual zh-en**
//!     build — fluent Mandarin (its English is acceptable but secondary).
//!   * **English only** → the **LJSpeech** build — a single-speaker English
//!     model with noticeably more natural English than the bilingual build.
//!
//! Both engines are loaded **once** and held process-wide in statics (lazy —
//! created on first use, so an English-only reply never pays the zh-en load and
//! vice-versa). Each `MatchaTts` is `Send + Sync`. Synthesis is serialized by a
//! dedicated lock so concurrent callers (the live voice loop and the typed-reply
//! path) get the same one-at-a-time, ordered behavior the old separate-server
//! model provided.
//!
//! Why in-process (not a separate `chatx-tts` binary + Unix socket):
//!   * `std::os::unix` doesn't exist on Windows;
//!   * iOS / Android apps are sandboxed to a **single** process.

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

// ── Synthesis cancellation (barge-in) ────────────────────────────────────────
// The flag lives in the `voice` crate (MATCHA_SYNTH_CANCEL) because Matcha's
// progress callback must be a free `fn`; these wrappers keep call sites clean.

/// Cancel any in-flight TTS synthesis (barge-in). Non-blocking; takes effect
/// at the next generation checkpoint.
pub fn tts_cancel_synth() {
    voice::tts::cancel_matcha_synth();
}

/// Reset the cancel flag before starting a new synthesis.
pub fn tts_reset_cancel() {
    voice::tts::reset_matcha_synth();
}

// ── Shared engines + serialization ───────────────────────────────────────────

/// Bilingual zh-en engine (Chinese + mixed). Lazy: loaded on first use.
static ZHEN_ENGINE: Mutex<Option<Arc<voice::tts::MatchaTts>>> = Mutex::new(None);
/// LJSpeech English-only engine. Lazy: loaded on first use.
static EN_ENGINE: Mutex<Option<Arc<voice::tts::MatchaTts>>> = Mutex::new(None);

/// The resolved TTS model **root** directory (set by [`tts_start`]). The
/// bilingual build lives under `<root>/matcha_zh_en/`, the English build under
/// `<root>/matcha_en/`.
static TTS_DIR: Mutex<Option<String>> = Mutex::new(None);

/// Serializes synthesis so calls run one at a time. Separate from the engine
/// locks so a long in-flight synth doesn't block `tts_start`/`tts_stop`.
static TTS_LOCK: Mutex<()> = Mutex::new(());

/// Lock a TTS mutex, recovering its inner value if a prior holder panicked and
/// poisoned it (instead of panicking again). Critical here: `tts_synth` runs on
/// the live voice-loop thread (NOT the typed-reply thread), so a poisoned
/// `TTS_LOCK`/engine lock would panic the whole voice loop the moment it next
/// tried to lock — which is exactly the "only the first sentence works, then
/// everything (ASR + playback) dies" symptom. Recovering the inner value keeps
/// the loop alive so the next utterance can still be transcribed and played.
fn tts_guard<'a, T>(m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// True if any character of `text` is a CJK ideograph (BMP + ext-A). Chinese
/// and mixed sentences route to the bilingual engine; English-only to LJSpeech.
fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        ('\u{4e00}'..='\u{9fff}').contains(&c) || ('\u{3400}'..='\u{4dbf}').contains(&c)
    })
}

/// Load (once) and cache a Matcha engine from `<root>/<sub>/`. `None` if that
/// layout isn't present or fails to load.
fn engine_for(
    slot: &Mutex<Option<Arc<voice::tts::MatchaTts>>>,
    sub: &str,
) -> Option<Arc<voice::tts::MatchaTts>> {
    if let Some(e) = tts_guard(slot).clone() {
        return Some(e);
    }
    let root = tts_guard(&TTS_DIR).clone()?;
    let dir = std::path::Path::new(&root).join(sub);
    if !dir.join("model-steps-3.onnx").exists() {
        return None;
    }
    match voice::tts::MatchaTts::load(&dir) {
        Ok(tts) => {
            let arc = Arc::new(tts);
            *tts_guard(slot) = Some(arc.clone());
            tracing::info!("[tts-proc] Matcha engine ready ({})", dir.display());
            Some(arc)
        }
        Err(e) => {
            tracing::warn!("[tts-proc] Matcha load failed ({}): {e}", dir.display());
            None
        }
    }
}

/// Synthesize one sentence and return audio as [`voice::SynthAudio`].
///
/// Routes by content: Chinese / mixed → bilingual zh-en (fluent Mandarin);
/// English-only → LJSpeech (more natural English). If a sentence's preferred
/// engine is unavailable, falls back to the other so it is never dropped.
pub fn tts_synth(text: &str) -> Result<voice::SynthAudio, String> {
    let _serial = tts_guard(&TTS_LOCK);
    // Per-*session* switch, reset once per playback session (not per-sentence):
    // a mid-session barge-in must cancel the rest of the session.
    let use_zhen = has_cjk(text);
    tracing::info!(
        "[tts-proc] synth start: {} chars, {}-route",
        text.chars().count(),
        if use_zhen { "zh-en" } else { "en" }
    );

    // Preferred engine first, then the other as a fallback.
    let (primary, fallback): (Option<Arc<voice::tts::MatchaTts>>, Option<Arc<voice::tts::MatchaTts>>) =
        if use_zhen {
            (engine_for(&ZHEN_ENGINE, "matcha_zh_en"), engine_for(&EN_ENGINE, "matcha_en"))
        } else {
            (engine_for(&EN_ENGINE, "matcha_en"), engine_for(&ZHEN_ENGINE, "matcha_zh_en"))
        };

    match primary {
        Some(e) => match e.synth_with_cancel(text) {
            Ok(a) => Ok(a),
            Err(e) => match fallback {
                Some(f) => {
                    tracing::warn!("[tts-proc] primary failed ({e}); using fallback");
                    f.synth_with_cancel(text)
                        .map_err(|f_e| format!("TTS synth failed (primary: {e}; fallback: {f_e})"))
                }
                None => Err(format!("TTS synth failed: {e}")),
            },
        },
        None => match fallback {
            Some(f) => f
                .synth_with_cancel(text)
                .map_err(|e| format!("TTS synth (fallback) failed: {e}")),
            None => Err("TTS engine not loaded (call tts_start first)".into()),
        },
    }
    .inspect(|a| {
        tracing::info!(
            "[tts-proc] synth done: {} samples @ {} Hz",
            a.samples.len(),
            a.sample_rate
        )
    })
}

/// Remember the model root for the lazily-loaded engines. Non-blocking (the
/// engines load on first use, not here). Idempotent.
///
/// `model_dir` is the TTS model **root** (the catalog's `<org>--<repo>` dir).
/// The bilingual build lives under `<model_dir>/matcha_zh_en/`, the English
/// build under `<model_dir>/matcha_en/`. Call this off the UI thread; `lib.rs`
/// already does.
pub fn tts_start(model_dir: &str, lang: &str) -> Result<(), String> {
    *tts_guard(&TTS_DIR) = Some(model_dir.to_string());
    TTS_ENABLED.store(true, Ordering::SeqCst);
    tracing::info!(
        "[tts-proc] TTS configured (dir={model_dir}, lang={lang}; engines load on first use)"
    );
    Ok(())
}

/// Drop both engines (no-op if not loaded). Frees the onnxruntime sessions and
/// weights so nothing lingers after the app exits.
pub fn tts_stop() {
    *tts_guard(&ZHEN_ENGINE) = None;
    *tts_guard(&EN_ENGINE) = None;
    TTS_ENABLED.store(false, Ordering::SeqCst);
    tracing::info!("[tts-proc] TTS engines stopped");
}
