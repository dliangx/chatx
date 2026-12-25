//! The agent loop: generate → parse tool calls → execute → feed results back
//! → regenerate, until the model produces a final answer (no tool calls) or a
//! limit trips. Runs synchronously on the caller's thread (the actor thread in
//! `apps/chat`), matching the [`crate::Llm`] threading model.
//!
//! With an empty [`crate::tools::ToolRegistry`] the loop degenerates to a
//! single `generate` call — byte-identical to the pre-tool behaviour — so the
//! framework is backward compatible with plain chat.

use crate::conversation::{Conversation, ImageRef, Message, Role};
use crate::tools::{parse_tool_calls, Decision, ToolRegistry};
use crate::{is_cancelled, Llm, Result};
use serde_json::Value;

/// Tuning for [`agent_loop`].
#[derive(Clone, Debug)]
pub struct AgentConfig {
    /// Maximum number of tool-call rounds per user turn. The loop finalises
    /// with the text produced so far once this is exceeded. Default 8.
    pub max_steps: usize,
    /// Per-tool-result truncation, in characters (the JSON value is serialised
    /// first, then truncated on a char boundary). Default 8000.
    pub max_result_chars: usize,
    /// Context compaction (see [`maybe_compact`]): when the conversation's
    /// estimated prompt exceeds this many tokens, the oldest turns are
    /// summarised by the model into one `<<compaction>>` marker turn. `None`
    /// (the default) disables compaction — the backend's render-time eviction
    /// then stays the only overflow guard.
    pub compact_above_tokens: Option<usize>,
    /// Recent messages kept verbatim when compaction fires. Default 6 (≈3
    /// exchanges) — enough immediate context for the model to continue.
    pub compact_keep: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_steps: 8,
            max_result_chars: 8_000,
            compact_above_tokens: None,
            compact_keep: 6,
        }
    }
}

/// The system prompt for the summarisation pass (see [`maybe_compact`]).
const COMPACTION_SYSTEM: &str = "You compact a conversation so an AI assistant \
     can continue with less context. Summarize the conversation below: preserve \
     the user's goals and requests, decisions made, facts established (names, \
     paths, numbers, preferences), work completed, and open questions. Drop \
     pleasantries and repetition. Be faithful — never invent. Output only the \
     summary, in the language the conversation used, as plain text (no \
     preamble, no quotes, no markdown headings).";

/// Context compaction: when the conversation's estimated prompt exceeds
/// `cfg.compact_above_tokens`, the model summarises its oldest turns into one
/// `<<compaction>>` marker turn (keeping the `cfg.compact_keep` most recent
/// messages verbatim) — far more signal preserved than dropping turns, and it
/// composes (an aged summary is re-summarised on a later pass).
///
/// Failure is non-fatal: a summarisation error is logged and the conversation
/// is left untouched (the backend's render-time eviction remains the overflow
/// guard). The summarisation pass runs the same backend as the turn itself, so
/// it costs one extra generation the first time compaction fires.
pub fn maybe_compact(backend: &mut dyn Llm, conv: &mut Conversation, cfg: &AgentConfig) {
    let Some(above) = cfg.compact_above_tokens else {
        return; // compaction disabled
    };
    if conv.estimate_tokens() <= above {
        return;
    }
    let history = conv.history();
    let keep = cfg.compact_keep.min(history.len());
    if history.len() - keep == 0 {
        return; // nothing old enough to summarise
    }
    // The summarisation conversation: the old turns verbatim (roles kept),
    // rendered in the conversation's own stable format by `generate`.
    let mut summary_conv = Conversation::new(COMPACTION_SYSTEM);
    for m in &history[..history.len() - keep] {
        summary_conv.push(m.clone());
    }
    let mut collected = String::new();
    match backend.generate(&summary_conv, &mut |tok| collected.push_str(&tok)) {
        Ok(full) => collected = full,
        Err(e) => {
            tracing::warn!("[agent] compaction failed ({e}) — leaving history intact");
            return;
        }
    }
    let summary = collected.trim();
    if summary.is_empty() {
        tracing::warn!("[agent] compaction produced an empty summary — leaving history intact");
        return;
    }
    tracing::info!(
        "[agent] compacted {} old message(s) into {} chars",
        history.len() - keep,
        summary.chars().count()
    );
    conv.compact(summary, keep);
}

/// Tool activity, surfaced to the UI so the user can see what the assistant is
/// doing between generations (the status line / audit trail).
#[derive(Clone, Debug)]
pub enum ToolEvent {
    /// The model called a tool. `args` is the pretty-printed arguments.
    Call { name: String, args: String },
    /// Interim output from a streaming tool (e.g. the shell tool's stdout /
    /// stderr lines while a long command runs): append it live to the call's
    /// row. Emitted between [`ToolEvent::Call`] and its
    /// [`ToolEvent::Result`]; tools that do not stream simply never emit it.
    Output { name: String, chunk: String },
    /// A tool call finished: `ok` = success, `preview` = truncated result or
    /// error text, `images` = tool-produced image paths (the `"images"`
    /// contract) for the UI to display.
    Result { name: String, ok: bool, preview: String, images: Vec<String> },
}

/// Run one user turn to completion, executing any tool calls the model makes.
///
/// * `backend` — the LLM (thread-confined; this function runs on its owner
///   thread).
/// * `conv` — the running conversation. The user turn is **not** added here
///   (the caller does that, as [`crate::Conversation::user`] already does);
///   assistant turns and tool-result turns are committed here.
/// * `tools` — the registry. Empty → single generation (plain chat).
/// * `on_token` — streams every decoded token as it is produced (UI painting).
/// * `on_event` — tool activity for the status line.
/// * `approve` — the [`Policy::Ask`] gate (UI dialog / terminal y/n).
///
/// Returns the final assistant text (the generation that contained no tool
/// calls). Cancellation ([`crate::cancel_generation`]) is honoured between
/// rounds: the loop stops and returns the text produced so far, exactly like a
/// barge-in stop.
pub fn agent_loop(
    backend: &mut dyn Llm,
    conv: &mut Conversation,
    tools: &ToolRegistry,
    cfg: &AgentConfig,
    mut on_token: impl FnMut(String),
    mut on_event: impl FnMut(ToolEvent),
    approve: &dyn Fn(&str, &Value) -> Decision,
) -> Result<String> {
    // Context compaction (opt-in via cfg): summarise the oldest turns into
    // one marker turn before the first generation of this user turn.
    maybe_compact(backend, conv, cfg);
    let mut final_text = String::new();
    let mut steps = 0usize;
    loop {
        // Cancellation between rounds (steps > 0): a cancel that arrived while
        // tools ran stops the loop. The FIRST round must NOT check: a stale flag
        // from a previous turn is cleared by the backend's `begin_generation()`
        // inside `generate` — checking here would skip the whole turn.
        if steps > 0 && is_cancelled() {
            tracing::info!("[agent] cancelled between rounds — finalising");
            return Ok(final_text);
        }
        let out = backend.generate(conv, &mut on_token)?;
        final_text = out.clone();
        conv.assistant(out.clone());
        if is_cancelled() {
            // Cancelled mid-generation: the backend returned the partial text;
            // finalise it without executing tools.
            tracing::info!("[agent] cancelled during generation — finalising partial reply");
            return Ok(out);
        }
        let parse = parse_tool_calls(&out);
        if parse.calls.is_empty() && parse.malformed.is_empty() {
            return Ok(out);
        }
        steps += 1;
        if steps > cfg.max_steps {
            tracing::warn!("[agent] tool-round limit ({}) reached — finalising", cfg.max_steps);
            return Ok(final_text);
        }
        // Malformed blocks: tell the model so it can self-correct.
        for issue in &parse.malformed {
            tracing::warn!("[agent] malformed tool block: {issue}");
            let payload = serde_json::json!({ "ok": false, "error": issue });
            conv.user(tool_result_turn(&payload));
            on_event(ToolEvent::Result {
                name: "(malformed)".into(),
                ok: false,
                preview: issue.clone(),
                images: Vec::new(),
            });
        }
        for call in &parse.calls {
            on_event(ToolEvent::Call {
                name: call.name.clone(),
                args: call.args.to_string(),
            });
            let result = tools.execute_with_output(
                &call.name,
                call.args.clone(),
                approve,
                &mut |chunk| {
                    on_event(ToolEvent::Output {
                        name: call.name.clone(),
                        chunk,
                    });
                },
            );
            let (payload, ok, images) = match &result {
                Ok(v) => {
                    // Tool-produced images (the visual strategy): a tool may
                    // return `"images": [path, …]` — they ride on the
                    // tool-result user turn so a vision model can see them
                    // (e.g. the screenshot tool → the model SEES the screen).
                    let images = result_images(v);
                    let s = truncate(&v.to_string(), cfg.max_result_chars);
                    (
                        serde_json::json!({ "name": call.name, "ok": true, "value": s }),
                        true,
                        images,
                    )
                }
                Err(e) => (
                    serde_json::json!({ "name": call.name, "ok": false, "error": e }),
                    false,
                    Vec::new(),
                ),
            };
            // Surface the image paths to the UI before `images` is moved into
            // the conversation turn (the `"images"` contract → chat display).
            let img_paths: Vec<String> = images
                .iter()
                .map(|ir| ir.path.to_string_lossy().into_owned())
                .collect();
            conv.push(Message {
                role: Role::User,
                text: tool_result_turn(&payload),
                images,
            });
            on_event(ToolEvent::Result {
                name: call.name.clone(),
                ok,
                preview: preview_of(&result),
                images: img_paths,
            });
        }
    }
}

/// The user-turn text that carries one tool result: `<<tool_result>>{json}`.
/// A user role (not a new `Role` variant) keeps the persisted conversation
/// format stable; the marker prefix is what the system prompt teaches the model.
fn tool_result_turn(payload: &serde_json::Value) -> String {
    format!("<<tool_result>>{payload}")
}

/// The images a tool result carries (`"images": [path, …]`): attached to the
/// tool-result user turn so a vision model can see them — the visual strategy
/// for computer operation (screenshot → the model sees the screen and can
/// locate click coordinates).
fn result_images(v: &serde_json::Value) -> Vec<ImageRef> {
    v.get("images")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str())
                .map(|p| ImageRef { path: p.into() })
                .collect()
        })
        .unwrap_or_default()
}

/// Truncate a tool result to `max_chars`, keeping the **head and the tail**
/// (middle-out) with a marker between them (Phase 5 compression). For long
/// file reads / API responses the start and end of the content are usually the
/// most informative parts (the beginning frames the document, the end often
/// holds the conclusion); the middle is frequently redundant. Falls back to
/// head-only when there is no room for both halves.
fn truncate(s: &str, max_chars: usize) -> String {
    let n = s.chars().count();
    if n <= max_chars {
        return s.to_string();
    }
    const MARKER: &str = "…[truncated: middle omitted]…";
    let marker = MARKER.chars().count();
    let budget = max_chars.saturating_sub(marker);
    if budget == 0 {
        // No room for head+tail — head-only (the original behaviour).
        let cut: String = s.chars().take(max_chars).collect();
        return format!("{cut}…[truncated]");
    }
    let head_n = budget.div_ceil(2);
    let tail_n = budget - head_n;
    let head: String = s.chars().take(head_n).collect();
    let tail: String = s.chars().skip(n - tail_n).collect();
    format!("{head}{MARKER}{tail}")
}

/// A short human-readable preview of a tool outcome, for the status line.
fn preview_of(result: &std::result::Result<serde_json::Value, String>) -> String {
    match result {
        Ok(v) => {
            let s = v.to_string();
            s.chars().take(120).collect()
        }
        Err(e) => e.chars().take(120).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{Danger, Policy, Tool};
    use std::sync::{Arc, Mutex};

    /// A backend that replays a script of outputs, one per `generate` call.
    struct ScriptedBackend {
        script: std::collections::VecDeque<String>,
        calls: Mutex<usize>,
    }
    impl ScriptedBackend {
        fn new(script: Vec<&str>) -> Self {
            Self {
                script: script.into_iter().map(String::from).collect(),
                calls: Mutex::new(0),
            }
        }
        fn call_count(&self) -> usize {
            *self.calls.lock().unwrap()
        }
    }
    impl Llm for ScriptedBackend {
        fn generate(
            &mut self,
            _conv: &Conversation,
            on_token: &mut dyn FnMut(String),
        ) -> Result<String> {
            *self.calls.lock().unwrap() += 1;
            crate::begin_generation(); // like the real backends
            let out = self
                .script
                .pop_front()
                .unwrap_or_else(|| "script exhausted".to_string());
            // Stream word by word, like MockBackend.
            for w in out.split_inclusive(' ') {
                on_token(w.to_string());
            }
            Ok(out)
        }
    }

    /// A tool that echoes its args (ReadOnly → default Allow).
    struct EchoTool;
    impl Tool for EchoTool {
        fn name(&self) -> &'static str {
            "echo"
        }
        fn description(&self) -> &'static str {
            "Echo"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        fn danger(&self) -> Danger {
            Danger::ReadOnly
        }
        fn execute(&self, args: Value) -> std::result::Result<Value, String> {
            Ok(serde_json::json!({"echo": args}))
        }
    }

    /// A tool that always fails (for error-feedback tests).
    struct FailTool;
    impl Tool for FailTool {
        fn name(&self) -> &'static str {
            "fail"
        }
        fn description(&self) -> &'static str {
            "Always fails"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        fn danger(&self) -> Danger {
            Danger::ReadOnly
        }
        fn execute(&self, _args: Value) -> std::result::Result<Value, String> {
            Err("deliberate failure".to_string())
        }
    }

    /// A tool that streams interim chunks (overrides `execute_streaming`).
    struct StreamTool;
    impl Tool for StreamTool {
        fn name(&self) -> &'static str {
            "stream"
        }
        fn description(&self) -> &'static str {
            "Streams chunks"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        fn danger(&self) -> Danger {
            Danger::ReadOnly
        }
        fn execute(&self, _args: Value) -> std::result::Result<Value, String> {
            Ok(serde_json::json!({"done": true}))
        }
        fn execute_streaming(
            &self,
            _args: Value,
            on_chunk: &mut dyn FnMut(String),
        ) -> std::result::Result<Value, String> {
            on_chunk("line-1\n".to_string());
            on_chunk("line-2\n".to_string());
            Ok(serde_json::json!({"done": true}))
        }
    }

    fn deny(_: &str, _: &Value) -> Decision {
        Decision::Deny
    }
    fn allow(_: &str, _: &Value) -> Decision {
        Decision::Allow
    }

    fn registry() -> ToolRegistry {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(EchoTool));
        r.register(Arc::new(FailTool));
        r
    }

    fn no_tokens(_s: String) {}
    fn no_events(_e: ToolEvent) {}

    /// A mutex serialising every test in this module: they all touch the
    /// process-global CANCELLED flag (cargo test runs tests in parallel
    /// threads within one process).
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn empty_registry_is_a_single_generation() {
        let _guard = lock();
        let mut b = ScriptedBackend::new(vec!["hello world"]);
        let mut conv = Conversation::new("sys");
        conv.user("hi");
        let tools = ToolRegistry::new();
        let out = agent_loop(
            &mut b,
            &mut conv,
            &tools,
            &AgentConfig::default(),
            &mut no_tokens,
            &mut no_events,
            &deny,
        )
        .unwrap();
        assert_eq!(out, "hello world");
        assert_eq!(b.call_count(), 1);
    }

    #[test]
    fn tool_call_round_trip() {
        let _guard = lock();
        let mut b = ScriptedBackend::new(vec![
            "let me read that\n```tool\n{\"name\": \"echo\", \"args\": {\"x\": 1}}\n```\n",
            "the echo says {\"echo\":{\"x\":1}}",
        ]);
        let mut conv = Conversation::new("sys");
        conv.user("hi");
        let out = agent_loop(
            &mut b,
            &mut conv,
            &registry(),
            &AgentConfig::default(),
            &mut no_tokens,
            &mut no_events,
            &deny,
        )
        .unwrap();
        assert_eq!(out, "the echo says {\"echo\":{\"x\":1}}");
        assert_eq!(b.call_count(), 2);
        // History: user, assistant(tool block), user(tool_result), assistant(final)
        let hist = conv.history();
        assert_eq!(hist.len(), 4);
        assert!(hist[2].text.starts_with("<<tool_result>>"));
        assert!(hist[2].text.contains("\"ok\":true"));
    }

    #[test]
    fn execution_errors_are_fed_back() {
        let _guard = lock();
        let mut b = ScriptedBackend::new(vec![
            "```tool\n{\"name\": \"fail\", \"args\": {}}\n```\n",
            "ok, the tool failed as expected",
        ]);
        let mut conv = Conversation::new("sys");
        conv.user("hi");
        let out = agent_loop(
            &mut b,
            &mut conv,
            &registry(),
            &AgentConfig::default(),
            &mut no_tokens,
            &mut no_events,
            &deny,
        )
        .unwrap();
        assert_eq!(out, "ok, the tool failed as expected");
        let hist = conv.history();
        assert!(hist[2].text.contains("deliberate failure"));
    }

    #[test]
    fn max_steps_finalises() {
        let _guard = lock();
        // The script always emits a tool call; the loop must stop at max_steps.
        let script: Vec<String> = (0..20)
            .map(|_| "```tool\n{\"name\": \"echo\", \"args\": {}}\n```\n".to_string())
            .collect();
        let mut b = ScriptedBackend {
            script: script.into_iter().collect(),
            calls: Mutex::new(0),
        };
        let mut conv = Conversation::new("sys");
        conv.user("hi");
        let cfg = AgentConfig {
            max_steps: 3,
            ..Default::default()
        };
        let _out = agent_loop(
            &mut b,
            &mut conv,
            &registry(),
            &cfg,
            &mut no_tokens,
            &mut no_events,
            &deny,
        )
        .unwrap();
        // steps 1..3 execute tools (3 generates), step 4 exceeds → finalise.
        assert_eq!(b.call_count(), 4);
    }

    #[test]
    fn cancellation_stops_the_loop() {
        let _guard = lock();
        crate::cancel_generation();
        let mut b = ScriptedBackend::new(vec!["first", "second"]);
        let mut conv = Conversation::new("sys");
        conv.user("hi");
        let out = agent_loop(
            &mut b,
            &mut conv,
            &registry(),
            &AgentConfig::default(),
            &mut no_tokens,
            &mut no_events,
            &deny,
        )
        .unwrap();
        crate::begin_generation(); // reset the global flag
        // The first generate runs (the backend's begin_generation clears the
        // flag, but agent_loop re-checks after it returns) — either way the
        // loop must NOT run to exhaustion.
        assert!(out.is_empty() || b.call_count() <= 1);
        assert!(b.call_count() <= 1);
    }

    #[test]
    fn truncates_large_tool_results() {
        let _guard = lock();
        struct BigTool;
        impl Tool for BigTool {
            fn name(&self) -> &'static str {
                "big"
            }
            fn description(&self) -> &'static str {
                "Big"
            }
            fn parameters(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn danger(&self) -> Danger {
                Danger::ReadOnly
            }
            fn execute(&self, _args: Value) -> std::result::Result<Value, String> {
                // Distinguishable head (x) / middle (MIDDLE) / tail (y) so the
                // middle-out truncation can be verified.
                Ok(serde_json::json!({
                    "text": format!("{}MIDDLE{}", "x".repeat(50_000), "y".repeat(50_000))
                }))
            }
        }
        let mut r = ToolRegistry::new();
        r.register(Arc::new(BigTool));
        let mut b = ScriptedBackend::new(vec![
            "```tool\n{\"name\": \"big\", \"args\": {}}\n```\n",
            "done",
        ]);
        let mut conv = Conversation::new("sys");
        conv.user("hi");
        let cfg = AgentConfig {
            max_result_chars: 100,
            ..Default::default()
        };
        let _out = agent_loop(
            &mut b,
            &mut conv,
            &r,
            &cfg,
            &mut no_tokens,
            &mut no_events,
            &deny,
        )
        .unwrap();
        let hist = conv.history();
        let result_turn = hist.iter().find(|m| m.text.starts_with("<<tool_result>>")).unwrap();
        assert!(result_turn.text.contains("[truncated:"), "{}", &result_turn.text);
        // Middle-out: head AND tail survive, the middle does not.
        assert!(result_turn.text.contains("xxx"), "head kept");
        assert!(result_turn.text.contains("yyy"), "tail kept");
        assert!(!result_turn.text.contains("MIDDLE"), "middle dropped");
        assert!(result_turn.text.chars().count() < 1000);
    }

    #[test]
    fn tool_result_images_ride_the_turn() {
        // The visual strategy: a tool that returns `"images": [path, …]` has
        // those images attached to the <<tool_result>> user turn, so a vision
        // model sees them (e.g. the screenshot tool → the model sees the
        // screen).
        let _guard = lock();
        struct ImageTool;
        impl Tool for ImageTool {
            fn name(&self) -> &'static str {
                "shot"
            }
            fn description(&self) -> &'static str {
                "Produces an image"
            }
            fn parameters(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn danger(&self) -> Danger {
                Danger::ReadOnly
            }
            fn execute(&self, _args: Value) -> std::result::Result<Value, String> {
                Ok(serde_json::json!({
                    "path": "/tmp/x.png",
                    "images": ["/tmp/x.png", "/tmp/y.png"]
                }))
            }
        }
        let mut r = ToolRegistry::new();
        r.register(Arc::new(ImageTool));
        let mut b = ScriptedBackend::new(vec![
            "```tool\n{\"name\": \"shot\", \"args\": {}}\n```\n",
            "done",
        ]);
        let mut conv = Conversation::new("sys");
        conv.user("hi");
        let _out = agent_loop(
            &mut b,
            &mut conv,
            &r,
            &AgentConfig::default(),
            &mut no_tokens,
            &mut no_events,
            &deny,
        )
        .unwrap();
        let result_turn = conv
            .history()
            .iter()
            .find(|m| m.text.starts_with("<<tool_result>>"))
            .expect("tool result turn");
        assert_eq!(result_turn.images.len(), 2);
        assert_eq!(result_turn.images[0].path, std::path::PathBuf::from("/tmp/x.png"));
        assert_eq!(result_turn.images[1].path, std::path::PathBuf::from("/tmp/y.png"));
    }

    #[test]
    fn policy_deny_blocks_execution() {
        let _guard = lock();
        let mut r = ToolRegistry::new();
        r.register(Arc::new(EchoTool));
        r.set_policy("echo", Policy::Deny);
        let mut b = ScriptedBackend::new(vec![
            "```tool\n{\"name\": \"echo\", \"args\": {}}\n```\n",
            "noted the denial",
        ]);
        let mut conv = Conversation::new("sys");
        conv.user("hi");
        let _out = agent_loop(
            &mut b,
            &mut conv,
            &r,
            &AgentConfig::default(),
            &mut no_tokens,
            &mut no_events,
            &allow,
        )
        .unwrap();
        let hist = conv.history();
        let result_turn = hist.iter().find(|m| m.text.starts_with("<<tool_result>>")).unwrap();
        assert!(result_turn.text.contains("denied by policy"));
    }

    #[test]
    fn compaction_summarises_the_oldest_turns() {
        let _guard = lock();
        let mut b = ScriptedBackend::new(vec![
            // The compaction pass (the first generate call of the turn).
            "The user asked about medical models; the assistant fetched a webpage.",
            // The main turn's reply (no tool calls → final).
            "continued answer",
        ]);
        let mut conv = Conversation::new("sys");
        conv.user("old question 1");
        conv.assistant("old answer 1");
        conv.user("old question 2");
        conv.assistant("old answer 2");
        conv.user("new question");
        let cfg = AgentConfig {
            compact_above_tokens: Some(8), // tiny → compaction fires
            compact_keep: 2,
            ..Default::default()
        };
        let out = agent_loop(
            &mut b,
            &mut conv,
            &ToolRegistry::new(),
            &cfg,
            &mut no_tokens,
            &mut no_events,
            &deny,
        )
        .unwrap();
        assert_eq!(out, "continued answer");
        // One compaction generate + one main generate.
        assert_eq!(b.call_count(), 2);
        let hist = conv.history();
        assert_eq!(
            hist[0].text,
            "<<compaction>>The user asked about medical models; the assistant fetched a webpage."
        );
        // The kept recent messages survive verbatim, in order.
        assert_eq!(hist[1].text, "old answer 2");
        assert_eq!(hist[2].text, "new question");
        assert_eq!(hist[3].text, "continued answer");
        assert_eq!(hist.len(), 4);
    }

    #[test]
    fn compaction_disabled_is_byte_identical() {
        let _guard = lock();
        let mut b = ScriptedBackend::new(vec!["plain reply"]);
        let mut conv = Conversation::new("sys");
        conv.user("old question 1");
        conv.assistant("old answer 1");
        conv.user("new question");
        let out = agent_loop(
            &mut b,
            &mut conv,
            &ToolRegistry::new(),
            &AgentConfig::default(),
            &mut no_tokens,
            &mut no_events,
            &deny,
        )
        .unwrap();
        assert_eq!(out, "plain reply");
        // Exactly one generate, history untouched (no marker turn).
        assert_eq!(b.call_count(), 1);
        assert!(!conv.history().iter().any(|m| m.text.starts_with("<<compaction>>")));
    }

    #[test]
    fn streaming_tool_chunks_reach_the_events() {
        let _guard = lock();
        let mut r = ToolRegistry::new();
        r.register(Arc::new(StreamTool));
        let mut b = ScriptedBackend::new(vec![
            "```tool\n{\"name\": \"stream\", \"args\": {}}\n```\n",
            "done",
        ]);
        let mut conv = Conversation::new("sys");
        conv.user("hi");
        let chunks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = chunks.clone();
        let _out = agent_loop(
            &mut b,
            &mut conv,
            &r,
            &AgentConfig::default(),
            &mut no_tokens,
            &mut move |ev: ToolEvent| {
                if let ToolEvent::Output { chunk, .. } = ev {
                    sink.lock().unwrap().push(chunk);
                }
            },
            &allow,
        )
        .unwrap();
        assert_eq!(*chunks.lock().unwrap(), vec!["line-1\n".to_string(), "line-2\n".to_string()]);
    }
}
