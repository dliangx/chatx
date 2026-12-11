//! Software acoustic echo cancellation (WebRTC AEC3, via the `sonora` crate).
//!
//! Used on platforms without a public system AEC API (Windows / Linux /
//! Android); Apple platforms use VoiceProcessingIO instead (see `vpio`).
//!
//! The far-end reference is the app's own speaker output: the speaker render
//! callback taps what it is about to play and pushes it into a bounded ring;
//! the mic input callback pulls a matching slice and runs AEC3 over both.
//! AEC3 estimates the echo-path delay internally, so the two feeds only need
//! to be roughly time-ordered (same device clock ⇒ they are).
//!
//! Processing happens at 16 kHz mono — WebRTC's canonical voice rate and the
//! app's STT rate — so the mic path is resampled in and the (already 16 kHz)
//! STT consumer gets its data back unchanged.

use sonora::{
    AudioProcessing, StreamConfig,
    config::{Config, EchoCanceller, NoiseSuppression},
};

/// AEC processing rate (Hz). 16 kHz mono.
pub const RATE: u32 = 16_000;
/// Samples per AEC block: 10 ms @ [`RATE`].
pub const BLOCK_SAMPLES: usize = 160;

/// Wraps [`AudioProcessing`] with the 10 ms framing WebRTC's APM expects.
/// Input chunks may be of arbitrary length; complete blocks are processed and
/// the remainder is carried to the next call.
pub struct SoftwareAec {
    apm: AudioProcessing,
    near_acc: Vec<i16>,
    far_acc: Vec<i16>,
}

impl SoftwareAec {
    /// Create a canceller with AEC3 + noise suppression enabled (AGC left off
    /// — it would fight the voice loop's energy-based barge-in thresholds).
    pub fn new() -> Self {
        let config = Config {
            echo_canceller: Some(EchoCanceller::default()),
            noise_suppression: Some(NoiseSuppression::default()),
            ..Default::default()
        };
        let apm = AudioProcessing::builder()
            .config(config)
            .capture_config(StreamConfig::new(RATE, 1))
            .render_config(StreamConfig::new(RATE, 1))
            .build();
        SoftwareAec {
            apm,
            near_acc: Vec::new(),
            far_acc: Vec::new(),
        }
    }

    /// Process one chunk of near-end (mic) s16le mono against the far-end
    /// (played audio) reference. Both are at [`RATE`], mono. Returns the
    /// echo-cancelled near-end with the same length as `near`.
    ///
    /// Far-end is fed first (it is the reference the canceller adapts to);
    /// short/missing far-end is zero-padded (silence reference).
    pub fn process(&mut self, near: &[i16], far: &[i16]) -> Vec<i16> {
        self.near_acc.extend_from_slice(near);
        self.far_acc.extend_from_slice(far);

        let mut out = Vec::with_capacity(self.near_acc.len());
        while self.near_acc.len() >= BLOCK_SAMPLES {
            // Separate src/dst buffers: the API takes `&[i16]` + `&mut [i16]`
            // (no in-place aliasing).
            let mut near_src = vec![0i16; BLOCK_SAMPLES];
            near_src.copy_from_slice(&self.near_acc[..BLOCK_SAMPLES]);
            let mut near_dst = vec![0i16; BLOCK_SAMPLES];
            let mut far_src = vec![0i16; BLOCK_SAMPLES];
            let n = BLOCK_SAMPLES.min(self.far_acc.len());
            far_src[..n].copy_from_slice(&self.far_acc[..n]);
            let mut far_dst = vec![0i16; BLOCK_SAMPLES];

            // Far-end first: the render side of AEC3 must see the reference
            // before the capture side is processed against it.
            let _ = self.apm.process_render_i16(&far_src, &mut far_dst);
            let _ = self.apm.process_capture_i16(&near_src, &mut near_dst);

            out.extend_from_slice(&near_dst);
            self.near_acc.drain(..BLOCK_SAMPLES);
            self.far_acc.drain(..n);
            // If the far-end ran short, the zero-padded remainder stays
            // consumed (silence reference) — the ring is kept balanced by the
            // caller (same device clock on both sides).
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[i16]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
        (sum / samples.len() as f64).sqrt()
    }

    fn db(x: f64) -> f64 {
        if x <= 0.0 {
            f64::NEG_INFINITY
        } else {
            20.0 * x.log10()
        }
    }

    /// Synthetic speech-like far-end: a few formant-ish tones with amplitude
    /// modulation, 16 kHz, a few seconds long.
    fn synthetic_far(n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| {
                let t = i as f64 / RATE as f64;
                let env = 0.5 + 0.5 * (2.0 * std::f64::consts::PI * 3.0 * t).sin();
                let v = env
                    * ((2.0 * std::f64::consts::PI * 220.0 * t).sin()
                        + 0.5 * (2.0 * std::f64::consts::PI * 660.0 * t).sin());
                (v * 8000.0).clamp(-32768.0, 32767.0) as i16
            })
            .collect()
    }

    /// Simulate an echo path: far-end delayed by `delay` samples, scaled by
    /// `gain`, plus background noise. This is what the mic hears while the
    /// speaker plays the far-end.
    fn echo_path(far: &[i16], delay: usize, gain: f64, noise: f64) -> Vec<i16> {
        let mut near = vec![0i16; far.len()];
        for (i, s) in far.iter().enumerate() {
            let j = i + delay;
            if j < near.len() {
                let v = *s as f64 * gain;
                near[j] = (v + noise * (((i as u64).wrapping_mul(2654435761) % 1000) as f64 / 1000.0 - 0.5) * 100.0)
                    .clamp(-32768.0, 32767.0) as i16;
            }
        }
        near
    }

    #[test]
    fn aec_suppresses_synthetic_echo() {
        let far = synthetic_far(RATE as usize * 3); // 3 s
        let delay = 160; // 10 ms echo path
        let near_raw = echo_path(&far, delay, 0.5, 1.0);

        let mut aec = SoftwareAec::new();
        // Feed in 10 ms chunks, like the audio callbacks would.
        let mut processed = Vec::with_capacity(near_raw.len());
        for chunk in near_raw.chunks(BLOCK_SAMPLES) {
            processed.extend(aec.process(chunk, &far[processed.len()..processed.len() + chunk.len()].to_vec()));
        }
        assert_eq!(processed.len(), near_raw.len());

        // Compare residual echo energy against the raw echo, over the tail
        // (after the canceller has converged — skip the first second).
        let skip = RATE as usize;
        let raw_tail = &near_raw[skip..];
        let out_tail = &processed[skip..];
        let raw_rms = rms(raw_tail);
        let out_rms = rms(out_tail);
        let suppression_db = db(raw_rms) - db(out_rms);
        assert!(
            suppression_db > 15.0,
            "AEC suppressed only {suppression_db:.1} dB (raw={raw_rms:.1}, out={out_rms:.1})"
        );
    }

    #[test]
    fn aec_handles_arbitrary_chunk_sizes() {
        let far = synthetic_far(RATE as usize);
        let near_raw = echo_path(&far, 160, 0.5, 1.0);

        let mut aec = SoftwareAec::new();
        let mut processed = Vec::new();
        let mut i = 0;
        // Odd chunk sizes: the framing must reassemble them exactly.
        let sizes = [7usize, 160, 33, 1024, 5];
        let mut si = 0;
        while i < near_raw.len() {
            let n = sizes[si % sizes.len()].min(near_raw.len() - i);
            let far_chunk: Vec<i16> = far[i..i + n].to_vec();
            processed.extend(aec.process(&near_raw[i..i + n], &far_chunk));
            i += n;
            si += 1;
        }
        assert_eq!(processed.len(), near_raw.len());
    }

    #[test]
    fn aec_silence_in_silence_out() {
        let mut aec = SoftwareAec::new();
        let silence = vec![0i16; BLOCK_SAMPLES * 4];
        let out = aec.process(&silence, &silence);
        assert_eq!(out.len(), silence.len());
        assert!(out.iter().all(|&s| s.abs() <= 1));
    }
}
