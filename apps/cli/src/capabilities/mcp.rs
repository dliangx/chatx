//! MCP external tools (Phase 5): a minimal stdio JSON-RPC client.
//!
//! Model Context Protocol servers are declared in `tool-policies.toml`:
//!
//! ```toml
//! [mcp.filesystem]
//! command = "npx"
//! args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
//! env = { SOME_KEY = "value" }   # optional
//! ```
//!
//! Each server's tools are registered as `<server>.<tool>` (the prefix keeps
//! them distinct from the built-ins — an MCP filesystem server's `read_file`
//! must NOT silently replace the sandboxed one). Tool danger class:
//! [`Danger::Network`] → default `Ask` (external code runs on the user's
//! machine; the user confirms until they pick "always allow").
//!
//! Transport: newline-delimited JSON-RPC 2.0 over the child's stdio (the MCP
//! stdio transport). A reader thread funnels stdout lines into a channel;
//! [`McpClient::request`] writes one request and waits for the matching id
//! (60 s timeout). Server-initiated requests get a `-32601` reply (this client
//! implements no server→client methods); notifications are ignored.

use super::permissions;
use chatx_agent::tools::{Danger, Tool};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Per-request timeout (a hung server must not wedge the actor forever).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// One configured MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerSpec {
    /// The config key (`[mcp.<name>]`).
    pub name: String,
    /// Executable to spawn.
    pub command: String,
    /// Command-line arguments.
    pub args: Vec<String>,
    /// Extra environment variables.
    pub env: Vec<(String, String)>,
}

/// Parse the `[mcp.*]` server definitions out of a tool-policies.toml string
/// (pure — unit-tested). Malformed entries are skipped.
pub fn parse_mcp_servers(text: &str) -> Vec<McpServerSpec> {
    let mut out = Vec::new();
    let Ok(v) = text.parse::<toml::Value>() else {
        return out;
    };
    let Some(mcp) = v.get("mcp").and_then(|m| m.as_table()) else {
        return out;
    };
    // Stable order: sort by name (the toml map order is insertion order anyway,
    // but sorting keeps the manifest deterministic).
    let mut entries: Vec<(&String, &toml::Value)> = mcp.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    for (name, val) in entries {
        let Some(command) = val.get("command").and_then(|c| c.as_str()) else {
            tracing::warn!("[mcp] server {name:?}: missing \"command\" — skipped");
            continue;
        };
        let args = val
            .get("args")
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default();
        let env = val
            .get("env")
            .and_then(|e| e.as_table())
            .map(|t| {
                t.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        out.push(McpServerSpec {
            name: name.clone(),
            command: command.to_string(),
            args,
            env,
        });
    }
    out
}

/// The configured MCP servers (from `tool-policies.toml`). Missing/corrupt
/// file → empty.
pub fn load_mcp_servers() -> Vec<McpServerSpec> {
    let Ok(text) = std::fs::read_to_string(permissions::policy_file()) else {
        return Vec::new();
    };
    parse_mcp_servers(&text)
}

// ── The client ──────────────────────────────────────────────────────────────

/// A spawned MCP server: stdin/stdout pipes + a reader thread funnelling
/// stdout lines into a channel.
pub struct McpClient {
    server: String,
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    /// The receiver is `Send` but not `Sync`; the mutex makes the whole client
    /// `Sync` (the [`chatx_agent::tools::Tool`] trait requires it). The
    /// request `gate` serialises access anyway.
    rx: Mutex<mpsc::Receiver<String>>,
    next_id: AtomicU64,
    /// Serialises request/response pairing (tools execute sequentially on the
    /// actor thread, but the registry is `Sync` — be safe).
    gate: Mutex<()>,
}

impl McpClient {
    /// Spawn the server process and start the reader thread.
    pub fn spawn(spec: &McpServerSpec) -> Result<Self, String> {
        let mut cmd = std::process::Command::new(&spec.command);
        cmd.args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear()
            // Keep a minimal, predictable environment; the spec's `env` adds to
            // it. (env_clear avoids leaking the whole shell environment into
            // every server.)
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", std::env::var("HOME").unwrap_or_default());
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn MCP server {:?}: {e}", spec.command))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "MCP server stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "MCP server stdout unavailable".to_string())?;
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name(format!("chatx-mcp-{}", spec.name))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let l = line.trim().to_string();
                            if !l.is_empty() && tx.send(l).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("MCP reader thread: {e}"))?;
        Ok(Self {
            server: spec.name.clone(),
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            rx: Mutex::new(rx),
            next_id: AtomicU64::new(0),
            gate: Mutex::new(()),
        })
    }

    /// The server's config name.
    pub fn server_name(&self) -> &str {
        &self.server
    }

    fn write_line(&self, value: &Value) -> Result<(), String> {
        let s = serde_json::to_string(value).map_err(|e| format!("json: {e}"))?;
        let mut stdin = self
            .stdin
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        stdin
            .write_all(s.as_bytes())
            .and_then(|_| stdin.write_all(b"\n"))
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("write to MCP server: {e}"))
    }

    /// One JSON-RPC request: write it, wait for the matching id (60 s).
    /// Server-initiated requests are answered with `-32601`; notifications are
    /// ignored.
    fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.write_line(&json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params
        }))?;
        loop {
            let line = {
                let rx = self.rx.lock().unwrap_or_else(|e| e.into_inner());
                rx.recv_timeout(REQUEST_TIMEOUT)
                    .map_err(|_| format!("MCP server {:?} timed out ({REQUEST_TIMEOUT:?})", self.server))?
            };
            let v: Value = serde_json::from_str(&line)
                .map_err(|e| format!("MCP server {:?} sent non-JSON: {e}", self.server))?;
            let is_response = v.get("id").and_then(|i| i.as_u64()) == Some(id);
            if is_response {
                if let Some(err) = v.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("unknown error");
                    return Err(format!("MCP server {:?}: {msg}", self.server));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            // Server-initiated request → refuse (this client implements no
            // server→client methods).
            if v.get("method").is_some() && v.get("id").is_some() {
                let _ = self.write_line(&json!({
                    "jsonrpc": "2.0",
                    "id": v.get("id").cloned().unwrap_or(Value::Null),
                    "error": {"code": -32601, "message": "client does not implement server→client requests"}
                }));
            }
            // Otherwise: a notification → ignore.
        }
    }

    /// Fire-and-forget notification (no id, no response expected).
    fn notify(&self, method: &str) -> Result<(), String> {
        self.write_line(&json!({"jsonrpc": "2.0", "method": method}))
    }

    /// The MCP `initialize` handshake (+ the `initialized` notification).
    pub fn initialize(&self) -> Result<(), String> {
        let params = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "chatx", "version": env!("CARGO_PKG_VERSION")},
        });
        let result = self.request("initialize", params)?;
        tracing::info!(
            "[mcp] {:?} initialized (protocol {})",
            self.server,
            result
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
        );
        self.notify("notifications/initialized")
    }

    /// `tools/list` → the server's tools (name, description, inputSchema).
    pub fn list_tools(&self) -> Result<Vec<Value>, String> {
        let result = self.request("tools/list", json!({}))?;
        Ok(result
            .get("tools")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default())
    }

    /// `tools/call` → the raw result object. `isError` results become `Err`
    /// (fed back to the model for self-correction, like any tool error).
    pub fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        let result = self.request(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )?;
        let is_error = result.get("isError").and_then(|b| b.as_bool()).unwrap_or(false);
        if is_error {
            // Surface the content text as the error.
            let text = content_text(&result);
            return Err(text);
        }
        Ok(result)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        // Kill the server when the client goes away (registry drop / shutdown).
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Join the text of a `tools/call` result's `content` array.
fn content_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(|c| c.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|i| i.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_else(|| result.to_string())
}

// ── The tool wrapper ────────────────────────────────────────────────────────

/// One MCP server tool, exposed as a chatx [`Tool`]. The tool name is
/// `<server>.<tool>` — leaked to `&'static str` (the trait's name type); the
/// strings live for the process lifetime anyway (the registry outlives every
/// call).
struct McpTool {
    full_name: &'static str,
    description: &'static str,
    parameters: Value,
    mcp_name: String,
    client: Arc<McpClient>,
}

impl McpTool {
    fn new(server: &str, tool: &Value, client: Arc<McpClient>) -> Option<Self> {
        let mcp_name = tool.get("name").and_then(|v| v.as_str())?.to_string();
        let full_name: &'static str =
            Box::leak(format!("{server}.{mcp_name}").into_boxed_str());
        let description: &'static str = Box::leak(
            tool.get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("(MCP tool — no description)")
                .to_string()
                .into_boxed_str(),
        );
        let parameters = tool
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}));
        Some(Self {
            full_name,
            description,
            parameters,
            mcp_name,
            client,
        })
    }
}

impl Tool for McpTool {
    fn name(&self) -> &'static str {
        self.full_name
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn parameters(&self) -> Value {
        self.parameters.clone()
    }
    fn danger(&self) -> Danger {
        // External code runs on the user's machine → ask by default.
        Danger::Network
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        self.client.call_tool(&self.mcp_name, args)
    }
}

// ── Registry wiring ─────────────────────────────────────────────────────────

/// Connect every configured MCP server and wrap its tools. A server that fails
/// to spawn / handshake / list is warned about and skipped — the rest of the
/// tool set is unaffected.
pub fn mcp_tools() -> Vec<Arc<dyn Tool>> {
    let mut out: Vec<Arc<dyn Tool>> = Vec::new();
    for spec in load_mcp_servers() {
        match McpClient::spawn(&spec) {
            Ok(client) => {
                let client = Arc::new(client);
                if let Err(e) = client.initialize() {
                    tracing::warn!("[mcp] {:?}: initialize failed: {e}", spec.name);
                    continue;
                }
                match client.list_tools() {
                    Ok(tools) => {
                        let n = tools.len();
                        for t in &tools {
                            if let Some(w) = McpTool::new(&spec.name, t, client.clone()) {
                                out.push(Arc::new(w));
                            }
                        }
                        tracing::info!("[mcp] {:?}: {n} tool(s) registered", spec.name);
                    }
                    Err(e) => tracing::warn!("[mcp] {:?}: tools/list failed: {e}", spec.name),
                }
            }
            Err(e) => tracing::warn!("[mcp] {:?}: {e}", spec.name),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny fake MCP server (python3): answers `initialize`, `tools/list`
    /// (one `echo` tool) and `tools/call` (reflects the argument). Used by
    /// the live round-trip test; skipped when python3 is absent.
    const FAKE_SERVER_PY: &str = r#"
import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
    except Exception:
        continue
    rid = req.get("id")
    method = req.get("method", "")
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {
            "protocolVersion": "2024-11-05",
            "serverInfo": {"name": "fake", "version": "0"},
            "capabilities": {"tools": {}}}}
    elif method == "tools/list":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"tools": [{
            "name": "echo",
            "description": "Echo the text back",
            "inputSchema": {"type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]}}]}}
    elif method == "tools/call":
        args = req.get("params", {}).get("arguments", {})
        resp = {"jsonrpc": "2.0", "id": rid, "result": {
            "content": [{"type": "text", "text": args.get("text", "")}]}}
    elif rid is not None:
        resp = {"jsonrpc": "2.0", "id": rid,
                "error": {"code": -32601, "message": "method not found"}}
    else:
        continue  # notification
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;

    #[test]
    fn live_mcp_roundtrip() {
        // The fake server is python3 — skip gracefully when it is absent.
        if std::process::Command::new("python3")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_err()
        {
            return;
        }
        let script = std::env::temp_dir().join(format!("chatx-fake-mcp-{}.py", std::process::id()));
        std::fs::write(&script, FAKE_SERVER_PY).unwrap();
        let spec = McpServerSpec {
            name: "fake".to_string(),
            command: "python3".to_string(),
            args: vec![script.display().to_string()],
            env: Vec::new(),
        };
        let client = McpClient::spawn(&spec).expect("spawn fake MCP server");
        client.initialize().expect("initialize");
        let tools = client.list_tools().expect("tools/list");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].get("name").and_then(|v| v.as_str()), Some("echo"));
        // The tool wrapper: name is "<server>.<tool>", danger Network (ask).
        let tool = McpTool::new(&spec.name, &tools[0], Arc::new(client)).expect("wrap");
        assert_eq!(tool.name(), "fake.echo");
        assert_eq!(tool.danger(), Danger::Network);
        // Execute → the fake server reflects the argument.
        let result = tool.execute(json!({"text": "hello mcp"})).expect("call");
        assert_eq!(content_text(&result), "hello mcp");
        let _ = std::fs::remove_file(&script);
    }

    #[test]
    fn parses_mcp_server_specs() {
        let toml = r#"
[tools]
read_file = "allow"

[mcp.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

[mcp.web]
command = "uvx"
args = ["mcp-server-fetch"]
env = { TOKEN = "secret" }

[mcp.broken]
args = ["no-command-here"]
"#;
        let servers = parse_mcp_servers(toml);
        assert_eq!(servers.len(), 2, "{:?}", servers);
        // Sorted by name: filesystem < web.
        assert_eq!(servers[0].name, "filesystem");
        assert_eq!(servers[0].command, "npx");
        assert_eq!(servers[0].args, vec!["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]);
        assert!(servers[0].env.is_empty());
        assert_eq!(servers[1].name, "web");
        assert_eq!(servers[1].env, vec![("TOKEN".to_string(), "secret".to_string())]);
        // "broken" (no command) is skipped.
    }

    #[test]
    fn parses_empty_and_malformed() {
        assert!(parse_mcp_servers("").is_empty());
        assert!(parse_mcp_servers("not toml at all {{{").is_empty());
        assert!(parse_mcp_servers("[tools]\nread_file = \"allow\"\n").is_empty());
    }

    #[test]
    fn content_text_joins_items() {
        let result = json!({"content": [
            {"type": "text", "text": "line1"},
            {"type": "image", "data": "..."},
            {"type": "text", "text": "line2"}
        ]});
        assert_eq!(content_text(&result), "line1\nline2");
        // No content → the raw JSON string.
        let bare = json!({"foo": 1});
        assert!(content_text(&bare).contains("foo"));
    }
}
