//! The capability layer (D1): low-level "touches the system" tools the AI
//! assistant can call. Phase 1: file capabilities. Phase 2: network + screen
//! (done); Phase 4 adds computer operation.

pub mod audit;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub mod background;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub mod computer;
pub mod file;
pub mod mcp;
pub mod net;
pub mod permissions;
pub mod sculta;
pub mod screen;
pub mod search_chats;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub mod shell;

use chatx_agent::tools::Tool;
use serde_json::Value;
use std::sync::Arc;

/// A required string argument: trimmed, non-empty, else an error string (fed
/// back to the model as a failed tool result).
pub(crate) fn str_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing or empty \"{key}\" argument"))
}

/// An optional string argument: trimmed; `None` when absent/empty.
pub(crate) fn opt_str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The standard tool set for the AI assistant, in presentation order.
///
/// `apps/chat` registers these into a [`chatx_agent::tools::ToolRegistry`]
/// at startup and applies the persisted policies ([`permissions::load_policies`]).
///
/// Phase 5 adds MCP external tools (the `[mcp.*]` servers in
/// tool-policies.toml) — appended after the built-ins.
pub fn default_tools() -> Vec<Arc<dyn Tool>> {
    // NB: the binding is annotated — without it, inference takes the element
    // type from the first `Arc::new` (concrete) and the trait-object coercion
    // never happens.
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(file::ReadFile::new()),
        Arc::new(file::ListDir::new()),
        Arc::new(file::SearchFiles::new()),
        // The assistant's cross-session memory: searches the persisted AI
        // conversations in messages.db (available on every platform).
        Arc::new(search_chats::SearchChats::new()),
        Arc::new(file::WriteFile::new()),
        Arc::new(net::HttpRequest::new()),
        Arc::new(screen::Screenshot::new()),
        // sculta is pure-Rust + cross-platform (no platform-specific code), so
        // it is NOT desktop-gated — 3D modeling works on mobile too.
        Arc::new(sculta::Sculta::new()),
    ];
    // Computer operation is desktop-only (mobile provides no cross-app input
    // injection; enigo has no mobile backend). The shell tool is desktop-only
    // too (it targets desktop professional-software scripting).
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    tools.push(Arc::new(computer::Computer::new()));
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    tools.push(Arc::new(shell::Shell::new()));
    // The background-task registry belongs to the shell tool (its `background`
    // argument is the only producer) — desktop-gated alongside it.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    tools.push(Arc::new(background::BackgroundTask::new()));
    tools.extend(mcp::mcp_tools());
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatx_agent::tools::Policy;

    #[test]
    fn default_tools_wire_into_the_registry() {
        let mut reg = chatx_agent::tools::ToolRegistry::new();
        for t in default_tools() {
            reg.register(t);
        }
        let names = reg.names();
        // The built-ins come first, in presentation order; MCP tools (when
        // `[mcp.*]` servers are configured in tool-policies.toml) are appended
        // after them. The computer tool is desktop-only.
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        let expected: &[&str] = &[
            "read_file",
            "list_dir",
            "search_files",
            "search_chats",
            "write_file",
            "http_request",
            "screenshot",
            "sculta",
            "computer",
            "shell",
            "background_task",
        ];
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        let expected: &[&str] = &[
            "read_file",
            "list_dir",
            "search_files",
            "search_chats",
            "write_file",
            "http_request",
            "screenshot",
            "sculta",
        ];
        assert_eq!(&names[..expected.len()], expected, "{names:?}");
        // Danger-class defaults: file reads allow, writes/network/private ask,
        // computer operation + shell deny (invisible until the user opts in).
        // sculta is ReadOnly (allow) — the smooth default 3D path.
        assert_eq!(reg.policy("read_file"), Policy::Allow);
        assert_eq!(reg.policy("write_file"), Policy::Ask);
        assert_eq!(reg.policy("http_request"), Policy::Ask);
        assert_eq!(reg.policy("screenshot"), Policy::Ask);
        assert_eq!(reg.policy("sculta"), Policy::Allow);
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            assert_eq!(reg.policy("computer"), chatx_agent::tools::Policy::Deny);
            assert_eq!(reg.policy("shell"), chatx_agent::tools::Policy::Deny);
        }
        // The manifest advertises the non-denied tools (computer is hidden
        // while denied).
        let m = reg.manifest();
        assert!(m.contains("http_request"), "{m}");
        assert!(m.contains("screenshot"), "{m}");
        assert!(!m.contains("computer"), "{m}");
    }
}
