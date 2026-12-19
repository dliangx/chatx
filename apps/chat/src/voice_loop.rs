//! The live voice assistant loop: mic → VAD (endpointing) → STT → LLM → TTS → speaker.
//!
//! Runs on a **dedicated thread** that owns all the (thread-confined) voice
//! engines plus the cpal mic/speaker streams. The UI never touches the
//! engines directly — it calls [`start`] / [`stop`]; the loop thread then:
//!
//! 1. captures mic frames (driver rate/channels) into a shared buffer;
//! 2. resamples to 16 kHz mono f32 and endpoint-detects speech by energy
//!    (start when loud, end after sustained silence);
//! 3. trims the captured region with the Silero VAD;
//! 4. transcribes it with Qwen3-ASR ([`voice::stt::QwenStt`]);
//! 5. runs a normal assistant turn with the AI actor ([`crate::ai::voice_turn`])
//!    — streamed to the UI + persisted, exactly like a typed turn — and gets
//!    the reply;
//! 6. synthesizes the reply with Matcha TTS ([`voice::tts::MatchaTts`])
//!    and plays it on the speaker.
//!
//! Every engine has a mock fallback: with no STT/TTS/VAD model downloaded the
//! loop still runs end-to-end (echo-style) so the mic → speaker path is
//! exercised without multi-GB weights.
//!
//! **Threading**: the cpal input callback (an OS audio thread) only appends
//! s16le bytes to an `Arc<Mutex<Vec<u8>>>`; the loop thread reads them. The
//! engines and the `Audio` streams live entirely inside the loop thread, so no
//! `!Send` value crosses a thread boundary — only the mic buffer, the stop
//! flag, and the join handle are shared.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use slint::ComponentHandle;

use voice::stt::QwenStt;
use voice::vad::SileroVad;
use voice::speaker::SpeakerVerifier;
use voice::{Stt, SynthAudio, Vad};

/// Mic frames captured by the cpal callback (s16le), drained by the loop.
type MicBuf = Arc<Mutex<Vec<u8>>>;

/// Lock the shared mic buffer, recovering its inner data if a previous holder
/// panicked and poisoned the lock (instead of panicking again). This is what
/// keeps the **capture side** (the cpal input sink pushing frames) and the
/// **playback side** (`play_paced`'s barge-in reads) from taking each other
/// down: a single bad frame on either side must never abort the whole voice
/// loop (the "voice input works but the reply never plays" bug was exactly this
/// — a poisoned `mic` lock made the loop thread panic in `live_mic_is_owner`
/// before it could synthesize anything, while the typed path — which never
/// touches this lock — still played fine).
fn mic_guard<'a>(m: &'a Mutex<Vec<u8>>) -> std::sync::MutexGuard<'a, Vec<u8>> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Hard cap on the shared mic buffer (~30 s at 48 kHz stereo) so a stalled
/// loop cannot grow it unbounded.
const MIC_BUF_CAP: usize = 30 * 48_000 * 2 * 2;

// Energy endpointing tuning (16 kHz). Instead of fixed absolute thresholds
// (which misfire on TV/music/noise and drop quiet speech), the start/end
// thresholds are derived from a running *noise floor* estimate (below), the
// way fast-vad / minutes' Rust VADs do it: `threshold = noise_floor × k`.
const FRAME_SAMPLES: usize = 160; // 10 ms @ 16 kHz
// Noise-floor estimation. The floor is the 60th percentile of the last
// NOISE_WINDOW idle (non-utterance) frames — a robust "background level" that
// ignores both loud speech/transient outliers and the single quietest frame.
// (A fast-attack mean rises into speech; a min-envelope collapses to near-
// silence; a percentile sits solidly in the background cluster — the approach
// WebRTC/VAD use.)
const NOISE_WINDOW: usize = 100; // ~1 s of idle frames to estimate from
const NOISE_MIN_SAMPLES: usize = 20; // use init floor until we have this many
const NOISE_PCT: usize = 60; // 60th percentile = background level
const NOISE_FLOOR_INIT: f32 = 0.01; // floor before the buffer fills
const NOISE_FLOOR_MIN: f32 = 0.003; // clamp on the estimated floor itself
const NOISE_FLOOR_MAX: f32 = 0.03; // clamp on the estimated floor itself
const NOISE_START_MULT: f32 = 3.0; // speech start when rms > floor × this
const NOISE_START_MIN: f32 = 0.022; // absolute floor for the start gate
// Silence gate for ending an utterance: a frame counts as silence when
// `rms < end`. Keep this LOW (just above background) so ordinary speech dips
// and breaths do NOT register as silence — that over-aggressive gate is what
// fragments a continuous sentence into pieces. A real pause then has to
// persist for END_SILENCE_FRAMES before the turn closes.
const NOISE_END_MULT: f32 = 1.2; // end gate = floor × this (fallback: low, speech dips aren't silence)
const NOISE_END_MIN: f32 = 0.008; // keep the end gate above true digital silence
const NOISE_END_MAX: f32 = 0.04; // keep the end gate below real speech
// Live endpointing uses the Silero VAD's per-frame speech probability (see
// `vad.frame_probability`) — a frame counts as "still speaking" when its
// probability ≥ this. Measured on real audio: speech scores ~0.83–1.00 (even
// soft sentence tails) and room noise/silence ≤~0.06, so 0.5 (the library
// default) splits the two cleanly. Lower (0.3–0.4) if it ends too early, raise
// (0.6–0.7) if it trails too long. Energy is only a fallback when the VAD is
// unavailable (see the `speaking` check in `run_loop`).
const VAD_SPEECH_THRESHOLD: f32 = 0.5;
const END_SILENCE_FRAMES: usize = 70; // ~700 ms of sustained non-speech ends an utterance
const MIN_UTTERANCE_FRAMES: usize = 30; // ~300 ms — ignore blips
const MAX_UTTERANCE_FRAMES: usize = 6000; // ~60 s — cut long rambles

// Barge-in (user interrupts the assistant). Only checked while the speaker is
// idle — without AEC we can't trust the mic while the speaker is loud. When the
// mic reads over BARGE_IN_RMS we confirm it's *sustained* speech (a cough or
// keyboard click won't stay loud for BARGE_IN_SAMPLES × BARGE_IN_SAMPLE_MS ≈
// 180 ms) before we actually interrupt.
const BARGE_IN_RMS: f32 = 0.05; // mic RMS must exceed this to count as speech
const BARGE_IN_SAMPLES: usize = 6; // consecutive loud samples to confirm
const BARGE_IN_SAMPLE_MS: u64 = 30; // spacing between confirmation samples

// Barge-in mic-buffer trimming (barge-in = 用户打断 AI 说话).
// When the user interrupts, the shared mic buffer still holds everything
// captured while the speaker was talking: the AI's own echo, room noise, and
// the head of the user's new utterance. On the interrupt we keep only the tail
// that can contain the user's speech so the next utterance starts cleanly from
// their first syllable (instead of swallowing it or dragging seconds of echo
// into ASR):
//   * `BARGE_IN_SCAN_MS` — window scanned with the Silero VAD to locate the
//     most recent speech onset (the user's interruption);
//   * `BARGE_IN_PRE_ROLL_MS` — audio kept BEFORE the detected onset, so the
//     first phoneme isn't clipped;
//   * `BARGE_IN_KEEP_MS` — fallback keep-window when the VAD scan finds no
//     onset (e.g. the trigger was a false positive / pure noise).
const BARGE_IN_SCAN_MS: usize = 3000;
/// Audio kept BEFORE the detected VAD onset, so the first phoneme isn't
/// clipped (covers Silero's onset ramp-up + a weak first syllable).
const BARGE_IN_PRE_ROLL_MS: usize = 400;
const BARGE_IN_KEEP_MS: usize = 400;

/// Drain the first `n` bytes of the shared mic buffer, keeping the tail.
/// Used by the barge-in trim to cut at an absolute position (see
/// [`trim_mic_for_barge_in`]).
fn trim_mic_buf_head(mic: &MicBuf, n: usize) {
    let mut g = mic_guard(&**mic);
    let len = g.len();
    if len > n {
        g.drain(..n);
    }
}

/// Drop the head of the shared mic buffer, keeping only the last `keep_ms`
/// milliseconds of s16le audio (option 1: barge-in must NOT wipe the whole
/// buffer — that re-introduces the "swallowed first word" bug — but the head,
/// which is mostly the AI's own echo + noise, must go).
///
/// No-op when the buffer is shorter than the window.
fn trim_mic_buf_to_last_ms(mic: &MicBuf, in_rate: &AtomicU32, in_ch: &AtomicU32, keep_ms: usize) {
    let rate = in_rate.load(Ordering::Relaxed).max(1) as usize;
    let ch = in_ch.load(Ordering::Relaxed).max(1) as usize;
    let keep_bytes = keep_ms * rate * ch * 2 / 1000;
    let mut g = mic_guard(&**mic);
    let len = g.len();
    if len > keep_bytes {
        g.drain(..len - keep_bytes);
    }
}

/// Trim the mic buffer down to the user's barge-in speech: the most recent
/// window the Silero VAD flags as speech, plus a small pre-roll so the first
/// phoneme isn't clipped. Falls back to [`trim_mic_buf_to_last_ms`] when the
/// VAD finds nothing (e.g. the barge-in trigger was a false positive).
fn trim_mic_for_barge_in(
    vad: &mut dyn Vad,
    mic: &MicBuf,
    in_rate: &AtomicU32,
    in_ch: &AtomicU32,
) {
    let rate = in_rate.load(Ordering::Relaxed).max(1);
    let ch = in_ch.load(Ordering::Relaxed).max(1);
    let want_bytes = (BARGE_IN_SCAN_MS / 1000 * rate as usize * ch as usize * 2) as usize;
    // Front offset of the snapshot in the live buffer. The buffer only grows
    // at the BACK while the endpointing loop is blocked in `play_paced`, so
    // this anchor stays valid across the VAD scan below.
    let front_bytes;
    let recent: Vec<u8> = {
        let g = mic_guard(&**mic);
        let len = g.len();
        let start = len.saturating_sub(want_bytes);
        front_bytes = start;
        g[start..].to_vec()
    };
    if recent.len() < 512 {
        trim_mic_buf_to_last_ms(mic, in_rate, in_ch, BARGE_IN_KEEP_MS);
        return;
    }
    let f32 = voice::to_16k_mono_f32(&recent, rate, ch);

    // Feed in 512-sample (32 ms @ 16 kHz) chunks and find where the most
    // recent CONTIGUOUS speech region started.
    //
    // The old code set `onset_ms = pos_ms` on EVERY speech chunk, so after a
    // continuous utterance it held the LAST chunk's position — the trim kept
    // only the tail and swallowed the user's first seconds. A region's onset
    // is its FIRST chunk: record it on the silence→speech transition, and
    // tolerate brief VAD dropouts inside a region.
    //
    // ~960 ms of silence ends a region: wide enough to bridge the pauses a
    // speaker takes at commas (a comma pause + a VAD dropout during
    // double-talk otherwise splits the utterance and trims the head).
    const GAP_TOLERANCE_CHUNKS: usize = 30;
    let mut buf: Vec<f32> = Vec::with_capacity(512);
    let mut pos_ms = 0usize; // ms from the start of `f32` to the next chunk
    let mut onset_ms: Option<usize> = None;
    let mut in_region = false;
    let mut silent_run = 0usize;
    for s in f32.iter() {
        buf.push(*s);
        if buf.len() == 512 {
            let speech = vad.frame_probability(&buf).unwrap_or(0.0) >= VAD_SPEECH_THRESHOLD;
            if speech {
                if !in_region {
                    onset_ms = Some(pos_ms); // first chunk of a new region
                    in_region = true;
                }
                silent_run = 0;
            } else if in_region {
                silent_run += 1;
                if silent_run > GAP_TOLERANCE_CHUNKS {
                    in_region = false; // region ended (real pause / echo gap)
                }
            }
            pos_ms += 32;
            buf.clear();
        }
    }

    vad.reset();
    match onset_ms {
        Some(onset) => {
            // Keep from (onset − pre-roll) to the end of the LIVE buffer.
            // Anchor the onset to the buffer's ABSOLUTE byte layout: the VAD
            // scan takes ~450 ms, during which the buffer grows at the back.
            // The old code derived keep_ms from the snapshot but applied it
            // as "keep the last N ms of the live buffer" — the window shifted
            // ~450 ms late and swallowed the first syllables of every
            // interruption ("乱我心者" → "心者，…").
            let bytes_per_ms = (rate as usize * ch as usize * 2) / 1000;
            let onset_bytes = front_bytes + onset * bytes_per_ms;
            let pre_roll_bytes = BARGE_IN_PRE_ROLL_MS * bytes_per_ms;
            let drain_to = onset_bytes.saturating_sub(pre_roll_bytes);
            trim_mic_buf_head(mic, drain_to);
            let kept_ms = {
                let g = mic_guard(&**mic);
                let denom = (rate as usize * ch as usize * 2).max(1);
                g.len() * 1000 / denom
            };
            tracing::info!(
                "[voice] barge-in trim: kept last {} ms (VAD onset at {} ms of the last {} ms window; drained {} bytes head)",
                kept_ms,
                onset,
                BARGE_IN_SCAN_MS,
                drain_to
            );
        }
        None => {
            trim_mic_buf_to_last_ms(mic, in_rate, in_ch, BARGE_IN_KEEP_MS);
            tracing::info!(
                "[voice] barge-in trim: no VAD onset in last {} ms — kept last {} ms",
                BARGE_IN_SCAN_MS,
                BARGE_IN_KEEP_MS
            );
        }
    }
}

/// Running noise-floor estimate (60th percentile of recent idle frames) plus
/// the start/end thresholds derived from it. Fed only by idle (non-utterance)
/// frames — the "update only on silence frames" rule fast-vad / minutes' Rust
/// VADs use — so speech itself can never contaminate the background level.
struct NoiseFloor {
    buf: VecDeque<f32>,
    cap: usize,
    floor: f32,
    start: f32,
    end: f32,
}

impl NoiseFloor {
    fn new() -> Self {
        let floor = NOISE_FLOOR_INIT;
        Self {
            buf: VecDeque::new(),
            cap: NOISE_WINDOW,
            floor,
            start: (floor * NOISE_START_MULT).max(NOISE_START_MIN),
            end: (floor * NOISE_END_MULT).clamp(NOISE_END_MIN, NOISE_END_MAX),
        }
    }

    /// Feed one idle (non-utterance) frame's RMS and recompute the start/end
    /// thresholds from the (possibly updated) floor.
    fn update(&mut self, rms: f32) {
        self.buf.push_back(rms);
        if self.buf.len() > self.cap {
            self.buf.pop_front();
        }
        if self.buf.len() < NOISE_MIN_SAMPLES {
            return; // not enough samples yet — keep the initial floor
        }
        let mut arr: Vec<f32> = self.buf.iter().copied().collect();
        let floor = percentile(&mut arr, NOISE_PCT).clamp(NOISE_FLOOR_MIN, NOISE_FLOOR_MAX);
        self.floor = floor;
        self.end = (floor * NOISE_END_MULT).clamp(NOISE_END_MIN, NOISE_END_MAX);
        self.start = (floor * NOISE_START_MULT).max(NOISE_START_MIN);
    }
}

/// `pct`th (0..=100) percentile of `samples` (sorted in place first).
fn percentile(samples: &mut [f32], pct: usize) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(f32::total_cmp);
    let rank = (pct.min(100) * (samples.len() - 1)) / 100;
    samples[rank]
}

/// The active voice loop's stop flag (`Some` while a loop is running or its
/// launcher is in flight). `None` = "stopped / safe to open a new mic".
static VOICE_ACTIVE: std::sync::Mutex<Option<Arc<AtomicBool>>> = std::sync::Mutex::new(None);
/// The most recent loop thread's handle, so the next launcher can `join` it
/// before opening a fresh mic (a cpal input stream is bound to the thread that
/// opened it, so the old loop must be dead first).
static VOICE_THREAD: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

/// True while a voice loop is running (or its launcher is in flight).
pub fn is_active() -> bool {
    VOICE_ACTIVE.lock().unwrap().is_some()
}

/// Clear the active slot only if it still points at `mine`. Guards against a
/// stale (already-superseded) loop thread clobbering a newer session's slot.
fn release_active_if(mine: &Arc<AtomicBool>) {
    let mut slot = VOICE_ACTIVE.lock().unwrap();
    if slot.as_ref().is_some_and(|s| Arc::ptr_eq(s, mine)) {
        *slot = None;
    }
}

/// Process-wide "deafen the mic until this instant" (epoch milliseconds).
///
/// Shared by BOTH the voice-loop reply path and the typed-reply path
/// (`speak_reply`). This is the anti-echo guard: while the AI is speaking (from
/// *either* path), the mic must be muted so the AI's own voice isn't
/// re-captured, transcribed, and answered as a brand-new turn — which is exactly
/// the "two voices overlapping" self-excitation bug. (Barge-in was tried and
/// removed: with no AEC the mic can't tell the user's voice from the speaker's
/// echo, so a loudness threshold just mis-fires on the AI's own echo.)
static MUTE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Deafen the mic for `ms` from now (only extends, never shortens an active window).
fn mute_for(ms: u64) {
    let until = now_ms().saturating_add(ms);
    MUTE_UNTIL_MS.fetch_max(until, Ordering::SeqCst);
}

/// True while the shared anti-echo mute window is still active.
fn is_muted() -> bool {
    MUTE_UNTIL_MS.load(Ordering::SeqCst) > now_ms()
}

/// Process-wide "the OS is doing real acoustic echo cancellation" flag. With
/// AEC active the mic can be trusted even while the speaker is loud, so the
/// legacy loudness-based barge-in path drops its "speaker nearly idle"
/// precondition. Set from `audio.using_aec()` (VPIO on Apple, software AEC3
/// on Windows/Linux/Android).
static SYSTEM_AEC: AtomicBool = AtomicBool::new(false);

/// Mark system AEC active/inactive (process-wide).
pub fn set_system_aec(active: bool) {
    SYSTEM_AEC.store(active, Ordering::SeqCst);
    tracing::info!("[voice] system AEC {active}");
}

/// True while system AEC is considered active.
pub fn system_aec() -> bool {
    SYSTEM_AEC.load(Ordering::SeqCst)
}

/// Barge-in guard: after the speaker queue is flushed on an interrupt, keep
/// the mic deafened for this long (device buffer + room reverb tail). With AEC
/// this could shrink toward ~50 ms; without it 200 ms covers the driver's
/// own hardware buffer + immediate reflection.
const BARGE_IN_GUARD_MS: u64 = 200;

/// Build the VAD + STT engines and (best-effort) the speaker verifier.
/// Returns an error if the hard prerequisites (VAD/STT) are unavailable. The
/// speaker verifier is optional: it is `None` when the ECAPA model is not
/// present on disk and cannot be downloaded (the loop then falls back to the
/// pure-energy barge-in + time-based mute, exactly as before speaker).
fn build_engines() -> Result<(Box<dyn Vad>, Box<dyn Stt>, Option<Arc<SpeakerVerifier>>), String> {
    let vad_dir =
        crate::models::ensure_vad().ok_or_else(|| "VAD model not downloaded".to_string())?;
    let vad: Box<dyn Vad> = SileroVad::load(vad_dir.join("model.onnx"))
        .map(Box::new)
        .map_err(|e| format!("VAD load failed: {e}"))?;

    let stt_dir =
        crate::models::selected_stt_dir().ok_or_else(|| "STT model not downloaded".to_string())?;
    let stt: Box<dyn Stt> = QwenStt::load(&stt_dir)
        .map(Box::new)
        .map_err(|e| format!("STT load failed: {e}"))?;

    // Speaker verification is optional: best-effort. `ensure_speaker` downloads
    // the ECAPA ONNX on first use; a failure here (no network / no config) just
    // leaves the gate off. We deliberately do NOT hard-fail the loop on it.
    let speaker = match crate::models::ensure_speaker() {
        Some(dir) => {
            // The single ECAPA ONNX file lives directly in the model dir: prefer
            // the canonical name, else the only .onnx present.
            let mut candidates: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok().map(|de| de.path()))
                .filter(|p| p.extension().map(|x| x == "onnx").unwrap_or(false))
                .collect();
            candidates.sort_by(|a, b| {
                let pref = |p: &std::path::Path| {
                    if p.file_name().map(|n| n.to_string_lossy().contains("campplus")).unwrap_or(false) {
                        0
                    } else {
                        1
                    }
                };
                pref(a).cmp(&pref(b))
            });
            let path = candidates.into_iter().next();
            match path {
                Some(p) => match SpeakerVerifier::load(&p) {
                    Ok(sv) => {
                        tracing::info!(
                            "[voice] speaker verification ready ({}-dim, threshold={})",
                            sv.dim(),
                            voice::speaker::OWNER_THRESHOLD
                        );
                        // Restore a previously-enrolled owner embedding, if any.
                        if let Some(emb) = load_owner_embedding() {
                            sv.restore_owner(emb);
                            tracing::info!("[voice] restored enrolled owner embedding");
                        }
                        Some(Arc::new(sv))
                    }
                    Err(e) => {
                        tracing::warn!("[voice] speaker load failed (gate off): {e}");
                        None
                    }
                },
                None => {
                    tracing::warn!(
                        "[voice] no ECAPA .onnx in {} — speaker gate off",
                        dir.display()
                    );
                    None
                }
            }
        }
        None => {
            tracing::info!("[voice] speaker model unavailable — gate off");
            None
        }
    };

    Ok((vad, stt, speaker))
}

/// Start continuous listening.
///
/// **Non-blocking for the UI.** This function only claims the active slot and
/// spawns a *launcher* thread; it returns immediately. The launcher (a
/// background thread) is responsible for the work that used to block the UI:
/// waiting for any previous loop to be fully dead (its mic released) **and**
/// joining it, then building engines + opening a fresh mic + running the loop.
///
/// A cpal input stream is bound to the loop thread that opened it, so the new
/// mic can only be opened once the old loop is dead. By doing that wait + join
/// on the launcher thread (not the UI thread), `stop()` can return instantly
/// and the UI never freezes — even while the previous loop is mid-turn doing a
/// long LLM/TTS synthesis.
pub fn start() {
    // Claim the active slot; a concurrent start is a no-op.
    let stop = {
        let mut slot = VOICE_ACTIVE.lock().unwrap();
        if slot.is_some() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        *slot = Some(stop.clone());
        stop
    };

    let mic: MicBuf = Arc::new(Mutex::new(Vec::new()));
    let in_rate = Arc::new(AtomicU32::new(48_000));
    let in_ch = Arc::new(AtomicU32::new(2));

    let stop2 = stop.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("chatx-voice-launcher".into())
        .spawn(move || {
            launcher_run(stop, mic, in_rate, in_ch);
        })
    {
        tracing::error!("[voice] failed to spawn launcher: {e}");
        release_active_if(&stop2);
    }
}

/// The launcher body (background thread). Order matters:
/// 1. **Join the previous loop thread** (if any) — this is the blocking step
///    that used to freeze the UI, now on a background thread. It guarantees the
///    old loop's cpal input stream is released before we open a new one.
/// 2. Install the mic sink, spawn the loop thread, and run it.
fn launcher_run(
    stop: Arc<AtomicBool>,
    mic: MicBuf,
    in_rate: Arc<AtomicU32>,
    in_ch: Arc<AtomicU32>,
) {
    // 1) Join any previous loop thread so its mic/cpal stream is gone. This is
    //    the one place the (potentially long) blocking wait lives — here, on a
    //    background thread, NOT the UI thread. `stop()` can therefore return
    //    instantly and the UI never freezes, even if the previous loop is
    //    mid-turn doing a long LLM/TTS synthesis.
    if let Some(prev) = VOICE_THREAD.lock().unwrap().take() {
        let _ = prev.join();
        audio::clear_input_sink();
    }

    // stop() may have raced us (pressed while we were waiting): bail cleanly.
    if stop.load(Ordering::Relaxed) {
        release_active_if(&stop);
        return;
    }

    // 2) Install the mic sink, then spawn the loop thread.
    {
        let sink = mic.clone();
        let sr = in_rate.clone();
        let sc = in_ch.clone();
        audio::set_input_sink(move |bytes: &[u8], rate: u32, ch: u32| {
            sr.store(rate, Ordering::Relaxed);
            sc.store(ch, Ordering::Relaxed);
            let mut g = mic_guard(&*sink);
            if g.len() + bytes.len() > MIC_BUF_CAP {
                let drop = (g.len() + bytes.len() - MIC_BUF_CAP).min(g.len());
                g.drain(..drop);
            }
            g.extend_from_slice(bytes);
        });
    }

    let l_mic = mic.clone();
    let l_rate = in_rate.clone();
    let l_ch = in_ch.clone();
    let l_stop = stop.clone();

    // Give the loop thread a generous stack. It runs the STT finalize
    // (qwen3-asr streaming) and the CAM++ speaker embedding over the whole
    // utterance on this thread; ML inference needs far more than macOS's default
    // 512 KiB, and a long utterance (e.g. >10 s) aborts with "stack overflow"
    // otherwise. 8 MiB is plenty and negligible for a dedicated thread.
    const VOICE_LOOP_STACK: usize = 8 * 1024 * 1024;
    let handle = std::thread::Builder::new()
        .name("chatx-voice-loop".into())
        .stack_size(VOICE_LOOP_STACK)
        .spawn(move || {
            // Build engines (VAD auto-download + STT load). TTS is shared
            // process-wide (see [`synth_stream`]). Speaker is optional.
            let (mut vad, stt, speaker) = match build_engines() {
                Ok(e) => e,
                Err(e) => {
                    tracing::error!("[voice] engine build failed: {e}");
                    if let Some(weak) = ui_weak() {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.global::<crate::AiAssistantState>()
                                    .set_voice_heard(slint::SharedString::from(format!("⚠ {e}")));
                            }
                        });
                    }
                    release_active_if(&stop);
                    return;
                }
            };

            // Open the mic on THIS thread (cpal streams are thread-confined).
            let mut audio = audio::Audio::new();
            if let Err(e) = audio.start_input() {
                tracing::error!("[voice] could not open mic: {e}");
                release_active_if(&stop);
                return;
            }
            tracing::info!(
                "[voice] mic open: {} Hz / {} ch",
                audio.in_rate(),
                audio.in_channels()
            );
            if audio.using_aec() {
                // Echo cancellation is active (VPIO on Apple, software AEC3
                // elsewhere) — relax the legacy barge-in precondition (see
                // `system_aec`).
                set_system_aec(true);
                tracing::info!("[voice] AEC active — echo-cancelled mic");
            }
            run_loop(
                &mut audio, &mut *vad, &*stt, speaker, &l_mic, &l_rate, &l_ch, &l_stop,
            );

            // Tear down on exit (same thread that opened the streams).
            audio.stop_input();
            audio::clear_input_sink();
            tracing::info!("[voice] loop exited; mic released");
            release_active_if(&stop);
        })
        .expect("spawn voice loop thread");

    *VOICE_THREAD.lock().unwrap() = Some(handle);
}

/// Stop listening.
///
/// **Non-blocking.** Sets the stop flag and releases the active slot so the UI
/// returns immediately. The blocking part — waiting for the loop to finish its
/// in-flight turn and joining it (so its mic is released) — is deferred to the
/// *next* [`start`]'s launcher ([`launcher_run`]). The loop thread also clears
/// the mic sink on exit. Idempotent.
pub fn stop() {
    let mut slot = VOICE_ACTIVE.lock().unwrap();
    if let Some(stop_flag) = slot.as_ref() {
        stop_flag.store(true, Ordering::SeqCst);
    }
    // Release the slot so is_active() flips and a following start's launcher can
    // proceed. We deliberately do NOT join here — that's what used to block the
    // UI. The next launcher (or the loop thread itself) finishes cleanup.
    *slot = None;
    drop(slot);
    tracing::info!("[voice] stop requested; UI unblocked (teardown deferred)");
}

/// The core endpointing → STT → LLM → TTS → speaker loop.
fn run_loop(
    audio: &mut audio::Audio,
    vad: &mut dyn Vad,
    stt: &dyn Stt,
    speaker: Option<Arc<SpeakerVerifier>>,
    mic: &MicBuf,
    in_rate: &AtomicU32,
    in_ch: &AtomicU32,
    stop: &AtomicBool,
) {
    let mut f32_buf: VecDeque<f32> = VecDeque::new(); // 16 kHz mono, drain order
    let mut speech: Vec<f32> = Vec::new(); // current utterance (16 kHz mono)
    let mut active = false;
    let mut silence_frames = 0usize;
    // Accumulator that feeds the Silero VAD in its native 512-sample (32 ms @
    // 16 kHz) frames for live speech probability (endpointing). Separate from
    // `speech` (the captured utterance) so VAD chunking is independent of the
    // 10 ms endpointing window.
    let mut vad_512_buf: Vec<f32> = Vec::new();
    // Latest Silero speech probability seen for the current 512-sample frame.
    let mut last_vad_prob: Option<f32> = None;
    let mut stt_stream: Option<Box<dyn voice::SttStream>> = None;
    // Running noise-floor estimate → start/end thresholds (see NoiseFloor).
    let mut floor = NoiseFloor::new();
    // Anti-echo mute window is process-wide (see MUTE_UNTIL_MS) so the
    // typed-reply path (`speak_reply`) can set it too; this loop only reads it.

    // Register the speaker verifier (if any) so `enroll_owner` can hot-update
    // it with a freshly-enrolled owner without restarting the loop.
    if let Some(sv) = speaker.as_ref() {
        register_live_speaker(sv);
    }

    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }

        let muted = is_muted();

        // Drain captured mic frames (s16le @ driver rate/ch) → 16 kHz mono f32.
        let frames = {
            let mut g = mic_guard(&**mic);
            let n = g.len() - (g.len() % 2); // whole s16 samples
            g.drain(..n).collect::<Vec<u8>>()
        };
        if muted {
            f32_buf.clear();
            stt_stream = None;
        } else if !frames.is_empty() {
            let rate = in_rate.load(Ordering::Relaxed);
            let ch = in_ch.load(Ordering::Relaxed);
            f32_buf.extend(voice::to_16k_mono_f32(&frames, rate, ch));
        }

        // Process in 10 ms frames for smooth endpointing.
        while f32_buf.len() >= FRAME_SAMPLES {
            let frame: Vec<f32> = f32_buf.drain(..FRAME_SAMPLES).collect();
            let rms = rms(&frame);

            if !active {
                // Idle (not mid-utterance): feed this frame into the low-
                // envelope noise floor and recompute the adaptive thresholds.
                floor.update(rms);
                if rms >= floor.start {
                    active = true;
                    silence_frames = 0;
                    speech = vec![];
                    vad_512_buf.clear();
                    last_vad_prob = None;
                    vad.reset(); // fresh recurrent state for this utterance
                    // Start streaming STT session
                    stt_stream = stt.init_streaming().ok();
                    tracing::info!(
                        "[voice] STT streaming session started (rms={:.4} > start={:.4}, floor={:.4})",
                        rms,
                        floor.start,
                        floor.floor
                    );
                }
            } else {
                speech.extend_from_slice(&frame);

                // Feed audio to streaming STT (inference triggers every ~1s internally).
                // Push partial results to UI for real-time display.
                if let Some(ref mut s) = stt_stream {
                    if let Ok(Some(partial)) = s.feed_audio(&frame) {
                        tracing::info!("[voice] STT partial: {partial:?}");
                        // Stream the running transcript into the conversation as
                        // it grows — the same streaming the assistant's reply
                        // gets — instead of flashing it only at the end.
                        crate::ai::push_asr_partial(partial);
                    }
                }

                // In speech: the floor must NOT be updated with this frame,
                // otherwise speech energy would contaminate the noise estimate
                // (the "only on silence frames" rule).
                //
                // Endpointing signal: prefer the Silero VAD's per-frame speech
                // probability — it tells *quiet speech* (a soft sentence tail)
                // apart from *real silence*, which a pure RMS threshold cannot.
                // Feed the VAD in its native 512-sample (32 ms) frames.
                vad_512_buf.extend_from_slice(&frame);
                while vad_512_buf.len() >= 512 {
                    let chunk: Vec<f32> = vad_512_buf.drain(..512).collect();
                    last_vad_prob = vad.frame_probability(&chunk);
                }

                // "Still speaking?" — trust the Silero VAD when it's alive.
                // Measured on real audio: speech scores ~0.83–1.00 (even soft
                // sentence tails) while room noise/silence scores ≤~0.06 — a wide
                // gap a 0.5 threshold splits cleanly. It is also immune to the
                // room's ambient RMS, which sat right at `floor.end` and kept
                // resetting the silence counter (the reason the utterance would
                // not end and had to be stopped by hand). Energy is used ONLY as
                // a fallback for the (rare) case the VAD stream is unavailable.
                let speaking = match last_vad_prob {
                    Some(p) => p >= VAD_SPEECH_THRESHOLD,
                    None => rms >= floor.end,
                };

                // Diagnostics: surface exactly WHY frames are/isn't counted as
                // speech (was "ends at a fixed ~700ms" a black box — this tells
                // us whether the VAD stream is alive and what it's scoring).
                let nf = speech.len() / FRAME_SAMPLES;
                if nf % 25 == 0 && nf > 0 {
                    tracing::info!(
                        "[voice] endpoint t={}ms rms={:.4} vad={:?} floor.end={:.4} speaking={} silence={}/{}",
                        nf * 10,
                        rms,
                        last_vad_prob.map(|p| format!("{p:.2}")),
                        floor.end,
                        speaking,
                        silence_frames,
                        END_SILENCE_FRAMES
                    );
                }

                // Sustained non-speech ends the utterance. Count consecutive
                // non-speaking frames; any real speech resets the countdown.
                // (VAD probabilities are already hysteresis-tolerant, so a
                // single breath won't reset the way a raw energy blip used to.)
                silence_frames = if speaking { 0 } else { silence_frames + 1 };

                    let n_frames = speech.len() / FRAME_SAMPLES;
                    let done = silence_frames >= END_SILENCE_FRAMES || n_frames >= MAX_UTTERANCE_FRAMES;
                    if done && n_frames >= MIN_UTTERANCE_FRAMES {
                        vad.reset();

                        // Owner-voice gate. Once an owner is enrolled the gate is
                        // ON: an utterance that is NOT the owner (a different
                        // person, another device playing audio, the AI's own
                        // echo) is discarded — NOT transcribed and NOT answered.
                        // This is what blocks the "crushed/garbled characters"
                        // that leaked in from other devices' audio. When no owner
                        // is enrolled the gate is OFF and every utterance is
                        // processed as before (legacy path).
                        let gate_on = speaker
                            .as_deref()
                            .is_some_and(|sv| sv.has_owner());
                        let is_owner = speaker
                            .as_deref()
                            .is_some_and(|sv| sv.is_owner(&speech));
                        if gate_on {
                            if let Ok(Some(s)) = speaker.as_deref().unwrap().score(&speech) {
                                tracing::info!(
                                    "[voice] utterance: owner-score={s:.3} (threshold={})",
                                    voice::speaker::OWNER_THRESHOLD
                                );
                            }
                            if !is_owner {
                                tracing::info!(
                                    "[voice] owner gate: not the owner — discarding utterance (no STT/LLM)"
                                );
                                // Drop the in-flight streaming session (do not
                                // finalize — we don't want its transcript).
                                stt_stream = None;
                                crate::ai::discard_asr();
                                speech.clear();
                                active = false;
                                silence_frames = 0;
                                vad_512_buf.clear();
                                last_vad_prob = None;
                                continue;
                            }
                        } else {
                            tracing::info!("[voice] utterance: no owner enrolled — gate off, processing all audio");
                        }

                        // Finalize streaming STT
                        let text = if let Some(mut s) = stt_stream.take() {
                            s.finish_streaming().ok()
                        } else {
                            None
                        };

                        let (played, barged) =
                            handle_utterance(audio, vad, stt, &speech, text, speaker.clone(), in_rate, in_ch, stop, mic);
                        speech.clear();
                        active = false;
                        silence_frames = 0;
                        vad_512_buf.clear();
                        last_vad_prob = None;
                        if played > 0.0 {
                            if barged {
                                // Barge-in: `play_paced` already waited for the
                                // speaker to finish its tail, and the user is
                                // mid-sentence on the NEW utterance — keep the mic
                                // open so the next words aren't lost.
                                tracing::info!("[voice] barge-in — skipping anti-echo mute");
                            } else if is_owner {
                                // This was the OWNER's voice (verified). We are
                                // confident the mic captured them, not the AI's
                                // echo, so keep the mic open for whatever they say
                                // next — this is the fix for the "swallowed
                                // first word" mute bug.
                                tracing::info!("[voice] owner verified — skipping anti-echo mute");
                            } else {
                                // Not the owner (or speaker gate off): the mic
                                // may well be picking up the AI's own echo, so
                                // mute until the speaker has drained.
                                let rem_ms = (audio.remaining_time() * 1000.0).round() as u64 + 300;
                                mute_for(rem_ms);
                                tracing::info!(
                                    "[voice] muting mic for {:.2}s (anti-echo, until speaker drains)",
                                    rem_ms as f32 / 1000.0
                                );
                            }
                        }
                    }
            }
        }

        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// VAD-trim → STT → LLM → TTS → speaker for one captured utterance.
///
/// Returns the reply's playback duration in seconds (0.0 when nothing was
/// played). The caller uses this to mute the mic for that window so the AI's
/// own voice isn't re-captured and re-triggered (echo / self-excitation).
///
/// `stop` is checked before each long step (STT / LLM / TTS), so a stop pressed
/// mid-utterance bails out before starting the *next* expensive step rather than
/// running the whole chain. An already-running engine call (e.g. a TTS
/// synthesis in progress) cannot be interrupted — it will still finish — but no
/// further step is started.
fn handle_utterance(
    audio: &mut audio::Audio,
    vad: &mut dyn Vad,
    stt: &dyn Stt,
    utterance_16k: &[f32],
    streaming_text: Option<String>,
    speaker: Option<Arc<SpeakerVerifier>>,
    in_rate: &AtomicU32,
    in_ch: &AtomicU32,
    stop: &AtomicBool,
    mic: &MicBuf,
) -> (f32, bool) {
    let cancelled = || {
        if stop.load(Ordering::Relaxed) {
            tracing::info!("[voice] stop requested — skipping remaining steps");
            true
        } else {
            false
        }
    };

    if cancelled() {
        return (0.0, false);
    }

    // Use streaming result if available, otherwise fallback to one-shot transcribe.
    let text = if let Some(t) = streaming_text.filter(|t| !t.trim().is_empty()) {
        tracing::info!("[voice] using streaming transcript");
        t
    } else {
        // Fallback: VAD-trim and transcribe offline. Log a VAD failure instead
        // of silently swallowing it (the old `unwrap_or_default` hid any real
        // error, so a broken model looked identical to "no speech detected").
        let segs = match vad.detect(utterance_16k) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("[voice] VAD detect failed — using full region: {e}");
                Vec::new()
            }
        };
        let (seg_start, seg_end) = if segs.is_empty() {
            (0, utterance_16k.len())
        } else {
            let start = segs.iter().map(|s| s.start).min().unwrap_or(0);
            let end = segs
                .iter()
                .map(|s| s.end)
                .max()
                .unwrap_or(utterance_16k.len());
            (start, end.min(utterance_16k.len()).max(start))
        };
        let region = &utterance_16k[seg_start..seg_end];
        if region.len() < MIN_UTTERANCE_FRAMES * FRAME_SAMPLES {
            tracing::debug!(
                "[voice] utterance too short ({} samples) — skipped",
                region.len()
            );
            return (0.0, false);
        }
        tracing::info!(
            "[voice] utterance captured: {:.1}s (offline fallback)",
            region.len() as f32 / 16000.0
        );
        match stt.transcribe(region) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("[voice] STT failed: {e}");
                return (0.0, false);
            }
        }
    };
    tracing::info!("[voice] transcribed: {text:?}");

    // Finalize the streamed user row (create it if no partials ever came in,
    // e.g. the offline path) and persist the user turn.
    crate::ai::push_asr_final(text.clone());
    crate::persist_voice_user_turn(text.clone());

    if cancelled() {
        return (0.0, false);
    }
    let sentence_rx = match crate::ai::voice_turn_stream(&text) {
        Ok(rx) => rx,
        Err(e) => {
            tracing::warn!("[voice] LLM turn failed: {e}");
            return (0.0, false);
        }
    };
    play_paced(audio, vad, &sentence_rx, speaker, in_rate, in_ch, &cancelled, mic)
}

/// Barge-in check + interrupt handling, shared by every wait loop in
/// [`play_paced`] (the top of the main loop, the LLM-sentence wait loop, and
/// the speaker-buffer pacing loop). Returns `true` when the user interrupted
/// and the caller must stop the current playback session.
///
/// Two triggers, in priority order:
///   (a) Owner path — speaker verification is on AND the LIVE mic sample is
///       the owner's voice. The owner can interrupt at any time, even while
///       the speaker is still loud. (The owner's voiceprint is different from
///       the AI's, so the speaker's echo doesn't confuse us — this is exactly
///       what the gate buys us.)
///   (b) Legacy path — no speaker gate (or the sample is not the owner). Fall
///       back to the original rule: only barge in while the speaker is nearly
///       idle, with a sustained-loudness confirmation (a cough or keyboard
///       click won't stay loud for this long).
fn try_barge_in(
    audio: &audio::Audio,
    vad: &mut dyn Vad,
    mic: &MicBuf,
    in_rate: &AtomicU32,
    in_ch: &AtomicU32,
    speaker: Option<&SpeakerVerifier>,
) -> bool {
    if speaker
        .as_deref()
        .is_some_and(|sv| sv.has_owner() && live_mic_is_owner(sv, in_rate, in_ch, mic))
    {
        tracing::info!("[voice] barge-in (owner verified live) — interrupting reply");
        // Stop wasting CPU on the rest of the reply: abort the LLM turn,
        // drop everything queued for the speaker NOW (option 2 — no more
        // 3 s "natural tail" drain), and cancel the in-flight Matcha synth.
        crate::ai::cancel_turn();
        audio.flush_output();
        crate::tts_proc::tts_cancel_synth();
        trim_mic_for_barge_in(vad, mic, in_rate, in_ch);
        // No mute guard here (option 4): the CAM++ speaker gate already
        // proved this is the owner, not the speaker's echo — and a mute
        // window would make the loop DISCARD the very mic-buffer tail we
        // just preserved. The speaker queue is flushed, so the echo is
        // gone; the new utterance is captured from the user's first word.
        return true;
    }
    // When the speaker gate is ON and the live sample is not the owner,
    // we deliberately do NOT barge in (we don't want the AI's own echo, or
    // another voice, to interrupt). Only the legacy path below then runs.
    //
    // Option 4: the "speaker nearly idle" precondition is a pure-AEC
    // workaround. When system AEC is active (future native AEC module) the
    // mic is trustworthy even while the speaker is loud, so the
    // precondition is relaxed; without AEC it stays (option 4 keeps the
    // speaker path as the primary trigger and legacy conservative).
    let gate_on = speaker.as_deref().is_some_and(|sv| sv.has_owner());
    if !gate_on
        && (system_aec() || audio.remaining_time() < 0.4)
        && mic_recent_rms(mic, 2 * 48_000) > BARGE_IN_RMS
    {
        let mut sustained = true;
        for _ in 0..BARGE_IN_SAMPLES {
            std::thread::sleep(std::time::Duration::from_millis(BARGE_IN_SAMPLE_MS));
            if mic_recent_rms(mic, 2 * 48_000) <= BARGE_IN_RMS {
                sustained = false;
                break;
            }
        }
        if sustained {
            tracing::info!("[voice] barge-in (legacy loudness) — interrupting reply");
            crate::ai::cancel_turn();
            audio.flush_output();
            crate::tts_proc::tts_cancel_synth();
            trim_mic_for_barge_in(vad, mic, in_rate, in_ch);
            mute_for(BARGE_IN_GUARD_MS);
            return true;
        }
    }
    false
}

/// Paced streaming playback: consume the LLM's sentence stream, synthesize
/// each sentence on the shared TTS engine, and feed the speaker.
///
/// Strategy (the LLM is much faster than TTS, so it piles sentences into the
/// channel ahead of us):
///   * the **first two** sentences are synthesized immediately — this primes
///     the playback buffer and gives us a real **RTF** (synth-time / audio-
///     duration) to estimate future work;
///   * every sentence after that is synthesized **only when the speaker's
///     remaining buffer has drained below ~2× the estimated synthesis time for
///     that sentence** — enough lead to avoid underruns (audio gaps) without
///     over-synthesizing and wasting CPU.
///
/// Returns the total reply duration in seconds (for the caller's anti-echo
/// mic-mute window). `cancelled` is checked before each synthesis and while
/// pacing, so a pressed stop button bails out promptly.
fn play_paced(
    audio: &mut audio::Audio,
    vad: &mut dyn Vad,
    sentence_rx: &std::sync::mpsc::Receiver<String>,
    speaker: Option<Arc<SpeakerVerifier>>,
    in_rate: &AtomicU32,
    in_ch: &AtomicU32,
    cancelled: &impl Fn() -> bool,
    mic: &MicBuf,
) -> (f32, bool) {
    // Returns (played_seconds, barged_in). `barged_in` tells the caller to skip
    // the anti-echo mute so the mic stays open for the user's new utterance.
    use std::sync::mpsc::TryRecvError;

    // Fresh session: clear any cancel flag left over from a previous turn's
    // barge-in so this session's synthesis isn't aborted at its first
    // checkpoint (see `tts_proc::tts_synth`).
    crate::tts_proc::tts_reset_cancel();

    // TTS off (icon greyed) — text-only mode: no synthesis/playback, so there's
    // no speaker to worry about. We MUST still drain the sentence channel until
    // the actor disconnects (LLM done) so the full reply is rendered and its
    // Row/Text/Done events land on the shared OUT channel before the voice loop
    // starts the next utterance's ASR (otherwise they interleave and scramble
    // the UI).
    //
    // …but draining must NOT blind the barge-in check: while the LLM streams
    // text the user can still speak to interrupt (the "voice interruption
    // doesn't work in text mode" gap — this branch used to block on a plain
    // `recv()` until the LLM finished, so a spoken interruption was only heard
    // AFTER the whole reply had streamed). Poll in short slices and run the
    // same `try_barge_in` as the playback path: on an interrupt the LLM turn is
    // cancelled between tokens, the partial reply is finalized (Done) and
    // persisted, and the user's utterance is kept in the mic buffer for the
    // next turn — exactly the TTS-on barge-in semantics.
    if !crate::tts_proc::tts_enabled() {
        loop {
            // Stop pressed (mic button): bail like every other wait loop here.
            if cancelled() {
                break;
            }
            if try_barge_in(audio, vad, mic, in_rate, in_ch, speaker.as_deref()) {
                return (0.0, true);
            }
            match sentence_rx.recv_timeout(std::time::Duration::from_millis(30)) {
                Ok(_) => {} // drain: the UI render events flow on the shared OUT channel
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            }
        }
        return (0.0, false);
    }

    let (out_rate, out_ch) = match audio.start_output() {
        Ok(rc) => rc,
        Err(e) => {
            tracing::warn!("[voice] start_output failed: {e}");
            return (0.0, false);
        }
    };
    let mut barged = false;

    let mut pending: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut llm_done = false;
    let mut synthed = 0usize;
    let mut rtf: Option<f32> = None;
    let mut ref_audio_dur = 0.0f32; // previous sentence's audio duration (s)
    let mut ref_chars = 0usize; // previous sentence's char count
    let mut total_played = 0.0f32;

    // Pull all currently-available sentences from the LLM into `pending`.
    // Returns `true` once the LLM's sender has disconnected (no more to come).
    let top_up = |rx: &std::sync::mpsc::Receiver<String>,
                  pending: &mut std::collections::VecDeque<String>| {
        loop {
            match rx.try_recv() {
                Ok(s) => {
                    let s = s.trim().to_string();
                    if !s.is_empty() {
                        pending.push_back(s);
                    }
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => return true,
            }
        }
    };

    'outer: loop {
        // Speaker/TTS toggle turned off mid-reply: stop reading aloud and
        // silence the speaker. This does NOT tear down the mic/loop (that's the
        // mic button's job) — STT keeps listening for the next turn.
        if !crate::tts_proc::tts_enabled() {
            audio.stop_output();
            break 'outer;
        }

        // Barge-in check, every iteration (not just while waiting on the LLM):
        // the user may start a new sentence at any point between two of the
        // assistant's sentences.
        //
        // Two paths, in priority order:
        //   (a) Owner path — speaker verification is on AND the LIVE mic sample
        //       is the owner's voice. The owner can interrupt at any time, even
        //       while the speaker is still loud. (The owner's voiceprint is
        //       different from the AI's, so the speaker's echo doesn't confuse
        //       us — this is exactly what the gate buys us.)
        //   (b) Legacy path — no speaker gate (or the sample is not the
        //       owner). Fall back to the original rule: only barge in while
        //       the speaker is nearly idle, with a sustained-loudness
        //       confirmation (a cough or keyboard click won't stay loud for
        //       this long).
        //
        // Diagnostic: log the gate state + live mic level periodically so a
        // "barge-in didn't fire" report can be told apart from "the gate never
        // saw the owner" (the window-arithmetic bug this replaces looked
        // exactly like the former).
        if synthed > 0 && synthed % 5 == 0 {
            tracing::debug!(
                "[voice] barge-in probe: gate_on={} rem={:.2}s rms={:.4}",
                speaker.as_deref().is_some_and(|sv| sv.has_owner()),
                audio.remaining_time(),
                mic_recent_rms(mic, 2 * 48_000)
            );
        }
        if try_barge_in(audio, vad, mic, in_rate, in_ch, speaker.as_deref()) {
            barged = true;
            break 'outer;
        }

        let done = top_up(sentence_rx, &mut pending);
        if done {
            llm_done = true;
        }

        if pending.is_empty() {
            if llm_done {
                break 'outer;
            }
            // No sentence ready yet — wait for the LLM to emit the next one.
            // Poll in short (~30 ms) slices so the top-of-loop barge-in check
            // keeps running; a 120 s timeout guards against a hung LLM.
            let wait_start = std::time::Instant::now();
            loop {
                if let Ok(s) = sentence_rx.recv_timeout(std::time::Duration::from_millis(30)) {
                    let s = s.trim().to_string();
                    if !s.is_empty() {
                        pending.push_back(s);
                        break;
                    }
                } else {
                    // The top-of-loop barge-in check does NOT run while this
                    // inner loop spins (the LLM can be silent for seconds
                    // before its first sentence lands) — check here too, or
                    // an interruption during LLM generation stays invisible.
                    if try_barge_in(audio, vad, mic, in_rate, in_ch, speaker.as_deref()) {
                        barged = true;
                        break 'outer;
                    }
                    if wait_start.elapsed() > std::time::Duration::from_secs(120) {
                        break 'outer;
                    }
                }
            }
            continue 'outer;
        }

        let next = pending.pop_front().unwrap();

        // Pacing (skipped for the first two sentences — synthesize them now to
        // prime the buffer and measure RTF).
        if synthed >= 2 {
            if let Some(r) = rtf {
                let est_dur = if ref_chars > 0 {
                    ref_audio_dur * next.chars().count() as f32 / ref_chars as f32
                } else {
                    ref_audio_dur
                };
                let est_synth = (r * est_dur).max(0.2);
                // Wait until the remaining playback buffer is low enough that
                // synthesizing now keeps ~1-2 sentences of lead without piling
                // up unbounded audio (which wastes CPU and RAM).
                loop {
                    if cancelled() {
                        break 'outer;
                    }
                    // Same as the LLM wait loop: this spin can last seconds
                    // (the speaker buffer is full while the user is already
                    // talking) — the barge-in check must run here too, or an
                    // interruption is only noticed once the buffer drains.
                    if try_barge_in(audio, vad, mic, in_rate, in_ch, speaker.as_deref()) {
                        barged = true;
                        break 'outer;
                    }
                    if audio.remaining_time() < 2.0 * est_synth {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                if cancelled() {
                    break 'outer;
                }
            }
        }

        let s0 = std::time::Instant::now();
        let a = match synth_one(&next) {
            Ok(a) => a,
            Err(e) => {
                // Skip this sentence and keep going — a single bad sentence
                // (e.g. one the engine can't phonemize) must NOT silently drop
                // the rest of the reply (the "only the first sentence plays"
                // bug). `synth_one` already cleans markdown/emoji, so genuine
                // failures here should be rare.
                tracing::warn!("[voice] TTS sentence failed (skipping): {e}");
                continue 'outer;
            }
        };
        let synth_time = s0.elapsed().as_secs_f32();
        let audio_dur = a.samples.len() as f32 / a.sample_rate.max(1) as f32;

        if synthed == 0 {
            let r = synth_time / audio_dur.max(0.01);
            rtf = Some(r);
            tracing::info!(
                "[voice] TTS sentence 1: synth {:.2}s / audio {:.2}s => RTF {:.2}",
                synth_time,
                audio_dur,
                r
            );
        }
        ref_audio_dur = audio_dur;
        ref_chars = next.chars().count().max(1);

        let f32_mono = if a.sample_rate == out_rate {
            a.samples
        } else {
            voice::resample_f32(&a.samples, a.sample_rate, out_rate)
        };
        let s16le_mono = voice::f32_to_s16le(&f32_mono);
        let s16le = if out_ch == 1 {
            s16le_mono
        } else {
            audio::resample_s16le(&s16le_mono, out_rate, 1, out_rate, out_ch)
        };
        total_played += audio_dur;
        audio.queue_output(s16le);
        synthed += 1;
    }

    // Stopped by the user (mic button) mid-reply: silence the speaker now
    // instead of letting already-queued sentences drain — that drain is the
    // "stop button lags" tail.
    if cancelled() {
        audio.stop_output();
    } else if barged {
        // Barge-in: kill the queued playback NOW (option 2). The old code let
        // the whole speaker queue drain (up to 3 s) as a "natural tail" before
        // handing back to the mic — that tail is exactly the barge-in lag.
        // What the hardware buffer still holds plays out and goes silent on its
        // own; the owner path relies on the CAM++ gate (no mute needed), the
        // legacy path on `mute_for(BARGE_IN_GUARD_MS)`.
        audio.flush_output();
        tracing::info!("[voice] barge-in — speaker queue flushed");
    }

    tracing::info!(
        "[voice] TTS reply done: {:.1}s over {} sentence(s){}",
        total_played,
        synthed,
        if barged { " [barge-in]" } else { "" }
    );
    (total_played, barged)
}

/// Reduce LLM markdown/emoji to something the TTS g2p frontend can handle.
///
/// Without this, sentences containing `**bold**`, emoji (👏😊), code fences,
/// `[links](url)`, or `\n\n` paragraph breaks crash synthesis with
/// "generate failed" — and because `play_paced` bails on the first
/// failure, the *entire* rest of the reply is lost (the "only the first
/// sentence plays" bug). We keep only characters that are actually speech-able
/// (letters/digits — which includes CJK ideographs — plus a small punctuation
/// set) and collapse whitespace, dropping everything else.
fn clean_for_tts(text: &str) -> String {
    let kept: String = text
        .chars()
        .filter(|c| {
            c.is_alphanumeric()
                || matches!(
                    c,
                    ' ' | '\t'
                        | '\n'
                        | '\r'
                        | ','
                        | '.'
                        | '!'
                        | '?'
                        | ';'
                        | ':'
                        | '\''
                        | '"'
                        | '‘'
                        | '’'
                        | '“'
                        | '”'
                        | '('
                        | ')'
                        | '/'
                        | '-'
                        | '%'
                        | '·'
                        | '°'
                        | '，'
                        | '。'
                        | '！'
                        | '？'
                        | '；'
                        | '：'
                        | '、'
                        | '…'
                        | '—'
                        | '～'
                        | '（'
                        | '）'
                        | '【'
                        | '】'
                        | '《'
                        | '》'
                        | '〈'
                        | '〉'
                )
        })
        .collect();
    // Collapse whitespace runs (incl. \n\n paragraph breaks) to single spaces.
    let mut res = String::with_capacity(kept.len());
    let mut ws = false;
    for ch in kept.chars() {
        if ch.is_whitespace() {
            if !ws && !res.is_empty() {
                res.push(' ');
            }
            ws = true;
        } else {
            res.push(ch);
            ws = false;
        }
    }
    res.trim().to_string()
}

/// Synthesize a single sentence on the **separate TTS server process** and
/// return its audio. Blocks until the server responds (typically <2 s for a
/// short sentence). Requires the server to be running (started via the TTS
/// icon → `tts_proc::tts_start`).
fn synth_one(text: &str) -> Result<SynthAudio, String> {
    // Clean markdown/emoji BEFORE sending so the server's g2p doesn't crash
    // (see `clean_for_tts`).
    let text = clean_for_tts(text);
    if text.is_empty() {
        // Nothing speech-able — skip cleanly (not an engine error).
        return Err("sentence had no speech-able text".to_string());
    }
    // Punctuation-only fragments ("。", "—", "…" — clean_for_tts keeps them as
    // speech-able) make Matcha's generate return None ("Matcha generate failed
    // or cancelled" log noise). Require at least one letter/digit/CJK char.
    if !text.chars().any(|c| c.is_alphanumeric()) {
        return Err("sentence had no speech-able text".to_string());
    }
    crate::tts_proc::tts_synth(&text).map_err(|e| format!("TTS synth failed: {e}"))
}

/// Peek the mic buffer (without draining) and compute a rough RMS over the
/// most recent `n_bytes` of s16le data. Used for barge-in detection while
/// `play_paced` is blocking on the LLM — the mic is the only way to know
/// "the user started talking again" while the speaker is idle.
fn mic_recent_rms(mic: &MicBuf, n_bytes: usize) -> f32 {
    let g = mic_guard(&**mic);
    let len = g.len();
    if len < 2 {
        return 0.0;
    }
    // saturating_sub: `n_bytes` (e.g. 2*48000) can exceed a small `len`, and
    // `len - n_bytes` would underflow → panic the voice loop. Saturate instead.
    let start = len.saturating_sub(n_bytes);
    let recent = &g[start..];
    let n = recent.len() / 2;
    if n == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for i in 0..n {
        let v = i16::from_le_bytes([recent[i * 2], recent[i * 2 + 1]]);
        sum_sq += (v as f64) * (v as f64);
    }
    (sum_sq / n as f64).sqrt() as f32 / 32768.0
}

/// RMS energy of a 16 kHz mono frame (f32 in [-1, 1]).
fn rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum: f32 = frame.iter().map(|s| s * s).sum();
    (sum / frame.len() as f32).sqrt()
}

// ─────────────────────────────────────────────────────────────────────────────
// Speaker enrollment (音色录入)
// ─────────────────────────────────────────────────────────────────────────────

/// How long to capture for enrollment (seconds). The ECAPA extractor needs
/// ~2 s of audio to produce a stable embedding, so we capture 4 s and slice
/// the middle 2 s to avoid the click at start/stop.
const ENROLL_CAPTURE_SECS: u64 = 4;

/// The on-disk path for the enrolled owner embedding (flat f32).
fn owner_emb_path() -> std::path::PathBuf {
    let base = chatx_core::identity::DeviceIdentity::home_dir();
    let p = crate::profile().trim().to_lowercase();
    let dir = if p.is_empty() { base } else { base.join(p) };
    dir.join("speaker").join("owner.bin")
}

/// Persist the owner embedding (flat f32).
fn save_owner_embedding(sv: &SpeakerVerifier) {
    if let Some(emb) = sv.owner_embedding() {
        let mut bytes = Vec::with_capacity(emb.len() * 4);
        for v in &emb {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        if let Some(parent) = owner_emb_path().parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(owner_emb_path(), bytes);
        tracing::info!("[voice] owner embedding saved to {}", owner_emb_path().display());
    }
}

/// Whether an owner voiceprint is persisted on disk (`speaker/owner.bin`).
/// Used at app launch to show the "already enrolled" state without starting
/// the voice loop.
pub fn owner_enrolled() -> bool {
    owner_emb_path().exists()
}

/// Load the persisted owner embedding (flat f32).
fn load_owner_embedding() -> Option<Vec<f32>> {
    let bytes = std::fs::read(owner_emb_path()).ok()?;
    if bytes.len() % 4 != 0 || bytes.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    let mut i = 0;
    while i + 4 <= bytes.len() {
        out.push(f32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]));
        i += 4;
    }
    Some(out)
}

/// Signal enrollment success to the UI **without carrying text**: the view owns
/// the localized success line (an `@tr` string in ai_assistant.slint, translated
/// via lang/<locale>/*.po) and renders it when `enroll-status-kind == "success"`.
/// Rust only returns the status.
fn push_ui_enroll_success() {
    if let Some(weak) = ui_weak() {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let st = ui.global::<crate::AiAssistantState>();
                st.set_enroll_status(slint::SharedString::new());
                st.set_enroll_status_kind(slint::SharedString::from("success"));
            }
        });
    }
}

/// Pick the right enrollment message based on the app's language
/// (`zh_CN` / `zh` → Chinese, everything else → English).
fn enroll_msg(zh: &str, en: &str) -> String {
    let lang = crate::trans::get_lang();
    if lang == "zh_CN" || lang == "zh" {
        zh.to_string()
    } else {
        en.to_string()
    }
}

/// Push a one-line status message to the AI-assistant UI (the enrollment
/// status line under the Enroll button). Classifies the message into a
/// `kind` (progress / success / error) so the view can color it without
/// doing string matching (Slint has no `.contains`).
fn push_ui_status(msg: impl AsRef<str> + Send) {
    let m = msg.as_ref();
    let kind = if m.starts_with('✓') {
        "success"
    } else if m.starts_with('⚠') {
        "error"
    } else {
        "progress"
    };
    if let Some(weak) = ui_weak() {
        let s = slint::SharedString::from(m);
        let k = slint::SharedString::from(kind);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let st = ui.global::<crate::AiAssistantState>();
                st.set_enroll_status(s);
                st.set_enroll_status_kind(k);
            }
        });
    }
}

/// Push the enroll-busy state to the UI (disables the enroll button while
/// enrollment is in flight).
fn push_ui_voice_busy(busy: bool) {
    if let Some(weak) = ui_weak() {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<crate::AiAssistantState>().set_enroll_busy(busy);
            }
        });
    }
}

/// Capture ~[`ENROLL_CAPTURE_SECS`] of live mic audio from the *global* input
/// sink (the same sink the voice loop uses, if running; otherwise a
/// thread-local cpal stream).
///
/// Returns `(s16le, rate, ch)` or `None` on failure.
fn capture_enroll_audio() -> Option<(Vec<u8>, u32, u32)> {
    use std::sync::atomic::{AtomicBool, Ordering as Ord};
    use std::sync::Arc as Arc2;

    let buf: Arc2<std::sync::Mutex<Vec<u8>>> = Arc2::new(std::sync::Mutex::new(Vec::new()));
    let rate = Arc2::new(std::sync::atomic::AtomicU32::new(0));
    let ch = Arc2::new(std::sync::atomic::AtomicU32::new(0));
    let stop = Arc2::new(AtomicBool::new(false));
    let capture_secs = ENROLL_CAPTURE_SECS;

    let buf_clone = buf.clone();
    let r2 = rate.clone();
    let c2 = ch.clone();
    let s2 = stop.clone();
    audio::set_input_sink(move |bytes: &[u8], rt: u32, c: u32| {
        r2.store(rt, Ord::Relaxed);
        c2.store(c, Ord::Relaxed);
        let mut g = buf_clone.lock().unwrap();
        g.extend_from_slice(bytes);
        if s2.load(Ord::Relaxed) {
            // cap: stop growing once we're well past the capture window
            let cap = (capture_secs as usize) * 48_000 * 2 * 2;
            while g.len() > cap {
                g.drain(..1024);
            }
        }
    });

    let audio_inst = audio::Audio::new();
    if audio_inst.start_input().is_err() {
        audio::clear_input_sink();
        return None;
    }

    // Wait for the full capture window.
    std::thread::sleep(std::time::Duration::from_secs(capture_secs));
    audio_inst.stop_input();
    audio::clear_input_sink();

    let data = buf.lock().unwrap().clone();
    let rt = rate.load(Ord::Relaxed);
    let c = ch.load(Ord::Relaxed);
    if data.len() < 2 * rt.max(1) as usize * 2 {
        return None;
    }
    Some((data, rt, c))
}

/// The public enrollment entry point (called from the UI callback on the
/// event-loop thread). Spawns a background thread that:
///   1. pushes "recording…" to the UI,
///   2. captures [`ENROLL_CAPTURE_SECS`] of mic audio,
///   3. loads the speaker model (downloading if needed),
///   4. enrolls + persists the owner embedding,
///   5. pushes "✓ enrolled" or the error to the UI.
///
/// **Idempotent + safe to call from the UI thread** (non-blocking).
pub fn enroll_owner() {
    // Guard: don't start a second enrollment while one is running.
    static ENROLLING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if ENROLLING.compare_exchange(false, true, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst).is_err() {
        tracing::info!("[voice] enrollment already in flight — ignoring");
        return;
    }
    // Release the latch when the enrollment thread finishes — on EVERY exit
    // path (Drop runs on normal completion, early returns and unwind), so the
    // user can re-enroll / record again as many times as they like. The old
    // code never reset the flag: the first enrollment worked, every later one
    // was silently dropped ("already in flight" forever).
    struct EnrollLatch;
    impl Drop for EnrollLatch {
        fn drop(&mut self) {
            ENROLLING.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    // CAM++ embedding inference runs on this thread; give it a real stack
    // (same reason as the loop thread — see VOICE_LOOP_STACK) so macOS's
    // 512 KiB default doesn't overflow on the (small) enrollment clip.
    const ENROLL_STACK: usize = 8 * 1024 * 1024;
    std::thread::Builder::new()
        .name("chatx-speak-enroll".into())
        .stack_size(ENROLL_STACK)
        .spawn(move || {
            let _latch = EnrollLatch;
            push_ui_voice_busy(true);
            push_ui_status(enroll_msg(
                "🎙 正在录音…请读：「今天天气不错，我们出去走走吧，顺便买点水果回来。」",
                "🎙 Recording… please read: “The weather is nice today, let’s go for a walk and pick up some fruit on the way.”",
            ));

            // 1. Capture mic.
            let captured = capture_enroll_audio();
            let Some((s16le, rt, c)) = captured else {
                push_ui_status(enroll_msg("⚠ 录音失败，请检查麦克风", "⚠ Recording failed, check your microphone"));
                push_ui_voice_busy(false);
                return;
            };
            tracing::info!(
                "[voice] enrollment captured {:.1}s @ {} Hz / {} ch",
                s16le.len() as f64 / (rt.max(1) as f64 * c.max(1) as f64 * 2.0),
                rt, c
            );

            // 2. Convert to 16 kHz mono f32. Use the WHOLE capture as the
            // enrollment anchor.
            //
            // The old code anchored on a single *loudest 2 s* window, which is
            // the worst possible choice: the `probe_stability` test shows CAM++
            // embeddings are very sensitive to WHICH 2 s slice is used — two
            // different 2 s slices of the SAME person can be only 0.57 apart in
            // cosine (below the 0.5 gate), while whole clips (>= 2.5 s) stay
            // >= 0.94. Enrolling on a lucky/unlucky 2 s is exactly why the
            // owner's own score jumped 0.41–0.80 turn-to-turn and re-enrolling
            // kept changing the baseline. A whole-clip anchor (and feeding whole
            // utterances at compare time — see `SpeakerVerifier::embedding`) is
            // the stable regime. `SpeakerVerifier::enroll` trims >8 s via
            // `robust_window`, so we hand it the full capture.
            let f32_full = voice::to_16k_mono_f32(&s16le, rt, c);
            // Keep at least ~2.5 s of speech so the anchor is in the stable
            // regime (the extractor is fine down to 0.5 s, but short anchors are
            // weak; the capture is 4–8 s, so this rarely fires).
            const MIN_ENROLL: usize = 2 * 16_000;
            if f32_full.len() < MIN_ENROLL {
                push_ui_status(enroll_msg("⚠ 录音太短，请多说几句", "⚠ Too short, please speak a bit more"));
                push_ui_voice_busy(false);
                return;
            }
            tracing::info!(
                "[voice] enrollment anchoring on {:.1}s of capture (whole-clip, stable regime)",
                f32_full.len() as f64 / 16000.0
            );

            // 3. Load the speaker model (download if needed).
            push_ui_status(enroll_msg("⏳ 加载/下载说话人模型…", "⏳ Loading / downloading speaker model…"));
            let Some(dir) = crate::models::ensure_speaker() else {
                push_ui_status(enroll_msg("⚠ 说话人模型下载失败", "⚠ Speaker model download failed"));
                push_ui_voice_busy(false);
                return;
            };
            let Some(path) = std::fs::read_dir(&dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok().map(|de| de.path()))
                .find(|p| p.extension().map(|x| x == "onnx").unwrap_or(false))
            else {
                push_ui_status(enroll_msg("⚠ 说话人模型文件缺失", "⚠ Speaker model file missing"));
                push_ui_voice_busy(false);
                return;
            };
            let sv = match SpeakerVerifier::load(&path) {
                Ok(v) => v,
                Err(e) => {
                    push_ui_status(format!("⚠ {}: {e}", enroll_msg("模型加载失败", "model load failed")));
                    push_ui_voice_busy(false);
                    return;
                }
            };

            // 4. Enroll + persist.
            match sv.enroll(&f32_full) {
                Ok(true) => {
                    save_owner_embedding(&sv);
                    // Also update the running loop's verifier (if any) so the
                    // new embedding takes effect immediately without restarting.
                    if let Some(slot) = LIVE_SPEAKER.get() {
                        if let Some(live) = slot.lock().unwrap().as_ref() {
                            live.restore_owner(sv.owner_embedding().unwrap_or_default());
                            tracing::info!("[voice] live speaker verifier updated");
                        }
                    }
                    push_ui_enroll_success();
                    tracing::info!("[voice] enrollment complete (dim={})", sv.dim());
                }
                Ok(false) => {
                    push_ui_status(enroll_msg("⚠ 录音太短，请多说几句再试", "⚠ Too short, please speak a bit more and retry"));
                }
                Err(e) => {
                    push_ui_status(format!("⚠ {}: {e}", enroll_msg("录入失败", "enrollment failed")));
                }
            }
            push_ui_voice_busy(false);
        })
        .expect("spawn enrollment thread");
}

/// The running voice-loop's speaker verifier (if any), so enrollment can
/// update it live without restarting the loop.
static LIVE_SPEAKER: std::sync::OnceLock<std::sync::Mutex<Option<Arc<SpeakerVerifier>>>> =
    std::sync::OnceLock::new();

/// Register the live speaker verifier (called by `run_loop` on startup).
fn register_live_speaker(sv: &Arc<SpeakerVerifier>) {
    let slot = LIVE_SPEAKER.get_or_init(|| std::sync::Mutex::new(None));
    *slot.lock().unwrap() = Some(Arc::clone(sv));
}

/// Check whether the LIVE mic sample (last ~1.5 s of the shared buffer) is the
/// owner. Returns `true` only when the speaker gate is on, enough audio is
/// available, AND the cosine similarity clears the threshold.
///
/// Window arithmetic: `rate` is samples/SECOND, so a 1.5 s window is
/// `1.5 * rate * ch * 2` bytes — NOT `1500 * rate * ch * 2` (that treated
/// 1500 as milliseconds and inflated the window 1000×, so the gate only ever
/// fired once the buffer had grown to many seconds — the "had to say it three
/// times before barge-in worked" bug).
fn live_mic_is_owner(
    sv: &SpeakerVerifier,
    in_rate: &AtomicU32,
    in_ch: &AtomicU32,
    mic: &MicBuf,
) -> bool {
    let rate = in_rate.load(Ordering::Relaxed).max(1);
    let ch = in_ch.load(Ordering::Relaxed).max(1);
    // Want ~2 s of the most recent mic data (bytes = seconds × rate × ch × 2).
    // 2 s (not 1.5 s): CAM++ embeddings are only stable on ≥2 s clips (see
    // `robust_window` in speaker.rs) — a 1.5 s window sits in the unstable
    // regime, which is what made the live owner check flicker around the
    // threshold ("had to say it three times before barge-in worked").
    let want_bytes = ((2_000 * rate as u64 * ch as u64 * 2) / 1000) as usize;
    let recent: Vec<u8> = {
        let g = mic_guard(&**mic);
        let len = g.len();
        if len < 2 {
            return false;
        }
        // saturating_sub, not `.max(0)`: `want_bytes` can legitimately exceed a
        // still-small `len` early in a session, so `len - want_bytes` would
        // underflow in debug and PANIC the voice-loop thread mid-playback (the
        // "only the first sentence works, then everything dies" bug). Saturate to
        // the whole buffer instead.
        let start = len.saturating_sub(want_bytes);
        g[start..].to_vec()
    };
    let f32 = voice::to_16k_mono_f32(&recent, rate, ch);
    // CAM++ embeddings are most stable on ≥2 s clips (see `robust_window`), but
    // a 1.5 s window can't supply that — score whatever we have rather than
    // refusing to check (refusing is what made barge-in lag seconds).
    if f32.is_empty() {
        return false;
    }
    sv.is_owner(&f32)
}


/// Speak the assistant's typed-reply aloud (TTS), sentence by sentence, as the
/// sentences arrive.
///
/// Used for the *typed* question path: while TTS is on, a typed question's
/// assistant answer is read out even though STT was never in the loop. The
/// sentences arrive on `sentence_rx` from the AI actor — the typed path
/// streams them exactly like the voice path (`ai::send_streaming`), so the
/// first sentence starts playing while the LLM is still generating the rest
/// (instead of waiting for the full reply).
///
/// Two things matter here, both learned the hard way:
///   * It must NOT run on the Slint event-loop thread — a reply's synthesis
///     takes many seconds and would freeze the UI. So it runs on a background
///     thread.
///   * The sentences are synthesized **one at a time, in order** (`synth_one`
///     sends one request to the shared TTS engine and blocks for its result
///     before the next is sent), so a single bad sentence can't sink the rest.
///
/// `record::play` is non-blocking (it queues the audio and starts the cpal
/// output stream, then returns), and that stream lives on the calling
/// thread's thread-local `P_AUDIO`. So this thread keeps itself alive until
/// the queued audio has fully played out — otherwise ending the thread would
/// drop the audio instance and cut off the tail of the reply.
///
/// **One reply at a time**: each call spawns a fresh player thread with its
/// own thread-local speaker stream, so asking B while A's reply is still
/// being read aloud would otherwise play BOTH answers simultaneously (two
/// streams, no shared state). To prevent that, every call begins a new
/// playback *session* (`record::begin_speak_session`); the previous session's
/// thread observes that it is stale at its next checkpoint, silences its own
/// stream and drops the rest of its reply. So when B's reply starts being
/// read, A's playback is removed.
///
/// **Anti-echo** is the crucial point: the voice-loop's mic runs free-running in
/// its own thread. If we don't mute it, it captures our own speaker output,
/// transcribes it, and triggers a *second* reply that plays on top of the first
/// (the "two voices overlapping" self-excitation). We therefore hold the shared
/// mute window open across the whole synthesize+play span. (Barge-in was tried
/// and removed: with no AEC the mic can't tell the user's voice from the speaker's
/// echo, so a loudness threshold just mis-fires on the AI's own echo.)
pub fn speak_reply(sentence_rx: std::sync::mpsc::Receiver<String>) {
    // Supersede any previous typed-reply playback: bump the session generation
    // so the previous reply's player thread silences itself (and stops
    // synthesizing) at its next checkpoint. Without this, asking B while A is
    // still being read aloud plays both answers at once — each player thread
    // owns its own thread-local speaker stream, so neither can silence the
    // other from the outside.
    let session = crate::record::begin_speak_session();
    // A stale "stop" from a previous reply must not kill this one instantly.
    crate::record::clear_speak_stop();
    // A stale TTS-synth cancel (from a previous turn's barge-in — the voice
    // loop's text-mode branch or the playback path both flip the process-wide
    // MATCHA_SYNTH_CANCEL flag) must not abort this reply's synthesis:
    // `synth_with_cancel` checks that flag at every generation checkpoint, so
    // without this reset every sentence of a later typed reply would fail with
    // "Matcha generate failed or cancelled".
    crate::tts_proc::tts_reset_cancel();
    std::thread::Builder::new()
        .name("chatx-tts-typed-reply".into())
        .spawn(move || {
            let mut played = 0usize;
            let mut received = 0usize;
            loop {
                // A "stop" was pressed, or a newer reply has superseded this
                // one: silence what's playing (our own thread-local stream)
                // and drop the rest of the reply.
                if crate::record::speak_stop_requested() || crate::record::speak_session_stale(session) {
                    crate::record::stop_playback();
                    break;
                }
                // Wait for the next sentence from the LLM, polling in short
                // slices so the stop/stale check above keeps running — the LLM
                // can be silent for seconds between sentences, and a superseded
                // player must not sit blocked on a plain `recv` meanwhile.
                match sentence_rx.recv_timeout(std::time::Duration::from_millis(100)) {
                    Ok(s) => {
                        received += 1;
                        let s = s.trim().to_string();
                        if s.is_empty() {
                            continue;
                        }
                        match synth_one(&s) {
                            Ok(a) => {
                                let s16le = voice::f32_to_s16le(&a.samples);
                                match crate::record::play(s16le, a.sample_rate, 1) {
                                    Ok(_) => {
                                        played += 1;
                                    }
                                    Err(e) => {
                                        tracing::warn!("[voice] speak_reply: playback failed ({e})");
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "[voice] speak_reply: sentence failed ({e}); continuing with rest"
                                );
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }

            // Keep this thread (and its thread-local speaker stream) alive until
            // the queued audio has *actually* drained — otherwise ending the
            // thread drops the stream and cuts off the tail of the reply. Waiting
            // on the real queue length (rather than a synth-time-vs-play-time
            // guess) is what fixes the "reply stops early" bug when synthesis is
            // slower than real time. Cap the wait so a stuck audio device can't
            // wedge us forever.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5 * 60);
            loop {
                // Stop requested, or a newer reply has superseded this one:
                // silence immediately instead of waiting out the queue (which
                // could be minutes).
                if crate::record::speak_stop_requested() || crate::record::speak_session_stale(session) {
                    crate::record::stop_playback();
                    break;
                }
                let rem = crate::record::remaining_ms();
                if rem == 0 || std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(rem.min(100).max(1)));
            }
            tracing::info!(
                "[voice] speak_reply: typed-reply TTS done over {} sentence(s), {} played",
                received,
                played
            );
        })
        .expect("spawn typed-reply TTS thread");
}

/// A weak reference to the main UI, set once by `crate::lib` on startup, so the
/// voice loop (a non-UI thread) can surface the transcript without holding a
/// strong reference.
static UI_WEAK: std::sync::Mutex<Option<slint::Weak<crate::MainWindow>>> =
    std::sync::Mutex::new(None);

pub fn set_ui(weak: slint::Weak<crate::MainWindow>) {
    *UI_WEAK.lock().unwrap() = Some(weak);
}

fn ui_weak() -> Option<slint::Weak<crate::MainWindow>> {
    UI_WEAK.lock().unwrap().clone()
}
