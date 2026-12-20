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
         the user must opt in. Args: {\"command\": string, \"cwd\"?: string \
         (default: the user home), \"timeout\"?: integer seconds (default 60, \
         max 1800)}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "the command line to run"},
                "cwd": {"type": "string", "description": "working directory (default: the user home)"},
                "timeout": {"type": "integer", "description": "seconds before the command is killed (default 60, max 1800)"}
            },
            "required": ["command"]
        })
    }
    fn danger(&self) -> Danger {
        // Acts on the machine → default Deny (invisible until opted in).
        Danger::System
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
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

        // Drain both streams on reader threads. Reading never stops (bytes past
        // the cap are counted, not kept), so the child can't block on a full
        // pipe — the timeout, not the output size, ends the command.
        let out_handle = spawn_reader(child.stdout.take());
        let err_handle = spawn_reader(child.stderr.take());

        // Poll-exit with a timeout; kill on expiry.
        let start = Instant::now();
        let limit = Duration::from_secs(timeout_secs as u64);
        let mut timed_out = false;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(e) => return Err(format!("wait: {e}")),
            }
            if start.elapsed() >= limit {
                let _ = child.kill();
                timed_out = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let status = child.wait().ok();
        let (out, out_total) = out_handle
            .join()
            .map_err(|_| "stdout reader panicked".to_string())?;
        let (err, err_total) = err_handle
            .join()
            .map_err(|_| "stderr reader panicked".to_string())?;

        Ok(json!({
            "code": status.as_ref().and_then(|s| s.code()),
            "timed_out": timed_out,
            "stdout": String::from_utf8_lossy(&out),
            "stdout_total": out_total,
            "stderr": String::from_utf8_lossy(&err),
            "stderr_total": err_total,
            "cwd": cwd.display().to_string(),
            "truncated": out_total > MAX_OUTPUT_BYTES as u64
                || err_total > MAX_OUTPUT_BYTES as u64,
        }))
    }
}

/// Spawn a thread that drains a piped stream, keeping at most `cap` bytes
/// (the remainder is counted so the child never blocks on a full pipe).
fn spawn_reader<R: Read + Send + 'static>(
    stream: Option<R>,
) -> std::thread::JoinHandle<(Vec<u8>, u64)> {
    std::thread::Builder::new()
        .name("chatx-shell-out".into())
        .spawn(move || {
            let mut r: Box<dyn Read> = match stream {
                Some(s) => Box::new(s),
                None => Box::new(std::io::empty()),
            };
            drain_capped(&mut *r, MAX_OUTPUT_BYTES)
        })
        .expect("spawn shell reader thread")
}

/// Read to EOF keeping at most `cap` bytes; returns (kept, total bytes read).
fn drain_capped(r: &mut dyn Read, cap: usize) -> (Vec<u8>, u64) {
    let mut kept: Vec<u8> = Vec::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                total += n as u64;
                if kept.len() < cap {
                    let room = cap - kept.len();
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
    }
    (kept, total)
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
}
