use std::path::PathBuf;
fn wav(path:&str,samples:&[f32],rate:u32){
    let pcm:Vec<u8>=samples.iter().flat_map(|s|(((*s).clamp(-1.0,1.0)*32767.0) as i16).to_le_bytes()).collect();
    let ch:u16=1; let br=rate*2; let bl:u16=2;
    let mut o=Vec::with_capacity(44+pcm.len());
    o.extend_from_slice(b"RIFF"); o.extend_from_slice(&(36u32+pcm.len() as u32).to_le_bytes());
    o.extend_from_slice(b"WAVE"); o.extend_from_slice(b"fmt ");
    o.extend_from_slice(&16u32.to_le_bytes()); o.extend_from_slice(&1u16.to_le_bytes());
    o.extend_from_slice(&ch.to_le_bytes()); o.extend_from_slice(&rate.to_le_bytes());
    o.extend_from_slice(&br.to_le_bytes()); o.extend_from_slice(&bl.to_le_bytes());
    o.extend_from_slice(&16u16.to_le_bytes()); o.extend_from_slice(b"data");
    o.extend_from_slice(&(pcm.len() as u32).to_le_bytes()); o.extend_from_slice(&pcm);
    let _=std::fs::write(path,o);
}
fn main(){
    let home=std::env::var("HOME").unwrap_or_default();
    let dir=PathBuf::from(home).join(".cache/adk-audio/models/csukuangfj--matcha-icefall-en_US-ljspeech");
    eprintln!("dir {}", dir.display());
    match voice::tts::MatchaTts::load(&dir){
        Err(e)=>{ eprintln!("LOAD FAILED: {e}"); return; }
        Ok(tts)=>{
            for (name,text) in [("EN","Hello, this is a test of English speech synthesis. In this rapidly changing world, artificial intelligence is transforming how we live and work.")]{
                match tts.synth(text){
                    Ok(a)=>{ let dur=a.samples.len() as f32/a.sample_rate.max(1) as f32;
                        let p="/tmp/lj_en.wav".to_string(); wav(&p,&a.samples,a.sample_rate);
                        println!("[{name}] rate={}Hz dur={:.2}s samples={}", a.sample_rate,dur,a.samples.len());
                        std::process::Command::new("afplay").arg(&p).status().ok(); }
                    Err(e)=>println!("[{name}] SYNTH FAILED: {e}"),
                }
            }
        }
    }
}
