//! End-to-end STT test: reads a WAV file, runs it through the voice crate's
//! QwenStt (transcribe.cpp), and prints the result.
//!
//! Run: cargo run -p chatx-voice --features stt --example e2e_stt -- <wav-path>

fn read_wav_16k_mono(path: &str) -> Vec<f32> {
    let data = std::fs::read(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    // RIFF header: "RIFF" + size + "WAVE" + "fmt " + fmt_size + audio_format + channels + sample_rate + byte_rate + block_align + bits_per_sample
    let fmt_idx = find_chunk(&data, b"fmt ");
    let fmt = &data[fmt_idx..];
    let audio_format = u16::from_le_bytes([fmt[8], fmt[9]]);
    let channels = u16::from_le_bytes([fmt[10], fmt[11]]) as u32;
    let sample_rate = u32::from_le_bytes([fmt[12], fmt[13], fmt[14], fmt[15]]);
    let bits = u16::from_le_bytes([fmt[22], fmt[23]]);
    assert_eq!(audio_format, 1, "expect PCM");
    assert_eq!(bits, 16, "expect 16-bit");

    let data_idx = find_chunk(&data, b"data");
    let chunk = &data[data_idx + 4..data_idx + 8];
    let data_len = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as usize;
    let pcm = &data[data_idx + 8..data_idx + 8 + data_len];

    let n = pcm.len() / 2;
    let mut samples = Vec::with_capacity(n);
    for i in 0..n {
        let v = i16::from_le_bytes([pcm[i * 2], pcm[i * 2 + 1]]);
        samples.push(v as f32 / 32768.0);
    }
    // Downmix to mono if stereo
    let mono: Vec<f32> = if channels > 1 {
        let ch = channels as usize;
        (0..n / ch).map(|i| {
            (0..ch).map(|c| samples[i * ch + c]).sum::<f32>() / ch as f32
        }).collect()
    } else {
        samples
    };
    // Resample if not 16k
    if sample_rate != 16000 {
        voice::resample_f32(&mono, sample_rate, 16000)
    } else {
        mono
    }
}

fn find_chunk(data: &[u8], name: &[u8; 4]) -> usize {
    let mut i = 12;
    while i + 8 <= data.len() {
        if &data[i..i + 4] == name {
            return i;
        }
        let size = u32::from_le_bytes(data[i + 4..i + 8].try_into().unwrap()) as usize;
        i += 8 + size + (size & 1);
    }
    panic!("chunk {name:?} not found");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let wav = args.get(1).expect("usage: e2e_stt <wav-path>");
    let model_dir: std::path::PathBuf = args
        .get(2)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap();
            std::path::PathBuf::from(home).join(".chatx/default/models/handy-computer--Qwen3-ASR-0.6B-gguf")
        });

    let samples = read_wav_16k_mono(wav);
    let dur = samples.len() as f64 / 16000.0;
    println!("[e2e] loaded {wav}: {} samples ({dur:.1}s @ 16kHz mono)", samples.len());

    let stt = voice::stt::QwenStt::load(model_dir.as_path())
        .unwrap_or_else(|e| panic!("load failed: {e}"));

    let t0 = std::time::Instant::now();
    let text = stt.transcribe(&samples)
        .unwrap_or_else(|e| panic!("transcribe failed: {e}"));
    let elapsed = t0.elapsed();

    println!("[e2e] transcript: {text}");
    println!("[e2e] took {:.1}s ({}x realtime)", elapsed.as_secs_f64(), dur / elapsed.as_secs_f64());
}
