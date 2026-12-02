//! Mock STT / TTS / VAD backends.
//!
//! These need no model, GPU, or network — they exist so the voice loop, tests,
//! and the feature-less (default) build all run end-to-end without downloading
//! multi-GB weights. They are NOT real speech engines:
//!
//! - [`MockStt`] reports a short placeholder transcript.
//! - [`MockTts`] emits a brief 440 Hz tone (so the speaker path is exercised).
//! - [`MockVad`] treats the entire buffer as one speech segment.

use crate::{Result, Segment, Stt, SynthAudio, Tts, Vad};

const MOCK_SR: u32 = 24_000;

#[derive(Debug, Default)]
pub struct MockStt;

impl MockStt {
    pub fn new() -> Self {
        Self
    }
}

impl Stt for MockStt {
    fn transcribe(&self, samples_16k: &[f32]) -> Result<String> {
        // Rough duration for a friendly message.
        let secs = if samples_16k.is_empty() { 0.0 } else { samples_16k.len() as f32 / 16000.0 };
        Ok(format!("[mock stt] heard {secs:.1}s of audio (no STT model loaded)"))
    }

    fn name(&self) -> &str {
        "MockStt"
    }
}

#[derive(Debug, Default)]
pub struct MockTts;

impl MockTts {
    pub fn new() -> Self {
        Self
    }
}

impl Tts for MockTts {
    fn synthesize(&self, text: &str) -> Result<SynthAudio> {
        let _ = text;
        // ~0.35 s of a 440 Hz sine at 24 kHz (the speaker path is real).
        let n = (MOCK_SR as f32 * 0.35) as usize;
        let mut samples = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 / MOCK_SR as f32;
            // Envelope (fade in/out) so it doesn't click.
            let env = (i as f32 / n as f32).min(1.0 - i as f32 / n as f32).min(0.5).max(0.0) * 2.0;
            samples.push(0.3 * env * (2.0 * std::f32::consts::PI * 440.0 * t).sin());
        }
        Ok(SynthAudio { samples, sample_rate: MOCK_SR })
    }

    fn name(&self) -> &str {
        "MockTts"
    }
}

#[derive(Debug, Default)]
pub struct MockVad;

impl MockVad {
    pub fn new() -> Self {
        Self
    }
}

impl Vad for MockVad {
    fn detect(&mut self, samples_16k: &[f32]) -> Result<Vec<Segment>> {
        // Treat the whole buffer as speech so the loop has something to
        // transcribe (the mock STT reports it).
        if samples_16k.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![Segment::new(0, samples_16k.len())])
    }

    fn reset(&mut self) {}

    fn name(&self) -> &str {
        "MockVad"
    }
}
