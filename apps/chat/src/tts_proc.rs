//! Separate TTS server process (Kokoro/sherpa-onnx) + in-process client.
//!
//! ## Server (the `chatx-tts` bin — see `src/bin/chatx-tts.rs`)
//!
//! Launched by the app with `<model_dir> <lang> <socket_path>`. Loads the
//! Kokoro engine once, listens on a Unix domain socket, and accepts
//! connections. Each connection = one synthesis request:
//!   * Client sends: 4-byte BE length + UTF-8 sentence
//!   * Server replies: 4-byte BE length + [4-byte BE rate][s16le PCM]
//!     OR a 0-length reply (failure).
//!
//! The server runs in its own OS process (the `chatx-tts` binary), so Kokoro
//! memory, thread pool, and onnxruntime all live independently of the main
//! GUI process.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

// ── Global enabled flag ──────────────────────────────────────────────────────

static TTS_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn tts_enabled() -> bool {
    TTS_ENABLED.load(Ordering::SeqCst)
}

pub fn tts_set_enabled(v: bool) {
    TTS_ENABLED.store(v, Ordering::SeqCst);
}

// ── Client (lives in the main GUI process) ───────────────────────────────────

/// The spawned TTS server child (killed on shutdown). `Option` so we can take()
/// it out without holding the lock during the blocking `wait()`.
static TTS_CHILD: Mutex<Option<Child>> = Mutex::new(None);
/// Unix socket path the server listens on (set on start, read by each synth).
static TTS_SOCK: Mutex<Option<String>> = Mutex::new(None);

/// Synthesize one sentence on the TTS server and return audio as
/// [`voice::SynthAudio`], or `Err` if the server isn't running / refused.
pub fn tts_synth(text: &str) -> Result<voice::SynthAudio, String> {
    let sock = TTS_SOCK.lock().unwrap().clone().ok_or("TTS server not running")?;
    let stream = UnixStream::connect(&sock).map_err(|e| format!("TTS server unreachable: {e}"))?;
    let mut s = stream;
    let bytes = text.as_bytes();
    s.write_all(&(bytes.len() as u32).to_be_bytes())
        .and_then(|_| s.write_all(bytes))
        .map_err(|e| format!("TTS send: {e}"))?;

    // 4-byte length header, then payload = [4-byte BE rate][s16le pcm...].
    let mut hdr = [0u8; 4];
    s.read_exact(&mut hdr).map_err(|e| format!("TTS recv hdr: {e}"))?;
    let alen = u32::from_be_bytes(hdr) as usize;
    if alen < 4 {
        return Err("TTS server returned empty (synthesis failed)".into());
    }
    let mut buf = vec![0u8; alen];
    s.read_exact(&mut buf).map_err(|e| format!("TTS recv data: {e}"))?;
    let rate = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let s16le = &buf[4..];
    // Convert s16le → f32 [-1, 1].
    let samples: Vec<f32> = (0..s16le.len() / 2)
        .map(|i| i16::from_le_bytes([s16le[2 * i], s16le[2 * i + 1]]) as f32 / 32768.0)
        .collect();
    Ok(voice::SynthAudio { samples, sample_rate: rate })
}

/// Locate the `chatx-tts` server binary. It is built as a sibling bin target
/// of the `chatx` app and installed next to the main binary, so it sits in the
/// same directory as the running exe (the `.app`'s MacOS dir in a bundle, or
/// the cargo target dir in dev).
fn tts_server_exe() -> Option<std::path::PathBuf> {
    let base = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let bin = base.join("chatx-tts");
    if bin.exists() {
        return Some(bin);
    }
    // Dev fallback: cargo run from the repo root — look under target/{debug,release}.
    let cwd = std::env::current_dir().ok()?;
    for mode in ["debug", "release"] {
        let cand = cwd.join("target").join(mode).join("chatx-tts");
        if cand.exists() {
            return Some(cand);
        }
    }
    None
}

/// Spawn the `chatx-tts` TTS server process and wait for its socket.
pub fn tts_start(model_dir: &str, lang: &str) -> Result<(), String> {
    if TTS_SOCK.lock().unwrap().is_some() {
        return Ok(()); // already running
    }
    let sock_path = std::env::temp_dir().join(format!("chatx-tts-{}.sock", std::process::id()));
    let sock_str = sock_path.to_string_lossy().into_owned();
    let _ = std::fs::remove_file(&sock_path);

    // Spawn the dedicated `chatx-tts` server binary (built as a sibling bin
    // target and installed next to the main binary).
    let bin = tts_server_exe().ok_or("chatx-tts server binary not found")?;
    let child = std::process::Command::new(&bin)
        .args([model_dir, lang, &sock_str])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn chatx-tts: {e}"))?;
    *TTS_CHILD.lock().unwrap() = Some(child);

    // Wait for the socket to appear (up to 5 s — Kokoro load takes ~1 s).
    let mut ready = false;
    for _ in 0..50 {
        if UnixStream::connect(&sock_str).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !ready {
        shutdown_inner();
        return Err("TTS server did not start within 5 s".into());
    }
    *TTS_SOCK.lock().unwrap() = Some(sock_str.clone());
    TTS_ENABLED.store(true, Ordering::SeqCst);
    tracing::info!("[tts-proc] server started (socket={sock_str})");
    Ok(())
}

fn shutdown_inner() {
    *TTS_SOCK.lock().unwrap() = None;
    TTS_ENABLED.store(false, Ordering::SeqCst);
    if let Some(mut c) = TTS_CHILD.lock().unwrap().take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    let p = std::env::temp_dir().join(format!("chatx-tts-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&p);
    tracing::info!("[tts-proc] server stopped");
}

/// Kill the TTS server (no-op if not running).
pub fn tts_stop() {
    shutdown_inner();
}

// ── Server (runs in the spawned child process) ───────────────────────────────

pub fn tts_server_main(model_dir: &str, lang: &str, sock_path: &str) -> ! {
    let dir = Path::new(model_dir);
    tracing::info!(
        "[tts-proc] loading Kokoro from {} (lang={lang})",
        dir.display()
    );
    let tts = match voice::tts::KokoroTts::with_language(dir, lang) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("[tts-proc] model load failed: {e}");
            std::process::exit(1);
        }
    };
    tracing::info!("[tts-proc] Kokoro ready");

    let _ = std::fs::remove_file(sock_path);
    let listener = match UnixListener::bind(sock_path) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("[tts-proc] bind {sock_path}: {e}");
            std::process::exit(1);
        }
    };
    tracing::info!("[tts-proc] listening on {sock_path}");

    for stream in listener.incoming() {
        match stream {
            Ok(mut s) => {
                // Read 4-byte length + payload.
                let mut hdr = [0u8; 4];
                if s.read_exact(&mut hdr).is_err() {
                    continue;
                }
                let len = u32::from_be_bytes(hdr) as usize;
                if len == 0 || len > 65536 {
                    continue;
                }
                let mut text = vec![0u8; len];
                if s.read_exact(&mut text).is_err() {
                    continue;
                }
                let text = match String::from_utf8(text) {
                    Ok(t) => t,
                    Err(_) => continue,
                };

                // Synthesize.
                let result = tts.synth(&text);
                let response: Vec<u8> = match result {
                    Ok(audio) => {
                        let rate = audio.sample_rate.to_be_bytes().to_vec();
                        let pcm = voice::f32_to_s16le(&audio.samples);
                        let mut buf = rate;
                        buf.extend_from_slice(&pcm);
                        buf
                    }
                    Err(e) => {
                        tracing::warn!("[tts-proc] synth failed: {e}");
                        Vec::new()
                    }
                };
                let rlen = (response.len() as u32).to_be_bytes();
                let _ = s.write_all(&rlen);
                if !response.is_empty() {
                    let _ = s.write_all(&response);
                }
            }
            Err(e) => {
                tracing::warn!("[tts-proc] accept: {e}");
            }
        }
    }
    std::process::exit(0);
}
