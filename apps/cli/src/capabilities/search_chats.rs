//! The assistant's cross-session memory: `search_chats` — substring search
//! over the persisted AI-assistant conversations (`messages.db`,
//! `conversations.type = 2`). Lets the model answer "what did we discuss
//! last week" / "the model you recommended before" from its own history
//! instead of guessing.
//!
//! The tool is read-only in spirit: it opens the app's database through the
//! `sqlite` crate's opener (WAL + busy timeout, so it coexists with the app's
//! writer) on a **private current-thread runtime** — tools execute on the
//! actor thread, which is never inside a tokio context, so the `block_on`
//! bridge is safe here (calling it from a runtime thread would panic).

use super::str_arg;
use chatx_agent::tools::{Danger, Tool};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::OnceLock;

/// Characters of context returned per matching message (window centered on
/// the first pattern occurrence — a head-only cut would often hide it).
const MAX_TEXT_CHARS: usize = 300;
/// Upper bound on the model-supplied `limit`.
const MAX_LIMIT: u64 = 200;

/// Search the assistant's persisted conversation history.
pub struct SearchChats {
    /// Explicit database path (tests/override); `None` = the default
    /// profile's `messages.db`.
    db_path: Option<PathBuf>,
    /// The pool, opened on first use and kept for the process lifetime (the
    /// open error is memoised too, so a missing database fails fast per call
    /// without re-opening).
    pool: OnceLock<Result<sqlite::Pool, String>>,
    /// The private runtime that drives the pool (current-thread; only ever
    /// blocked on from the tool's calling thread).
    rt: OnceLock<tokio::runtime::Runtime>,
}

impl SearchChats {
    pub fn new() -> Self {
        Self {
            db_path: None,
            pool: OnceLock::new(),
            rt: OnceLock::new(),
        }
    }

    /// Test/override constructor: search the database at `path`.
    pub fn with_db_path(path: PathBuf) -> Self {
        Self {
            db_path: Some(path),
            pool: OnceLock::new(),
            rt: OnceLock::new(),
        }
    }

    fn runtime(&self) -> &tokio::runtime::Runtime {
        self.rt.get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build search-chats runtime")
        })
    }

    /// The resolved database path: the override, else the default profile's
    /// `messages.db` (same resolution as the tool-policies file).
    fn resolved_db_path(&self) -> PathBuf {
        match &self.db_path {
            Some(p) => p.clone(),
            None => chatx_core::identity::DeviceIdentity::profile_dir(
                &chatx_core::identity::DeviceIdentity::default_profile(),
            )
            .join("messages.db"),
        }
    }

    fn pool(&self) -> Result<sqlite::Pool, String> {
        let path = self.resolved_db_path();
        let res = self.pool.get_or_init(|| {
            self.runtime()
                .block_on(sqlite::open(&path))
                .map_err(|e| format!("cannot open the assistant history database ({path:?}): {e}"))
        });
        match res {
            Ok(p) => Ok(p.clone()),
            Err(e) => Err(e.clone()),
        }
    }
}

impl Default for SearchChats {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for SearchChats {
    fn name(&self) -> &'static str {
        "search_chats"
    }
    fn description(&self) -> &'static str {
        "Search the assistant's own past conversations (its memory across chat \
         sessions) for a substring of message text. Use it whenever the user refers \
         to an earlier discussion — \"what did we talk about last week\", \"the model \
         you recommended before\", \"that webpage you translated\". Newest matches \
         first. Args: {\"pattern\": string (required, case-insensitive substring), \
         \"limit\"?: number (default 20)}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "case-insensitive substring to find in past assistant conversations"},
                "limit": {"type": "number", "description": "max matches to return (default 20)"}
            },
            "required": ["pattern"]
        })
    }
    fn danger(&self) -> Danger {
        Danger::ReadOnly
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        let pattern = str_arg(&args, "pattern")?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(20)
            .clamp(1, MAX_LIMIT) as u32;
        let pool = self.pool()?;
        let hits = self
            .runtime()
            .block_on(sqlite::messages::search_ai_turns(&pool, &pattern, limit))
            .map_err(|e| format!("search failed: {e}"))?;
        let matches: Vec<Value> = hits
            .iter()
            .map(|h| {
                json!({
                    "conv": h.conv,
                    "time": iso_utc(h.ts),
                    "who": if h.is_assistant { "assistant" } else { "user" },
                    "text": excerpt(&h.text, &pattern, MAX_TEXT_CHARS),
                })
            })
            .collect();
        Ok(json!({ "count": matches.len(), "matches": matches }))
    }
}

/// Milliseconds-since-epoch → ISO-8601 UTC (readable by the model without
/// arithmetic); falls back to the raw number if the timestamp is out of range.
fn iso_utc(ts_ms: i64) -> String {
    match chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ts_ms) {
        Some(dt) => dt.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        None => ts_ms.to_string(),
    }
}

/// The message text, trimmed to `max` chars with a window **centered on the
/// first case-insensitive occurrence of `pattern`** (a head-only cut would
/// often hide the match). Elided edges are marked with `…`.
fn excerpt(text: &str, pattern: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    let pat: Vec<char> = pattern.chars().flat_map(|c| c.to_lowercase()).collect();
    let hay: Vec<char> = chars.iter().flat_map(|c| c.to_lowercase()).collect();
    let start = hay
        .windows(pat.len().max(1))
        .position(|w| w == pat)
        .map(|p| p.saturating_sub(max / 2))
        .unwrap_or(0);
    let end = (start + max).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(chars[start..end].iter().copied());
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpt_centers_on_the_match_and_marks_elision() {
        let long = "x".repeat(200) + "NEEDLE" + &"y".repeat(200);
        let e = excerpt(&long, "needle", 40);
        assert!(e.contains("NEEDLE"), "{e}");
        assert!(e.starts_with('…') && e.ends_with('…'), "{e}");
        assert_eq!(e.chars().count(), 42); // 40 + two ellipses

        // Short text passes through untouched.
        assert_eq!(excerpt("short", "short", 40), "short");
    }

    #[test]
    fn tool_searches_persisted_assistant_history() {
        let dir = std::env::temp_dir().join(format!("chatx-search-chats-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("messages.db");

        // Seed the database through the same opener the tool uses.
        let seed_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let pool = seed_rt.block_on(sqlite::open(&db)).unwrap();
        seed_rt
            .block_on(sqlite::messages::insert_ai_turn(&pool, "ai:1", false, "translate this webpage: https://ollama.com/x"))
            .unwrap();
        seed_rt
            .block_on(sqlite::messages::insert_ai_turn(&pool, "ai:1", true, "MedGemma 1.5 is a medical model"))
            .unwrap();
        seed_rt
            .block_on(sqlite::messages::insert_ai_turn(&pool, "ai:2", false, "unrelated 3D printing chat"))
            .unwrap();
        drop(pool);
        drop(seed_rt);

        let tool = SearchChats::with_db_path(db.clone());
        let out = tool.execute(json!({"pattern": "ollama"})).unwrap();
        assert_eq!(out["count"], 1);
        assert_eq!(out["matches"][0]["conv"], "ai:1");
        assert_eq!(out["matches"][0]["who"], "user");
        assert!(out["matches"][0]["time"].as_str().unwrap().ends_with('Z'));

        // Case-insensitive, assistant-side hit.
        let out = tool.execute(json!({"pattern": "MEDGEMMA"})).unwrap();
        assert_eq!(out["count"], 1);
        assert_eq!(out["matches"][0]["who"], "assistant");

        // Limit honoured; miss is empty, not an error.
        assert_eq!(tool.execute(json!({"pattern": "e", "limit": 1})).unwrap()["count"], 1);
        assert_eq!(tool.execute(json!({"pattern": "zzz-nope"})).unwrap()["count"], 0);

        // Missing pattern → error string (fed back to the model).
        assert!(tool.execute(json!({})).is_err());

        drop(tool);
        std::fs::remove_dir_all(&dir).ok();
    }
}