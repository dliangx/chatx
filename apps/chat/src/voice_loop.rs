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
//! 6. synthesizes the reply with Qwen3-TTS ([`voice::tts::QwenTts`]) and plays
//!    it on the speaker.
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
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use slint::ComponentHandle;

use voice::stt::QwenStt;
use voice::tts::QwenTts;
use voice::vad::SileroVad;
use voice::{Stt, Tts, Vad};

/// Mic frames captured by the cpal callback (s16le), drained by the loop.
type MicBuf = Arc<Mutex<Vec<u8>>>;

/// Hard cap on the shared mic buffer (~30 s at 48 kHz stereo) so a stalled
/// loop cannot grow it unbounded.
const MIC_BUF_CAP: usize = 30 * 48_000 * 2 * 2;

// Energy endpointing tuning (16 kHz). Speech RMS is typically 0.02–0.3;
// noise/silence is < 0.01.
const FRAME_SAMPLES: usize = 160; // 10 ms @ 16 kHz
const START_RMS: f32 = 0.028; // speech start threshold
const END_RMS: f32 = 0.018; // speech-end (silence) threshold
const END_SILENCE_FRAMES: usize = 55; // ~550 ms of silence ends an utterance
const MIN_UTTERANCE_FRAMES: usize = 30; // ~300 ms — ignore blips
const MAX_UTTERANCE_FRAMES: usize = 2000; // ~20 s — cut long rambles

/// The running voice loop's stop flag (`Some` while active).
static VOICE_STOP: std::sync::Mutex<Option<Arc<AtomicBool>>> = std::sync::Mutex::new(None);
/// The loop thread handle (for joining on stop).
static VOICE_THREAD: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

/// True while the voice loop is running (for the UI to reflect state).
pub fn is_active() -> bool {
    VOICE_STOP.lock().unwrap().is_some()
}

/// Build the three engines for the current model selections, with mock
/// fallbacks when a model is not downloaded. Called on the loop thread.
fn build_engines() -> (Box<dyn Vad>, Box<dyn Stt>, Box<dyn Tts>) {
    // VAD — tiny; auto-downloaded if missing. Falls back to mock on failure.
    let vad: Box<dyn Vad> = match crate::models::ensure_vad() {
        Some(dir) => match SileroVad::load(dir.join("model.onnx")) {
            Ok(v) => Box::new(v),
            Err(e) => {
                tracing::warn!("[voice] VAD load failed ({e}); using mock VAD");
                Box::new(voice::mock::MockVad)
            }
        },
        None => {
            tracing::warn!("[voice] no VAD model available; using mock VAD");
            Box::new(voice::mock::MockVad)
        }
    };

    // STT — Qwen3-ASR. Falls back to mock when no model is selected/downloaded.
    let stt: Box<dyn Stt> = match crate::models::selected_stt_dir() {
        Some(dir) => match QwenStt::load(&dir) {
            Ok(s) => Box::new(s),
            Err(e) => {
                tracing::warn!("[voice] STT load failed ({e}); using mock STT");
                Box::new(voice::mock::MockStt)
            }
        },
        None => {
            tracing::warn!("[voice] no STT model selected; using mock STT");
            Box::new(voice::mock::MockStt)
        }
    };

    // TTS — Qwen3-TTS. Falls back to mock when no voice is selected/downloaded.
    let tts: Box<dyn Tts> = match crate::models::selected_tts_dir() {
        Some(dir) => match QwenTts::load(&dir) {
            Ok(t) => Box::new(t),
            Err(e) => {
                tracing::warn!("[voice] TTS load failed ({e}); using mock TTS");
                Box::new(voice::mock::MockTts)
            }
        },
        None => {
            tracing::warn!("[voice] no TTS voice selected; using mock TTS");
            Box::new(voice::mock::MockTts)
        }
    };

    (vad, stt, tts)
}

/// Start continuous listening: spawn a dedicated thread that opens the mic and
/// runs the endpointing → STT → LLM → TTS → speaker loop.
///
/// Idempotent — a call while already active is a no-op.
pub fn start() {
    if VOICE_STOP.lock().unwrap().is_some() {
        return;
    }

    let mic: MicBuf = Arc::new(Mutex::new(Vec::new()));
    let in_rate = Arc::new(AtomicU32::new(48_000));
    let in_ch = Arc::new(AtomicU32::new(2));
    let stop = Arc::new(AtomicBool::new(false));

    // The cpal input callback (OS audio thread) pushes s16le frames into `mic`.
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
            // Build the engines first (VAD auto-download + STT/TTS load). This
            // runs before the mic opens, so no audio is captured while models
            // are still loading. Mocks are used whenever a model is missing.
            let (mut vad, stt, tts) = build_engines();

            // Open the mic on THIS thread (cpal streams are thread-confined).
            let mut audio = audio::Audio::new();
            if let Err(e) = audio.start_input() {
                tracing::error!("[voice] could not open mic: {e}");
                audio::clear_input_sink();
                *VOICE_STOP.lock().unwrap() = None;
                return;
            }
            tracing::info!(
                "[voice] mic open: {} Hz / {} ch",
                audio.in_rate(),
                audio.in_channels()
            );
            run_loop(&mut audio, &mut *vad, &*stt, &*tts, &l_mic, &l_rate, &l_ch, &l_stop);

            // Tear down on exit (same thread that opened the streams).
            audio.stop_input();
            audio::clear_input_sink();
            tracing::info!("[voice] loop exited; mic released");
        })
        .expect("spawn voice loop thread");

    *VOICE_STOP.lock().unwrap() = Some(stop);
    *VOICE_THREAD.lock().unwrap() = Some(handle);
}

/// Stop listening: signal the loop to end, join it, and clear the mic sink.
/// Idempotent.
pub fn stop() {
    if let Some(flag) = VOICE_STOP.lock().unwrap().as_ref() {
        flag.store(true, Ordering::SeqCst);
    }
    // Join so the cpal streams (owned by the loop thread) are released before
    // we clear the global sink (avoids a stray callback after teardown).
    if let Some(h) = VOICE_THREAD.lock().unwrap().take() {
        let _ = h.join();
    }
    audio::clear_input_sink();
    *VOICE_STOP.lock().unwrap() = None;
}

/// The core endpointing → STT → LLM → TTS → speaker loop.
fn run_loop(
    audio: &mut audio::Audio,
    vad: &mut dyn Vad,
    stt: &dyn Stt,
    tts: &dyn Tts,
    mic: &MicBuf,
    in_rate: &AtomicU32,
    in_ch: &AtomicU32,
    stop: &AtomicBool,
) {
    let mut f32_buf: VecDeque<f32> = VecDeque::new(); // 16 kHz mono, drain order
    let mut speech: Vec<f32> = Vec::new(); // current utterance (16 kHz mono)
    let mut active = false;
    let mut silence_frames = 0usize;

    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }

        // Drain captured mic frames (s16le @ driver rate/ch) → 16 kHz mono f32.
        let frames = {
            let mut g = mic.lock().unwrap();
            let n = g.len() - (g.len() % 2); // whole s16 samples
            g.drain(..n).collect::<Vec<u8>>()
        };
        if !frames.is_empty() {
            let rate = in_rate.load(Ordering::Relaxed);
            let ch = in_ch.load(Ordering::Relaxed);
            f32_buf.extend(voice::to_16k_mono_f32(&frames, rate, ch));
        }

        // Process in 10 ms frames for smooth endpointing.
        while f32_buf.len() >= FRAME_SAMPLES {
            let frame: Vec<f32> = f32_buf.drain(..FRAME_SAMPLES).collect();
            let rms = rms(&frame);

            if !active {
                if rms >= START_RMS {
                    active = true;
                    silence_frames = 0;
                    speech = frame;
                }
            } else {
                speech.extend_from_slice(&frame);
                silence_frames = if rms < END_RMS { silence_frames + 1 } else { 0 };

                let n_frames = speech.len() / FRAME_SAMPLES;
                let done = silence_frames >= END_SILENCE_FRAMES || n_frames >= MAX_UTTERANCE_FRAMES;
                if done && n_frames >= MIN_UTTERANCE_FRAMES {
                    vad.reset();
                    handle_utterance(audio, vad, stt, tts, &speech);
                    speech.clear();
                    active = false;
                    silence_frames = 0;
                }
            }
        }

        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// VAD-trim → STT → LLM → TTS → speaker for one captured utterance.
fn handle_utterance(
    audio: &mut audio::Audio,
    vad: &mut dyn Vad,
    stt: &dyn Stt,
    tts: &dyn Tts,
    utterance_16k: &[f32],
) {
    // Trim the captured region with the VAD (union of its speech segments);
    // fall back to the whole region if the VAD found nothing.
    let segs = vad.detect(utterance_16k).unwrap_or_default();
    let (seg_start, seg_end) = if segs.is_empty() {
        (0, utterance_16k.len())
    } else {
        let start = segs.iter().map(|s| s.start).min().unwrap_or(0);
        let end = segs.iter().map(|s| s.end).max().unwrap_or(utterance_16k.len());
        (start, end.min(utterance_16k.len()).max(start))
    };
    let region = &utterance_16k[seg_start..seg_end];
    if region.len() < MIN_UTTERANCE_FRAMES * FRAME_SAMPLES {
        tracing::debug!("[voice] utterance too short ({} samples) — skipped", region.len());
        return;
    }
    tracing::info!("[voice] utterance captured: {:.1}s", region.len() as f32 / 16000.0);

    // STT.
    let text = match stt.transcribe(region) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("[voice] STT failed: {e}");
            return;
        }
    };
    tracing::info!("[voice] transcribed: {text:?}");

    // Flash the transcript in the UI + persist the user turn (the transcript)
    // to the running conversation, exactly like a typed turn.
    crate::persist_voice_user_turn(text.clone());
    if let Some(weak) = ui_weak() {
        let t = text.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.global::<crate::AiAssistantState>()
                .set_voice_heard(slint::SharedString::from(t));
        });
    }

    // LLM (a normal assistant turn — streamed to the UI + persisted). Blocks
    // this loop thread until the reply is ready.
    let reply = match crate::ai::voice_turn(&text) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("[voice] LLM turn failed: {e}");
            return;
        }
    };
    if reply.trim().is_empty() {
        return;
    }

    // TTS + playback.
    let synth = match tts.synthesize(&reply) {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("[voice] TTS failed: {e}");
            return;
        }
    };
    let (out_rate, out_ch) = match audio.start_output() {
        Ok(rc) => rc,
        Err(e) => {
            tracing::warn!("[voice] start_output failed: {e}");
            return;
        }
    };
    // Resample the TTS output (typically 24 kHz mono) to the speaker's
    // negotiated rate/channels, then queue it.
    let f32_mono = if synth.sample_rate == out_rate {
        synth.samples
    } else {
        voice::resample_f32(&synth.samples, synth.sample_rate, out_rate)
    };
    let s16le_mono = voice::f32_to_s16le(&f32_mono);
    let s16le = if out_ch == 1 {
        s16le_mono
    } else {
        audio::resample_s16le(&s16le_mono, out_rate, 1, out_rate, out_ch)
    };
    audio.queue_output(s16le);
    tracing::info!(
        "[voice] playing TTS reply: {:.1}s",
        f32_mono.len() as f32 / out_rate as f32
    );
}

/// RMS energy of a 16 kHz mono frame (f32 in [-1, 1]).
fn rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum: f32 = frame.iter().map(|s| s * s).sum();
    (sum / frame.len() as f32).sqrt()
}

/// A single long-lived worker thread that owns the (thread-confined,
/// multi-GB) TTS engine. `speak_reply` sends text in; the thread synthesizes +
/// plays it. Kept alive across calls so the model is loaded only once.
static SPEAK_TX: std::sync::Mutex<Option<std::sync::mpsc::Sender<String>>> =
    std::sync::Mutex::new(None);

/// Speak `text` aloud (TTS) and play it.
///
/// Used for the *typed* reply path: while voice mode is on (`voice-on`), a
/// typed question's assistant answer is read out even though STT was never in
/// the loop. The TTS engine is thread-confined (Candle) and multi-GB, so it
/// lives on a single long-lived worker thread (loaded once, see
/// [`SPEAK_TX`]); playback reuses the `record::play` path the voice loop's own
/// TTS output uses. No-ops (with a log) when no TTS voice is selected.
pub fn speak_reply(text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let Some(dir) = crate::models::selected_tts_dir() else {
        tracing::warn!("[voice] speak_reply: no TTS voice selected — not reading reply");
        return;
    };
    if SPEAK_TX.lock().unwrap().is_none() {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::Builder::new()
            .name("chatx-voice-speak".into())
            .spawn(move || speak_worker(dir, rx))
            .expect("spawn voice speak thread");
        *SPEAK_TX.lock().unwrap() = Some(tx);
    }
    if let Some(tx) = SPEAK_TX.lock().unwrap().as_ref() {
        if tx.send(text.to_string()).is_err() {
            tracing::warn!("[voice] speak_reply: speak worker gone — dropping reply");
        }
    }
}

/// The long-lived TTS worker: load the engine once, then synthesize + play each
/// queued reply until the sender is dropped (process exit).
fn speak_worker(dir: std::path::PathBuf, rx: std::sync::mpsc::Receiver<String>) {
    let tts = match voice::tts::QwenTts::load(&dir) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("[voice] speak_worker: TTS load failed ({e})");
            for _ in rx {} // drain so any pending senders unblock
            return;
        }
    };
    tracing::info!("[voice] speak_worker: TTS ready");
    while let Ok(text) = rx.recv() {
        let t0 = std::time::Instant::now();
        let synth = match tts.synthesize(&text) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("[voice] speak_worker: synth failed ({e})");
                continue;
            }
        };
        tracing::info!(
            "[voice] speak_worker: synth OK in {:.1}s ({} samples @ {} Hz)",
            t0.elapsed().as_secs_f32(),
            synth.samples.len(),
            synth.sample_rate
        );
        let s16le = voice::f32_to_s16le(&synth.samples);
        if let Err(e) = crate::record::play(s16le, synth.sample_rate, 1) {
            tracing::warn!("[voice] speak_worker: playback failed ({e})");
        } else {
            tracing::info!(
                "[voice] speak_worker: playing typed-reply TTS {:.1}s",
                synth.samples.len() as f32 / synth.sample_rate.max(1) as f32
            );
        }
    }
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
