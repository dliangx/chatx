//! Cross-platform audio I/O for the chatx call path (cpal-backed; on macOS
//! the mic + speaker share a single VoiceProcessingIO unit for system-level
//! acoustic echo cancellation — see the `vpio` module).
//!
//! Normalises to **s16le (little-endian 16-bit signed)** PCM, which is the
//! canonical layout the rest of the codebase and the mobile shells use.
//!
//! - **Microphone input**: install a sink with [`set_input_sink`], then
//!   [`Audio::start_input`]. Every device frame is converted to s16le and
//!   delivered to your sink with the negotiated sample rate + channel count.
//!
//!   **Important**: the sink is captured at stream-build time. Install it
//!   *before* calling `start_input`.
//!
//! - **Speaker output**: [`Audio::queue_output`] any s16le buffer at any
//!   time, then [`Audio::start_output`]. The OS render callback dequeues
//!   s16le samples and writes f32 values into cpal's frame, zero-filling
//!   (silence) for any shortfall.
//!
//! ## Threads
//!
//! Callbacks run on the OS audio thread (Core Audio on iOS/macOS, AAudio on
//! Android, WASAPI on Windows). Keep them cheap — hop to the app thread for
//! anything non-trivial.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod vpio;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use vpio::Vpio;

/// Software AEC (WebRTC AEC3) — compiles on all platforms so its tests run
/// everywhere; wired into [`Audio`] on non-Apple targets only.
pub mod software_aec;

/// Incoming microphone frame, already packed to s16le.
///
/// - `bytes` — raw s16le PCM (`len == samples_total * 2`)
/// - `rate` — sample rate in Hz as negotiated with the driver
/// - `channels` — 1 or 2
pub type InputCb = Box<dyn Fn(&[u8], u32, u32) + Send + 'static>;

/// Shared input-sink slot. The audio thread reads this on every stream tick;
/// the app thread writes it whenever the UI wants a new callback.
static INPUT_SINK: OnceLock<Mutex<Option<InputCb>>> = OnceLock::new();

/// A pair of cpal streams (input = mic, output = speaker) plus the
/// speaker-side sample queue. Use the singleton `start_input` / `start_output`
/// below to drive it globally, or construct directly for tests.
pub struct Audio {
    input: RefCell<Option<cpal::Stream>>,
    output: RefCell<Option<cpal::Stream>>,
    /// Pending s16le sample buffers to play next, FIFO. Consumed by the
    /// render callback in `start_output`.
    out_queue: Arc<Mutex<VecDeque<u8>>>,
    in_rate: std::cell::Cell<u32>,
    in_ch: std::cell::Cell<u32>,
    out_rate: std::cell::Cell<u32>,
    out_ch: std::cell::Cell<u32>,
    /// macOS only: shared full-duplex VPIO unit (system AEC); mic and speaker
    /// both go through it so the AEC has its far-end reference.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    vpio: RefCell<Option<Vpio>>,
    /// macOS/iOS only: sticky fallback flag — once VPIO fails we stay on cpal.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    vpio_failed: std::cell::Cell<bool>,
    /// Software AEC (WebRTC AEC3) — non-Apple platforms (Windows/Linux/
    /// Android). Created by `start_input`; the mic callback runs every frame
    /// through it against the far-end ring below.
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    aec: RefCell<Option<Arc<Mutex<software_aec::SoftwareAec>>>>,
    /// Far-end reference ring (16 kHz mono s16le): the speaker render callback
    /// pushes what it plays; the mic input callback pops it as the AEC far-end.
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    far_ring: Arc<Mutex<VecDeque<i16>>>,
}

impl Default for Audio {
    fn default() -> Self {
        Self::new()
    }
}

impl Audio {
    pub fn new() -> Self {
        Audio {
            input: RefCell::new(None),
            output: RefCell::new(None),
            out_queue: Arc::new(Mutex::new(VecDeque::new())),
            in_rate: std::cell::Cell::new(0),
            in_ch: std::cell::Cell::new(0),
            out_rate: std::cell::Cell::new(0),
            out_ch: std::cell::Cell::new(0),
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            vpio: RefCell::new(None),
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            vpio_failed: std::cell::Cell::new(false),
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            aec: RefCell::new(None),
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            far_ring: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub fn in_rate(&self) -> u32 {
        self.in_rate.get()
    }

    /// Access the speaker output queue from any thread. The audio render
    /// callback (running on cpal's audio thread) consumes from this queue, so
    /// producers may be on any thread — just extend the `VecDeque` with
    /// s16le bytes.
    ///
    /// Useful for WebRTC / network sinks that run on their own runtime
    /// threads and cannot borrow `Audio` (which is not `Sync` because of its
    /// `RefCell`-held cpal streams).
    pub fn output_queue(&self) -> &Arc<Mutex<VecDeque<u8>>> {
        &self.out_queue
    }

    /// Append bytes to the speaker queue from any thread, bounded the same
    /// way as [`queue_output`](Self::queue_output). This is the
    /// thread-safe entry point for remote-media sinks.
    pub fn push_output_shared(&self, s16le: Vec<u8>) {
        let mut q = self.out_queue.lock().unwrap();
        q.extend(s16le);
        const CAP: usize = 5 * 60 * 48_000 * 2 * 2;
        while q.len() > CAP {
            q.pop_front();
        }
    }
    pub fn in_channels(&self) -> u32 {
        self.in_ch.get()
    }
    pub fn out_rate(&self) -> u32 {
        self.out_rate.get()
    }
    pub fn out_channels(&self) -> u32 {
        self.out_ch.get()
    }

    /// Seconds of s16le audio currently pending in the output queue.
    /// Thread-safe (locks the shared `out_queue`). Returns `0.0` if no output
    /// stream has been started or the queue is empty. Used by the streaming
    /// TTS consumer to pace synthesis against the speaker's remaining buffer.
    pub fn remaining_time(&self) -> f32 {
        let rate = self.out_rate.get();
        let ch = self.out_ch.get().max(1) as usize;
        if rate == 0 {
            return 0.0;
        }
        let n_bytes = self.out_queue.lock().unwrap().len();
        (n_bytes / (2 * ch)) as f32 / rate as f32
    }

    /// Append an s16le buffer to the speaker queue. Safe to call any time —
    /// even before `start_output`. The buffer is taken by value; the audio
    /// thread consumes it.
    ///
    /// Bounded to ~5 minutes of audio (at 48 kHz stereo) — excess samples
    /// are dropped from the front so a runaway producer cannot wedge
    /// playback. Must comfortably hold a full voice clip (up to ~5 min
    /// recorded by `apps/chat/src/record.rs`) so we never lose the head of
    /// a queued message.
    pub fn queue_output(&self, s16le: Vec<u8>) {
        let mut q = self.out_queue.lock().unwrap();
        q.extend(s16le);
        const CAP: usize = 5 * 60 * 48_000 * 2 * 2;
        while q.len() > CAP {
            q.pop_front();
        }
    }

    /// Start the microphone. Uses the device's default input configuration
    /// (whatever the driver gives us — typically 44.1 / 48 kHz on iOS &
    /// macOS). Each frame is converted to s16le and forwarded to
    /// [`set_input_sink`]'s callback. Idempotent.
    ///
    /// On macOS the mic goes through the shared VPIO unit (system AEC) instead
    /// of a plain cpal input stream; falls back to cpal if VPIO is unavailable.
    pub fn start_input(&self) -> Result<(u32, u32), String> {
        if self.input.borrow().is_some() {
            return Ok((self.in_rate.get(), self.in_ch.get()));
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        if let Ok(rc) = self.vpio_start_input() {
            return Ok(rc);
        }
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| "no default input device (audio) present".to_string())?;
        let supported = device
            .default_input_config()
            .map_err(|e| format!("default_input_config: {e}"))?;
        let config = supported.config();
        let (rate, ch) = (config.sample_rate.0, config.channels as u32);

        // Non-Apple: the mic goes through the software AEC (WebRTC AEC3).
        // Created here, shared with the input callback below.
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        let aec = {
            let a = Arc::new(Mutex::new(software_aec::SoftwareAec::new()));
            *self.aec.borrow_mut() = Some(Arc::clone(&a));
            a
        };
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        let far_ring = self.far_ring.clone();

        let stream = device
            .build_input_stream(
                &config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    // Runs on Core Audio's C++ thread via an `extern "C"`
                    // trampoline — a panic here cannot unwind across the C
                    // boundary and would abort the process. Guard the body and
                    // drop the frame (silence) on any panic or poisoned lock.
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        // Read the latest sink under a brief lock (audio thread);
                        // cheap because the callback itself is expected to be
                        // "hop-and-return" — do NOT do heavy work here.
                        let slot = INPUT_SINK.get();
                        if let Some(slot) = slot {
                            if let Ok(g) = slot.lock() {
                                if let Some(cb) = g.as_ref() {
                                    let bytes = pack_f32_to_s16le(data);
                                    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
                                    let (bytes, rate, ch) =
                                        aec_process_mic(&bytes, rate, ch, &aec, &far_ring);
                                    cb(&bytes, rate, ch);
                                }
                            }
                        }
                    }));
                    if r.is_err() {
                        tracing::error!(
                            "[audio] input sink callback panicked; dropping frame"
                        );
                    }
                },
                |err| tracing::warn!("[audio] input stream error: {err}"),
                None,
            )
            .map_err(|e| format!("build_input_stream: {e}"))?;
        stream
            .play()
            .map_err(|e| format!("input stream play: {e}"))?;

        *self.input.borrow_mut() = Some(stream);
        // Non-Apple: the AEC stage resamples to 16 kHz mono, so that is what
        // the sink delivers (and what the voice loop's STT path wants anyway).
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        let (rate, ch) = (software_aec::RATE, 1);
        self.in_rate.set(rate);
        self.in_ch.set(ch);
        Ok((rate, ch))
    }

    /// Start the speaker output. The render callback drains
    /// [`queue_output`]`s` FIFO (2-byte s16le samples) into cpal's f32
    /// buffer, zero-filling (silence) for any shortfall. Idempotent.
    ///
    /// Returns the negotiated (rate, channels). Consumers should produce
    /// s16le at the SAME rate/channels to avoid internal resampling.
    ///
    /// On macOS the speaker goes through the shared VPIO unit (the AEC
    /// far-end reference) instead of a plain cpal output stream.
    pub fn start_output(&self) -> Result<(u32, u32), String> {
        if self.output.borrow().is_some() {
            return Ok((self.out_rate.get(), self.out_ch.get()));
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        if let Ok(rc) = self.vpio_start_output() {
            return Ok(rc);
        }
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no default output device (audio) present".to_string())?;
        let supported = device
            .default_output_config()
            .map_err(|e| format!("default_output_config: {e}"))?;
        let config = supported.config();
        let (rate, ch) = (config.sample_rate.0, config.channels as u32);
        let ch_usize = ch as usize;

        let q = self.out_queue.clone();
        // Non-Apple: the render callback taps everything it plays into the
        // AEC far-end ring (the software AEC's reference signal).
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        let far_ring = self.far_ring.clone();

        let stream = device
            .build_output_stream(
                &config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    // The render callback runs on Core Audio's C++ thread via an
                    // `extern "C"` trampoline. A panic that escapes this closure
                    // cannot unwind across that boundary — it would abort the
                    // whole process. So guard the body; on any panic (or a
                    // poisoned queue lock) log it and emit silence instead.
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let n = data.len();
                        let total = n / ch_usize; // number of frames to fill

                        let mut got_frames = 0usize;
                        let mut guard = q.lock().unwrap_or_else(|p| p.into_inner());
                        // Consume enough 2-byte samples (2 bytes × channels
                        // samples per frame) to cover `total` frames.
                        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
                        let mut consumed: Vec<u8> = Vec::new();
                        while got_frames < total && guard.len() >= ch_usize * 2 {
                            for c in 0..ch_usize {
                                let lo = guard.pop_front().unwrap_or(0);
                                let hi = guard.pop_front().unwrap_or(0);
                                #[cfg(not(any(target_os = "macos", target_os = "ios")))]
                                {
                                    consumed.push(lo);
                                    consumed.push(hi);
                                }
                                let v = i16::from_le_bytes([lo, hi]);
                                data[got_frames * ch_usize + c] =
                                    v as f32 / 32768.0;
                            }
                            got_frames += 1;
                        }
                        // Zero-fill the rest (silence).
                        for slot in data.iter_mut().skip(got_frames * ch_usize) {
                            *slot = 0.0;
                        }
                        // Non-Apple: feed the played audio to the AEC far-end
                        // ring (resampled to 16 kHz mono, bounded).
                        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
                        if !consumed.is_empty() {
                            push_far(&far_ring, &consumed, rate, ch);
                        }
                    }));
                    if r.is_err() {
                        tracing::error!(
                            "[audio] output render callback panicked; emitting silence"
                        );
                        for slot in data.iter_mut() {
                            *slot = 0.0;
                        }
                    }
                },
                |err| tracing::warn!("[audio] output stream error: {err}"),
                None,
            )
            .map_err(|e| format!("build_output_stream: {e}"))?;
        stream
            .play()
            .map_err(|e| format!("output stream play: {e}"))?;

        *self.output.borrow_mut() = Some(stream);
        self.out_rate.set(rate);
        self.out_ch.set(ch);
        Ok((rate, ch))
    }

    pub fn stop_input(&self) {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        self.vpio_stop_input();
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        {
            *self.aec.borrow_mut() = None;
        }
        *self.input.borrow_mut() = None;
    }

    /// Discard all pending s16le bytes queued for playback **without** stopping
    /// the output stream. Used on barge-in: drop the not-yet-played reply audio
    /// immediately (instead of letting it drain) while keeping the render
    /// callback running — what the driver still holds plays out and then goes
    /// silent on its own.
    pub fn flush_output(&self) {
        let mut q = self.out_queue.lock().unwrap_or_else(|p| p.into_inner());
        q.clear();
    }
    /// Stop the speaker and discard any samples still queued for playback.
    /// Clearing the queue matters: without it, unplayed bytes from a stopped
    /// clip would be re-emitted at the head of the *next* clip (stale audio)
    /// and would keep occupying the queue's backing allocation.
    pub fn stop_output(&self) {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        self.vpio_stop_output();
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        {
            self.far_ring.lock().unwrap_or_else(|p| p.into_inner()).clear();
        }
        *self.output.borrow_mut() = None;
        self.out_queue.lock().unwrap().clear();
    }

    /// True while the mic path is served by the macOS VPIO unit (system AEC
    /// active). Always `false` on other platforms.
    /// True while the mic path has echo cancellation active — VPIO on Apple
    /// platforms, the software AEC3 elsewhere. Callers use this to relax
    /// echo-sensitive logic (the voice loop's barge-in precondition).
    pub fn using_aec(&self) -> bool {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            let slot = self.vpio.borrow();
            slot.as_ref().is_some_and(|v| v.input_on())
        }
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        {
            self.aec.borrow().is_some()
        }
    }

    // ── macOS VPIO helpers ────────────────────────────────────────────────

    /// macOS: gate the mic on/off through the shared VPIO unit, stopping the
    /// unit entirely when both directions are off.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn vpio_stop_input(&self) {
        let mut slot = self.vpio.borrow_mut();
        if let Some(v) = slot.as_mut() {
            v.set_input_on(false);
            if !v.output_on() {
                v.stop();
            }
        }
    }

    /// macOS: gate the speaker on/off through the shared VPIO unit, stopping
    /// the unit entirely when both directions are off.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn vpio_stop_output(&self) {
        let mut slot = self.vpio.borrow_mut();
        if let Some(v) = slot.as_mut() {
            v.set_output_on(false);
            if !v.input_on() {
                v.stop();
            }
        }
    }

    /// macOS: start the mic via VPIO (sticky-failure guarded — on any error
    /// the caller falls back to a plain cpal input stream).
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn vpio_start_input(&self) -> Result<(u32, u32), String> {
        if self.vpio_failed.get() {
            return Err("VPIO unavailable (previous failure)".to_string());
        }
        let mut slot = self.vpio.borrow_mut();
        if slot.is_none() {
            let q = self.out_queue.clone();
            // The mic is being opened: enable the unit's input scope so the
            // voice loop actually captures (and VPIO's AEC/NS/AGC apply).
            match Vpio::create(q, true) {
                Ok(v) => *slot = Some(v),
                Err(e) => {
                    self.vpio_failed.set(true);
                    return Err(e);
                }
            }
        }
        let v = slot.as_mut().unwrap();
        v.set_input_on(true);
        if let Err(e) = v.start() {
            self.vpio_failed.set(true);
            *slot = None;
            return Err(e);
        }
        self.in_rate.set(v.in_rate());
        self.in_ch.set(v.in_channels());
        tracing::info!(
            "[audio] VPIO mic open: {} Hz / {} ch (system AEC + NS + AGC)",
            v.in_rate(),
            v.in_channels()
        );
        Ok((v.in_rate(), v.in_channels()))
    }

    /// macOS: start the speaker via VPIO (sticky-failure guarded — on any
    /// error the caller falls back to a plain cpal output stream).
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn vpio_start_output(&self) -> Result<(u32, u32), String> {
        if self.vpio_failed.get() {
            return Err("VPIO unavailable (previous failure)".to_string());
        }
        {
            let slot = self.vpio.borrow();
            if let Some(v) = slot.as_ref() {
                if v.output_on() {
                    return Ok((v.out_rate(), v.out_channels()));
                }
            }
        }
        let mut slot = self.vpio.borrow_mut();
        if slot.is_none() {
            let q = self.out_queue.clone();
            // Speaker-only unit: do NOT enable the input scope — a started VPIO
            // unit with its input scope on makes macOS treat the app as recording
            // (orange mic indicator) even though nothing ever reads the mic.
            match Vpio::create(q, false) {
                Ok(v) => *slot = Some(v),
                Err(e) => {
                    self.vpio_failed.set(true);
                    return Err(e);
                }
            }
        }
        let v = slot.as_mut().unwrap();
        v.set_output_on(true);
        if let Err(e) = v.start() {
            self.vpio_failed.set(true);
            *slot = None;
            return Err(e);
        }
        self.out_rate.set(v.out_rate());
        self.out_ch.set(v.out_channels());
        tracing::info!(
            "[audio] VPIO speaker open: {} Hz / {} ch (AEC far-end reference)",
            v.out_rate(),
            v.out_channels()
        );
        Ok((v.out_rate(), v.out_channels()))
    }
}

/// Install a fresh sink for incoming mic frames from the *global* slot.
/// Call before `start_input` (or the next `start_input`) for the new
/// callback to pick up.
pub fn set_input_sink(cb: impl Fn(&[u8], u32, u32) + Send + 'static) {
    *INPUT_SINK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap() = Some(Box::new(cb));
}

/// Clear the input sink (subsequent mic frames are discarded).
pub fn clear_input_sink() {
    *INPUT_SINK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap() = None;
}

/// Resample s16le PCM from `(in_rate, in_ch)` to `(out_rate, out_ch)`.
///
/// The remote WebRTC audio track is fixed at 8 kHz mono (PCMU), but the local
/// speaker stream is negotiated at the device default (typically 48 kHz
/// stereo). Pushing the raw 8 kHz mono bytes straight into the speaker queue
/// makes the render callback misinterpret the layout (wrong sample rate →
/// pitch shift, stereo vs mono → channel corruption). This normalises the
/// payload to exactly what [`Audio::start_output`] will consume.
///
/// Strategy (voice-first, cheap): downmix the input to mono, linearly
/// resample the sample rate, then expand to the output channel count.
/// Linear interpolation is fine for telephone-band audio and keeps the render
/// callback's producer side O(n) with no allocation-heavy filtering.
///
/// No-op (returns a copy) when the layout already matches.
pub fn resample_s16le(
    input: &[u8],
    in_rate: u32,
    in_ch: u32,
    out_rate: u32,
    out_ch: u32,
) -> Vec<u8> {
    let n_in = (input.len() / (2 * in_ch.max(1) as usize)).max(0);
    if n_in == 0 {
        return Vec::new();
    }
    if in_rate == out_rate && in_ch == out_ch {
        return input.to_vec();
    }

    // 1) Downmix to mono (average over input channels).
    let mono: Vec<f32> = (0..n_in)
        .map(|i| {
            let mut acc = 0f32;
            for c in 0..in_ch as usize {
                let off = (i * in_ch as usize + c) * 2;
                let v = i16::from_le_bytes([input[off], input[off + 1]]) as f32;
                acc += v;
            }
            acc / in_ch as f32
        })
        .collect();

    let in_n = mono.len();
    let out_n = (in_n as u64 * out_rate as u64 / in_rate.max(1) as u64) as usize;
    if out_n == 0 {
        return Vec::new();
    }
    let ratio = in_n as f64 / out_n as f64;

    // 2) Linear-interpolate resample to out_rate. `mono` holds values in the
    //    i16 range (±32768), so interpolate in that range and round back.
    let resampled: Vec<i16> = (0..out_n)
        .map(|j| {
            let pos = j as f64 * ratio;
            let i0 = pos as usize;
            let frac = pos - i0 as f64;
            let a = mono[i0.min(in_n - 1)] as f64;
            let b = mono[(i0 + 1).min(in_n - 1)] as f64;
            let v = a * (1.0 - frac) + b * frac;
            (v.round().clamp(-32768.0, 32767.0)) as i16
        })
        .collect();

    // 3) Expand to out_ch.
    let mut out = Vec::with_capacity(out_n * out_ch as usize * 2);
    for s in resampled {
        for _ in 0..out_ch {
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
    out
}

/// Convert an `&[f32]` (linear [-1.0, 1.0]) slice to s16le PCM bytes.
pub fn pack_f32_to_s16le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        let v = ((*s).clamp(-1.0, 1.0) * 32767.0) as i16;
        let b = v.to_le_bytes();
        out.extend_from_slice(&b);
    }
    out
}

/// Non-Apple: run one mic chunk through the software AEC. Resamples to
/// 16 kHz mono, cancels the echo of the far-end ring, returns
/// (s16le bytes, rate, channels) of the processed stream.
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn aec_process_mic(
    bytes: &[u8],
    rate: u32,
    ch: u32,
    aec: &Arc<Mutex<software_aec::SoftwareAec>>,
    far_ring: &Arc<Mutex<VecDeque<i16>>>,
) -> (Vec<u8>, u32, u32) {
    let mono = resample_s16le(bytes, rate, ch, software_aec::RATE, 1);
    let near: Vec<i16> = mono
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    // Pop the matching far-end reference (zero-pad if the ring is short —
    // e.g. the speaker just went silent).
    let mut far = Vec::with_capacity(near.len());
    {
        let mut ring = far_ring.lock().unwrap_or_else(|p| p.into_inner());
        let n = near.len().min(ring.len());
        for _ in 0..n {
            far.push(ring.pop_front().unwrap_or(0));
        }
    }
    far.resize(near.len(), 0);
    let processed = {
        let mut g = aec.lock().unwrap_or_else(|p| p.into_inner());
        g.process(&near, &far)
    };
    let out: Vec<u8> = processed.iter().flat_map(|s| s.to_le_bytes()).collect();
    (out, software_aec::RATE, 1)
}

/// Non-Apple: push played s16le audio into the AEC far-end ring, resampled
/// to 16 kHz mono and bounded (~2 s; oldest dropped on overflow).
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn push_far(far_ring: &Arc<Mutex<VecDeque<i16>>>, s16le: &[u8], rate: u32, ch: u32) {
    const CAP: usize = 2 * software_aec::RATE as usize;
    let mono = resample_s16le(s16le, rate, ch, software_aec::RATE, 1);
    let samples: Vec<i16> = mono
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let mut ring = far_ring.lock().unwrap_or_else(|p| p.into_inner());
    ring.extend(samples);
    while ring.len() > CAP {
        ring.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_identity_is_copy() {
        let in_ = [0, 1, 2, 3, 4u8];
        let out = resample_s16le(&in_, 8000, 1, 8000, 1);
        assert_eq!(out, in_);
    }

    #[test]
    fn resample_rate_and_channels_length() {
        // 1 s of 8 kHz mono = 8000 samples = 16000 B. Out: 48 kHz stereo.
        let in_: Vec<u8> = (0..16000u32).map(|i| (i & 0xffff) as u8).collect();
        let out = resample_s16le(&in_, 8000, 1, 48000, 2);
        let expect = 48000 * 2 * 2; // 48000 frames * 2 ch * 2 B = 192000
        assert_eq!(out.len(), expect);
    }

    #[test]
    fn resample_dc_level_preserved() {
        // A +16k mono DC tone at 8 kHz should map (roughly) to +16k at any rate.
        let n = 8000usize;
        let in_: Vec<u8> = (0..n)
            .flat_map(|_| 16000i16.to_le_bytes())
            .collect();
        let out = resample_s16le(&in_, 8000, 1, 48000, 2);
        let v = i16::from_le_bytes([out[0], out[1]]);
        assert!((v - 16000).abs() < 64, "got {v}");
    }
}
