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
/// Empirical default — the user can tune this after testing. CAM++ owner
/// embeddings typically score ~0.75–0.95 against themselves; other speakers and
/// the AI voice score ~0.1–0.45.
pub const OWNER_THRESHOLD: f32 = 0.5;

/// Minimum seconds of 16 kHz audio needed for the extractor to produce an
/// embedding (sherpa's internal ~2 s window).
const MIN_EMBED_SECS: f32 = 2.0;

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
    pub fn load(model_path: impl AsRef<Path>) -> Result<Self> {
        let path = model_path.as_ref();
        tracing::info!("[speaker] loading CAM++ extractor from {}", path.display());
        let cfg = sherpa_onnx::SpeakerEmbeddingExtractorConfig {
            model: Some(path.to_string_lossy().into_owned()),
            num_threads: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1) as i32,
            debug: false,
            provider: Some("cpu".to_string()),
        };
        let extractor = sherpa_onnx::SpeakerEmbeddingExtractor::create(&cfg)
            .ok_or_else(|| Error::Model("CAM++ extractor create failed".into()))?;
        tracing::info!("[speaker] CAM++ ready (dim={})", extractor.dim());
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
        *self.owner.lock().unwrap() = Some(emb);
        tracing::info!("[speaker] owner enrolled ({}-dim)", self.dim());
        Ok(true)
    }

    /// Restore a previously-persisted owner embedding (raw f32, any length the
    /// extractor produced).
    pub fn restore_owner(&self, emb: Vec<f32>) {
        if !emb.is_empty() {
            *self.owner.lock().unwrap() = Some(emb);
        }
    }

    /// The currently-enrolled owner embedding, if any (for persistence).
    pub fn owner_embedding(&self) -> Option<Vec<f32>> {
        self.owner.lock().unwrap().clone()
    }

    /// Whether an owner is enrolled.
    pub fn has_owner(&self) -> bool {
        self.owner.lock().unwrap().is_some()
    }

    /// Cosine similarity of `samples_16k` against the enrolled owner.
    /// `None` when no owner is enrolled or there is not enough audio.
    pub fn score(&self, samples_16k: &[f32]) -> Result<Option<f32>> {
        let owner = self.owner.lock().unwrap().clone().ok_or_else(|| Error::Empty)?;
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
        assert!(!SpeakerVerifier::has_enough(&vec![0.0; 16_000])); // 1 s
        assert!(SpeakerVerifier::has_enough(&vec![0.0; 2 * 16_000])); // 2 s
    }
}
