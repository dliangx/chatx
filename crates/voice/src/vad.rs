//! Silero VAD (Candle) endpointing backend.
//!
//! Enabled with the `vad` feature. Runs the Silero VAD model (a ~1.2 MB
//! ONNX graph) on Candle — effectively CPU-bound and negligible in memory —
//! to segment 16 kHz mono speech.
//!
//! We use `extract-speech`'s `Detector` (Silero, Candle runtime). Input is
//! 16 kHz mono f32 in `[-1, 1]`; output is speech `[start, end)` sample spans.
//!
//! `detect` is `&mut self` because the underlying `Detector` holds mutable
//! recurrent state; the voice loop calls [`Vad::reset`] before each new
//! audio stream.

use std::path::Path;

use extract_speech::{Detector, Model, Runtime, VadParams};

use crate::{Error, Result, Segment, Vad};

pub struct SileroVad {
    detector: Detector,
}

impl SileroVad {
    /// Load Silero VAD from the ONNX `model_path` (e.g. `silero_vad.onnx`).
    pub fn load(model_path: impl AsRef<Path>) -> Result<Self> {
        let path = model_path.as_ref();
        tracing::info!("[vad] loading Silero VAD from {}", path.display());
        let params = VadParams {
            // Silero @ 16 kHz: 512-sample (32 ms) frames.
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
            .parameters(params)
            .build()
            .map_err(|e| Error::Model(format!("build Silero VAD: {e}")))?;
        tracing::info!("[vad] Silero VAD ready");
        Ok(Self { detector })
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

    fn reset(&mut self) {
        // The Detector re-resets its model state internally on each `detect`
        // (VadIter::process calls reset_states). Nothing else to do here.
    }

    fn name(&self) -> &str {
        "Silero-VAD"
    }
}
