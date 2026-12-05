//! Smoke-test a Matcha model dir: load it and synthesize a Chinese and an
//! English sentence, printing sample-rate / duration / timing. Run with:
//!   cargo run -p chatx-voice --features tts --example tts_smoke -- <model_dir>
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir: PathBuf = args
        .get(1)
        .cloned()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            PathBuf::from(home).join(".cache/adk-audio/models/csukuangfj--kokoro-int8-multi-lang-v1_0/matcha_zh_en")
        });
    eprintln!("== Matcha dir: {}", dir.display());

    let t0 = std::time::Instant::now();
    let tts = voice::tts::MatchaTts::load(&dir).expect("MatchaTts::load failed");
    eprintln!("load took {:.2}s", t0.elapsed().as_secs_f32());

    for (label, text) in [
        ("ZH", "你好，这是一条用来测试中文合成的句子。"),
        ("EN", "Hello, this is a test of English speech synthesis."),
    ] {
        let s = std::time::Instant::now();
        match tts.synth(text) {
            Ok(a) => {
                let dur = a.samples.len() as f32 / a.sample_rate.max(1) as f32;
                println!(
                    "[{label}] synth={:.2}s audio={:.2}s rate={}Hz samples={} RTF={:.2}",
                    s.elapsed().as_secs_f32(),
                    dur,
                    a.sample_rate,
                    a.samples.len(),
                    s.elapsed().as_secs_f32() / dur.max(0.01)
                );
            }
            Err(e) => println!("[{label}] FAILED: {e}"),
        }
    }
}
