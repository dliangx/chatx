//! AI-assistant copilot (local LLM) glue for the Slint UI.
//!
//! A single **actor thread** owns the (thread-confined, `!Send`)
//! [`chatx_agent::Llm`] backend and the running [`chatx_agent::Conversation`].
//! The UI never touches the LLM directly: it sends a command to the actor and
//! a UI `Timer` "pumps" tokens out of a single shared output channel into the
//! message model — the `pump-mini-app` pattern from this codebase. The actor
//! thread blocks only on the (long) model inference; the UI thread is never
//! blocked.
//!
//! Backend: [`chatx_agent::default_backend`]
//! - `llama` feature + `CHATX_MODEL` set → the on-device GGUF model.
//! - otherwise → the echo `MockBackend` (page works end-to-end with no model).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use slint::ComponentHandle;
use slint::SharedString;

use crate::{AiAssistantState, AiMessageRow, MainWindow, MsgSeg};

/// Monotonic row identifier — every [`AiMessageRow`] gets a unique one at
/// construction. `apply_math_seg` matches rows by it: text matching is
/// ambiguous when several math-only rows share an empty text (a loaded
/// conversation can contain many of them).
static NEXT_ROW_ID: AtomicU64 = AtomicU64::new(1);

/// The next unique row id.
pub(crate) fn next_row_id() -> i32 {
    NEXT_ROW_ID.fetch_add(1, Ordering::Relaxed) as i32
}

/// Formula ink on the user's own bubble: the theme's `fg-on-accent`
/// (#ffffff, fixed in theme.slint — the brand-purple user bubble always
/// carries white text). Rendered into the formula image so it reads on the
/// purple background, exactly like the bubble's text segments.
const USER_MATH_COLOR: (u8, u8, u8) = (0xFF, 0xFF, 0xFF);

/// Base persona — always true, whatever the tool set is.
const SYSTEM_BASE: &str = "You are ChatX's built-in assistant. Be concise and helpful. \
     The model runs fully locally (private); any ability to act beyond answering from \
     knowledge comes from your tools — use them proactively, and never claim you lack \
     a capability a tool provides.";

/// Capability lines are asserted **only while the tool they name is registered
/// and not denied** (the manifest hides denied tools — the prompt must not
/// promise what the manifest withholds). This is the "capability-true" rule:
/// no static claim the registry cannot back.
const CAPABILITY_NETWORK: &str = " When the user gives you a URL or asks about online \
     content, fetch it with http_request and work from the fetched content — never claim \
     you have no network access.";
const CAPABILITY_3D: &str = " For 3D modeling, use the sculta tool by default (fast, \
     watertight, in-process); use the blender MCP tools only when the user explicitly \
     asks for Blender.";

/// The assistant's tool registry (D1/D2): the low-level capabilities live in
/// `apps/cli`, the framework in `chatx-agent`. Built once on first use; the
/// persisted policies ([`cli::capabilities::permissions::load_policies`]) are
/// applied on top of the danger-class defaults.
static TOOLS: std::sync::OnceLock<chatx_agent::tools::ToolRegistry> =
    std::sync::OnceLock::new();

fn tools() -> &'static chatx_agent::tools::ToolRegistry {
    TOOLS.get_or_init(|| {
        let mut reg = chatx_agent::tools::ToolRegistry::new();
        for t in cli::capabilities::default_tools() {
            reg.register(t);
        }
        for (name, p) in cli::capabilities::permissions::load_policies() {
            reg.set_policy(&name, p);
        }
        // Mandatory audit trail: every resolved call appends one JSON line to
        // <profile dir>/tool-audit.log (design doc §5).
        cli::capabilities::audit::install(&reg);
        reg
    })
}

/// The system prompt for the *main* conversation: base persona + one line per
/// capability the live registry actually backs + the tool manifest (empty when
/// no tools are visible → the prompt promises nothing the model cannot do,
/// which keeps the plain-chat / MockBackend path regression-free).
fn system_prompt() -> String {
    format!("{}{}", capability_base(tools()), tools().manifest())
}

/// Base persona + the capability lines the registry can back. Pure (takes the
/// registry) so tests can exercise every policy combination.
fn capability_base(reg: &chatx_agent::tools::ToolRegistry) -> String {
    let mut s = String::from(SYSTEM_BASE);
    if reg.policy("http_request") != chatx_agent::tools::Policy::Deny {
        s.push_str(CAPABILITY_NETWORK);
    }
    if reg.policy("sculta") != chatx_agent::tools::Policy::Deny {
        s.push_str(CAPABILITY_3D);
    }
    s
}

// ── sculta 3D scene preview + deferred tool images ─────────────────────────

/// The preview view selected via the scene row's view buttons ("" = default
/// "iso"). The actor thread renders with it on every sculta success.
static SCENE_VIEW: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// Tool-produced image paths (the `"images"` contract), deferred until the
/// turn ends so they group below the assistant's reply instead of scattering
/// mid-conversation. Flushed by `finalize` (UI thread).
static PENDING_TOOL_IMAGES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
/// Latest sculta scene render (PNG bytes), deferred the same way and flushed
/// as a special "scene" row (with view buttons) at turn end.
static PENDING_SCENE_PNG: std::sync::Mutex<Option<Vec<u8>>> = std::sync::Mutex::new(None);

/// Empty `segs` model for rows that are not math-bearing messages.
pub(crate) fn no_segs() -> slint::ModelRc<MsgSeg> {
    slint::ModelRc::new(slint::VecModel::from(Vec::new()))
}

/// Materialize a [`RowDesc`] into the slint model row — decoding the tool
/// image here (UI thread): pixels never cross the actor→UI channel.
fn materialize_row(d: RowDesc) -> AiMessageRow {
    let (img, w, h) = if d.image_path.is_empty() {
        (slint::Image::default(), 0, 0)
    } else {
        match std::fs::read(&d.image_path) {
            Ok(bytes) => crate::image::doc_image_from_bytes(&bytes, 480),
            Err(_) => (slint::Image::default(), 0, 0),
        }
    };
    AiMessageRow {
        side: d.side,
        pending: d.pending,
        text: d.text.into(),
        tool: SharedString::new(),
        image_path: d.image_path.into(),
        image_img: img,
        image_w: w as i32,
        image_h: h as i32,
        segs: no_segs(),
        segs_img_h: 0,
        row_id: next_row_id(),
    }
}

/// Render the sculta scene to PNG bytes (None = empty scene). Thread-safe
/// (SCENE is mutex-guarded); callers decode for display.
fn render_scene_preview() -> Option<Vec<u8>> {
    let view = {
        let v = SCENE_VIEW.lock().unwrap_or_else(|e| e.into_inner());
        if v.is_empty() {
            "iso".to_string()
        } else {
            v.clone()
        }
    };
    cli::capabilities::sculta::render_scene_png_bytes(&view, 512)
}

/// A view button was tapped (UI thread): remember the view + refresh the
/// scene row in place (mid-turn there is no row yet — it appears at turn end,
/// rendered with the remembered view).
pub fn switch_scene_view(a: &AiAssistantState, view: &str) {
    *SCENE_VIEW.lock().unwrap_or_else(|e| e.into_inner()) = view.to_string();
    if let Some(bytes) = render_scene_preview() {
        update_last_scene_row(a, &bytes);
    }
}

/// Replace the last "scene" row's image in place (view-button clicks). No-op
/// when no scene row exists yet.
fn update_last_scene_row(a: &AiAssistantState, bytes: &[u8]) {
    use slint::Model as _;
    let n = a.get_messages().row_count();
    for i in (0..n).rev() {
        if let Some(mut row) = a.get_messages().row_data(i) {
            if row.image_path.as_str() == "scene" {
                let (img, w, h) = crate::image::doc_image_from_bytes(bytes, 512);
                row.image_img = img;
                row.image_w = w as i32;
                row.image_h = h as i32;
                a.get_messages().set_row_data(i, row);
                return;
            }
        }
    }
}

/// New conversation: the sculta scene resets — clear the view choice and any
/// deferred rows.
fn reset_scene_state() {
    *SCENE_VIEW.lock().unwrap_or_else(|e| e.into_inner()) = String::new();
    PENDING_TOOL_IMAGES.lock().unwrap_or_else(|e| e.into_inner()).clear();
    *PENDING_SCENE_PNG.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

const TRANSLATE_SYSTEM_PROMPT: &str = "You are a precise translator. You translate the user's text into the requested \
     target language and reply with the translation only — no preamble, no quotation, \
     no notes. Preserve line breaks, links and emoji.";

/// A new chat row descriptor — Send-safe (no slint types): `slint::Image`
/// is not `Send`, so image **pixels** never cross the actor→UI channel.
/// The pump materializes this into an `AiMessageRow` on the UI thread,
/// decoding `image_path` there when present.
#[derive(Clone)]
struct RowDesc {
    side: i32,
    pending: bool,
    text: String,
    image_path: String,
}

/// A single item pushed from the actor to the UI.
#[derive(Clone)]
enum UiEvent {
    /// A new conversation row.
    Row(RowDesc),
    /// The model called a tool: shown as a compact activity row (name + args).
    ToolCall { name: String, args: String },
    /// A tool call resolved: its outcome (✓/✗ + preview) is appended to the
    /// matching activity row in place.
    ToolOutcome { name: String, ok: bool, preview: String },
    /// Interim output from a streaming tool (the shell tool's lines while a
    /// command runs): appended live to the call's activity row.
    ToolOutput { name: String, chunk: String },
    /// One assistant text chunk (append to last row).
    Text(String),
    /// Generation failed with `msg`.
    Err(String),
    /// Generation finished (success).
    Done,
    /// A *partial* ASR transcript (voice loop, still speaking): update the
    /// current user row in place as it grows, so it streams in like the
    /// assistant's reply instead of appearing all at once at the end.
    UserText(String),
    /// The final ASR transcript (voice loop, utterance complete): set the user
    /// row's text and mark it no longer pending.
    UserFinal(String),
    /// Discard the in-flight ASR user row (voice loop): the utterance was
    /// rejected by the owner-voice gate (not the owner), so remove the partial
    /// transcript from the conversation instead of keeping a stray row.
    UserDiscard,
}

/// Commands the actor understands.
enum Cmd {
    /// A typed question (the AI-assistant input box). `sentence_tx`, when
    /// provided, receives each completed sentence of the reply as soon as the
    /// LLM emits it (so the caller can pipeline TTS instead of waiting for the
    /// full reply — see [`send_streaming`]); the actor drops it when the turn
    /// ends.
    Send {
        text: String,
        /// Attached image files (vision input, Phase 3 / D3): empty for
        /// text-only turns. The backend turns them into media markers when the
        /// selected model has a vision projector; text-only backends note it.
        images: Vec<std::path::PathBuf>,
        sentence_tx: Option<Sender<String>>,
    },
    /// Start a fresh, empty conversation (drop the current one). Sent by
    /// "new chat" / "clear conversation".
    Reset,
    /// Rebuild the backend from the (possibly new) selected model. Sent after a
    /// model finishes downloading or the user picks a different one.
    Reload,
    /// Replace the running conversation with the loaded history (user/assistant
    /// turns) so the next turn continues it. Sent when opening a past
    /// AI-assistant conversation.
    Load(Vec<(bool, String)>),
    /// One-shot question against a given conversation context (chat history).
    /// The answer is delivered to the provided oneshot channel and the running
    /// AI-assistant conversation is left untouched (this is the `@bot` chat
    /// reply path).
    Ask {
        /// Prior turns: `(is_assistant, text)` in chronological order.
        context: Vec<(bool, String)>,
        question: String,
        reply: std::sync::mpsc::Sender<String>,
    },
    /// One-shot translation: translate `text` into the `target` language.
    /// The answer is delivered to the provided oneshot channel. A separate
    /// actor path (no running AI-assistant conversation is touched) with a
    /// translation-dedicated system prompt.
    Translate {
        text: String,
        target: String,
        reply: std::sync::mpsc::Sender<String>,
    },
    /// A voice turn: behaves exactly like [`Cmd::Send`] (user turn on the
    /// running conversation, streamed to the UI + persisted), but also returns
    /// the full reply text to the caller (the voice loop). Each completed
    /// sentence is sent on `sentence_tx` as soon as the LLM emits it, so the
    /// caller can start TTS on sentence 1 while the LLM is still generating
    /// sentence 2 — true LLM↔TTS pipeline overlap.
    VoiceTurnStream {
        text: String,
        reply: std::sync::mpsc::Sender<String>,
        sentence_tx: std::sync::mpsc::Sender<String>,
    },
}

/// The actor's command sender (created once by [`ensure_actor`]).
static CMD: std::sync::Mutex<Option<Sender<Cmd>>> = std::sync::Mutex::new(None);

/// The actor thread's `JoinHandle`. `None` once [`shutdown`] has joined it.
static ACTOR_THREAD: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

/// The app-lifetime output channel from the actor to the UI. One pair for the
/// process lifetime. `OUT_TX` is moved into the actor at spawn time; `OUT_RX`
/// is owned by this crate and drained on each `pump`.
static OUT_TX: std::sync::Mutex<Option<Sender<UiEvent>>> = std::sync::Mutex::new(None);
static OUT_RX: std::sync::Mutex<Option<Receiver<UiEvent>>> = std::sync::Mutex::new(None);

/// Guards against [`shutdown`] running twice. AppKit's `⌘Q` / red-X path calls
/// `exit()`, which runs C++ static destructors *after* `atexit` handlers — so
/// the Metal residency sets must be emptied on the actor thread **before**
/// `ggml_metal_device_free` runs, or `GGML_ASSERT([rsets->data count] == 0)`
/// aborts the process. The `atexit` handler (see [`install_exit_guard`]) and the
/// normal `run_app` teardown both funnel through here.
static SHUTDOWN_CALLED: AtomicBool = AtomicBool::new(false);

/// Called on the UI thread once a generation finishes, with the full assistant
/// text. Registered by `lib.rs` to persist the assistant turn to the AI
/// conversation (type-2) in SQLite.
static DONE_HOOK: std::sync::Mutex<Option<Box<dyn Fn(String) + Send>>> =
    std::sync::Mutex::new(None);

/// Register the assistant-turn completion hook (called with the final text).
pub fn set_done_hook(f: impl Fn(String) + Send + 'static) {
    *DONE_HOOK.lock().unwrap() = Some(Box::new(f));
}

/// The index of the user row currently being streamed in by the voice loop's
/// ASR partials (`None` when no ASR row is in flight). Set on the first
/// [`UiEvent::UserText`], cleared on [`UiEvent::UserFinal`]. Lets the voice
/// transcript stream into the conversation exactly like the assistant's reply
/// instead of appearing as one block at the end.
static ASR_ROW: std::sync::Mutex<Option<usize>> = std::sync::Mutex::new(None);

// ── Tool approval bridge (Policy::Ask) ────────────────────────────────────
// The approval callback runs on the **actor thread** (inside `agent_loop` →
// `ToolRegistry::execute`); it must not block the UI. Each pending approval
// parks its sender here; the UI resolves it via [`resolve_approval`] (a Slint
// callback wired in `lib.rs`). Timeout → deny (safe default).

/// Approval decision codes (the Slint callback's `int`): allow-once /
/// always-allow / deny.
pub const APPROVAL_ALLOW: i32 = 0;
pub const APPROVAL_ALLOW_ALWAYS: i32 = 1;
pub const APPROVAL_DENY: i32 = 2;

/// Pending approval requests: call id → (sender for the actor thread, tool name).
static PENDING_APPROVAL: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<u64, (Sender<bool>, String)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
/// Monotonic approval request id.
static APPROVAL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Resolve a pending tool approval (UI thread). `decision` is one of
/// [`APPROVAL_ALLOW`] / [`APPROVAL_ALLOW_ALWAYS`] / [`APPROVAL_DENY`].
/// "Always allow" also persists the policy (tool-policies.toml + registry).
/// Unknown/already-resolved ids are ignored.
pub fn resolve_approval(call_id: u64, decision: i32) {
    let entry = PENDING_APPROVAL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&call_id);
    let Some((tx, name)) = entry else { return };
    if decision == APPROVAL_ALLOW_ALWAYS {
        tools().set_policy(&name, chatx_agent::tools::Policy::Allow);
        if let Err(e) = cli::capabilities::permissions::save_policy(&name, chatx_agent::tools::Policy::Allow) {
            tracing::warn!("[tools] cannot persist policy for {name}: {e}");
        }
    }
    let _ = tx.send(decision == APPROVAL_ALLOW || decision == APPROVAL_ALLOW_ALWAYS);
}

/// How long the actor thread waits for an approval decision before denying.
const APPROVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// The approval callback handed to [`chatx_agent::agent_loop`]: registers a
/// pending request, pings the UI (when a weak handle is set), and blocks the
/// actor thread for the decision (timeout → deny).
fn approval_bridge(name: &str, args: &serde_json::Value) -> chatx_agent::tools::Decision {
    let id = APPROVAL_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let (tx, rx) = channel::<bool>();
    PENDING_APPROVAL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, (tx, name.to_string()));
    // Ping the UI so the approval dialog can appear (no-op when no handle is
    // set — e.g. headless runs; the timeout then denies, safe default).
    if let Some(weak) = UI_WEAK.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        let name_s = name.to_string();
        // Truncate long args (write_file content can be megabytes) so the
        // dialog stays responsive.
        let args_s: String = args.to_string().chars().take(500).collect();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let a = ui.global::<AiAssistantState>();
            a.set_approval_id(id as i32);
            a.set_approval_tool(SharedString::from(name_s));
            a.set_approval_args(SharedString::from(args_s));
        });
    }
    let allow = rx.recv_timeout(APPROVAL_TIMEOUT).unwrap_or(false);
    PENDING_APPROVAL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    tracing::info!("[tools] approval #{id} for {name}: {}", if allow { "allow" } else { "deny" });
    if allow {
        chatx_agent::tools::Decision::Allow
    } else {
        chatx_agent::tools::Decision::Deny
    }
}

/// Weak UI handle for approval dialogs (set once by `lib.rs` at startup).
static UI_WEAK: std::sync::Mutex<Option<slint::Weak<crate::MainWindow>>> =
    std::sync::Mutex::new(None);

/// Register the UI handle the approval bridge pings (idempotent).
pub fn set_ui_weak(weak: slint::Weak<crate::MainWindow>) {
    *UI_WEAK.lock().unwrap() = Some(weak);
}

fn ensure_actor() {
    {
        let cmd = CMD.lock().unwrap();
        if cmd.is_some() {
            // Verify the actor thread is still alive (it may have panicked).
            let thread = ACTOR_THREAD.lock().unwrap();
            if let Some(h) = thread.as_ref() {
                if !h.is_finished() {
                    return; // alive
                }
            }
        }
    }
    // Actor is dead (or never started) — respawn.
    tracing::warn!("[ai] actor thread dead or missing; respawning");
    let (cmd_tx, cmd_rx) = channel::<Cmd>();
    let (out_tx, out_rx) = channel::<UiEvent>();
    *OUT_RX.lock().unwrap() = Some(out_rx);
    let handle = std::thread::Builder::new()
        .name("chatx-ai-actor".into())
        .spawn(move || {
            *OUT_TX.lock().unwrap() = Some(out_tx);
            actor_loop(cmd_rx);
        })
        .expect("spawn ai actor");
    *CMD.lock().unwrap() = Some(cmd_tx);
    *ACTOR_THREAD.lock().unwrap() = Some(handle);
}

/// Shut the actor down cleanly: end its command stream so the loop exits and
/// the (thread-confined) LLM backend drops **on the actor thread**, then join
/// the thread before returning.
///
/// The local GGUF backend owns Metal resources (GGUF residency sets) that
/// must be released before llama.cpp's C++ static destructors run at process
/// exit; otherwise `ggml_metal_rsets_free` hits `GGML_ASSERT([data count] ==
/// 0)` and aborts the process. Joining the actor first guarantees the backend
/// (and its Metal buffers) are freed before `main` returns, so the static
/// destructors find empty residency sets.
pub fn shutdown() {
    if SHUTDOWN_CALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    // Drop the only sender so the actor's `for cmd in rx` iterator ends (the
    // receiver becomes broken) and the loop returns, dropping the backend.
    *CMD.lock().unwrap() = None;
    let Some(handle) = ACTOR_THREAD.lock().unwrap().take() else {
        return;
    };
    let _ = handle.join();
}

/// Install an `atexit` handler that tears down the LLM actor **before**
/// llama.cpp's C++ static destructors run.
///
/// Safe to call more than once: only the first call registers (the rest are
/// no-ops), and the handler itself is idempotent via [`SHUTDOWN_CALLED`].
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn install_exit_guard() {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    if REGISTERED.swap(true, Ordering::SeqCst) {
        return;
    }
    // `atexit` requires `extern "C" fn()`, so wrap the idempotent [`shutdown`]
    // (guarded by `SHUTDOWN_CALLED`) in an extern-C trampoline.
    extern "C" fn atexit_shutdown() {
        shutdown();
    }
    unsafe {
        let _ = libc::atexit(atexit_shutdown);
    }
}

/// Build a validated backend for the currently-selected model, running on the
/// actor thread.
fn build_backend() -> Box<dyn chatx_agent::Llm> {
    let (name, path) = crate::models::selected_name_and_path();
    if let Some(ref p) = path {
        match chatx_agent::try_load_selected(p.clone()) {
            Ok(be) => {
                crate::models::report_model_ok(&name);
                return be;
            }
            Err(e) => {
                let detail = e.to_string();
                if let Some(fallback) = crate::models::report_model_corrupt(&name, &detail) {
                    return match chatx_agent::try_load_selected(fallback) {
                        Ok(be) => be,
                        Err(_) => Box::new(chatx_agent::MockBackend::new()),
                    };
                }
                return Box::new(chatx_agent::MockBackend::new());
            }
        }
    }
    Box::new(chatx_agent::MockBackend::new())
}

fn actor_loop(cmd_rx: Receiver<Cmd>) {
    let mut backend = build_backend();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    install_exit_guard();
    let mut conv = chatx_agent::Conversation::new(system_prompt());

    for cmd in cmd_rx {
        match cmd {
            Cmd::Reload => {
                drop(backend);
                backend = build_backend();
            }
            Cmd::Reset => {
                conv = chatx_agent::Conversation::new(system_prompt());
            }
            Cmd::Load(turns) => {
                let mut c = chatx_agent::Conversation::new(system_prompt());
                for (is_assistant, text) in turns {
                    if is_assistant {
                        c.assistant(text);
                    } else {
                        c.user(text);
                    }
                }
                conv = c;
            }
            Cmd::Ask {
                context,
                question,
                reply,
            } => {
                // One-shot @bot reply path: base persona only, no tool manifest
                // (kept tool-free deliberately — it answers from knowledge).
                let mut c = chatx_agent::Conversation::new(SYSTEM_BASE);
                for (is_assistant, text) in context {
                    if is_assistant {
                        c.assistant(text);
                    } else {
                        c.user(text);
                    }
                }
                c.user(question);
                let mut collected = String::new();
                match backend.generate(&c, &mut |tok| collected.push_str(&tok)) {
                    Ok(full) => {
                        collected = full;
                    }
                    Err(e) => {
                        collected = format!("(AI error: {e})");
                    }
                }
                let _ = reply.send(collected);
            }
            Cmd::Translate {
                text,
                target,
                reply,
            } => {
                // One-shot translation. The conversation is seeded with a
                // translation-dedicated system prompt so the model answers
                // with the translation (and nothing else).
                let mut c = chatx_agent::Conversation::new(TRANSLATE_SYSTEM_PROMPT);
                c.user(format!(
                    "Translate the following text into {target}. Reply with the translation only.\n\n{text}"
                ));
                let mut collected = String::new();
                match backend.generate(&c, &mut |tok| collected.push_str(&tok)) {
                    Ok(full) => {
                        collected = full;
                    }
                    Err(e) => {
                        collected = format!("(AI error: {e})");
                    }
                }
                let _ = reply.send(collected);
            }
            Cmd::Send {
                text,
                images,
                sentence_tx,
            } => {
                // Typed path: `run_turn` emits the user row itself. When a
                // sentence sink is provided, each completed sentence is
                // forwarded the moment the LLM emits it, so the caller can
                // start TTS on sentence 1 while the LLM is still generating
                // sentence 2 (same LLM↔TTS pipelining as the voice path).
                let mut on_sentence = sentence_tx.map(|tx| {
                    Box::new(move |s: &str| {
                        let _ = tx.send(s.to_string());
                    }) as Box<dyn FnMut(&str)>
                });
                let _ = run_turn(
                    &mut backend,
                    &mut conv,
                    &text,
                    &images,
                    &mut on_sentence,
                    true,
                );
            }
            Cmd::VoiceTurnStream {
                text,
                reply,
                sentence_tx,
            } => {
                let mut on_sentence = Some(Box::new(move |s: &str| {
                    let _ = sentence_tx.send(s.to_string());
                }) as Box<dyn FnMut(&str)>);
                // Voice path: the voice loop owns the user row (it streams the
                // ASR partials in via UiEvent::UserText/UserFinal), so `run_turn`
                // must NOT also emit a user row or it would appear twice.
                let out = run_turn(&mut backend, &mut conv, &text, &[], &mut on_sentence, false);
                let _ = reply.send(out);
            }
        }
    }
}

/// Execute one assistant turn: add `text` (+ attached `images`) as a user
/// message on `conv`, stream the reply to the UI (rows + tokens), persist the
/// assistant turn, and return the full reply text (so the voice loop can TTS
/// it). Shared by [`Cmd::Send`] (typed) and [`Cmd::VoiceTurnStream`] (voice).
fn run_turn(
    backend: &mut Box<dyn chatx_agent::Llm>,
    conv: &mut chatx_agent::Conversation,
    text: &str,
    images: &[std::path::PathBuf],
    on_sentence: &mut Option<Box<dyn FnMut(&str)>>,
    emit_user_row: bool,
) -> String {
    let tx = OUT_TX.lock().unwrap().clone();
    let Some(tx) = tx else {
        return String::new();
    };

    let ui_text = text.to_string();
    if images.is_empty() {
        conv.user(text);
    } else {
        // Vision input (Phase 3 / D3): the images ride on the user message —
        // the backend turns them into media markers when the selected model
        // has a vision projector (text-only backends note it in the prompt).
        conv.push(chatx_agent::Message {
            role: chatx_agent::Role::User,
            text: text.to_string(),
            images: images
                .iter()
                .map(|p| chatx_agent::conversation::ImageRef { path: p.clone() })
                .collect(),
        });
    }

    // The user row is emitted here for the *typed* path. On the *voice* path
    // the caller owns it (the voice loop streams the ASR partials in via
    // UiEvent::UserText / UserFinal), so we skip it to avoid a duplicate row.
    if emit_user_row {
        let _ = tx.send(UiEvent::Row(RowDesc {
            side: 0,
            pending: false,
            text: ui_text,
            image_path: String::new(),
        }));
    }
    let _ = tx.send(UiEvent::Row(RowDesc {
        side: 1,
        pending: true,
        text: String::new(),
        image_path: String::new(),
    }));

    // Speed instrumentation: total turn time, first-piece latency (prefill /
    // context-rebuild indicator), piece count (≈ tokens) and the gap since the
    // previous turn — together these expose context-growth slowdown and any
    // idle/resume effects from real usage (see ~/.chatx/chatx.log).
    let turn_start = std::time::Instant::now();
    let mut first_piece: Option<std::time::Duration> = None;
    let mut pieces = 0u32;
    let mut collected = String::new();
    // When a sentence sink is provided, accumulate the streamed tokens and emit
    // each completed sentence the moment its terminator is decoded, so the
    // caller can start TTS on sentence 1 while the LLM is still producing
    // sentence 2 (true LLM↔TTS overlap). Tool-call protocol lines (fences and
    // the call JSON) are filtered out — they must never be spoken.
    let mut sentence_buf = String::new();
    // Context compaction: once the conversation approaches the model's context
    // window, the oldest turns are summarised into one `<<compaction>>` marker
    // turn (3/4 of the window) — far more signal preserved than the backend's
    // render-time turn dropping. Backends without a known window (mock) keep
    // compaction off.
    let mut agent_cfg = chatx_agent::AgentConfig::default();
    agent_cfg.compact_above_tokens = backend.context_window().map(|w| w * 3 / 4);

    let result = chatx_agent::agent_loop(
        // `&mut **backend`: `agent_loop` takes `&mut dyn Llm`, but `backend` is
        // `&mut Box<dyn Llm>`. The unsize coercion `&mut Box<dyn Llm>` →
        // `&mut dyn Llm` needs `Box<dyn Llm>: Llm`, which only holds for traits
        // std re-implements for Box (e.g. `io::Write`) — a custom trait has no
        // such blanket impl, so deref through the box explicitly.
        &mut **backend,
        conv,
        tools(),
        &agent_cfg,
        &mut |tok: String| {
            // Stream each piece to the UI the moment it is decoded.
            if first_piece.is_none() {
                first_piece = Some(turn_start.elapsed());
            }
            pieces += 1;
            collected.push_str(&tok);
            let _ = tx.send(UiEvent::Text(tok.clone()));
            if let Some(cb) = on_sentence.as_mut() {
                sentence_buf.push_str(&tok);
                while let Some(pos) = sentence_break(&sentence_buf) {
                    let s: String = sentence_buf.drain(..pos).collect();
                    let s = s.trim().to_string();
                    if !s.is_empty() && !is_tool_protocol(&s) {
                        cb(&s);
                    }
                }
            }
        },
        &mut |ev: chatx_agent::agent_loop::ToolEvent| match ev {
            // Tool activity is surfaced as first-class rows: one compact chip
            // per call, its outcome appended in place when it resolves.
            chatx_agent::agent_loop::ToolEvent::Call { name, args } => {
                let _ = tx.send(UiEvent::ToolCall {
                    name,
                    args: clip_chars(&args, 240),
                });
            }
            chatx_agent::agent_loop::ToolEvent::Output { name, chunk } => {
                let _ = tx.send(UiEvent::ToolOutput { name, chunk });
            }
            chatx_agent::agent_loop::ToolEvent::Result {
                name,
                ok,
                preview,
                images,
                ..
            } => {
                // Tool images + scene renders are DEFERRED to turn end: they
                // group below the assistant's reply (finalize) instead of
                // scattering mid-conversation. Buffers are Mutex statics —
                // Send-safe across the actor→UI boundary (no slint types).
                if !images.is_empty() {
                    PENDING_TOOL_IMAGES
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend(images.iter().cloned());
                }
                // sculta success → remember the latest scene render.
                if name == "sculta" && ok {
                    if let Some(bytes) = render_scene_preview() {
                        *PENDING_SCENE_PNG.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(bytes);
                    }
                }
                // Surface the outcome on the activity row (moves `name` last).
                let _ = tx.send(UiEvent::ToolOutcome { name, ok, preview });
            }
        },
        &approval_bridge,
    );
    // Flush any trailing sentence that never hit a terminator.
    if let Some(cb) = on_sentence.as_mut() {
        let s = sentence_buf.trim().to_string();
        if !s.is_empty() && !is_tool_protocol(&s) {
            cb(&s);
        }
    }
    {
        // Speed instrumentation (see the counters at the top of this fn).
        use std::sync::atomic::{AtomicU64, Ordering};
        static LAST_TURN_MS: AtomicU64 = AtomicU64::new(0);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let prev_ms = LAST_TURN_MS.swap(now_ms, Ordering::SeqCst);
        let gap_s = if prev_ms == 0 {
            -1.0
        } else {
            now_ms.saturating_sub(prev_ms) as f64 / 1000.0
        };
        let elapsed = turn_start.elapsed().as_secs_f64();
        let first_s = first_piece.map(|d| d.as_secs_f64()).unwrap_or(-1.0);
        let tps = if elapsed > 0.0 { pieces as f64 / elapsed } else { 0.0 };
        tracing::warn!(
            "[turn] speed: {elapsed:.1}s total, first-piece {first_s:.1}s, {pieces} pieces, ~{tps:.1} tok/s, gap-since-last {gap_s:.0}s"
        );
    }
    match result {
        Ok(full) => {
            collected = full;
            // NOTE: no `conv.assistant(...)` here — `agent_loop` commits each
            // round's assistant turn itself (the model needs its own tool-call
            // turns in the prompt for cross-round continuity).
            let _ = tx.send(UiEvent::Done);
            // Persist the assistant turn to the AI conversation (type-2) on the
            // UI/runtime side — registered by lib.rs.
            if let Some(h) = DONE_HOOK.lock().unwrap().as_ref() {
                h(collected.clone());
            }
        }
        Err(e) => {
            let _ = tx.send(UiEvent::Err(e.to_string()));
        }
    }
    collected
}

/// True for a streamed sentence that is tool-call protocol (a fence marker or
/// the call JSON itself) — protocol text must never reach TTS.
fn is_tool_protocol(s: &str) -> bool {
    s.starts_with("```") || (s.starts_with('{') && s.contains("\"name\""))
}

pub fn send(text: &str, images: Vec<std::path::PathBuf>) {
    ensure_actor();
    let Some(cmd_tx) = CMD.lock().unwrap().clone() else {
        return;
    };
    let _ = cmd_tx.send(Cmd::Send {
        text: text.to_string(),
        images,
        sentence_tx: None,
    });
}

/// Typed send with sentence streaming (the TTS-on input-box path): like
/// [`send`], but each completed sentence of the reply is sent on the returned
/// channel as soon as the LLM emits it, so the caller can start TTS on
/// sentence 1 while the LLM is still generating sentence 2 — the same
/// LLM↔TTS pipelining the voice loop gets via [`voice_turn_stream`]. The
/// channel closes when the turn ends (success or error).
pub fn send_streaming(text: &str, images: Vec<std::path::PathBuf>) -> Receiver<String> {
    ensure_actor();
    let (tx, rx) = channel::<String>();
    if let Some(cmd_tx) = CMD.lock().unwrap().clone() {
        let _ = cmd_tx.send(Cmd::Send {
            text: text.to_string(),
            images,
            sentence_tx: Some(tx),
        });
    }
    // Actor unavailable → `tx` is dropped here → `rx` arrives disconnected,
    // so the player thread exits immediately instead of blocking.
    rx
}

/// One voice turn: ask the running AI-assistant conversation about `text` (a
/// transcribed utterance), streaming + persisting exactly like a typed
/// [`send`]. Each completed **sentence** is sent on the returned channel as
/// soon as the LLM emits it, so the caller can begin TTS on sentence 1 while
/// the LLM is still producing later sentences. The channel closes when the
/// turn ends. The full reply is also returned (after the channel closes) for
/// persistence.
pub fn voice_turn_stream(
    text: &str,
) -> Result<std::sync::mpsc::Receiver<String>, String> {
    ensure_actor();
    let Some(cmd_tx) = CMD.lock().unwrap().clone() else {
        return Err("AI actor unavailable".to_string());
    };
    let (reply_tx, _reply_rx) = channel::<String>();
    let (sentence_tx, sentence_rx) = channel::<String>();
    cmd_tx
        .send(Cmd::VoiceTurnStream {
            text: text.to_string(),
            reply: reply_tx,
            sentence_tx,
        })
        .map_err(|e| e.to_string())?;
    Ok(sentence_rx)
}

/// Stream a *partial* ASR transcript into the conversation (voice loop, still
/// speaking). Updates the user row in place as the text grows — the same
/// streaming behaviour the assistant's reply gets. No-op before the actor is up.
pub fn push_asr_partial(text: String) {
    ensure_actor();
    if let Some(tx) = OUT_TX.lock().unwrap().clone() {
        let _ = tx.send(UiEvent::UserText(text));
    }
}

/// Finalize the streamed ASR transcript (utterance complete). Sets the user
/// row's final text and clears its pending state.
pub fn push_asr_final(text: String) {
    ensure_actor();
    if let Some(tx) = OUT_TX.lock().unwrap().clone() {
        let _ = tx.send(UiEvent::UserFinal(text));
    }
}

/// Discard the in-flight ASR user row (utterance rejected by the owner-voice
/// gate — not the owner, so the partial transcript is removed instead of kept).
pub fn discard_asr() {
    ensure_actor();
    if let Some(tx) = OUT_TX.lock().unwrap().clone() {
        let _ = tx.send(UiEvent::UserDiscard);
    }
}

/// Ask the actor to stop the in-flight LLM generation (barge-in). The backend
/// stops decoding between tokens; `run_turn` then finalizes the (partial)
/// reply and emits `Done`, after which the caller can safely start the next
/// turn. No-op if no generation is running.
pub fn cancel_turn() {
    chatx_agent::cancel_generation();
}

/// The index (byte offset) of the next sentence terminator in `buf`, or
/// `None` when the buffer does not yet end a sentence. Scans for the first
/// sentence-final punctuation (CJK or Latin) and returns its index so the
/// caller can `drain(..=idx)` to detach the finished sentence while keeping
/// any following text for the next one.
fn sentence_break(buf: &str) -> Option<usize> {
    for (i, c) in buf.char_indices() {
        if matches!(c, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '\n') {
            return Some(i + c.len_utf8());
        }
    }
    None
}

/// Rebuild the actor's backend from the currently-selected model. Called after
/// a model finishes downloading or the user picks a different one, so the next
/// turn uses the real LLM instead of the echo backend.
pub fn reload() {
    ensure_actor();
    let Some(cmd_tx) = CMD.lock().unwrap().clone() else {
        return;
    };
    let _ = cmd_tx.send(Cmd::Reload);
}

/// Replace the running conversation with `turns` (each `(is_assistant, text)`),
/// so the next turn continues a past AI conversation. Called when opening a
/// type-2 conversation from the chat list.
pub fn load(turns: Vec<(bool, String)>) {
    ensure_actor();
    let Some(cmd_tx) = CMD.lock().unwrap().clone() else {
        return;
    };
    let _ = cmd_tx.send(Cmd::Load(turns));
}

/// One-shot question (the `@bot` chat reply path). Asks the actor to answer
/// `question` given `context` (chronological `(is_assistant, text)` turns)
/// and blocks until the full answer is ready (or a 120s timeout). The actor's
/// running AI-assistant conversation is left untouched.
pub fn ask_on(context: Vec<(bool, String)>, question: String) -> Result<String, String> {
    ensure_actor();
    let Some(cmd_tx) = CMD.lock().unwrap().clone() else {
        return Err("AI actor unavailable".to_string());
    };
    let (tx, rx) = channel::<String>();
    cmd_tx
        .send(Cmd::Ask {
            context,
            question,
            reply: tx,
        })
        .map_err(|e| e.to_string())?;
    rx.recv_timeout(std::time::Duration::from_secs(120))
        .map_err(|e| format!("AI reply timed out: {e}"))
}

/// One-shot translation (the chat "translate" header button path). Asks the
/// actor to translate `text` into `target` and blocks until the full answer is
/// ready (or a 120s timeout). The actor's running AI-assistant conversation is
/// left untouched — the translation uses its own dedicated system prompt.
pub fn translate(text: &str, target: &str) -> Result<String, String> {
    ensure_actor();
    let Some(cmd_tx) = CMD.lock().unwrap().clone() else {
        return Err("AI actor unavailable".to_string());
    };
    let (tx, rx) = channel::<String>();
    cmd_tx
        .send(Cmd::Translate {
            text: text.to_string(),
            target: target.to_string(),
            reply: tx,
        })
        .map_err(|e| e.to_string())?;
    rx.recv_timeout(std::time::Duration::from_secs(120))
        .map_err(|e| format!("AI translate timed out: {e}"))
}

pub fn reset(weak: slint::Weak<MainWindow>) {
    ensure_actor();
    let Some(cmd_tx) = CMD.lock().unwrap().clone() else {
        return;
    };
    let _ = cmd_tx.send(Cmd::Reset);
    reset_scene_state();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        let a = ui.global::<AiAssistantState>();
        a.set_messages(slint::ModelRc::new(slint::VecModel::from(Vec::<
            AiMessageRow,
        >::new())));
        a.set_error(SharedString::new());
        a.set_busy(false);
    });
}

pub fn pump(weak: slint::Weak<MainWindow>) {
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        let a = ui.global::<AiAssistantState>();
        // Take the receiver out of the static (moves it, no Clone needed),
        // drain whatever is queued, and put it back.
        let rx = OUT_RX.lock().unwrap().take();
        let Some(rx) = rx else { return };

        let mut finished = false;
        while let Some(ev) = rx.try_recv().ok() {
            match ev {
                UiEvent::Row(desc) => {
                    use slint::Model as _;
                    // A user-sent message carrying math gets the same
                    // treatment as the assistant's reply: split into text
                    // segs + formula-image segs so the user's own bubble
                    // shows the typeset formula (white ink on the brand
                    // purple bubble).
                    let user_math = desc.side == 0 && crate::math::has_math(&desc.text);
                    push_row(&a, materialize_row(desc));
                    if user_math {
                        let n = a.get_messages().row_count();
                        split_math_row_at(&a, &weak, n - 1, Some(USER_MATH_COLOR));
                    }
                }
                UiEvent::ToolCall { name, args } => push_tool_call_row(&a, &name, &args),
                UiEvent::ToolOutput { name, chunk } => append_tool_output(&a, &name, &chunk),
                UiEvent::ToolOutcome { name, ok, preview } => {
                    update_tool_row(&a, &name, ok, &preview)
                }
                UiEvent::Text(tok) => append_token(&a, tok),
                UiEvent::UserText(partial) => set_user_row(&a, partial, false),
                UiEvent::UserFinal(final_text) => set_user_row(&a, final_text, true),
                UiEvent::UserDiscard => discard_user_row(&a),
                UiEvent::Err(msg) => {
                    a.set_error(SharedString::from(msg));
                    finalize(&a);
                    finished = true;
                    break;
                }
                UiEvent::Done => {
                    // Formula rendering: when the finished reply contains
                    // `$...$` / `$$...$$`, split the message into text rows +
                    // math image rows (rendered on a background thread — the
                    // pixels fill in via `apply_math_rows`). Text stays text;
                    // only the math becomes pixels. Falls back to the plain
                    // text row on any failure.
                    render_last_math_row(&a, &weak);
                    finalize(&a);
                    // NOTE: the spoken playback of a typed reply is NOT started
                    // here anymore — the TTS-on input-box path streams each
                    // sentence to the player the moment the LLM emits it
                    // (`ai::send_streaming` → `voice_loop::speak_reply`), so
                    // playback starts on sentence 1 instead of after the full
                    // reply. Waiting for `Done` would delay it by the whole
                    // generation time.
                    finished = true;
                    break;
                }
            }
        }
        *OUT_RX.lock().unwrap() = Some(rx);
        let _ = finished;
    });
}

/// Split the row at `idx` into text segs + math image segs when it carries
/// math, and spawn parallel render threads for the math segs. Rows without
/// math (or image rows) are left untouched.
///
/// `math_color`: the RGB the formula ink is rendered in (`None` = theme fg,
/// for assistant bubbles; white for the user's brand-purple bubble).
///
/// The math segs are placeholders until the render threads deliver their
/// pixels; on any rendering failure a math seg falls back to showing its raw
/// source text — the message is never lost.
///
/// Rendering runs on background threads (`std::thread`, one per math line):
/// the Typst compile is CPU-heavy and must not stall the UI. Only the final
/// `slint::Image`s are built on the UI thread (in [`apply_math_seg`], via
/// `invoke_from_event_loop`).
fn split_math_row_at(
    a: &AiAssistantState,
    weak: &slint::Weak<MainWindow>,
    idx: usize,
    math_color: Option<(u8, u8, u8)>,
) {
    use slint::Model as _;
    let n = a.get_messages().row_count();
    if idx >= n {
        return;
    }
    let row = match a.get_messages().row_data(idx) {
        Some(r) => r,
        None => return,
    };
    if !row.image_path.is_empty() || !crate::math::has_math(&row.text) {
        return;
    }
    let text = row.text.to_string();
    let row_id = row.row_id;
    let units = crate::math::split_lines(&text);

    // Build the segments + the render job list. Text segments keep their text
    // (selectable); math segments carry the raw line as fallback text and an
    // empty image until rendered.
    let mut segs: Vec<MsgSeg> = Vec::new();
    let mut math_jobs: Vec<(usize, String)> = Vec::new();
    let mut text_lines: Vec<String> = Vec::new();
    for unit in units {
        match unit {
            crate::math::LineUnit::Text(t) => {
                if t.trim().is_empty() {
                    continue; // whitespace-only piece: the seg gap separates
                }
                text_lines.push(t.clone());
                segs.push(MsgSeg {
                    text: t.into(),
                    img: slint::Image::default(),
                    img_w: 0,
                    img_h: 0,
                    is_math: false,
                });
            }
            crate::math::LineUnit::Math(line) => {
                let pos = segs.len();
                math_jobs.push((pos, line.clone()));
                segs.push(MsgSeg {
                    text: line.into(),
                    img: slint::Image::default(),
                    img_w: 0,
                    img_h: 0,
                    is_math: true,
                });
            }
        }
    }
    if math_jobs.is_empty() {
        return;
    }
    let matcher = text_lines.join("\n");
    {
        // Replace the row in place (the model stays append-only during a
        // turn). The row keeps its `row_id`, which `apply_math_seg` matches
        // on; `row.text` (= the joined text segments) feeds the hidden
        // measure TextInput that sizes the bubble.
        let mut row = row;
        row.text = matcher.into();
        row.segs = slint::ModelRc::new(slint::VecModel::from(segs));
        row.segs_img_h = 0;
        a.get_messages().set_row_data(idx, row);
    }

    // Render the math lines IN PARALLEL — one thread per line. The shared
    // Typst engine is Send+Sync (the `OnceLock` static would not compile
    // otherwise) and every compile builds its own world from immutable
    // engine state, so concurrent compiles are safe. Each finished line is
    // posted back to the UI thread and fills its segment as soon as it is
    // ready — formulas appear one by one instead of all at the end.
    for (pos, line) in math_jobs {
        let weak2 = weak.clone();
        std::thread::spawn(move || {
            let result = crate::math::render_line_pixels_with_color(&line, 2.0, math_color);
            let _ = slint::invoke_from_event_loop(move || {
                apply_math_seg(&weak2, row_id, pos, result)
            });
        });
    }
}

/// Split + render the math in the LAST row (the one that just finished
/// streaming) — the live-turn path. Assistant bubbles use the theme fg ink.
fn render_last_math_row(a: &AiAssistantState, weak: &slint::Weak<MainWindow>) {
    use slint::Model as _;
    let n = a.get_messages().row_count();
    if n == 0 {
        return;
    }
    split_math_row_at(a, weak, n - 1, None);
}

/// Split + render the math in EVERY row of the conversation that was just
/// loaded from the database — so switching back to a chat shows the rendered
/// formulas again instead of raw `$...$` text (both the user's own messages
/// and the assistant's replies).
pub fn render_math_rows_on_load(a: &AiAssistantState, weak: &slint::Weak<MainWindow>) {
    use slint::Model as _;
    let n = a.get_messages().row_count();
    for i in 0..n {
        let side = a
            .get_messages()
            .row_data(i)
            .map(|r| r.side)
            .unwrap_or(1);
        // User bubbles (brand purple) get white formula ink; assistant
        // bubbles use the theme fg.
        let color = if side == 0 {
            Some(USER_MATH_COLOR)
        } else {
            None
        };
        split_math_row_at(a, weak, i, color);
    }
}

/// Fill ONE rendered formula into its segment of the math-bearing message row
/// (UI thread). The row is identified by its unique `row_id` (text matching
/// would be ambiguous when several math-only rows share an empty text); a
/// row that is no longer present (conversation switched / cleared) is
/// skipped.
fn apply_math_seg(
    weak: &slint::Weak<MainWindow>,
    row_id: i32,
    pos: usize,
    result: Option<crate::math::RenderedMath>,
) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    let a = ui.global::<AiAssistantState>();
    use slint::Model as _;
    let model = a.get_messages();
    // Locate the row by its unique id.
    let n = model.row_count();
    let mut found: Option<usize> = None;
    for i in (0..n).rev() {
        let Some(r) = model.row_data(i) else { continue };
        if r.row_id == row_id && r.segs.row_count() > 0 {
            found = Some(i);
            break;
        }
    }
    let Some(i) = found else {
        tracing::warn!("[math] apply: row_id {row_id} not found (switched?)");
        return; // the row is gone (conversation switched) — drop
    };
    let mut row = match model.row_data(i) {
        Some(r) => r,
        None => return,
    };
    if result.is_none() {
        tracing::warn!("[math] apply: row_id {row_id} seg {pos}: RENDER FAILED (raw source kept)");
    }
    if let Some(m) = result {
        // Rebuild the whole seg model rather than mutating in place: slint's
        // ForEach over a model nested in a struct row does not always
        // re-render items when the inner model is mutated via set_row_data
        // (some formula images stayed hidden while the raw-source fallback
        // kept showing). Replacing row.segs with a fresh ModelRc forces the
        // outer ForEach to update and the inner ForEach to rebind.
        let old = row.segs.clone();
        let count = old.row_count();
        let mut all_segs: Vec<MsgSeg> = Vec::with_capacity(count);
        for j in 0..count {
            if let Some(s) = old.row_data(j) {
                all_segs.push(s);
            }
        }
        if pos < all_segs.len() {
            let mut seg = all_segs[pos].clone();
            let mut buf =
                slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(m.buf_w, m.buf_h);
            buf.make_mut_bytes().copy_from_slice(&m.rgba);
            seg.img = slint::Image::from_rgba8(buf);
            seg.img_w = m.logical_w as i32;
            seg.img_h = m.logical_h as i32;
            all_segs[pos] = seg;
        }
        row.segs = slint::ModelRc::new(slint::VecModel::from(all_segs));
        row.segs_img_h += m.logical_h as i32;
    }
    // A failed render (None) leaves the segment's raw-source text fallback.
    model.set_row_data(i, row);
}

/// Append a new chat row in place.
///
/// **In-place** (`push_row`) rather than rebuilding the whole model: replacing
/// `set_messages(VecModel::from(all_rows))` on every token/row used to tear
/// down and recreate *every* bubble `TextInput`, which is what made the whole
/// list flicker (cursors/layers resetting) while a reply streamed. Pushing a
/// single row only invalidates that one bubble.
fn push_row(a: &AiAssistantState, row: AiMessageRow) {
    use slint::Model as _;
    // A new row means a turn is starting. Arm `busy` so the auto-scroll timer
    // (gated on `busy` in ai_assistant.slint) keeps the newest bubble in view
    // during streaming. `finalize()` clears it again. This covers the *voice*
    // turn path too — it goes through `run_turn` → `pump` but never via the
    // slint `send()` that arms `busy` for typed messages — which is why voice
    // replies used to need a manual scroll-to-bottom.
    a.set_busy(true);
    let _ = a.get_messages().push_row(row);
}

/// One compact activity row per tool call (Llama Chat shows tool traffic as
/// first-class rows; chatx keeps it minimal): name + clipped args while the
/// call is in flight, outcome appended in place by [`update_tool_row`].
/// Tool rows are UI-only — they are not part of the persisted conversation.
fn push_tool_call_row(a: &AiAssistantState, name: &str, args: &str) {
    use slint::Model as _;
    let _ = a.get_messages().push_row(AiMessageRow {
        side: 1,
        pending: true,
        text: format!("⚒ {name}  {args}").into(),
        tool: SharedString::from(name),
        image_path: SharedString::new(),
        image_img: slint::Image::default(),
        image_w: 0,
        image_h: 0,
        segs: no_segs(),
        segs_img_h: 0,
        row_id: next_row_id(),
    });
}

/// Append a tool call's outcome (✓/✗ + preview) to its activity row, in place.
/// Calls resolve in order (the agent loop runs them sequentially), so the LAST
/// row carrying this tool name and still pending is the one awaiting this
/// outcome. When no such row exists — the "(malformed)" pseudo-tool: protocol
/// errors have no call row — show the outcome as its own row so it stays
/// visible.
fn update_tool_row(a: &AiAssistantState, name: &str, ok: bool, preview: &str) {
    use slint::Model as _;
    let n = a.get_messages().row_count();
    for i in (0..n).rev() {
        let mut row = a.get_messages().row_data(i).unwrap_or_default();
        if row.tool.as_str() == name && row.pending {
            let mark = if ok { "✓" } else { "✗" };
            row.text = format!("{}\n{mark} {}", row.text, preview).into();
            row.pending = false;
            a.get_messages().set_row_data(i, row);
            return;
        }
    }
    push_tool_call_row(a, name, preview);
}

/// Bytes of streamed tool output a single activity row keeps: lines append
/// until the cap, then the row freezes (a chatty command must not bloat the
/// UI model).
const TOOL_ROW_TEXT_CAP: usize = 64 * 1024;

/// Append one interim-output chunk to the named tool's pending activity row.
/// Chunks are dropped once no pending row matches (e.g. output arriving after
/// finalisation) — the resolved row already carries the result preview.
fn append_tool_output(a: &AiAssistantState, name: &str, chunk: &str) {
    use slint::Model as _;
    let n = a.get_messages().row_count();
    for i in (0..n).rev() {
        let mut row = a.get_messages().row_data(i).unwrap_or_default();
        if row.tool.as_str() == name && row.pending {
            if row.text.len() >= TOOL_ROW_TEXT_CAP {
                return; // frozen at the cap
            }
            let mut text = format!("{}{}", row.text, chunk);
            if text.len() > TOOL_ROW_TEXT_CAP {
                let mut end = TOOL_ROW_TEXT_CAP;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                text.push('…');
            }
            row.text = text.into();
            a.get_messages().set_row_data(i, row);
            return;
        }
    }
}

/// Clip a string to `max` chars (on a char boundary), marking truncation.
fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}…")
}

/// Append a streamed LLM token to the last (assistant) row, in place.
fn append_token(a: &AiAssistantState, tok: String) {
    use slint::Model as _;
    let n = a.get_messages().row_count();
    if n == 0 {
        return;
    }
    // Tool-image and tool-activity rows are not text rows: generated text
    // after one starts a fresh row (appending would feed the image row's
    // invisible text field, or corrupt a tool chip's text).
    let last_is_non_text = a
        .get_messages()
        .row_data(n - 1)
        .map(|r| !r.image_path.is_empty() || !r.tool.is_empty())
        .unwrap_or(false);
    if last_is_non_text {
        let _ = a.get_messages().push_row(AiMessageRow {
            side: 1,
            pending: true,
            text: SharedString::new(),
            tool: SharedString::new(),
            image_path: SharedString::new(),
            image_img: slint::Image::default(),
            image_w: 0,
            image_h: 0,
            segs: no_segs(),
            segs_img_h: 0,
            row_id: next_row_id(),
        });
    }
    let n = a.get_messages().row_count();
    let mut last = a.get_messages().row_data(n - 1).unwrap_or_default();
    last.text = format!("{}{}", last.text, tok).into();
    a.get_messages().set_row_data(n - 1, last);
}

/// Update (or create, on first call) the voice transcript's user row in place,
/// so the ASR result streams in like the assistant's reply. `partial` is the
/// running transcript so far; `final_text` marks the end (clears pending).
fn set_user_row(a: &AiAssistantState, text: String, final_text: bool) {
    use slint::Model as _;
    // Create the user row on the first ASR event of a turn (in place — just
    // push a single new row, don't rebuild the whole model).
    let idx = {
        let mut slot = ASR_ROW.lock().unwrap();
        match *slot {
            Some(i) => i,
            None => {
                let i = a.get_messages().row_count();
                let _ = a.get_messages().push_row(AiMessageRow {
                    side: 0,
                    pending: true,
                    text: SharedString::new(),
                    tool: SharedString::new(),
                    image_path: SharedString::new(),
                    image_img: slint::Image::default(),
                    image_w: 0,
                    image_h: 0,
                    segs: no_segs(),
                    segs_img_h: 0,
                    row_id: next_row_id(),
                });
                *slot = Some(i);
                i
            }
        }
    };
    // Update the existing row in place (only that bubble invalidates).
    let row = a.get_messages().row_data(idx).unwrap_or_default();
    let mut row = row;
    row.text = text.into();
    if final_text {
        row.pending = false;
    }
    a.get_messages().set_row_data(idx, row);
    if final_text {
        *ASR_ROW.lock().unwrap() = None;
    }
}

/// Remove the in-flight ASR user row (the voice loop rejected the utterance via
/// the owner gate, so the partial transcript should not linger in the view).
fn discard_user_row(a: &AiAssistantState) {
    use slint::Model as _;
    let idx = *ASR_ROW.lock().unwrap();
    if let Some(idx) = idx {
        if idx < a.get_messages().row_count() {
            let _ = a.get_messages().remove_row(idx);
        }
    }
    *ASR_ROW.lock().unwrap() = None;
}

fn finalize(a: &AiAssistantState) {
    use slint::Model as _;
    let n = a.get_messages().row_count();
    if n > 0 {
        let last = a.get_messages().row_data(n - 1).unwrap_or_default();
        let mut last = last;
        last.pending = false;
        a.get_messages().set_row_data(n - 1, last);
    }
    // Flush the deferred tool images + scene render: they group below the
    // turn's reply (images first, scene row last — the live viewport stays
    // at the bottom of the list).
    flush_pending_media(a);
    a.set_busy(false);
    a.set_voice_busy(false);
}

/// Push the buffered tool-image rows + the scene preview row (UI thread).
fn flush_pending_media(a: &AiAssistantState) {
    use slint::Model as _;
    let images: Vec<String> = {
        let mut p = PENDING_TOOL_IMAGES.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *p)
    };
    for path in &images {
        let row = materialize_row(RowDesc {
            side: 1,
            pending: false,
            text: String::new(),
            image_path: path.clone(),
        });
        let _ = a.get_messages().push_row(row);
    }
    let scene: Option<Vec<u8>> = {
        let mut s = PENDING_SCENE_PNG.lock().unwrap_or_else(|e| e.into_inner());
        s.take()
    };
    if let Some(bytes) = scene {
        let (img, w, h) = crate::image::doc_image_from_bytes(&bytes, 512);
        let _ = a.get_messages().push_row(AiMessageRow {
            side: 1,
            pending: false,
            text: SharedString::new(),
            tool: SharedString::new(),
            image_path: SharedString::from("scene"),
            image_img: img,
            image_w: w as i32,
            image_h: h as i32,
            segs: no_segs(),
            segs_img_h: 0,
            row_id: next_row_id(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatx_agent::tools::{Danger, Policy, Tool};
    use serde_json::{json, Value};
    use std::sync::Arc;

    /// A stand-in capability: named, ReadOnly (so the danger-class default is
    /// Allow), and inert.
    struct Stub(&'static str);

    impl Tool for Stub {
        fn name(&self) -> &'static str {
            self.0
        }
        fn description(&self) -> &'static str {
            "stub"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        fn danger(&self) -> Danger {
            Danger::ReadOnly
        }
        fn execute(&self, _args: Value) -> Result<Value, String> {
            Ok(json!({"ok": true}))
        }
    }

    fn registry_with(names: &[&'static str]) -> chatx_agent::tools::ToolRegistry {
        let mut reg = chatx_agent::tools::ToolRegistry::new();
        for n in names {
            reg.register(Arc::new(Stub(n)));
        }
        reg
    }

    /// The prompt may only claim a capability the registry actually backs:
    /// a denied (or absent) tool must not leave its promise in the prompt.
    #[test]
    fn capability_lines_follow_the_registry() {
        let empty = chatx_agent::tools::ToolRegistry::new();
        let base = capability_base(&empty);
        assert!(base.contains("ChatX's built-in assistant"));
        assert!(!base.contains("http_request"), "no network promise without the tool");
        assert!(!base.contains("sculta"), "no 3D promise without the tool");

        let net = registry_with(&["http_request"]);
        assert!(capability_base(&net).contains("http_request"));
        net.set_policy("http_request", Policy::Deny);
        assert!(
            !capability_base(&net).contains("http_request"),
            "a denied tool must not be promised"
        );

        let three_d = registry_with(&["sculta"]);
        assert!(capability_base(&three_d).contains("sculta"));
        three_d.set_policy("sculta", Policy::Deny);
        assert!(!capability_base(&three_d).contains("sculta"));
    }
}
