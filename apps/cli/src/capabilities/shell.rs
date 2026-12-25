//! Shell execution capability: `shell` — run a command line through the
//! platform shell (`sh -c` on macOS/Linux, `cmd /C` on Windows).
//!
//! Safety model (same as [`super::computer`]): [`Danger::System`] → default
//! [`Policy::Deny`] — the tool is hidden from the manifest until the user
//! opts in (`[tools] shell = "allow"|"ask"` in tool-policies.toml); every
//! resolved call is audit-logged (mandatory).
//!
//! This is the **execution channel for scripting professional software**:
//! the model writes a script with `write_file` and runs it here — e.g.
//! `blender --background --python scene.py` builds a complex scene headlessly
//! (orders of magnitude more reliable than input-event driving, and it compresses
//! hundreds of GUI actions into one audited command).
//!
//! Long-running commands have two escape hatches from the blocking wait:
//! - `background: true` detaches the command into the [`super::background`]
//!   registry — the call returns immediately with a task id, output is
//!   collected later via the `background_task` tool;
//! - a foreground wait honours [`chatx_agent::is_cancelled`]: a barge-in
//!   kill kills the command promptly (partial output is still returned).
//!
//! Foreground output streams live: every line the child produces is reported
//! through the streaming callback (the UI appends it to the call's row while
//! the command runs).

use super::permissions;
use super::{opt_str_arg, str_arg};
use chatx_agent::tools::{Danger, Tool};
use serde_json::{json, Value};
use std::io::Read;
use std::time::{Duration, Instant};

/// Default command timeout (seconds).
const DEFAULT_TIMEOUT_SECS: i64 = 60;
/// Hard cap on the `timeout` argument (seconds).
const MAX_TIMEOUT_SECS: i64 = 1800;
/// Per-stream output cap (bytes). Beyond the cap the bytes are counted, not
/// kept — reading never stops, so the child can't block on a full pipe.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Run a command line through the platform shell.
#[derive(Default)]
pub struct Shell;

impl Shell {
    pub fn new() -> Self {
        Self
    }
}

impl Tool for Shell {
    fn name(&self) -> &'static str {
        "shell"
    }
    fn description(&self) -> &'static str {
        "Run a shell command (sh -c on macOS/Linux, cmd /C on Windows) and \
         return its exit code + captured output (64 KiB per stream). The \
         execution channel for scripting professional software (e.g. \
         `blender --background --python script.py`). Disabled by default — \
         the user must opt in. For a command that runs longer than a \
         conversation should wait, pass background:true — it detaches into a \
         background task (collect it later with background_task). Args: \
         {\"command\": string, \"cwd\"?: string (default: the user home), \
         \"timeout\"?: integer seconds (default 60, max 1800), \"background\"?: \
         bool (default false)}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "the command line to run"},
                "cwd": {"type": "string", "description": "working directory (default: the user home)"},
                "timeout": {"type": "integer", "description": "seconds before the command is killed (default 60, max 1800)"},
                "background": {"type": "boolean", "description": "detach a long-running command into a background task (collect later with background_task)"}
            },
            "required": ["command"]
        })
    }
    fn danger(&self) -> Danger {
        // Acts on the machine → default Deny (invisible until opted in).
        Danger::System
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        self.run(args, &mut |_| {})
    }
    fn execute_streaming(
        &self,
        args: Value,
        on_chunk: &mut dyn FnMut(String),
    ) -> Result<Value, String> {
        self.run(args, on_chunk)
    }
}

impl Shell {
    /// The shared execution path: parse the args, spawn, then either detach
    /// (`background: true`) or wait in the foreground — streaming every output
    /// line through `on_chunk` while honouring cancellation and the timeout.
    fn run(&self, args: Value, on_chunk: &mut dyn FnMut(String)) -> Result<Value, String> {
        let command = str_arg(&args, "command")?;
        let cwd = match opt_str_arg(&args, "cwd") {
            Some(c) => {
                let p = std::path::PathBuf::from(c.trim());
                if !p.is_dir() {
                    return Err(format!("cwd {c:?} is not a directory"));
                }
                p
            }
            None => permissions::user_home(),
        };
        let timeout_secs = args
            .get("timeout")
            .and_then(|v| v.as_i64())
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        let background = args
            .get("background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Platform shell: the command line is ONE argument (no re-quoting).
        let (prog, flag): (&str, &str) = if cfg!(target_os = "windows") {
            ("cmd", "/C")
        } else {
            ("sh", "-c")
        };
        let mut child = std::process::Command::new(prog)
            .arg(flag)
            .arg(&command)
            .current_dir(&cwd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot spawn {prog}: {e}"))?;

        if background {
            // Detach: the command outlives this call; output is collected via
            // the background_task tool. Nothing here waits or kills it.
            let id = super::background::detach(child, command.clone(), cwd.clone())?;
            return Ok(json!({
                "backgrounded": true,
                "task_id": id,
                "command": command,
                "cwd": cwd.display().to_string(),
                "hint": "the command runs in the background; collect its output \
                         later with the background_task tool (action=output, \
                         task_id, wait_secs).",
            }));
        }

        // ── Foreground: stream lines live; wait with cancel + timeout ──────
        // Reader threads forward lines over a channel; the wait loop drains it
        // (bounded per pass, so kill/cancel stay responsive), accumulates the
        // capped buffers, and reports every line through `on_chunk`. Reading
        // never stops counting past the cap, so the child can't block on a
        // full pipe — the timeout / cancellation, not the output size, ends
        // the command.
        let (tx, rx) = std::sync::mpsc::channel::<(bool, Vec<u8>)>();
        let out_handle = spawn_line_reader(child.stdout.take(), tx.clone(), false);
        let err_handle = spawn_line_reader(child.stderr.take(), tx, true);

        let start = Instant::now();
        let limit = Duration::from_secs(timeout_secs as u64);
        let mut timed_out = false;
        let mut cancelled = false;
        let mut out = Capped::default();
        let mut err = Capped::default();
        loop {
            drain_chunks(&rx, &mut out, &mut err, on_chunk);
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(e) => return Err(format!("wait: {e}")),
            }
            // Barge-in: the user cancelled — kill promptly and keep the
            // partial output (the agent loop finalises after this call).
            if chatx_agent::is_cancelled() {
                let _ = child.kill();
                cancelled = true;
                break;
            }
            if start.elapsed() >= limit {
                let _ = child.kill();
                timed_out = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let status = child.wait().ok();
        // The readers end at EOF (the kill closed the pipes); joining them
        // guarantees every line was delivered…
        let _ = out_handle.join();
        let _ = err_handle.join();
        // …and the final drain picks up whatever was still in the channel.
        drain_chunks(&rx, &mut out, &mut err, on_chunk);

        Ok(json!({
            "code": status.as_ref().and_then(|s| s.code()),
            "timed_out": timed_out,
            "cancelled": cancelled,
            "stdout": String::from_utf8_lossy(&out.bytes),
            "stdout_total": out.total,
            "stderr": String::from_utf8_lossy(&err.bytes),
            "stderr_total": err.total,
            "cwd": cwd.display().to_string(),
            "truncated": out.total > MAX_OUTPUT_BYTES as u64
                || err.total > MAX_OUTPUT_BYTES as u64,
        }))
    }
}

/// Keep at most `MAX_OUTPUT_BYTES` per stream, counting the rest.
#[derive(Default)]
struct Capped {
    bytes: Vec<u8>,
    total: u64,
}

impl Capped {
    fn absorb(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        if self.bytes.len() < MAX_OUTPUT_BYTES {
            let room = MAX_OUTPUT_BYTES - self.bytes.len();
            self.bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
        }
    }
}

/// Move whatever the readers delivered into the capped buffers, forwarding
/// every line through `on_chunk` (live view; the UI caps its own row text).
fn drain_chunks(
    rx: &std::sync::mpsc::Receiver<(bool, Vec<u8>)>,
    out: &mut Capped,
    err: &mut Capped,
    on_chunk: &mut dyn FnMut(String),
) {
    // Bounded per pass so the wait loop stays responsive to kill/cancel.
    for _ in 0..4096 {
        match rx.try_recv() {
            Ok((is_stderr, bytes)) => {
                if is_stderr {
                    err.absorb(&bytes);
                } else {
                    out.absorb(&bytes);
                }
                on_chunk(String::from_utf8_lossy(&bytes).into_owned());
            }
            Err(_) => break,
        }
    }
}

/// Spawn a thread that drains a piped stream, forwarding complete lines (with
/// their newline) to `tx`. Reads are fixed-size chunks (binary-safe: no UTF-8
/// validation); a line buffer that reaches the cap without seeing a newline is
/// flushed as-is, so newline-less output cannot grow it without bound. The
/// thread ends at EOF (or when the receiver goes away).
fn spawn_line_reader<R: Read + Send + 'static>(
    stream: Option<R>,
    tx: std::sync::mpsc::Sender<(bool, Vec<u8>)>,
    is_stderr: bool,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("chatx-shell-out".into())
        .spawn(move || {
            let mut reader: Box<dyn Read> = match stream {
                Some(s) => Box::new(s),
                None => Box::new(std::io::empty()),
            };
            let mut buf = [0u8; 8192];
            let mut line: Vec<u8> = Vec::new();
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        line.extend_from_slice(&buf[..n]);
                        // Split out every complete line.
                        while let Some(pos) = line.iter().position(|&b| b == b'\n') {
                            let bytes: Vec<u8> = line.drain(..=pos).collect();
                            if tx.send((is_stderr, bytes)).is_err() {
                                return;
                            }
                        }
                        // Never-a-newline stream: flush at the cap.
                        if line.len() >= MAX_OUTPUT_BYTES {
                            let bytes = std::mem::take(&mut line);
                            if tx.send((is_stderr, bytes)).is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            // EOF: flush the trailing partial line.
            if !line.is_empty() {
                let _ = tx.send((is_stderr, std::mem::take(&mut line)));
            }
        })
        .expect("spawn shell reader thread")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_command_is_an_error() {
        let tool = Shell::new();
        assert!(tool.execute(json!({})).is_err());
        assert!(tool.execute(json!({"command": "   "})).is_err());
    }

    #[test]
    fn bad_cwd_is_an_error() {
        let tool = Shell::new();
        let err = tool
            .execute(json!({"command": "echo x", "cwd": "/definitely/not/a/dir"}))
            .unwrap_err();
        assert!(err.contains("not a directory"), "{err}");
    }

    #[test]
    fn live_echo_and_exit_code() {
        let tool = Shell::new();
        // A successful command: exit 0 + captured stdout.
        let v = tool
            .execute(json!({"command": "echo chatx-probe", "timeout": 10}))
            .unwrap();
        assert_eq!(v["code"].as_i64(), Some(0), "{v}");
        assert_eq!(v["timed_out"].as_bool(), Some(false));
        assert!(v["stdout"].as_str().unwrap().contains("chatx-probe"), "{v}");
        // A failing command: its exit code surfaces (the model self-corrects).
        #[cfg(not(target_os = "windows"))]
        {
            let v = tool
                .execute(json!({"command": "exit 3", "timeout": 10}))
                .unwrap();
            assert_eq!(v["code"].as_i64(), Some(3), "{v}");
        }
    }

    #[test]
    fn live_cwd_is_honored() {
        let d = std::env::temp_dir().join(format!("chatx-shell-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let tool = Shell::new();
        #[cfg(not(target_os = "windows"))]
        let cmd = "pwd";
        #[cfg(target_os = "windows")]
        let cmd = "cd";
        let v = tool
            .execute(json!({"command": cmd, "cwd": d.display().to_string(), "timeout": 10}))
            .unwrap();
        let stdout = v["stdout"].as_str().unwrap();
        // The temp dir name appears in the reported cwd (path case/symlink
        // variance aside, the unique tag survives).
        assert!(
            stdout.to_ascii_lowercase().contains("chatx-shell-cwd-"),
            "{stdout}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn live_timeout_kills() {
        let tool = Shell::new();
        let start = Instant::now();
        let v = tool
            .execute(json!({"command": "sleep 30", "timeout": 1}))
            .unwrap();
        assert_eq!(v["timed_out"].as_bool(), Some(true), "{v}");
        assert!(v["code"].is_null(), "{v}");
        // The kill is prompt (1 s timeout + poll slack).
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn streaming_chunks_arrive_live() {
        let tool = Shell::new();
        let chunks: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = chunks.clone();
        let v = tool
            .execute_streaming(
                json!({"command": "printf 'line-1\\nline-2\\nline-3\\n'", "timeout": 10}),
                &mut move |c: String| sink.lock().unwrap().push(c),
            )
            .unwrap();
        assert_eq!(v["code"].as_i64(), Some(0), "{v}");
        let got: Vec<String> = chunks.lock().unwrap().clone();
        // Every line was streamed live (order preserved per stream).
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[0].contains("line-1"), "{got:?}");
        assert!(got[2].contains("line-3"), "{got:?}");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cancellation_kills_a_long_command_promptly() {
        chatx_agent::cancel_generation();
        let tool = Shell::new();
        let start = Instant::now();
        let v = tool
            .execute(json!({"command": "sleep 30", "timeout": 60}))
            .unwrap();
        chatx_agent::begin_generation(); // reset the global flag
        assert_eq!(v["cancelled"].as_bool(), Some(true), "{v}");
        // The kill is prompt (first poll iteration), not the 60 s timeout.
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn background_detaches_and_collects() {
        let tool = Shell::new();
        let v = tool
            .execute(json!({
                "command": "echo detached-output; exit 0",
                "background": true,
            }))
            .unwrap();
        assert_eq!(v["backgrounded"], json!(true), "{v}");
        let id = v["task_id"].as_str().unwrap().to_string();
        // The call returned immediately; the task finishes on its own.
        let bt = crate::capabilities::background::BackgroundTask::new();
        let out = bt
            .execute(json!({"action": "output", "task_id": id, "wait_secs": 15}))
            .unwrap();
        assert_eq!(out["status"], json!("exited"), "{out}");
        assert!(out["stdout"].as_str().unwrap().contains("detached-output"), "{out}");
    }
}
