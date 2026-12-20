//! File capabilities (Phase 1): `read_file`, `list_dir`, `search_files`.
//!
//! Every path goes through the sandbox in [`super::permissions`] — the user
//! home (plus configured roots) is the boundary; anything outside is an error
//! string fed back to the model.
//!
//! Each tool carries an optional explicit root list (`with_roots`) so tests can
//! sandbox against a temp dir without touching the user's real policy file;
//! production uses the persisted roots ([`super::permissions::sandbox_roots`]).

use super::permissions;
use super::{opt_str_arg, str_arg};
use chatx_agent::tools::{Danger, Tool};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Largest file `read_file` will return (1 MiB).
const READ_MAX_BYTES: u64 = 1024 * 1024;
/// Largest file `search_files` will scan.
const SEARCH_MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Result caps.
const LIST_MAX_ENTRIES: usize = 500;
const SEARCH_MAX_RESULTS: usize = 100;
const SEARCH_MAX_FILES: usize = 5000;

/// True when the first bytes look binary (a NUL byte in the first 8 KiB).
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|b| *b == 0)
}

/// Resolve `raw` against the tool's roots (explicit list, else the persisted
/// sandbox roots).
fn resolve(raw: &str, roots: Option<&[PathBuf]>) -> Result<PathBuf, String> {
    match roots {
        Some(r) => permissions::resolve_with_roots(raw, r),
        None => permissions::resolve_sandboxed(raw),
    }
}

// ── read_file ──────────────────────────────────────────────────────────────

/// Read a local text file (sandboxed, size-capped, binary-refused).
#[derive(Default)]
pub struct ReadFile {
    roots: Option<Vec<PathBuf>>,
}

impl ReadFile {
    pub fn new() -> Self {
        Self::default()
    }
    /// Test/override constructor: sandbox against exactly these roots.
    pub fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self { roots: Some(roots) }
    }
}

impl Tool for ReadFile {
    fn name(&self) -> &'static str {
        "read_file"
    }
    fn description(&self) -> &'static str {
        "Read a local text file. Refuses files over 1 MiB and binary files. \
         Args: {\"path\": string (absolute or ~-rooted, inside the sandbox)}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "absolute or ~-rooted path"}
            },
            "required": ["path"]
        })
    }
    fn danger(&self) -> Danger {
        Danger::ReadOnly
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        let raw = str_arg(&args, "path")?;
        let p = resolve(&raw, self.roots.as_deref())?;
        let meta = std::fs::metadata(&p).map_err(|e| format!("cannot stat {raw:?}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{raw:?} is not a regular file"));
        }
        if meta.len() > READ_MAX_BYTES {
            return Err(format!(
                "file is {} bytes — over the 1 MiB limit; narrow the request (search_files, or a smaller file)",
                meta.len()
            ));
        }
        let bytes = std::fs::read(&p).map_err(|e| format!("cannot read {raw:?}: {e}"))?;
        if looks_binary(&bytes) {
            return Err(format!("{raw:?} looks binary (NUL bytes) — not readable as text"));
        }
        let text = String::from_utf8_lossy(&bytes);
        Ok(json!({
            "path": p.display().to_string(),
            "size": bytes.len(),
            "text": text,
        }))
    }
}

// ── list_dir ───────────────────────────────────────────────────────────────

/// List a directory (sandboxed, capped at 500 entries).
#[derive(Default)]
pub struct ListDir {
    roots: Option<Vec<PathBuf>>,
}

impl ListDir {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self { roots: Some(roots) }
    }
}

impl Tool for ListDir {
    fn name(&self) -> &'static str {
        "list_dir"
    }
    fn description(&self) -> &'static str {
        "List a directory's entries (name, size, is_dir), sorted by name, \
         capped at 500. Args: {\"path\": string (absolute or ~-rooted, inside the sandbox)}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "absolute or ~-rooted directory path"}
            },
            "required": ["path"]
        })
    }
    fn danger(&self) -> Danger {
        Danger::ReadOnly
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        let raw = str_arg(&args, "path")?;
        let p = resolve(&raw, self.roots.as_deref())?;
        let meta = std::fs::metadata(&p).map_err(|e| format!("cannot stat {raw:?}: {e}"))?;
        if !meta.is_dir() {
            return Err(format!("{raw:?} is not a directory"));
        }
        let mut items: Vec<(String, u64, bool)> = Vec::new();
        let rd = std::fs::read_dir(&p).map_err(|e| format!("cannot list {raw:?}: {e}"))?;
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let (size, is_dir) = entry
                .metadata()
                .map(|m| (m.len(), m.is_dir()))
                .unwrap_or((0, false));
            items.push((name, size, is_dir));
        }
        items.sort_by(|a, b| a.0.cmp(&b.0));
        let truncated = items.len() > LIST_MAX_ENTRIES;
        let entries: Vec<Value> = items
            .into_iter()
            .take(LIST_MAX_ENTRIES)
            .map(|(name, size, is_dir)| json!({"name": name, "size": size, "is_dir": is_dir}))
            .collect();
        Ok(json!({
            "path": p.display().to_string(),
            "count": entries.len(),
            "truncated": truncated,
            "entries": entries,
        }))
    }
}

// ── search_files ───────────────────────────────────────────────────────────

/// Recursive line search (sandboxed, capped).
#[derive(Default)]
pub struct SearchFiles {
    roots: Option<Vec<PathBuf>>,
}

impl SearchFiles {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self { roots: Some(roots) }
    }
}

impl Tool for SearchFiles {
    fn name(&self) -> &'static str {
        "search_files"
    }
    fn description(&self) -> &'static str {
        "Search file contents for a substring (case-insensitive), walking a \
         directory tree. Skips files over 1 MiB and binary files; caps at 100 \
         matches. Args: {\"pattern\": string, \"path\"?: string (default: home), \
         \"glob\"?: string (* wildcards, matched against file names)}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "substring to find (case-insensitive)"},
                "path": {"type": "string", "description": "directory to search (default: the user home)"},
                "glob": {"type": "string", "description": "optional * wildcard filter on file names"}
            },
            "required": ["pattern"]
        })
    }
    fn danger(&self) -> Danger {
        Danger::ReadOnly
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        let pattern = str_arg(&args, "pattern")?.to_lowercase();
        let glob = opt_str_arg(&args, "glob");
        let root = match opt_str_arg(&args, "path") {
            Some(raw) => resolve(&raw, self.roots.as_deref())?,
            None => permissions::user_home(),
        };
        let meta = std::fs::metadata(&root)
            .map_err(|e| format!("cannot stat search root {root:?}: {e}"))?;
        if !meta.is_dir() {
            return Err(format!("search root {root:?} is not a directory"));
        }
        let mut matches: Vec<Value> = Vec::new();
        let mut files_scanned = 0usize;
        let mut truncated = false;
        walk_search(
            &root,
            &root,
            &pattern,
            glob.as_deref(),
            &mut matches,
            &mut files_scanned,
            &mut truncated,
        );
        Ok(json!({
            "root": root.display().to_string(),
            "files_scanned": files_scanned,
            "count": matches.len(),
            "truncated": truncated || matches.len() >= SEARCH_MAX_RESULTS,
            "matches": matches,
        }))
    }
}

// ── write_file ─────────────────────────────────────────────────────────────

/// Largest content `write_file` accepts (4 MiB — a sanity cap; the approval
/// dialog summarises long args anyway).
const WRITE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Write a text file inside the sandbox (create/overwrite or append; parent
/// dirs are created). Default policy: [`chatx_agent::tools::Policy::Ask`]
/// (writes mutate user data).
#[derive(Default)]
pub struct WriteFile {
    roots: Option<Vec<PathBuf>>,
}

impl WriteFile {
    pub fn new() -> Self {
        Self::default()
    }
    /// Test/override constructor: sandbox against exactly these roots.
    pub fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self { roots: Some(roots) }
    }
}

impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        "write_file"
    }
    fn description(&self) -> &'static str {
        "Write a text file inside the sandbox (creates parent directories; \
         overwrite by default, append with \"append\": true). Capped at 4 MiB. \
         Args: {\"path\": string (absolute or ~-rooted, inside the sandbox), \
         \"content\": string, \"append\"?: bool}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "absolute or ~-rooted path"},
                "content": {"type": "string", "description": "file content (may be empty)"},
                "append": {"type": "boolean", "description": "append instead of overwrite (default false)"}
            },
            "required": ["path", "content"]
        })
    }
    fn danger(&self) -> Danger {
        Danger::Writes
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        let raw = str_arg(&args, "path")?;
        // `content` may legitimately be empty (truncate-to-empty) — require the
        // key, but not non-emptiness.
        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "missing \"content\" argument".to_string())?;
        if content.len() > WRITE_MAX_BYTES {
            return Err(format!(
                "content is {} bytes — over the {} MiB limit",
                content.len(),
                WRITE_MAX_BYTES / 1024 / 1024
            ));
        }
        let append = args.get("append").and_then(|v| v.as_bool()).unwrap_or(false);
        let p = resolve(&raw, self.roots.as_deref())?;
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create parent dir {}: {e}", parent.display()))?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true);
        if append {
            opts.append(true);
        } else {
            opts.truncate(true);
        }
        let mut f = opts
            .open(&p)
            .map_err(|e| format!("cannot open {} for writing: {e}", p.display()))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", p.display()))?;
        f.flush().ok();
        Ok(json!({
            "path": p.display().to_string(),
            "bytes": content.len(),
            "appended": append,
        }))
    }
}

/// Depth-first walk with caps. `root` is the search root (for relative paths
/// in the results); symlinks are not followed (loop safety).
fn walk_search(
    dir: &Path,
    root: &Path,
    pattern: &str,
    glob: Option<&str>,
    matches: &mut Vec<Value>,
    files_scanned: &mut usize,
    truncated: &mut bool,
) {
    if matches.len() >= SEARCH_MAX_RESULTS || *files_scanned >= SEARCH_MAX_FILES || *truncated {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<std::path::PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if matches.len() >= SEARCH_MAX_RESULTS || *files_scanned >= SEARCH_MAX_FILES {
            *truncated = true;
            return;
        }
        let Ok(md) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        let is_symlink = md.file_type().is_symlink();
        let is_dir = std::fs::metadata(&p).map(|m| m.is_dir()).unwrap_or(false);
        if is_dir {
            if !is_symlink {
                walk_search(&p, root, pattern, glob, matches, files_scanned, truncated);
            }
            continue;
        }
        if is_symlink {
            continue;
        }
        let Some(name) = p.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        if let Some(g) = glob {
            if !glob_match(g, &name) {
                continue;
            }
        }
        *files_scanned += 1;
        scan_file(&p, root, pattern, matches);
    }
}

/// Line-scan one file, appending up to the result cap.
fn scan_file(p: &Path, root: &Path, pattern: &str, matches: &mut Vec<Value>) {
    let Ok(meta) = std::fs::metadata(p) else {
        return;
    };
    if meta.len() > SEARCH_MAX_FILE_BYTES {
        return;
    }
    let Ok(bytes) = std::fs::read(p) else {
        return;
    };
    if looks_binary(&bytes) {
        return;
    }
    let text = String::from_utf8_lossy(&bytes);
    let rel = p.strip_prefix(root).unwrap_or(p);
    for (i, line) in text.lines().enumerate() {
        if matches.len() >= SEARCH_MAX_RESULTS {
            return;
        }
        if line.to_lowercase().contains(pattern) {
            let snippet: String = line.chars().take(200).collect();
            matches.push(json!({
                "path": rel.display().to_string(),
                "line": i + 1,
                "text": snippet,
            }));
        }
    }
}

/// Simple `*`-wildcard match against a file name (case-insensitive).
fn glob_match(pattern: &str, name: &str) -> bool {    let pat = pattern.to_lowercase();
    let name = name.to_lowercase();
    let parts: Vec<&str> = pat.split('*').collect();
    if parts.len() == 1 {
        return name.contains(parts[0]);
    }
    let mut pos = 0usize;
    // First segment must match at the start (unless the pattern starts with *).
    if !parts[0].is_empty() {
        if !name.starts_with(parts[0]) {
            return false;
        }
        pos = parts[0].len();
    }
    // Middle segments match in order.
    for seg in &parts[1..parts.len() - 1] {
        if seg.is_empty() {
            continue;
        }
        match name[pos..].find(seg) {
            Some(idx) => pos += idx + seg.len(),
            None => return false,
        }
    }
    // Last segment must match at the end (unless the pattern ends with *).
    let last = parts[parts.len() - 1];
    if !last.is_empty() && !name[pos..].ends_with(last) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("chatx-cli-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn glob_match_basics() {
        assert!(glob_match("*.txt", "notes.txt"));
        assert!(glob_match("*.txt", "a.b.txt"));
        assert!(!glob_match("*.txt", "notes.md"));
        assert!(glob_match("note*", "notes.txt"));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("*.TXT", "notes.txt")); // case-insensitive
        assert!(glob_match("a*c", "axxc"));
        assert!(glob_match("a*c", "ac"));
        assert!(!glob_match("a*c", "bxc"));
    }

    #[test]
    fn read_file_reads_and_refuses() {
        let d = tempdir("read");
        let tool = ReadFile::with_roots(vec![d.clone()]);
        // A small text file reads fine.
        std::fs::write(d.join("a.txt"), b"hello world").unwrap();
        let v = tool.execute(json!({"path": d.join("a.txt").display().to_string()})).unwrap();
        assert_eq!(v["text"].as_str().unwrap(), "hello world");
        assert_eq!(v["size"].as_u64().unwrap(), 11);
        // A binary file is refused.
        std::fs::write(d.join("bin.dat"), b"\x00\x01\x02").unwrap();
        let err = tool.execute(json!({"path": d.join("bin.dat").display().to_string()})).unwrap_err();
        assert!(err.contains("binary"), "{err}");
        // Escape outside the roots is refused.
        let err = tool.execute(json!({"path": "/etc/passwd"})).unwrap_err();
        assert!(err.contains("outside"), "{err}");
        // Missing arg.
        assert!(tool.execute(json!({})).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn list_dir_sorts() {
        let d = tempdir("list");
        for n in ["b.txt", "a.txt", "c.txt"] {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let v = ListDir::with_roots(vec![d.clone()])
            .execute(json!({"path": d.display().to_string()}))
            .unwrap();
        assert_eq!(v["count"].as_u64().unwrap(), 4);
        let entries = v["entries"].as_array().unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["a.txt", "b.txt", "c.txt", "sub"]);
        assert_eq!(v["truncated"].as_bool().unwrap(), false);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn write_file_roundtrip_append_and_sandbox() {
        let d = tempdir("write");
        let tool = WriteFile::with_roots(vec![d.clone()]);
        // Create (with parent dirs) + overwrite.
        let nested = d.join("sub/dir/a.txt");
        let v = tool
            .execute(json!({"path": nested.display().to_string(), "content": "hello"}))
            .unwrap();
        assert_eq!(v["bytes"].as_u64(), Some(5));
        assert_eq!(v["appended"].as_bool(), Some(false));
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "hello");
        // Overwrite (truncate) by default.
        tool.execute(json!({"path": nested.display().to_string(), "content": "world!!"}))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "world!!");
        // Append mode.
        tool.execute(json!({"path": nested.display().to_string(), "content": "!", "append": true}))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "world!!!");
        // Empty content is valid (truncate-to-empty).
        tool.execute(json!({"path": nested.display().to_string(), "content": ""}))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "");
        // Sandbox escape refused.
        let err = tool
            .execute(json!({"path": "/etc/chatx-pwned.txt", "content": "x"}))
            .unwrap_err();
        assert!(err.contains("outside"), "{err}");
        // Missing content refused.
        assert!(tool.execute(json!({"path": d.join("x.txt").display().to_string()})).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn search_finds_lines_and_respects_glob() {
        let d = tempdir("search");
        std::fs::write(d.join("one.txt"), b"alpha\nBETA gamma\n").unwrap();
        std::fs::write(d.join("two.md"), b"beta delta\n").unwrap();
        std::fs::write(d.join("skip.bin"), b"\x00beta").unwrap();
        // Substring, case-insensitive.
        let v = SearchFiles::with_roots(vec![d.clone()])
            .execute(json!({"pattern": "beta", "path": d.display().to_string()}))
            .unwrap();
        assert_eq!(v["count"].as_u64().unwrap(), 2); // one.txt + two.md (skip.bin is binary)
        // Glob filter.
        let v = SearchFiles::with_roots(vec![d.clone()])
            .execute(json!({"pattern": "beta", "path": d.display().to_string(), "glob": "*.txt"}))
            .unwrap();
        assert_eq!(v["count"].as_u64().unwrap(), 1);
        assert_eq!(v["matches"][0]["path"].as_str().unwrap(), "one.txt");
        assert_eq!(v["matches"][0]["line"].as_u64().unwrap(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }
}
