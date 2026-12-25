//! Background task registry: shell commands detached from the agent loop
//! (`shell` with `background: true`), collected later through the
//! `background_task` tool. Llama Chat's equivalent streams exec output as
//! conversation tasks; chatx keeps detached commands in a process-global
//! registry the model can list/read on demand — a long build no longer wedges
//! the conversation while it runs.
//!
//! Detached commands are **never killed by cancellation or pruning**: the
//! registry only forgets finished tasks beyond [`MAX_FINISHED_TASKS`] (a
//! dropped handle orphans the buffers, so running tasks are always kept).

use super::str_arg;
use chatx_agent::tools::{Danger, Tool};
use serde_json::{json, Value};
use std::io::{BufRead, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Per-stream output cap for detached commands (bytes) — same reasoning as the
/// shell tool's: beyond the cap the bytes are counted, not kept.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// Finished tasks kept in the registry (the oldest are pruned).
const MAX_FINISHED_TASKS: usize = 32;
/// Default `wait_secs` for the `output` action when not supplied: 0 = snapshot
/// without waiting.
const DEFAULT_WAIT_SECS: u64 = 0;
/// Poll interval while waiting for a task to finish.
const WAIT_POLL: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TaskStatus {
    Running,
    /// `wait()` returned Ok — the exit code is in [`Task::exit_code`].
    Exited,
    /// `wait()` errored (the child could not be waited on).
    Failed,
}

impl TaskStatus {
    fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Running => "running",
            TaskStatus::Exited => "exited",
            TaskStatus::Failed => "failed",
        }
    }
}

/// Output kept for a detached command: at most `MAX_OUTPUT_BYTES` per stream,
/// plus the total byte count (so the model can tell truncation).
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
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

struct Task {
    id: String,
    command: String,
    cwd: String,
    started_ms: u64,
    ended_ms: Mutex<Option<u64>>,
    status: Mutex<TaskStatus>,
    exit_code: Mutex<Option<i32>>,
    stdout: Arc<Mutex<Capped>>,
    stderr: Arc<Mutex<Capped>>,
}

impl Task {
    fn status(&self) -> TaskStatus {
        *self.status.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn exit_code(&self) -> Option<i32> {
        *self.exit_code.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn is_finished(&self) -> bool {
        self.status() != TaskStatus::Running
    }
    fn summary(&self) -> Value {
        json!({
            "task_id": self.id,
            "command": clip(&self.command, 200),
            "cwd": self.cwd,
            "status": self.status().as_str(),
            "exit_code": self.exit_code(),
            "started_ms": self.started_ms,
            "ended_ms": *self.ended_ms.lock().unwrap_or_else(|e| e.into_inner()),
            "stdout_bytes": self.stdout.lock().unwrap_or_else(|e| e.into_inner()).total,
            "stderr_bytes": self.stderr.lock().unwrap_or_else(|e| e.into_inner()).total,
        })
    }
}

static TASKS: Mutex<Vec<Arc<Task>>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Detach a spawned child command: pump its streams into registry buffers and
/// reap it on a background thread. Returns the task id (`t1`, `t2`, …).
pub fn detach(
    mut child: std::process::Child,
    command: String,
    cwd: std::path::PathBuf,
) -> Result<String, String> {
    let id = format!("t{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
    let task = Arc::new(Task {
        id: id.clone(),
        command,
        cwd: cwd.display().to_string(),
        started_ms: now_ms(),
        ended_ms: Mutex::new(None),
        status: Mutex::new(TaskStatus::Running),
        exit_code: Mutex::new(None),
        stdout: Arc::new(Mutex::new(Capped::default())),
        stderr: Arc::new(Mutex::new(Capped::default())),
    });

    // Stream pumps: line-buffered reads into the task's capped buffers. They
    // end at EOF (the child exiting closes the pipes); nobody joins them —
    // the task outlives the call by definition.
    spawn_pump(child.stdout.take(), task.stdout.clone());
    spawn_pump(child.stderr.take(), task.stderr.clone());

    // Reaper: wait for the child, then record status + exit code.
    let reaper = task.clone();
    std::thread::Builder::new()
        .name("chatx-bg-reap".into())
        .spawn(move || {
            let waited = child.wait();
            let (status, code) = match waited {
                Ok(s) => (TaskStatus::Exited, s.code()),
                Err(_) => (TaskStatus::Failed, None),
            };
            *reaper.status.lock().unwrap_or_else(|e| e.into_inner()) = status;
            *reaper.exit_code.lock().unwrap_or_else(|e| e.into_inner()) = code;
            *reaper.ended_ms.lock().unwrap_or_else(|e| e.into_inner()) = Some(now_ms());
        })
        .map_err(|e| format!("cannot spawn reaper thread: {e}"))?;

    // Register + prune finished tasks beyond the cap (oldest first). Running
    // tasks are never pruned.
    let mut tasks = TASKS.lock().unwrap_or_else(|e| e.into_inner());
    tasks.push(task);
    if tasks.iter().filter(|t| t.is_finished()).count() > MAX_FINISHED_TASKS {
        let mut finished_ids: Vec<String> = tasks
            .iter()
            .filter(|t| t.is_finished())
            .map(|t| t.id.clone())
            .collect();
        let excess = finished_ids.len() - MAX_FINISHED_TASKS;
        finished_ids.truncate(excess);
        tasks.retain(|t| !finished_ids.contains(&t.id));
    }
    Ok(id)
}

/// One pump thread: read the stream line-by-line (raw bytes — `read_until`,
/// no UTF-8 validation) and absorb each line into the task's buffer.
fn spawn_pump<R: Read + Send + 'static>(stream: Option<R>, slot: Arc<Mutex<Capped>>) {
    std::thread::Builder::new()
        .name("chatx-bg-pump".into())
        .spawn(move || {
            let boxed: Box<dyn Read> = match stream {
                Some(s) => Box::new(s),
                None => Box::new(std::io::empty()),
            };
            let mut reader = std::io::BufReader::new(boxed);
            let mut line: Vec<u8> = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let bytes = std::mem::take(&mut line);
                        if let Ok(mut slot) = slot.lock() {
                            slot.absorb(&bytes);
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .expect("spawn background pump thread");
}

fn all_tasks() -> Vec<Arc<Task>> {
    TASKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect()
}

/// Find a task by id.
fn find(id: &str) -> Option<Arc<Task>> {
    all_tasks().into_iter().find(|t| t.id == id)
}

/// Snapshot of every registered task (for the `list` action).
pub fn list() -> Vec<Value> {
    all_tasks().iter().map(|t| t.summary()).collect()
}

/// One task's captured output. `wait_secs` polls until the task finishes (or
/// the wait expires) before snapshotting; 0/None = immediate snapshot.
pub fn output(id: &str, wait_secs: Option<u64>) -> Result<Value, String> {
    let wait = wait_secs.unwrap_or(DEFAULT_WAIT_SECS).min(1800);
    if wait > 0 {
        let start = std::time::Instant::now();
        loop {
            match find(id) {
                Some(t) if t.is_finished() => break,
                Some(_) if start.elapsed() >= std::time::Duration::from_secs(wait) => break,
                Some(_) => std::thread::sleep(WAIT_POLL),
                None => return Err(format!("unknown background task {id:?}")),
            }
        }
    }
    let task = find(id).ok_or_else(|| format!("unknown background task {id:?}"))?;
    let mut value = task.summary();
    let (out, out_total) = {
        let c = task.stdout.lock().unwrap_or_else(|e| e.into_inner());
        (c.text(), c.total)
    };
    let (err, err_total) = {
        let c = task.stderr.lock().unwrap_or_else(|e| e.into_inner());
        (c.text(), c.total)
    };
    value["stdout"] = json!(out);
    value["stderr"] = json!(err);
    value["stdout_total"] = json!(out_total);
    value["stderr_total"] = json!(err_total);
    Ok(value)
}

/// Clip a string to `max` chars on a char boundary, marking truncation.
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}…")
}

/// The `background_task` tool: list / read the detached shell commands.
#[derive(Default)]
pub struct BackgroundTask;

impl BackgroundTask {
    pub fn new() -> Self {
        Self
    }
}

impl Tool for BackgroundTask {
    fn name(&self) -> &'static str {
        "background_task"
    }
    fn description(&self) -> &'static str {
        "Manage background tasks — shell commands detached with background:true \
         that outlive the conversation turn. Actions: \"list\" every task (id, \
         command, status, output sizes); \"output\" one task's captured stdout / \
         stderr (task_id required; wait_secs polls until it finishes). Use it to \
         collect a long-running command's result after the turn moved on. Args: \
         {\"action\": \"list\"|\"output\", \"task_id\"?: string, \"wait_secs\"?: number}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "output"], "description": "list all tasks, or read one task's output"},
                "task_id": {"type": "string", "description": "required for action=output"},
                "wait_secs": {"type": "number", "description": "for action=output: poll up to this many seconds for the task to finish (default 0 = snapshot now)"}
            },
            "required": ["action"]
        })
    }
    fn danger(&self) -> Danger {
        // Reads process-local state only (list/snapshot); killing is not offered.
        Danger::ReadOnly
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        let action = str_arg(&args, "action")?;
        match action.as_str() {
            "list" => Ok(json!({ "tasks": list() })),
            "output" => {
                let id = str_arg(&args, "task_id")?;
                let wait = args.get("wait_secs").and_then(|v| v.as_u64());
                Ok(output(&id, wait)?)
            }
            other => Err(format!(
                "unknown action {other:?} — expected \"list\" or \"output\""
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_command_is_listed_and_its_output_collected() {
        let tool = BackgroundTask::new();
        // A command that outlives the immediate snapshot: sleep, then print.
        let shell = crate::capabilities::shell::Shell::new();
        let v = shell
            .execute(json!({
                "command": "sleep 1; echo bg-done",
                "background": true,
            }))
            .unwrap();
        assert_eq!(v["backgrounded"], json!(true));
        let id = v["task_id"].as_str().unwrap().to_string();

        // list shows it running-or-finished with the command echoed.
        let listed = tool.execute(json!({"action": "list"})).unwrap();
        let tasks = listed["tasks"].as_array().unwrap();
        assert!(tasks.iter().any(|t| t["task_id"] == json!(id)));

        // output(wait) collects the printed line.
        let out = tool
            .execute(json!({"action": "output", "task_id": id, "wait_secs": 15}))
            .unwrap();
        assert_eq!(out["status"], json!("exited"));
        assert_eq!(out["exit_code"], json!(0));
        assert!(out["stdout"].as_str().unwrap().contains("bg-done"), "{out}");

        // Snapshot without waiting is also well-formed.
        let snap = tool.execute(json!({"action": "output", "task_id": id})).unwrap();
        assert_eq!(snap["task_id"], json!(id));

        // Unknown task → error string (fed back to the model).
        assert!(tool.execute(json!({"action": "output", "task_id": "t99999"})).is_err());
        // Bad action → error.
        assert!(tool.execute(json!({"action": "nope"})).is_err());
        // Missing task_id for output → error.
        assert!(tool.execute(json!({"action": "output"})).is_err());
    }

    #[test]
    fn capped_buffer_counts_past_the_cap() {
        let mut c = Capped::default();
        let chunk = vec![b'x'; 1024];
        for _ in 0..200 {
            c.absorb(&chunk);
        }
        assert_eq!(c.total, 200 * 1024);
        assert_eq!(c.bytes.len(), MAX_OUTPUT_BYTES);
    }
}