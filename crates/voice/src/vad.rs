//! Silero VAD (Candle) endpointing backend.
//!
//! Enabled with the `vad` feature. Runs the Silero VAD model (a ~1.2 MB
//! ONNX graph) on Candle — effectively CPU-bound and negligible in memory —
//! to segment 16 kHz mono speech.
//!
//! Two views over the *same* model are kept:
//!   * `detector` — batch segment detection ([`Vad::detect`]) for offline
//!     trimming, using `extract_speech::Detector`;
//!   * `stream`  — a live per-frame speech-probability scorer
//!     ([`Vad::frame_probability`]) driven by the loop's 32 ms frames, which
//!     is what live endpointing (stop-after-sustained-silence) relies on.
//!
//! Input is 16 kHz mono f32 in `[-1, 1]`; segment output is speech
//! `[start, end)` sample spans.
//!
//! `frame_probability` is `&mut self` because the underlying Silero holds
//! mutable recurrent state; the voice loop calls [`Vad::reset`] before each
//! new audio stream.

use std::path::Path;

use extract_speech::vad_iter::VadModel;
use extract_speech::{Detector, Model, Runtime, VadParams};
use extract_speech::models::silero::candle::Silero;
use extract_speech::candle_core::Device;

use crate::{Error, Result, Segment, Vad};

pub struct SileroVad {
    detector: Detector,
    /// Live per-frame scorer. Uses a 32 ms (512-sample @ 16 kHz) frame so the
    /// loop gets low-latency speech probabilities instead of 512 ms chunks.
    stream: Silero,
}

impl SileroVad {
    /// Load Silero VAD from the ONNX `model_path` (e.g. `silero_vad.onnx`).
    pub fn load(model_path: impl AsRef<Path>) -> Result<Self> {
        let path = model_path.as_ref();
        tracing::info!("[vad] loading Silero VAD from {}", path.display());

        // Batch detector: 512 ms frames are fine for offline segment trimming.
        let detect_params = VadParams {
            frame_size: 512,
            threshold: 0.5,
            min_silence_duration_ms: 500,
            speech_pad_ms: 30,
            min_speech_duration_ms: 250,
            max_speech_duration_s: 60.0,
            ..VadParams::default()
        };
        let detector = Detector::builder(path)
            .model(Model::Silero)
            .runtime(Runtime::Candle)
            .parameters(detect_params)
            .build()
            .map_err(|e| Error::Model(format!("build Silero VAD: {e}")))?;

        // Live scorer: 32 ms → 512 samples @ 16 kHz, for low-latency
        // per-frame speech probability in the voice loop.
        let stream_params = VadParams {
            frame_size: 32,
            threshold: 0.5,
            ..VadParams::default()
        };
        let stream = Silero::new(stream_params, path.to_path_buf(), Device::Cpu)
            .map_err(|e| Error::Model(format!("build Silero VAD stream: {e}")))?;

        tracing::info!("[vad] Silero VAD ready");
        Ok(Self { detector, stream })
    }
}

impl Vad for SileroVad {
    fn detect(&mut self, samples_16k: &[f32]) -> Result<Vec<Segment>> {
        if samples_16k.is_empty() {
            return Ok(Vec::new());
        }
        let segs = self
            .detector
            .detect(samples_16k)
            .map_err(|e| Error::Inference(e.to_string()))?;
        Ok(segs.into_iter().map(|s| Segment::new(s.start, s.end)).collect())
    }

    fn frame_probability(&mut self, frame_512: &[f32]) -> Option<f32> {
        // `VadModel::probability` needs exactly the stream's frame size
        // (512 samples @ 16 kHz for the 32 ms `frame_size` above).
        self.stream.probability(frame_512).ok()
    }

    fn reset(&mut self) {
        // The Detector re-resets its model state internally on each `detect`
        // (VadIter::process calls reset_states). The live stream is a separate
        // graph, so clear its recurrent state explicitly.
        let _ = self.stream.reset();
    }

    fn name(&self) -> &str {
        "Silero-VAD"
    }
}
