//! Permission model for the local-computer capabilities (D1/D6):
//! the per-tool policy store (`allow` / `ask` / `deny`) and the path sandbox
//! that gates every file tool.
//!
//! State lives in one small TOML file next to the profile's config
//! (`<chatx home>/<profile>/tool-policies.toml`) — the same "one tiny state
//! file" pattern the app already uses for the selected model. Shape:
//!
//! ```toml
//! [sandbox]
//! roots = ["~/Documents"]      # extra allowed roots (the user home is always allowed)
//!
//! [tools]
//! read_file = "allow"           # allow | ask | deny
//!
//! [net]
//! allow_domains = []            # empty = unrestricted (http_request's ask policy backstops)
//! ```

use chatx_agent::tools::Policy;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The user's home directory (desktop: `$HOME`/`%USERPROFILE%`; mobile falls
/// back to the app-private data dir, which `DeviceIdentity::home_dir` already
/// resolves per platform).
pub fn user_home() -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    #[cfg(not(windows))]
    let home = std::env::var("HOME").unwrap_or_default();
    if home.is_empty() {
        chatx_core::identity::DeviceIdentity::home_dir()
    } else {
        PathBuf::from(home)
    }
}

/// The policy/sandbox state file path.
pub fn policy_file() -> PathBuf {
    chatx_core::identity::DeviceIdentity::profile_dir(
        &chatx_core::identity::DeviceIdentity::default_profile(),
    )
    .join("tool-policies.toml")
}

/// The media directory for tool-produced files (screenshots, …):
/// `<profile dir>/media`.
pub fn media_dir() -> PathBuf {
    chatx_core::identity::DeviceIdentity::profile_dir(
        &chatx_core::identity::DeviceIdentity::default_profile(),
    )
    .join("media")
}

/// Read the persisted `[tools]` policies. Missing/corrupt file → empty map
/// (defaults by danger class apply). Never fails.
pub fn load_policies() -> HashMap<String, Policy> {
    let mut out = HashMap::new();
    let Ok(text) = std::fs::read_to_string(policy_file()) else {
        return out;
    };
    let Ok(v) = text.parse::<toml::Value>() else {
        return out;
    };
    if let Some(tools) = v.get("tools").and_then(|t| t.as_table()) {
        for (name, val) in tools {
            let Some(s) = val.as_str() else { continue };
            let policy = match s.trim().to_ascii_lowercase().as_str() {
                "allow" => Policy::Allow,
                "ask" => Policy::Ask,
                "deny" => Policy::Deny,
                _ => continue,
            };
            out.insert(name.clone(), policy);
        }
    }
    out
}

/// Persist one tool's policy (merge-write; keeps other keys). Best-effort:
/// returns `Err(String)` only when the file cannot be written.
pub fn save_policy(name: &str, policy: Policy) -> Result<(), String> {
    let mut table: toml::Table = std::fs::read_to_string(policy_file())
        .ok()
        .and_then(|t| toml::from_str::<toml::Table>(&t).ok())
        .unwrap_or_default();
    let s = match policy {
        Policy::Allow => "allow",
        Policy::Ask => "ask",
        Policy::Deny => "deny",
    };
    table
        .entry("tools".to_string())
        .or_insert_with(|| toml::Value::Table(Default::default()));
    let tools = table
        .get_mut("tools")
        .and_then(|v| v.as_table_mut())
        .ok_or_else(|| "tool-policies.toml: [tools] is not a table".to_string())?;
    tools.insert(name.to_string(), toml::Value::String(s.to_string()));
    write_table(&table)
}

/// The persisted `[net] allow_domains` list (empty = unrestricted). Lowercased,
/// de-duplicated. Missing/corrupt file → empty. Never fails.
pub fn load_allow_domains() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(text) = std::fs::read_to_string(policy_file()) else {
        return out;
    };
    let Ok(v) = text.parse::<toml::Value>() else {
        return out;
    };
    if let Some(list) = v
        .get("net")
        .and_then(|n| n.get("allow_domains"))
        .and_then(|a| a.as_array())
    {
        for item in list {
            if let Some(s) = item.as_str() {
                let s = s.trim().to_ascii_lowercase();
                if !s.is_empty() && !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    }
    out
}

/// The sandbox roots: the user home (always) plus any configured extras
/// (`~` expanded). Missing/corrupt file → just the home.
pub fn sandbox_roots() -> Vec<PathBuf> {
    let mut roots = vec![user_home()];
    let Ok(text) = std::fs::read_to_string(policy_file()) else {
        return roots;
    };
    let Ok(v) = text.parse::<toml::Value>() else {
        return roots;
    };
    if let Some(list) = v
        .get("sandbox")
        .and_then(|s| s.get("roots"))
        .and_then(|r| r.as_array())
    {
        for item in list {
            if let Some(s) = item.as_str() {
                if let Some(p) = expand_tilde(s) {
                    let p = normalize(&p);
                    if !roots.contains(&p) {
                        roots.push(p);
                    }
                }
            }
        }
    }
    roots
}

/// Expand a leading `~` to the user home. `None` when the path is relative
/// and not `~`-rooted (callers reject relative paths).
fn expand_tilde(raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw == "~" {
        return Some(user_home());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return Some(user_home().join(rest));
    }
    if Path::new(raw).is_absolute() {
        return Some(PathBuf::from(raw));
    }
    None
}

/// Lexically normalise a path (resolve `.`/`..` components without touching
/// the filesystem — the target may not exist yet).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        use std::path::Component::*;
        match comp {
            CurDir => {}
            ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve a model-supplied path against the sandbox: expand `~`, require
/// absolute, normalise, then check it stays under an allowed root. When the
/// target exists, the canonicalised path is checked too (symlink escapes).
///
/// `Err(String)` is fed back to the model as a failed tool result.
pub fn resolve_sandboxed(raw: &str) -> Result<PathBuf, String> {
    resolve_with_roots(raw, &sandbox_roots())
}

/// [`resolve_sandboxed`] against an explicit root list (tests).
pub fn resolve_with_roots(raw: &str, roots: &[PathBuf]) -> Result<PathBuf, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty path".to_string());
    }
    let expanded = expand_tilde(raw).ok_or_else(|| {
        format!("path must be absolute or start with ~ (got {raw:?})")
    })?;
    let p = normalize(&expanded);
    let roots: Vec<PathBuf> = roots.iter().map(|r| normalize(r)).collect();
    if !roots.iter().any(|r| p.starts_with(r)) {
        return Err(format!(
            "path {raw:?} is outside the allowed sandbox roots ({} root(s): the user home{})",
            roots.len(),
            if roots.len() > 1 { ", plus configured extras" } else { "" }
        ));
    }
    // Symlink escape check: when the target exists, its canonical form must
    // stay inside the canonical roots as well.
    if let Ok(canon) = p.canonicalize() {
        let ok = roots.iter().any(|r| {
            r.canonicalize()
                .map(|rc| canon.starts_with(rc))
                .unwrap_or(false)
        });
        if !ok {
            return Err(format!("path {raw:?} resolves outside the sandbox (symlink?)"));
        }
    }
    Ok(p)
}

fn write_table(table: &toml::Table) -> Result<(), String> {
    let path = policy_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let s = toml::to_string(table).map_err(|e| format!("cannot serialise policies: {e}"))?;
    std::fs::write(&path, s).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_with_roots_blocks_escapes() {
        let root = PathBuf::from("/sandbox");
        // Inside.
        assert_eq!(
            resolve_with_roots("/sandbox/docs/a.txt", &[root.clone()]).unwrap(),
            PathBuf::from("/sandbox/docs/a.txt")
        );
        // `..` escape.
        assert!(resolve_with_roots("/sandbox/docs/../../etc/passwd", &[root.clone()]).is_err());
        // Absolute outside.
        assert!(resolve_with_roots("/etc/passwd", &[root.clone()]).is_err());
        // Relative.
        assert!(resolve_with_roots("relative/path", &[root.clone()]).is_err());
        // Empty.
        assert!(resolve_with_roots("  ", &[root.clone()]).is_err());
    }

    #[test]
    fn resolve_with_roots_allows_sibling_roots() {
        let roots = [PathBuf::from("/a"), PathBuf::from("/b")];
        assert!(resolve_with_roots("/b/x", &roots).is_ok());
        assert!(resolve_with_roots("/c/x", &roots).is_err());
    }

    #[test]
    fn normalize_resolves_dots() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
    }

    #[test]
    fn tilde_expands_to_home() {
        assert_eq!(expand_tilde("~"), Some(user_home()));
        assert_eq!(expand_tilde("~/x"), Some(user_home().join("x")));
        assert_eq!(expand_tilde("rel"), None);
    }

    #[test]
    fn sandbox_roots_always_include_home() {
        let roots = sandbox_roots();
        assert!(roots.iter().any(|r| *r == user_home()));
    }
}
