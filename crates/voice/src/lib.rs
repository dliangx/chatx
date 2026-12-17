//! `chatx-voice` — on-device voice I/O for the chatx AI assistant.
//!
//! Three engines, each feature-gated so the crate (and the app that depends on
//! it) can be built with none, some, or all of them:
//!
//! | Role | Feature | Crate            | Model                                        |
//! |------|---------|------------------|----------------------------------------------|
//! | STT  | `stt`   | `llama-cpp-2`    | Qwen3-ASR (GGUF: backbone + mmproj encoder)  |
//! | TTS  | `tts`   | `sherpa-onnx`    | Matcha (non-autoregressive)                  |
//! | VAD  | `vad`   | `extract-speech` | Silero VAD (1.2 MB, CPU)                     |
//!
//! **Local-first**: all inference runs on-device so speech never leaves the
//! machine — consistent with chatx's E2E / no-network privacy model. STT runs
//! on the vendored llama.cpp (GGUF weights, same backend as the agent's LLM),
//! TTS on the sherpa-onnx / ONNX runtime, VAD on a tiny Candle graph (CPU).
//!
//! ## Trait design
//!
//! [`Stt`] / [`Tts`] / [`Vad`] are object-safe and synchronous. The STT/TTS
//! engines are `Send + Sync` (sherpa-onnx guards its C handle); the methods
//! take `&self` so any thread can call them. The voice loop in the app owns
//! them and crosses only plain audio bytes / text over channels.
//!
//! Every engine has a **mock** fallback (no model, no GPU) so the loop,
//! tests, and the app's default (feature-less) build all work end-to-end
//! without downloading multi-GB weights.
//!
//! ## PCM conventions
//!
//! The STT and VAD engines want **16 kHz mono f32 in [-1, 1]**; the mic
//! delivers whatever the driver negotiated (typically 48 kHz stereo s16le).
//! [`to_16k_mono_f32`] bridges that (downmix + linear resample). The TTS
//! engine returns **f32 in [-1, 1]** at its own rate (24 kHz); the app
//! resamples it to the speaker's negotiated rate before playback. The
//! `audio` crate (call path) already owns s16le packing/resampling; the
//! helpers here are small and dependency-free so the crate stays portable.

use thiserror::Error;

#[cfg(feature = "stt")]
pub mod stt;
#[cfg(feature = "tts")]
pub mod tts;
#[cfg(feature = "vad")]
pub mod vad;
#[cfg(feature = "speaker")]
pub mod speaker;

/// Best onnxruntime execution provider for the current platform (GPU).
///
/// The `sherpa-onnx` prebuilt onnxruntime bundles a GPU EP per platform
/// (CoreML on Apple, DirectML on Windows, CUDA on Linux). `None` = let
/// onnxruntime use its CPU default. Setting it is always safe: ops the EP
/// can't run silently fall back to CPU. Shared by the TTS and speaker
/// engines so both get the same GPU-first / CPU-fallback behaviour.
///
/// Android deliberately gets `None` (CPU): the NNAPI EP is deprecated
/// (Android 15+), not reliably present in prebuilt onnxruntime, and has
/// device-level SIGABRT crashes (k2-fsa/sherpa-onnx#3611) that no Rust
/// fallback can catch. The Matcha TTS / CAM++ models are small enough that
/// CPU inference is comfortably faster than real time anyway.
pub fn best_onnx_provider() -> Option<&'static str> {
    if cfg!(any(target_os = "macos", target_os = "ios")) {
        Some("CoreML")
    } else if cfg!(target_os = "windows") {
        Some("Dml")
    } else if cfg!(target_os = "linux") {
        Some("CUDA")
    } else {
        None
    }
}

/// Errors surfaced by the voice engines.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    #[error("model error: {0}")]
    Model(String),

    #[error("inference error: {0}")]
    Inference(String),

    #[error("empty result from engine")]
    Empty,

    #[error("PCM error: {0}")]
    Pcm(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// One speech segment, as sample offsets (at the engine's sample rate — 16 kHz
/// for VAD/STT). `start`/`end` are half-open (`[start, end)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Segment {
    pub start: usize,
    pub end: usize,
}

impl Segment {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// Duration in seconds at `rate` Hz.
    pub fn dur_secs(&self, rate: u32) -> f32 {
        if rate == 0 {
            0.0
        } else {
            (self.end.saturating_sub(self.start)) as f32 / rate as f32
        }
    }
}

/// Synthesized speech: linear f32 samples in `[-1.0, 1.0]` at `sample_rate`.
#[derive(Debug, Clone)]
pub struct SynthAudio {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
}

impl SynthAudio {
    pub fn duration_secs(&self) -> f32 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.samples.len() as f32 / self.sample_rate as f32
        }
    }
}

/// Speech-to-text.
///
/// `transcribe` takes 16 kHz mono f32 in `[-1, 1]` and returns the text.
/// Implementations are thread-confined (see the crate docs).
pub trait Stt {
    /// Transcribe `samples` (16 kHz mono, linear f32) into text (one-shot).
    fn transcribe(&self, samples_16k: &[f32]) -> Result<String>;

    /// Create a streaming session. Audio is fed via `feed_audio`; call
    /// `finish_streaming` to get the final result.
    fn init_streaming(&self) -> Result<Box<dyn SttStream>>;

    /// Human-readable name (for logs / the UI).
    fn name(&self) -> &str;
}

/// A streaming STT session. Feed audio in 16 kHz mono f32 chunks.
pub trait SttStream {
    /// Feed a chunk of 16 kHz mono f32 audio. Returns `Some(text)` when a
    /// streaming inference step completes (every `chunk_size_sec`), `None`
    /// otherwise.
    fn feed_audio(&mut self, samples_16k: &[f32]) -> Result<Option<String>>;

    /// Finalize the session: flush remaining audio and return the final text.
    fn finish_streaming(&mut self) -> Result<String>;
}

/// Text-to-speech.
pub trait Tts {
    /// Synthesize `text` into linear f32 audio (at the engine's sample rate).
    fn synthesize(&self, text: &str) -> Result<SynthAudio>;

    /// Human-readable name (for logs / the UI).
    fn name(&self) -> &str;
}

/// Voice activity detection (endpointing).
///
/// `detect` takes 16 kHz mono f32 in `[-1, 1]` and returns the speech
/// segments within it. `reset` clears the engine's internal recurrent state
/// so a fresh audio stream is segmented independently.
pub trait Vad {
    /// Detect speech in `samples_16k`; returns the `[start, end)` sample spans.
    fn detect(&mut self, samples_16k: &[f32]) -> Result<Vec<Segment>>;

    /// Per-frame speech probability for live endpointing.
    ///
    /// `frame_512` is one 32 ms frame — exactly **512 samples** @ 16 kHz — fed
    /// in arrival order, and the return value is the model's speech
    /// probability in `[0, 1]` for that frame. Used by the voice loop to
    /// distinguish *quiet speech* (still talking) from *real silence*, which a
    /// pure energy/RMS threshold cannot do. Returns `None` when the backend has
    /// no live scorer (falls back to energy-only endpointing).
    ///
    /// The engine holds recurrent state across calls; call [`Vad::reset`]
    /// before starting a fresh utterance.
    fn frame_probability(&mut self, frame_512: &[f32]) -> Option<f32> {
        let _ = frame_512;
        None
    }

    /// Clear the engine's state (call before a new audio stream).
    fn reset(&mut self);

    /// Human-readable name (for logs / the UI).
    fn name(&self) -> &str;
}

// ─────────────────────────────────────────────────────────────────────────────
// PCM helpers (dependency-free, so the crate stays portable + testable)
// ─────────────────────────────────────────────────────────────────────────────

/// Convert s16le PCM at `(rate, ch)` to **16 kHz mono f32** in `[-1, 1]`.
///
/// Used to feed mic audio to the 16 kHz STT/VAD engines regardless of the
/// driver's negotiated rate/channels. Linear-interpolation resample (fine for
/// speech), downmix to mono by averaging. No-op copy path when already 16k.
pub fn to_16k_mono_f32(s16le: &[u8], rate: u32, ch: u32) -> Vec<f32> {
    const TARGET: u32 = 16_000;
    let ch = ch.max(1) as usize;
    if s16le.is_empty() || rate == 0 {
        return Vec::new();
    }
    let frames = s16le.len() / (2 * ch);
    if frames == 0 {
        return Vec::new();
    }

    // 1) Downmix to mono in the i16 range.
    let mono: Vec<f32> = (0..frames)
        .map(|i| {
            let mut acc = 0f32;
            for c in 0..ch {
                let off = (i * ch + c) * 2;
                acc += i16::from_le_bytes([s16le[off], s16le[off + 1]]) as f32;
            }
            acc / ch as f32
        })
        .collect();

    if rate == TARGET {
        // Same rate: just normalize to [-1, 1].
        return mono.iter().map(|v| v / 32768.0).collect();
    }

    // 2) Linear-interpolation resample to 16 kHz.
    let in_n = mono.len();
    let out_n = (in_n as u64 * TARGET as u64 / rate as u64) as usize;
    if out_n == 0 {
        return Vec::new();
    }
    let ratio = in_n as f64 / out_n as f64;
    (0..out_n)
        .map(|j| {
            let pos = j as f64 * ratio;
            let i0 = pos as usize;
            let frac = (pos - i0 as f64) as f32;
            let a = mono[i0.min(in_n - 1)];
            let b = mono[(i0 + 1).min(in_n - 1)];
            let v = (a * (1.0 - frac) + b * frac) / 32768.0;
            v.clamp(-1.0, 1.0)
        })
        .collect()
}

/// Convert linear f32 in `[-1, 1]` to s16le PCM bytes (for the speaker queue).
pub fn f32_to_s16le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        let v = s.clamp(-1.0, 1.0) * 32767.0;
        out.extend_from_slice(&(v as i16).to_le_bytes());
    }
    out
}

/// Resample linear f32 in `[-1, 1]` from `in_rate` to `out_rate` (mono).
pub fn resample_f32(samples: &[f32], in_rate: u32, out_rate: u32) -> Vec<f32> {
    if samples.is_empty() || in_rate == 0 || in_rate == out_rate {
        return samples.to_vec();
    }
    let in_n = samples.len();
    let out_n = (in_n as u64 * out_rate as u64 / in_rate as u64) as usize;
    if out_n == 0 {
        return Vec::new();
    }
    let ratio = in_n as f64 / out_n as f64;
    (0..out_n)
        .map(|j| {
            let pos = j as f64 * ratio;
            let i0 = pos as usize;
            let frac = (pos - i0 as f64) as f32;
            let a = samples[i0.min(in_n - 1)];
            let b = samples[(i0 + 1).min(in_n - 1)];
            let v = a * (1.0 - frac) + b * frac;
            v.clamp(-1.0, 1.0)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build 1 s of an 8 kHz mono DC tone (+16000) as s16le.
    fn dc_8k() -> Vec<u8> {
        (0..8000).flat_map(|_| 16000i16.to_le_bytes()).collect()
    }

    #[test]
    fn to_16k_resamples_length_and_level() {
        let out = to_16k_mono_f32(&dc_8k(), 8000, 1);
        assert_eq!(out.len(), 16000, "8 kHz → 16 kHz should double length");
        // +16000/32768 ≈ +0.488.
        let v = out[0];
        assert!((v - (16000.0 / 32768.0)).abs() < 1e-3, "got {v}");
    }

    #[test]
    fn to_16k_downmixes_stereo() {
        // 8 kHz stereo, both channels +16000 → mono +16000.
        let mut pcm = Vec::new();
        for _ in 0..8000 {
            pcm.extend_from_slice(&16000i16.to_le_bytes());
            pcm.extend_from_slice(&16000i16.to_le_bytes());
        }
        let out = to_16k_mono_f32(&pcm, 8000, 2);
        assert_eq!(out.len(), 16000);
        let v = out[0];
        assert!((v - (16000.0 / 32768.0)).abs() < 1e-3, "got {v}");
    }

    #[test]
    fn to_16k_identity_when_already_16k() {
        let mut pcm = Vec::new();
        for _ in 0..16000 {
            pcm.extend_from_slice(&20000i16.to_le_bytes());
        }
        let out = to_16k_mono_f32(&pcm, 16000, 1);
        assert_eq!(out.len(), 16000);
        assert!((out[0] - (20000.0 / 32768.0)).abs() < 1e-4);
    }

    #[test]
    fn f32_s16_roundtrip() {
        let f32: Vec<f32> = vec![-1.0, -0.5, 0.0, 0.5, 1.0];
        let pcm = f32_to_s16le(&f32);
        assert_eq!(pcm.len(), f32.len() * 2);
        // sample 0 = -1.0 → -32767; sample 3 = +0.5 → ~16383.
        let s0 = i16::from_le_bytes([pcm[0], pcm[1]]);
        let s3 = i16::from_le_bytes([pcm[6], pcm[7]]);
        assert!((s0 as i32 - -32767).abs() < 2, "got {s0}");
        assert!((s3 as i32 - 16383).abs() < 2, "got {s3}");
    }

    #[test]
    fn resample_f32_length() {
        let s: Vec<f32> = (0..48000).map(|i| (i % 100) as f32 / 100.0).collect();
        let out = resample_f32(&s, 48000, 16000);
        assert_eq!(out.len(), 16000);
    }

    #[test]
    fn empty_and_bad_inputs() {
        assert!(to_16k_mono_f32(&[], 48000, 2).is_empty());
        assert!(to_16k_mono_f32(&[0, 1, 2], 0, 2).is_empty());
    }
}
