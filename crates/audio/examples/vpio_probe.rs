//! macOS VoiceProcessingIO (VPIO) echo-cancellation probe.
//!
//! VPIO is Apple's voice-processing AudioUnit (subtype `vpio`) — the same
//! stack FaceTime / CallKit use for AEC + noise suppression + AGC. This probe
//! opens a **full-duplex VPIO unit**:
//!
//!   * the **render callback** supplies a test tone — this is the AEC far-end
//!     reference (VPIO cancels the echo of what *it* renders);
//!   * the **input callback** captures the processed mic signal.
//!
//! It measures the mic level in three phases:
//!
//!   A: VPIO renders silence, nothing else plays  → baseline (noise floor)
//!   B: VPIO renders the tone                     → mic level, AEC on
//!   C: VPIO renders silence, a *separate cpal output stream* plays the same
//!      tone                                       → does VPIO cancel
//!      playback that did NOT go through it?
//!
//! Interpretation:
//!   * B ≈ A  → VPIO's AEC cancels the echo of audio rendered through the
//!     unit itself. The app must therefore route TTS playback through VPIO
//!     (not a separate cpal output stream) for barge-in to work.
//!   * C ≈ A  → bonus: VPIO cancels system-wide echo (integration can stay
//!     cpal-based). C ≫ A (expected) confirms the far-end reference must be
//!     the VPIO-rendered signal.
//!
//! Run: `cargo run -p audio --example vpio_probe --release`
#![cfg(target_os = "macos")]

use coreaudio::audio_unit::render_callback::{self, data};
use coreaudio::audio_unit::{AudioUnit, Element, IOType, Scope};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// kAudioOutputUnitProperty_EnableIO — stable Apple constant.
const ENABLE_IO: u32 = 2003;

/// Test tone frequencies (Hz) — a two-tone mix is a demanding-but-realistic
/// AEC target (broadband-ish, sustained).
const TONE_FREQS: [f64; 2] = [440.0, 1500.0];
/// Tone amplitude (linear, [-1, 1]).
const TONE_AMP: f64 = 0.2;

#[derive(Default)]
struct Stats {
    mic_sum_sq: f64,
    mic_samples: usize,
    out_frames: usize,
}

fn take_stats(stats: &Arc<Mutex<Stats>>) -> (f64, usize, usize) {
    let mut g = stats.lock().unwrap_or_else(|p| p.into_inner());
    let out = (g.mic_sum_sq, g.mic_samples, g.out_frames);
    g.mic_sum_sq = 0.0;
    g.mic_samples = 0;
    g.out_frames = 0;
    out
}

fn rms_db(sum_sq: f64, n: usize) -> f64 {
    if n == 0 || sum_sq <= 0.0 {
        f64::NEG_INFINITY
    } else {
        20.0 * (sum_sq / n as f64).sqrt().log10()
    }
}

fn tone_value(t: f64) -> f32 {
    let mut v = 0.0;
    for &f in &TONE_FREQS {
        v += (t * f * 2.0 * std::f64::consts::PI).sin();
    }
    (TONE_AMP * v / TONE_FREQS.len() as f64) as f32
}

fn main() {
    let stats = Arc::new(Mutex::new(Stats::default()));
    let play_tone = Arc::new(AtomicBool::new(false));

    // ── open the VPIO unit ──────────────────────────────────────────────────
    let mut unit = match AudioUnit::new(IOType::VoiceProcessingIO) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("✗ VPIO unit create failed: {e:?}");
            std::process::exit(1);
        }
    };
    // Best effort: enable the input scope (VPIO is bidirectional by design;
    // cpal sets the same property for its HalOutput input streams).
    let _ = unit.set_property(ENABLE_IO, Scope::Input, Element::Input, Some(&1u32));

    let in_fmt = unit.input_stream_format().ok();
    let out_fmt = unit.output_stream_format().ok();
    println!("VPIO input format : {in_fmt:?}");
    println!("VPIO output format: {out_fmt:?}");
    let rate = in_fmt
        .as_ref()
        .map(|f| f.sample_rate)
        .or_else(|| out_fmt.as_ref().map(|f| f.sample_rate))
        .unwrap_or(48_000.0);
    println!("VPIO sample rate  : {rate} Hz\n");

    // ── input callback: measure the (processed) mic ────────────────────────
    let stats_in = stats.clone();
    if let Err(e) = unit.set_input_callback(
        move |args: render_callback::Args<data::Interleaved<f32>>| {
            let mut sum = 0f64;
            for &s in args.data.buffer.iter() {
                let v = s as f64;
                sum += v * v;
            }
            let mut g = stats_in.lock().unwrap_or_else(|p| p.into_inner());
            g.mic_sum_sq += sum;
            g.mic_samples += args.data.buffer.len();
            Ok(())
        },
    ) {
        eprintln!("✗ input callback install failed (stream-format mismatch?): {e:?}");
        std::process::exit(1);
    }

    // ── render callback: supply the tone (the AEC far-end reference) ───────
    // NOTE: VPIO's OUTPUT scope negotiates NON-interleaved f32 (probe output:
    // flags IS_FLOAT | IS_PACKED | IS_NON_INTERLEAVED, 2 ch), so the render
    // callback must use `data::NonInterleaved<f32>` — the input scope, by
    // contrast, is interleaved (1 ch).
    let play = play_tone.clone();
    let stats_out = stats.clone();
    let mut tone_phase = 0.0f64; // seconds at the start of each callback
    if let Err(e) = unit.set_render_callback(
        move |mut args: render_callback::Args<data::NonInterleaved<f32>>| {
            let mut frames = 0usize;
            for ch_data in args.data.channels_mut() {
                frames = ch_data.len();
                if play.load(Ordering::Relaxed) {
                    for (frame, s) in ch_data.iter_mut().enumerate() {
                        *s = tone_value(tone_phase + frame as f64 / rate);
                    }
                } else {
                    for s in ch_data.iter_mut() {
                        *s = 0.0;
                    }
                }
            }
            tone_phase += frames as f64 / rate;
            let mut g = stats_out.lock().unwrap_or_else(|p| p.into_inner());
            g.out_frames += frames;
            Ok(())
        },
    ) {
        eprintln!("✗ render callback install failed: {e:?}");
        std::process::exit(1);
    }

    if let Err(e) = unit.start() {
        eprintln!("✗ unit start failed: {e:?}");
        std::process::exit(1);
    }

    // ── phases ──────────────────────────────────────────────────────────────
    let phase = |name: &str, dur: Duration| -> f64 {
        let t0 = Instant::now();
        std::thread::sleep(dur);
        let (sum_sq, n, out_frames) = take_stats(&stats);
        let db = rms_db(sum_sq, n);
        println!(
            "{name:<46} mic rms = {:>10}  ({n} samples in, {out_frames} frames rendered in {:.1}s)",
            fmt_db(db),
            t0.elapsed().as_secs_f64()
        );
        db
    };

    println!("Phase A: VPIO renders silence (baseline / noise floor)");
    let a_db = phase("A  VPIO silence", Duration::from_secs(2));

    println!("\nPhase B: VPIO renders the tone (AEC far-end = same unit)");
    play_tone.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(200));
    let b_db = phase("B  VPIO tone, AEC on", Duration::from_secs(4));
    play_tone.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(200));

    println!("\nPhase C: VPIO silent, separate cpal output plays the tone");
    // A completely separate cpal output stream — if VPIO's AEC only references
    // its own rendered audio, the mic will hear this echo (C ≫ A).
    let _cpal_stream = build_cpal_tone_stream();
    let c_db = phase("C  cpal tone, VPIO silent", Duration::from_secs(4));

    // Phase D (control): with VPIO stopped, measure the RAW mic via a plain
    // cpal input stream while the cpal output keeps playing the tone. This is
    // the uncancelled echo level — i.e. what the app's current cpal-based mic
    // path sees. Comparing D against B/C tells us whether VPIO's AEC actually
    // suppressed anything (or whether the echo path is simply weak at this
    // volume).
    let _ = unit.stop();
    println!("\nPhase D: VPIO stopped — raw cpal input, cpal output still playing");
    let d_db = measure_raw_mic_db(Duration::from_secs(4));
    println!(
        "D  raw echo (no VPIO)                    mic rms = {}",
        fmt_db(d_db)
    );

    // ── summary ─────────────────────────────────────────────────────────────
    println!("\nSummary (mic RMS, dBFS):");
    println!("  A  VPIO silence (baseline)      = {}", fmt_db(a_db));
    println!("  B  VPIO renders tone (AEC on)   = {}", fmt_db(b_db));
    println!("  C  cpal tone, VPIO silent       = {}", fmt_db(c_db));
    println!("  D  raw echo, no VPIO (control)  = {}", fmt_db(d_db));
    println!("\nDone.");
}

fn fmt_db(db: f64) -> String {
    if db.is_infinite() && db.is_sign_negative() {
        "-inf dB".to_string()
    } else {
        format!("{db:.1} dB")
    }
}

/// Phase D control: open a plain cpal INPUT stream (no VPIO processing) and
/// measure the mic RMS for `dur` while the cpal output stream keeps playing the
/// tone. Returns the mic level in dBFS (−∞ when no samples arrive).
fn measure_raw_mic_db(dur: Duration) -> f64 {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let stats = Arc::new(Mutex::new(Stats::default()));
    let host = cpal::default_host();
    let Some(device) = host.default_input_device() else {
        eprintln!("  (no default input device)");
        return f64::NEG_INFINITY;
    };
    let Ok(config) = device.default_input_config() else {
        eprintln!("  (default input config failed)");
        return f64::NEG_INFINITY;
    };
    let config = config.config();
    let st = stats.clone();
    let stream = device.build_input_stream(
        &config,
        move |data: &[f32], _: &cpal::InputCallbackInfo| {
            let mut sum = 0f64;
            for &s in data.iter() {
                let v = s as f64;
                sum += v * v;
            }
            let mut g = st.lock().unwrap_or_else(|p| p.into_inner());
            g.mic_sum_sq += sum;
            g.mic_samples += data.len();
        },
        |err| eprintln!("cpal input error: {err}"),
        None,
    );
    let Ok(stream) = stream else {
        eprintln!("  (input stream build failed)");
        return f64::NEG_INFINITY;
    };
    if stream.play().is_err() {
        eprintln!("  (input stream play failed)");
        return f64::NEG_INFINITY;
    }
    std::thread::sleep(dur);
    let (sum_sq, n, _) = take_stats(&stats);
    drop(stream);
    rms_db(sum_sq, n)
}

/// Build + play a cpal output stream that renders the same test tone. Returns
/// `None` if no output device is available (phase C then measures silence).
fn build_cpal_tone_stream() -> Option<cpal::Stream> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let config = device.default_output_config().ok()?.config();
    let rate = config.sample_rate.0 as f64;
    let ch = config.channels as usize;
    let mut phase = 0.0f64;
    let stream = device
        .build_output_stream(
            &config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                let frames = data.len() / ch.max(1);
                for frame in 0..frames {
                    let v = tone_value(phase + frame as f64 / rate);
                    for c in 0..ch.max(1) {
                        data[frame * ch.max(1) + c] = v;
                    }
                }
                phase += frames as f64 / rate;
            },
            |err| eprintln!("cpal output error: {err}"),
            None,
        )
        .ok()?;
    stream.play().ok()?;
    Some(stream)
}