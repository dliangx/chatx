//! `chatx-tts` — standalone TTS server process (Kokoro/sherpa-onnx).
//!
//! Spawned by the main app (`tts_proc::tts_start`) when the TTS playback icon
//! is turned on. It loads the Kokoro engine once and serves synthesis over a
//! Unix domain socket, so the heavy engine + onnxruntime live in their own OS
//! process, separate from the GUI.
//!
//! Usage: `chatx-tts <model_dir> <lang> <socket_path>`

#![windows_subsystem = "windows"]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (dir, lang, sock) = match (args.get(1), args.get(2), args.get(3)) {
        (Some(a), Some(b), Some(c)) => (a.clone(), b.clone(), c.clone()),
        _ => {
            eprintln!("usage: chatx-tts <model_dir> <lang> <socket_path>");
            std::process::exit(2);
        }
    };
    chatx::tts_proc::tts_server_main(&dir, &lang, &sock);
}
