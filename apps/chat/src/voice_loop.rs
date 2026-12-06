//! The live voice assistant loop: mic → VAD (endpointing) → STT → LLM → TTS → speaker.
//!
//! Runs on a **dedicated thread** that owns all the (thread-confined, `!Send`)
//! Candle engines plus the cpal mic/speaker streams. The UI never touches the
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
use voice::{Stt, SynthAudio, Vad};

/// Mic frames captured by the cpal callback (s16le), drained by the loop.
type MicBuf = Arc<Mutex<Vec<u8>>>;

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
const NOISE_END_MULT: f32 = 1.4; // end gate = floor × this (only true quiet counts)
const NOISE_END_MIN: f32 = 0.01; // keep the end gate above true digital silence
const NOISE_END_MAX: f32 = 0.05; // keep the end gate below real speech
const END_SILENCE_FRAMES: usize = 65; // ~65 ms of sustained silence ends an utterance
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

/// Build the VAD + STT engines. Returns an error if models are not available.
fn build_engines() -> Result<(Box<dyn Vad>, Box<dyn Stt>), String> {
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

    Ok((vad, stt))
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
            let mut g = sink.lock().unwrap();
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

    let handle = std::thread::Builder::new()
        .name("chatx-voice-loop".into())
        .spawn(move || {
            // Build engines (VAD auto-download + STT load). TTS is shared
            // process-wide (see [`synth_stream`]).
            let (mut vad, stt) = match build_engines() {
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
            run_loop(
                &mut audio, &mut *vad, &*stt, &l_mic, &l_rate, &l_ch, &l_stop,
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
    mic: &MicBuf,
    in_rate: &AtomicU32,
    in_ch: &AtomicU32,
    stop: &AtomicBool,
) {
    let mut f32_buf: VecDeque<f32> = VecDeque::new(); // 16 kHz mono, drain order
    let mut speech: Vec<f32> = Vec::new(); // current utterance (16 kHz mono)
    let mut active = false;
    let mut silence_frames = 0usize;
    let mut stt_stream: Option<Box<dyn voice::SttStream>> = None;
    // Running noise-floor estimate → start/end thresholds (see NoiseFloor).
    let mut floor = NoiseFloor::new();
    // Log the floor + thresholds once per second so they're visible in the log.
    let mut floor_log = std::time::Instant::now();
    let mut log_floor = |floor: &NoiseFloor| {
        if floor_log.elapsed() < std::time::Duration::from_secs(1) {
            return;
        }
        floor_log = std::time::Instant::now();
        tracing::info!(
            "[voice] noise floor={:.4}  start>{:.4}  end<{:.4}",
            floor.floor,
            floor.start,
            floor.end
        );
    };
    // Anti-echo mute window is process-wide (see MUTE_UNTIL_MS) so the
    // typed-reply path (`speak_reply`) can set it too; this loop only reads it.

    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }

        let muted = is_muted();

        // Drain captured mic frames (s16le @ driver rate/ch) → 16 kHz mono f32.
        let frames = {
            let mut g = mic.lock().unwrap();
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
                log_floor(&floor);
                if rms >= floor.start {
                    active = true;
                    silence_frames = 0;
                    speech = vec![];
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
                // (the "only on silence frames" rule). Silence ends the
                // utterance once it drops below the adaptive end threshold.
                silence_frames = if rms < floor.end {
                    silence_frames + 1
                } else {
                    0
                };

                let n_frames = speech.len() / FRAME_SAMPLES;
                let done = silence_frames >= END_SILENCE_FRAMES || n_frames >= MAX_UTTERANCE_FRAMES;
                if done && n_frames >= MIN_UTTERANCE_FRAMES {
                    vad.reset();

                    // Finalize streaming STT
                    let text = if let Some(mut s) = stt_stream.take() {
                        s.finish_streaming().ok()
                    } else {
                        None
                    };

                    let (played, barged) =
                        handle_utterance(audio, vad, stt, &speech, text, stop, mic);
                    speech.clear();
                    active = false;
                    silence_frames = 0;
                    if played > 0.0 {
                        if barged {
                            // Barge-in: `play_paced` already waited for the
                            // speaker to finish its tail, and the user is
                            // mid-sentence on the NEW utterance — keep the mic
                            // open so the next words aren't lost.
                            tracing::info!("[voice] barge-in — skipping anti-echo mute");
                        } else {
                            // Mute only for the audio the speaker has NOT yet
                            // played (the queued tail), not the whole reply.
                            // `remaining_time()` decays in real time as the
                            // speaker drains, so the mute window and the
                            // remaining playback expire together — the mic
                            // reopens the instant the AI goes quiet, instead of
                            // eating the start of the user's next utterance.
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
    play_paced(audio, &sentence_rx, &cancelled, mic)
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
    sentence_rx: &std::sync::mpsc::Receiver<String>,
    cancelled: &impl Fn() -> bool,
    mic: &MicBuf,
) -> (f32, bool) {
    // Returns (played_seconds, barged_in). `barged_in` tells the caller to skip
    // the anti-echo mute so the mic stays open for the user's new utterance.
    use std::sync::mpsc::TryRecvError;

    // TTS off (icon greyed) — text-only mode: no synthesis/playback, so there's
    // nothing to barge into and no speaker to worry about. We MUST drain the
    // sentence channel until the actor disconnects (LLM done) so the full reply
    // is rendered and its Row/Text/Done events land on the shared OUT channel
    // before the voice loop starts the next utterance's ASR (otherwise they
    // interleave and scramble the UI).
    if !crate::tts_proc::tts_enabled() {
        while sentence_rx.recv().is_ok() {}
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
        // assistant's sentences. We only trust the mic while the speaker is
        // (nearly) idle — no AEC, so while the speaker is loud we can't tell
        // the user's voice from the AI's echo. `remaining_time()` is the
        // speaker's queued-audio seconds, so `< 0.4` means "not sounding".
        // When the mic is loud we do a short *sustained* confirmation (a cough
        // or keyboard click won't stay loud for this long) before interrupting.
        if audio.remaining_time() < 0.4 && mic_recent_rms(mic, 2 * 48_000) > BARGE_IN_RMS {
            let mut sustained = true;
            for _ in 0..BARGE_IN_SAMPLES {
                std::thread::sleep(std::time::Duration::from_millis(BARGE_IN_SAMPLE_MS));
                if mic_recent_rms(mic, 2 * 48_000) <= BARGE_IN_RMS {
                    sustained = false;
                    break;
                }
            }
            if sustained {
                tracing::info!("[voice] barge-in detected — interrupting reply");
                barged = true;
                crate::ai::cancel_turn();
                break 'outer;
            }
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
                } else if wait_start.elapsed() > std::time::Duration::from_secs(120) {
                    break 'outer;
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
        // Barge-in "natural tail": let the already-queued audio finish playing
        // (a human-like wrap-up) BEFORE handing back to the mic. Without this,
        // run_loop would start capturing/ASR-ing the new utterance while the old
        // TTS is still sounding, and (no AEC) that leftover echo would bleed
        // into the new transcript. Wait for the speaker to drain, capped so a
        // stuck device can't wedge us.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while audio.remaining_time() > 0.05 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        audio.stop_output();
        tracing::info!("[voice] barge-in tail finished; mic released for new utterance");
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
    crate::tts_proc::tts_synth(&text).map_err(|e| format!("TTS synth failed: {e}"))
}

/// Peek the mic buffer (without draining) and compute a rough RMS over the
/// most recent `n_bytes` of s16le data. Used for barge-in detection while
/// `play_paced` is blocking on the LLM — the mic is the only way to know
/// "the user started talking again" while the speaker is idle.
fn mic_recent_rms(mic: &MicBuf, n_bytes: usize) -> f32 {
    let g = mic.lock().unwrap();
    let len = g.len();
    if len < 2 {
        return 0.0;
    }
    let start = (len - n_bytes).max(0);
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

/// Split `text` into sentences for TTS, breaking on sentence-final
/// punctuation (CJK or Latin). A reply is synthesized one sentence at a time
/// (rather than as one big block), so a long reply reads out sentence-by-
/// sentence as it's produced instead of waiting for the whole thing — and a
/// single bad sentence can't sink the rest.
fn split_sentences(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        cur.push(c);
        if matches!(c, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '\n') {
            let s = cur.trim().to_string();
            if !s.is_empty() {
                out.push(s);
            }
            cur.clear();
        }
    }
    let s = cur.trim().to_string();
    if !s.is_empty() {
        out.push(s);
    }
    if out.is_empty() {
        let s = text.trim().to_string();
        if !s.is_empty() {
            out.push(s);
        }
    }
    out
}

/// Speak `text` aloud (TTS) and play it.
///
/// Used for the *typed* reply path: while voice mode is on (`voice-on`), a
/// typed question's assistant answer is read out even though STT was never in
/// the loop.
///
/// Two things matter here, both learned the hard way:
///   * It must NOT run on the Slint event-loop thread (the typed-reply path in
///     `ai::pump` calls this synchronously) — a reply's synthesis takes many
///     seconds and would freeze the UI. So it runs on a background thread.
///   * The reply is split into sentences and synthesized **one at a time, in
///     order** (`synth_one` sends one request to the shared worker and blocks
///     for its result before the next is sent). The old code sent the *whole*
///     reply as a single request and waited for it, so a long reply could take
///     minutes and looked like "nothing plays". Sentence-by-sentence means the
///     first sentence starts playing almost immediately.
///
/// `record::play` is non-blocking (it queues the audio and starts the cpal
/// output stream, then returns), and that stream lives on the calling
/// thread's thread-local `P_AUDIO`. So this thread keeps itself alive until
/// the queued audio has fully played out — otherwise ending the thread would
/// drop the audio instance and cut off the tail of the reply.
///
/// **Anti-echo** is the crucial point: the voice-loop's mic runs free-running in
/// its own thread. If we don't mute it, it captures our own speaker output,
/// transcribes it, and triggers a *second* reply that plays on top of the first
/// (the "two voices overlapping" self-excitation). We therefore hold the shared
/// mute window open across the whole synthesize+play span. (Barge-in was tried
/// and removed: with no AEC the mic can't tell the user's voice from the speaker's
/// echo, so a loudness threshold just mis-fires on the AI's own echo.)
pub fn speak_reply(text: &str) {
    let sentences = split_sentences(text);
    if sentences.is_empty() {
        return;
    }
    // A stale "stop" from a previous reply must not kill this one instantly.
    crate::record::clear_speak_stop();
    // Deafen the mic generously for the whole operation (length-proportional),
    // and re-extend it after every sentence is queued (below) so a long reply
    // never re-exposes the mic mid-playback.
    let total_chars: u64 = sentences.iter().map(|s| s.chars().count() as u64).sum();
    mute_for(total_chars.saturating_mul(400).saturating_add(8_000));
    std::thread::Builder::new()
        .name("chatx-tts-typed-reply".into())
        .spawn(move || {
            let mut played = 0usize;
            for sent in &sentences {
                // A "stop" was pressed: silence what's playing (our own
                // thread-local stream) and drop the rest of the reply.
                if crate::record::speak_stop_requested() {
                    crate::record::stop_playback();
                    break;
                }
                match synth_one(sent) {
                    Ok(a) => {
                        let s16le = voice::f32_to_s16le(&a.samples);
                        match crate::record::play(s16le, a.sample_rate, 1) {
                            Ok(_) => {
                                played += 1;
                                // Keep the mic deafened while this sentence —
                                // and the tail still queued after it — is
                                // audible, plus a margin for any further synth.
                                mute_for(crate::record::remaining_ms().saturating_add(4_000));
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

            // Keep this thread (and its thread-local speaker stream) alive until
            // the queued audio has *actually* drained — otherwise ending the
            // thread drops the stream and cuts off the tail of the reply. Waiting
            // on the real queue length (rather than a synth-time-vs-play-time
            // guess) is what fixes the "reply stops early" bug when synthesis is
            // slower than real time. Cap the wait so a stuck audio device can't
            // wedge us forever.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5 * 60);
            loop {
                // Stop requested: silence immediately instead of waiting out
                // the queue (which could be minutes).
                if crate::record::speak_stop_requested() {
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
                sentences.len(),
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
