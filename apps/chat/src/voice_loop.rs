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
//! 6. synthesizes the reply with Kokoro int8 TTS ([`voice::tts::KokoroTts`])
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
use voice::tts::KokoroTts;
use voice::vad::SileroVad;
use voice::{Stt, SynthAudio, Vad};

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

/// Build the VAD + STT engines for the current model selections, with mock
/// fallbacks when a model is not downloaded. Called on the loop thread.
///
/// TTS is deliberately NOT built here: it is loaded **once, process-wide**, by
/// the shared synth service ([`synth_stream`]) so the voice-reply path and the
/// typed-reply path reuse the *same* engine instead of each loading their own
/// copy.
fn build_engines() -> (Box<dyn Vad>, Box<dyn Stt>) {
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

    (vad, stt)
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
            let (mut vad, stt) = build_engines();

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
            run_loop(&mut audio, &mut *vad, &*stt, &l_mic, &l_rate, &l_ch, &l_stop);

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
            // Anti-echo window: discard incoming frames AND anything buffered
            // from before we entered the window, so it can't leak back in as
            // a fresh utterance once the window ends.
            f32_buf.clear();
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
                    // `handle_utterance` blocks through STT + LLM + TTS
                    // synthesis; it returns once playback has been queued, so
                    // "now" is the start of the audible window. It checks `stop`
                    // before each long step so a pressed stop button bails out
                    // before starting the next (possibly minutes-long) step.
                    let played = handle_utterance(audio, vad, stt, &speech, stop);
                    speech.clear();
                    active = false;
                    silence_frames = 0;
                    if played > 0.0 {
                        mute_for((played * 1000.0) as u64);
                        tracing::info!(
                            "[voice] muting mic for {:.1}s (anti-echo)",
                            played
                        );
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
    stop: &AtomicBool,
) -> f32 {
    let cancelled = || {
        if stop.load(Ordering::Relaxed) {
            tracing::info!("[voice] stop requested — skipping remaining steps");
            true
        } else {
            false
        }
    };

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
        return 0.0;
    }
    tracing::info!("[voice] utterance captured: {:.1}s", region.len() as f32 / 16000.0);

    // STT.
    if cancelled() {
        return 0.0;
    }
    let text = match stt.transcribe(region) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("[voice] STT failed: {e}");
            return 0.0;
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

    // LLM + TTS, streamed end-to-end: the LLM pushes each completed sentence
    // as it generates them; the paced consumer below synthesizes one at a time
    // (TTS is the slow stage) and feeds the speaker, so sentence 1 is already
    // playing while the LLM is still producing sentence 2.
    if cancelled() {
        return 0.0;
    }
    let sentence_rx = match crate::ai::voice_turn_stream(&text) {
        Ok(rx) => rx,
        Err(e) => {
            tracing::warn!("[voice] LLM turn failed: {e}");
            return 0.0;
        }
    };
    play_paced(audio, &sentence_rx, &cancelled)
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
) -> f32 {
    use std::sync::mpsc::TryRecvError;

    let (out_rate, out_ch) = match audio.start_output() {
        Ok(rc) => rc,
        Err(e) => {
            tracing::warn!("[voice] start_output failed: {e}");
            return 0.0;
        }
    };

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
        let done = top_up(sentence_rx, &mut pending);
        if done {
            llm_done = true;
        }

        if pending.is_empty() {
            if llm_done {
                break 'outer;
            }
            // No sentence ready yet — block until the LLM emits the next one.
            match sentence_rx.recv_timeout(std::time::Duration::from_secs(120)) {
                Ok(s) => {
                    let s = s.trim().to_string();
                    if !s.is_empty() {
                        pending.push_back(s);
                    }
                }
                Err(_) => {
                    llm_done = true;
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

    tracing::info!(
        "[voice] TTS reply done: {:.1}s over {} sentence(s)",
        total_played,
        synthed
    );
    total_played
}

/// Reduce LLM markdown/emoji to something Kokoro's g2p frontend can handle.
///
/// Without this, sentences containing `**bold**`, emoji (👏😊), code fences,
/// `[links](url)`, or `\n\n` paragraph breaks crash synthesis with
/// "Kokoro generate failed" — and because `play_paced` bails on the first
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
                    ' ' | '\t' | '\n' | '\r'
                        | ',' | '.' | '!' | '?' | ';' | ':'
                        | '\'' | '"' | '‘' | '’' | '“' | '”'
                        | '(' | ')' | '/' | '-' | '%' | '·' | '°'
                        | '，' | '。' | '！' | '？' | '；' | '：'
                        | '、' | '…' | '—' | '～'
                        | '（' | '）' | '【' | '】' | '《' | '》' | '〈' | '〉'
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

/// Synthesize a single sentence on the process-wide shared TTS engine and
/// return its audio. Blocks until the worker finishes this one sentence.
fn synth_one(text: &str) -> Result<SynthAudio, String> {
    // Clean markdown/emoji BEFORE synthesis so a sentence with `**`/emoji
    // doesn't crash the engine (see `clean_for_tts`).
    let text = clean_for_tts(text);
    if text.is_empty() {
        // Nothing speech-able in this sentence — skip it cleanly (the caller
        // treats this as "no audio", not an engine error).
        return Err("sentence had no speech-able text".to_string());
    }
    let Some(sender) = ensure_shared_synth() else {
        return Err("no TTS voice selected".to_string());
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel::<Result<SynthAudio, String>>();
    if sender.send((text, reply_tx)).is_err() {
        return Err("TTS worker gone".to_string());
    }
    reply_rx
        .recv_timeout(std::time::Duration::from_secs(120))
        .map_err(|e| format!("TTS synth timed out: {e}"))?
}

/// RMS energy of a 16 kHz mono frame (f32 in [-1, 1]).
fn rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum: f32 = frame.iter().map(|s| s * s).sum();
    (sum / frame.len() as f32).sqrt()
}

/// The process-wide TTS synthesis service.
///
/// The TTS engine is a single heavy instance, so it is owned by ONE thread.
/// Previously two threads each loaded their own copy (the voice-loop reply path
/// and the typed-reply path) — a duplicate set of multi-GB weights. Now ONE
/// long-lived thread owns the *only* engine; callers send text in over a
/// channel and receive the [`SynthAudio`] back, then play it on whatever
/// speaker they own (cpal streams are likewise thread-confined, so playback
/// stays on each caller's own thread).
///
/// A request is the text plus a one-shot channel to return the audio.
type SynthRequest = (String, std::sync::mpsc::Sender<Result<SynthAudio, String>>);

/// `None` until the first request; spawned lazily by [`ensure_shared_synth`].
static SHARED_SYNTH: std::sync::Mutex<Option<std::sync::mpsc::Sender<SynthRequest>>> =
    std::sync::Mutex::new(None);

/// Ensure the shared TTS thread is running and return its request sender.
///
/// Loads the engine (once, on the worker thread) and returns a [`Sender`] that
/// any caller can use to dispatch [`synth_stream`] requests. Idempotent:
/// subsequent calls reuse the same thread + engine.
fn ensure_shared_synth() -> Option<std::sync::mpsc::Sender<SynthRequest>> {
    {
        if let Some(tx) = SHARED_SYNTH.lock().unwrap().as_ref() {
            return Some(tx.clone());
        }
    }
    let dir = crate::models::selected_tts_dir()?;
    let (tx, rx) = std::sync::mpsc::channel::<SynthRequest>();
    std::thread::Builder::new()
        .name("chatx-tts-shared".into())
        .spawn(move || shared_synth_worker(dir, rx))
        .expect("spawn shared TTS thread");
    *SHARED_SYNTH.lock().unwrap() = Some(tx.clone());
    Some(tx)
}

/// The single long-lived TTS worker: load the engine once, then for each
/// request synthesize the text and ship the [`SynthAudio`] back over the
/// request's one-shot channel. Runs until the request sender is dropped
/// (process exit).
fn shared_synth_worker(dir: std::path::PathBuf, rx: std::sync::mpsc::Receiver<SynthRequest>) {
    // Read the app's language once, when the shared engine is first built
    // (it is the value persisted in the `settings` table under "lang", mirrored
    // into the thread-safe `trans::get_lang()`; defaults to "en" when unset).
    // A Chinese code picks a Mandarin voice, anything else English.
    let lang = crate::trans::get_lang();
    let tts = match KokoroTts::with_language(&dir, &lang) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("[voice] shared_tts: load failed ({e})");
            for (_text, reply_tx) in rx {
                let _ = reply_tx.send(Err(format!("TTS engine unavailable: {e}")));
            }
            return;
        }
    };
    tracing::info!("[voice] shared_tts: engine ready (lang={lang})");
    // One request = one sentence (the caller splits the reply). Synthesize it
    // and ship the audio back. The caller paces *when* to issue each request so
    // synthesis keeps up with playback without over-running.
    for (text, reply_tx) in rx {
        match tts.synth(&text) {
            Ok(a) => {
                if reply_tx.send(Ok(a)).is_err() {
                    tracing::warn!("[voice] shared_tts: caller dropped the reply");
                }
            }
            Err(e) => {
                let _ = reply_tx.send(Err(e.to_string()));
            }
        }
    }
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
    // Deafen the mic generously for the whole operation (length-proportional),
    // and re-extend it after every sentence is queued (below) so a long reply
    // never re-exposes the mic mid-playback.
    let total_chars: u64 = sentences.iter().map(|s| s.chars().count() as u64).sum();
    mute_for(total_chars.saturating_mul(400).saturating_add(8_000));
    std::thread::Builder::new()
        .name("chatx-tts-typed-reply".into())
        .spawn(move || {
            let start = std::time::Instant::now();
            let mut total_ms: u64 = 0;
            let mut played = 0usize;
            for sent in &sentences {
                match synth_one(sent) {
                    Ok(a) => {
                        let s16le = voice::f32_to_s16le(&a.samples);
                        match crate::record::play(s16le, a.sample_rate, 1) {
                            Ok(ms) => {
                                total_ms += ms;
                                played += 1;
                                // Keep the mic deafened while this sentence —
                                // and the tail still queued after it — is
                                // audible, plus a margin for any further synth.
                                mute_for(ms.saturating_add(4_000));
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

            // Keep the thread (and its thread-local audio stream) alive until
            // the queued audio has actually finished playing, so we don't drop
            // it mid-sentence. `total_ms` is the sum of every clip we queued;
            // some of it is already playing, so only sleep the remainder.
            let total = std::time::Duration::from_millis(total_ms);
            let elapsed = start.elapsed();
            if elapsed < total {
                std::thread::sleep(total - elapsed);
            }
            tracing::info!(
                "[voice] speak_reply: typed-reply TTS done ({:.1}s over {} sentence(s), {} played)",
                total.as_secs_f32(),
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
