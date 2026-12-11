//! Speaker verification (音色门禁) backend, via sherpa-onnx's 3D-Speaker
//! CAM++ speaker-embedding model.
//!
//! Enabled with the `speaker` feature. It is the mechanism for distinguishing
//! the *owner's* voice from the AI's own echo (AEC residual) so the voice loop
//! can (a) let the owner barge in even while the speaker is still loud, and
//! (b) skip the anti-echo mute for a genuine owner utterance (fixing the
//! "swallowed first word" bug).
//!
//! Model: **CAM++** (3D-Speaker / sherpa-onnx) — a 192-dim embedding
//! extractor. Input is 16 kHz mono f32 in `[-1, 1]` (the same convention as
//! STT / VAD engines). The extractor only produces an embedding once ~2 s of
//! audio has been fed, so callers must collect at least that much speech before
//! [`SpeakerVerifier::enroll`] / [`SpeakerVerifier::is_owner`].
//!
//! The verifier is `Send + Sync` (sherpa-onnx guards its C handle), so it can
//! live on the voice-loop thread and be shared with the enrollment thread.

use std::path::Path;
use std::sync::Mutex;

use crate::{Error, Result};

/// Cosine-similarity threshold: an embedding at or above this is "the owner".
/// Measured on real sessions: owner utterances score ~0.47–0.79, non-owner
/// (AI echo, other devices) ~0.09–0.29. 0.4 splits the two clusters with
/// margin; the old 0.5 sat inside the owner's cluster and rejected the owner.
pub const OWNER_THRESHOLD: f32 = 0.4;

/// Minimum seconds of 16 kHz audio before we even attempt an embedding.
///
/// This is NOT a model limit — probing the CAM++ extractor showed `is_ready`/
/// `compute` succeed from ~0.2 s of audio. It is a small floor against feeding
/// near-silence to the
/// model. Lowering it from the old 2.0 s is what lets short utterances ("好",
/// "停", "对") be judged by the owner gate at all, instead of being hard-rejected.
const MIN_EMBED_SECS: f32 = 0.5;

/// Speaker gate: the CAM++ extractor plus the single enrolled owner
/// embedding. The owner vector is kept in-process (it is tiny — 192 f32s)
/// and also persisted to disk by the caller; similarity is computed with a
/// local cosine, so no onnxruntime manager is needed at compare time.
pub struct SpeakerVerifier {
    extractor: sherpa_onnx::SpeakerEmbeddingExtractor,
    owner: Mutex<Option<Vec<f32>>>,
}

impl SpeakerVerifier {
    /// Load the CAM++ extractor from `model_path`.
    ///
    /// Tries the platform GPU execution provider first (CoreML / DML / CUDA,
    /// see [`crate::best_onnx_provider`]); if onnxruntime can't create the
    /// session with it, retries once on CPU — same pattern as the TTS engine.
    pub fn load(model_path: impl AsRef<Path>) -> Result<Self> {
        let path = model_path.as_ref();
        tracing::info!("[speaker] loading CAM++ extractor from {}", path.display());
        if let Some(gpu) = crate::best_onnx_provider() {
            match Self::load_with_provider(path, gpu) {
                Ok(sv) => return Ok(sv),
                Err(e) => tracing::warn!(
                    "[speaker] CAM++ GPU load failed ({e}); retrying on CPU"
                ),
            }
        }
        Self::load_with_provider(path, "CPU")
    }

    fn load_with_provider(path: &Path, provider: &str) -> Result<Self> {
        let cfg = sherpa_onnx::SpeakerEmbeddingExtractorConfig {
            model: Some(path.to_string_lossy().into_owned()),
            num_threads: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1) as i32,
            debug: false,
            provider: Some(provider.to_string()),
        };
        let extractor = sherpa_onnx::SpeakerEmbeddingExtractor::create(&cfg)
            .ok_or_else(|| Error::Model("CAM++ extractor create failed".into()))?;
        tracing::info!(
            "[speaker] CAM++ ready (dim={}, provider={})",
            extractor.dim(),
            provider
        );
        Ok(Self {
            extractor,
            owner: Mutex::new(None),
        })
    }

    /// The embedding dimension (used to size persistence buffers).
    pub fn dim(&self) -> i32 {
        self.extractor.dim()
    }

    /// Whether `samples_16k` holds at least [`MIN_EMBED_SECS`] of audio.
    pub fn has_enough(samples_16k: &[f32]) -> bool {
        samples_16k.len() as f32 / 16_000.0 >= MIN_EMBED_SECS
    }

    /// Compute the embedding for `samples_16k` (16 kHz mono f32), if the
    /// extractor has enough audio. `None` when too short or inference failed.
    fn embedding(&self, samples_16k: &[f32]) -> Option<Vec<f32>> {
        // CAM++ has no internal VAD and its embedding is HIGHLY sensitive to
        // WHICH slice of speech is fed:
        // two different 2 s slices of the same person can be only 0.57 apart
        // in cosine (below the 0.5 gate), whereas whole clips (>= 4 s) of the
        // same person stay >= 0.80. So feed the *whole* utterance (the natural
        // length of a sentence, 2.5–3.5 s) rather than a single 2 s slice —
        // that is exactly the instability that made the owner's own score jump
        // between 0.41 and 0.80 turn-to-turn ("score not enough, can't pass").
        // Only very long rambles are trimmed (to the loudest ~8 s) to bound
        // compute. Enrollment uses the same `robust_window`, so enroll and
        // compare always see like-for-like, whole-clip embeddings.
        let samples_16k = robust_window(samples_16k);
        if !Self::has_enough(samples_16k) {
            return None;
        }
        let stream = self.extractor.create_stream()?;
        stream.accept_waveform(16_000, samples_16k);
        stream.input_finished();
        self.extractor.compute(&stream)
    }

    /// Enroll (or re-enroll) `samples_16k` as the owner. Returns `Ok(true)` on
    /// success, `Ok(false)` when there was not enough audio, `Err` on inference
    /// failure.
    pub fn enroll(&self, samples_16k: &[f32]) -> Result<bool> {
        let emb = self.embedding(samples_16k).ok_or_else(|| Error::Empty)?;
        *self.owner_slot() = Some(emb);
        tracing::info!("[speaker] owner enrolled ({}-dim)", self.dim());
        Ok(true)
    }

    /// Restore a previously-persisted owner embedding (raw f32, any length the
    /// extractor produced).
    pub fn restore_owner(&self, emb: Vec<f32>) {
        if !emb.is_empty() {
            *self.owner_slot() = Some(emb);
        }
    }

    /// The currently-enrolled owner embedding, if any (for persistence).
    pub fn owner_embedding(&self) -> Option<Vec<f32>> {
        self.owner_slot().clone()
    }

    /// Lock the owner slot, recovering its inner value if a prior holder
    /// panicked and poisoned it (the `embedding` FFI can panic). Without this,
    /// one poisoned `owner` lock would make every later `has_owner` / `score` /
    /// `enroll` panic in turn — taking the whole voice loop down with it.
    fn owner_slot<'a>(&'a self) -> std::sync::MutexGuard<'a, Option<Vec<f32>>> {
        self.owner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether an owner is enrolled.
    pub fn has_owner(&self) -> bool {
        self.owner_slot().is_some()
    }

    /// Cosine similarity of `samples_16k` against the enrolled owner.
    /// `None` when no owner is enrolled or there is not enough audio.
    pub fn score(&self, samples_16k: &[f32]) -> Result<Option<f32>> {
        let owner = self.owner_slot().clone().ok_or_else(|| Error::Empty)?;
        let emb = match self.embedding(samples_16k) {
            Some(e) => e,
            None => return Ok(None),
        };
        Ok(Some(cosine(&emb, &owner)))
    }

    /// True when `samples_16k` is the owner (cosine similarity ≥
    /// [`OWNER_THRESHOLD`]). `false` when no owner is enrolled, there is not
    /// enough audio, or the similarity is below the threshold.
    pub fn is_owner(&self, samples_16k: &[f32]) -> bool {
        match self.score(samples_16k) {
            Ok(Some(s)) => s >= OWNER_THRESHOLD,
            _ => false,
        }
    }
}

/// Trim `samples` to a speech-representative window for CAM++.
///
/// The extractor is very sensitive to WHICH slice is fed: two different 2 s slices of the same person can be only ~0.57
/// apart in cosine (below the gate), while whole clips (>= 4 s) stay >= 0.80.
/// A normal utterance is 2.5–3.5 s — exactly the stable "whole clip" regime —
/// so we feed it in full. Only genuinely long rambles (> ~8 s, e.g. an
/// enrollment clip with trailing silence) are trimmed, down to the loudest 8 s
/// (still long enough to be in the stable regime), which is also what the
/// enrollment path does. Enroll and compare therefore always see like-for-like
/// whole-clip embeddings.
fn robust_window(samples: &[f32]) -> &[f32] {
    const WIN: usize = 8 * 16_000; // 8 s — long enough to be stable, short enough to bound compute
    const STEP: usize = 1_600; // 100 ms
    if samples.len() <= WIN {
        return samples;
    }
    let mut best_start = 0usize;
    let mut best_energy = -1.0f64;
    let mut start = 0usize;
    while start + WIN <= samples.len() {
        let slice = &samples[start..start + WIN];
        let energy = slice.iter().map(|s| *s as f64 * *s as f64).sum::<f64>() / WIN as f64;
        if energy > best_energy {
            best_energy = energy;
            best_start = start;
        }
        start += STEP;
    }
    &samples[best_start..best_start + WIN]
}

/// Cosine similarity of two equal-dimension vectors (1.0 = identical).
fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let mut dot = 0f64;
    let mut na = 0f64;
    let mut nb = 0f64;
    for i in 0..n {
        let x = a[i] as f64;
        let y = b[i] as f64;
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let d = (na * nb).sqrt();
    if d == 0.0 {
        0.0
    } else {
        (dot / d) as f32
    }
}

impl std::fmt::Debug for SpeakerVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpeakerVerifier")
            .field("dim", &self.extractor.dim())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_identical_is_one() {
        let v = vec![0.3, -0.2, 0.9, 0.1];
        assert!((cosine(&v, &v) - 1.0).abs() < 1e-5);
    }

    #[test]
    fn cosine_orthogonal_is_zero() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        assert!(cosine(&a, &b).abs() < 1e-6);
    }

    #[test]
    fn cosine_opposite_is_negative() {
        let a = vec![1.0, 2.0];
        let b = vec![-1.0, -2.0];
        assert!((cosine(&a, &b) + 1.0).abs() < 1e-5);
    }

    #[test]
    fn cosine_empty_is_zero() {
        assert_eq!(cosine(&[], &[]), 0.0);
    }

    #[test]
    fn has_enough_gate() {
        assert!(!SpeakerVerifier::has_enough(&vec![0.0; 4_000])); // 0.25 s — below floor
        assert!(SpeakerVerifier::has_enough(&vec![0.0; 10_000])); // 0.625 s
        assert!(SpeakerVerifier::has_enough(&vec![0.0; 2 * 16_000])); // 2 s
    }

}
