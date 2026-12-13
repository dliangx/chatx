//! macOS VoiceProcessingIO (VPIO) backend — Apple's system voice processing
//! (AEC + noise suppression + AGC, the FaceTime/CallKit stack).
//!
//! One full-duplex unit carries both directions: the input callback delivers
//! the processed mic to the app; the render callback drains the speaker queue,
//! which doubles as the AEC far-end reference (VPIO only cancels the echo of
//! audio rendered through the unit itself, so TTS must go through it).
//! Negotiated formats (44.1 kHz): input 1-ch interleaved f32, output 2-ch
//! NON-interleaved f32.

use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use coreaudio::audio_unit::render_callback::{self, data};
use coreaudio::audio_unit::{AudioUnit, Element, IOType, Scope};

/// `kAudioOutputUnitProperty_EnableIO` (Apple constant 2003).
const ENABLE_IO: u32 = 2003;

/// A full-duplex VPIO unit shared by the mic and speaker paths. Each direction
/// is gated by its own flag; the OS audio thread runs the callbacks installed
/// at creation.
pub struct Vpio {
    unit: AudioUnit,
    in_rate: u32,
    in_ch: u32,
    out_rate: u32,
    out_ch: u32,
    input_on: Arc<AtomicBool>,
    output_on: Arc<AtomicBool>,
    started: bool,
}

impl Vpio {
    /// Create the unit and install both callbacks; call [`Vpio::start`] to run.
    /// `out_queue` is the shared s16le speaker FIFO, drained by the render
    /// callback as `(out_rate, out_ch)` interleaved s16le.
    ///
    /// `enable_input_scope` gates the unit's INPUT (mic) scope: VPIO is a
    /// full-duplex voice-processing unit, so once the unit is started with its
    /// input scope enabled the OS treats the app as recording — macOS lights the
    /// orange mic indicator even if the app never reads a sample. A speaker-only
    /// unit (TTS playback) must therefore pass `false` so the mic stays OFF;
    /// only a unit that actually captures (the voice loop / a call) passes
    /// `true`.
    pub fn create(out_queue: Arc<Mutex<VecDeque<u8>>>, enable_input_scope: bool) -> Result<Self, String> {
        let mut unit = AudioUnit::new(IOType::VoiceProcessingIO)
            .map_err(|e| format!("VPIO unit create failed: {e:?}"))?;
        // Best effort: VPIO is bidirectional; enabling the input scope mirrors
        // cpal's HalOutput. If it fails, input stays silent. Setting it to the
        // requested state (0 for a speaker-only unit) keeps the mic off so the
        // OS does not show the "app is using the microphone" indicator.
        let _ = unit.set_property(
            ENABLE_IO,
            Scope::Input,
            Element::Input,
            Some(&(enable_input_scope as u32)),
        );

        let in_fmt = unit.input_stream_format().ok();
        let out_fmt = unit.output_stream_format().ok();
        let in_rate = in_fmt.as_ref().map(|f| f.sample_rate as u32).unwrap_or(48_000);
        let in_ch = in_fmt.as_ref().map(|f| f.channels as u32).unwrap_or(1);
        let out_rate = out_fmt.as_ref().map(|f| f.sample_rate as u32).unwrap_or(48_000);
        let out_ch = out_fmt.as_ref().map(|f| f.channels as u32).unwrap_or(2);

        // ── input callback: processed mic → global INPUT_SINK ─────────────
        // Input scope is INTERLEAVED f32.
        let input_on = Arc::new(AtomicBool::new(false));
        let on = input_on.clone();
        unit.set_input_callback(
            move |args: render_callback::Args<data::Interleaved<f32>>| {
                if !on.load(Ordering::Relaxed) {
                    return Ok(());
                }
                // Panic-guard: runs on Core Audio's real-time thread via an
                // `extern "C"` trampoline — unwinding aborts the process.
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let bytes = super::pack_f32_to_s16le(&args.data.buffer);
                    if let Some(slot) = super::INPUT_SINK.get() {
                        if let Ok(g) = slot.lock() {
                            if let Some(cb) = g.as_ref() {
                                cb(&bytes, in_rate, in_ch);
                            }
                        }
                    }
                }));
                if r.is_err() {
                    tracing::error!("[audio] VPIO input callback panicked; dropping frame");
                }
                Ok(())
            },
        )
        .map_err(|e| format!("VPIO input callback install failed: {e:?}"))?;

        // ── render callback: speaker FIFO → AEC far-end reference ─────────
        // Output scope is NON-INTERLEAVED f32; the queue is drained once per
        // frame and fanned out to every channel buffer.
        let output_on = Arc::new(AtomicBool::new(false));
        let on = output_on.clone();
        let n_ch = out_ch as usize;
        let q = out_queue.clone();
        unit.set_render_callback(
            move |mut args: render_callback::Args<data::NonInterleaved<f32>>| {
                if !on.load(Ordering::Relaxed) {
                    for ch_data in args.data.channels_mut() {
                        for s in ch_data.iter_mut() {
                            *s = 0.0;
                        }
                    }
                    return Ok(());
                }
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // One mutable slice per hardware channel.
                    let mut chans: Vec<&mut [f32]> = args.data.channels_mut().collect();
                    let frames = chans.first().map(|c| c.len()).unwrap_or(0);
                    let mut got = 0usize;
                    let mut guard = q.lock().unwrap_or_else(|p| p.into_inner());
                    while got < frames && guard.len() >= n_ch * 2 {
                        for c in 0..n_ch {
                            let lo = guard.pop_front().unwrap_or(0);
                            let hi = guard.pop_front().unwrap_or(0);
                            let v = i16::from_le_bytes([lo, hi]) as f32 / 32768.0;
                            if let Some(ch) = chans.get_mut(c) {
                                ch[got] = v;
                            }
                        }
                        got += 1;
                    }
                    // Zero-fill the remainder (silence).
                    for ch in chans.iter_mut() {
                        for s in ch.iter_mut().skip(got) {
                            *s = 0.0;
                        }
                    }
                }));
                if r.is_err() {
                    tracing::error!("[audio] VPIO render callback panicked; emitting silence");
                    for ch_data in args.data.channels_mut() {
                        for s in ch_data.iter_mut() {
                            *s = 0.0;
                        }
                    }
                }
                Ok(())
            },
        )
        .map_err(|e| format!("VPIO render callback install failed: {e:?}"))?;

        Ok(Vpio {
            unit,
            in_rate,
            in_ch,
            out_rate,
            out_ch,
            input_on,
            output_on,
            started: false,
        })
    }

    /// Start the unit (idempotent).
    pub fn start(&mut self) -> Result<(), String> {
        if self.started {
            return Ok(());
        }
        self.unit.start().map_err(|e| format!("VPIO unit start failed: {e:?}"))?;
        self.started = true;
        Ok(())
    }

    /// Stop the unit (idempotent). Only called when both directions are off.
    pub fn stop(&mut self) {
        if self.started {
            let _ = self.unit.stop();
            self.started = false;
        }
    }

    /// Gate the mic path. When `on` is false the input callback drops frames.
    pub fn set_input_on(&self, on: bool) {
        self.input_on.store(on, Ordering::Relaxed);
    }

    /// Gate the speaker path. When `on` is false the render callback emits
    /// silence — which also feeds VPIO's AEC a silent far-end reference, so
    /// no stale echo cancellation state accumulates between replies.
    pub fn set_output_on(&self, on: bool) {
        self.output_on.store(on, Ordering::Relaxed);
    }

    pub fn input_on(&self) -> bool {
        self.input_on.load(Ordering::Relaxed)
    }

    pub fn output_on(&self) -> bool {
        self.output_on.load(Ordering::Relaxed)
    }

    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }
    pub fn in_channels(&self) -> u32 {
        self.in_ch
    }
    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }
    pub fn out_channels(&self) -> u32 {
        self.out_ch
    }
}

impl Drop for Vpio {
    fn drop(&mut self) {
        self.stop();
    }
}
