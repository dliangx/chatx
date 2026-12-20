//! Computer-operation capability (Phase 4): `computer` — click / type / key /
//! scroll / move, via [`enigo`].
//!
//! Safety model (design doc §5 / D6):
//! - **default deny**: [`Danger::System`] → [`Policy::Deny`] — the tool is
//!   hidden from the system-prompt manifest while denied (the model cannot
//!   even see it). Opt in by setting `[tools] computer = "allow"` (or
//!   `"ask"`) in `tool-policies.toml`.
//! - **per-call ask**: with `"ask"`, every call goes through the approval
//!   dialog (the framework's approver bridge).
//! - **mandatory audit**: every resolved call is audit-logged by the app's
//!   registry hook (no per-tool off switch).
//! - **macOS TCC**: event posting needs the Accessibility permission; without
//!   it macOS silently drops the events, so the tool checks
//!   `AXIsProcessTrusted` first and returns an actionable error.

use super::str_arg;
use chatx_agent::tools::{Danger, Tool};
use serde_json::{json, Value};

// ── macOS TCC gate ──────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    /// `Boolean AXIsProcessTrusted(void)` — 1 when this process holds the
    /// Accessibility permission (System Settings → Privacy & Security →
    /// Accessibility). Without it, posted events are silently dropped.
    fn AXIsProcessTrusted() -> bool;
}

/// True when input events can actually reach the system on this platform.
/// macOS: the Accessibility TCC gate. Other platforms: enigo surfaces its own
/// errors (UIPI on Windows, display-server access on Linux).
fn events_permitted() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { AXIsProcessTrusted() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

fn tcc_error() -> String {
    "macOS Accessibility permission is not granted — event posting is \
     blocked. Enable it in System Settings → Privacy & Security → \
     Accessibility (add chatx), then try again."
        .to_string()
}

// ── open_app (launch / activate an application) ────────────────────────────
//
// Process launch only — no input-event permission is involved, so this works
// without the Accessibility grant. Name resolution differs per platform:
//   macOS   — `open -a <name>` (LaunchServices: localized names + bundle ids)
//   Windows — PowerShell `Start-Process` (PATH / registered apps)
//   Linux   — exec the name directly (PATH lookup; full paths work)

#[cfg(target_os = "macos")]
fn open_app(name: &str) -> Result<(), String> {
    let out = std::process::Command::new("open")
        .arg("-a")
        .arg(name)
        .output()
        .map_err(|e| format!("cannot run `open`: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "`open -a {name:?}` failed: {} — use the app's name (e.g. \"WeChat\") \
         or its bundle id (e.g. \"com.tencent.xinWeChat\")",
        err.trim()
    ))
}

#[cfg(target_os = "windows")]
fn open_app(name: &str) -> Result<(), String> {
    // The name is model-supplied: escape single quotes by doubling them
    // (PowerShell string literal escaping). Start-Process resolves PATH
    // entries and registered apps.
    let escaped = name.replace('\'', "''");
    let script = format!("Start-Process -FilePath '{escaped}'");
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|e| format!("cannot run powershell: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "Start-Process {name:?} failed: {} — use the executable name (on PATH) \
         or a full path",
        err.trim()
    ))
}

#[cfg(target_os = "linux")]
fn open_app(name: &str) -> Result<(), String> {
    // Spawn detached: `.status()` would block until the app exits (GUI apps
    // run indefinitely). A bad name fails the spawn immediately (ENOENT).
    std::process::Command::new(name)
        .spawn()
        .map_err(|e| {
            format!(
                "cannot launch {name:?}: {e} — use the executable name (on PATH) \
                 or a full path"
            )
        })?;
    Ok(())
}

// ── Parsed actions ──────────────────────────────────────────────────────────

/// One parsed `computer` call. Parsing/validation is pure (unit-tested);
/// execution posts the events.
#[derive(Debug, PartialEq)]
enum Action {
    /// Launch or activate an application by name (process launch — no input
    /// permission involved).
    OpenApp { app: String },
    /// Mouse click (optionally at absolute coordinates first).
    Click {
        button: enigo::Button,
        x: Option<i32>,
        y: Option<i32>,
    },
    /// Type text (character by character).
    Type { text: String },
    /// Key press: modifiers + the final key (a "+"-joined combo such as
    /// `cmd+shift+4`; modifiers are held while the final key is clicked).
    Key { keys: Vec<enigo::Key> },
    /// Scroll wheel. `delta > 0` scrolls up (vertical) / left (horizontal).
    Scroll {
        axis: enigo::Axis,
        delta: i32,
        x: Option<i32>,
        y: Option<i32>,
    },
    /// Move the mouse to absolute coordinates.
    Move { x: i32, y: i32 },
}

const ACTIONS: &str = "open_app | click | type | key | scroll | move";

fn int_arg(args: &Value, key: &str) -> Option<i32> {
    args.get(key).and_then(|v| v.as_i64()).map(|v| v as i32)
}

fn coord_err(x: Option<i32>, y: Option<i32>) -> String {
    format!("coordinates must be non-negative integers (got x={x:?}, y={y:?})")
}

fn valid_coord(v: Option<i32>) -> bool {
    v.map(|n| n >= 0).unwrap_or(true)
}

/// Parse + validate the call arguments (pure — unit-tested).
fn parse_action(args: &Value) -> Result<Action, String> {
    let action = str_arg(args, "action")?;
    match action.to_ascii_lowercase().as_str() {
        "open_app" | "open" | "launch" => {
            let app = str_arg(args, "app")?;
            if app.len() > 512 {
                return Err("app name is over the 512-byte limit".to_string());
            }
            Ok(Action::OpenApp { app })
        }
        "click" => {
            let button = match super::opt_str_arg(args, "button") {
                None => enigo::Button::Left,
                Some(b) => match b.to_ascii_lowercase().as_str() {
                    "left" => enigo::Button::Left,
                    "right" => enigo::Button::Right,
                    "middle" => enigo::Button::Middle,
                    other => return Err(format!("unknown mouse button {other:?}")),
                },
            };
            let x = int_arg(args, "x");
            let y = int_arg(args, "y");
            if !valid_coord(x) || !valid_coord(y) {
                return Err(coord_err(x, y));
            }
            // Coordinates come as a pair (both or neither).
            if x.is_some() != y.is_some() {
                return Err(coord_err(x, y));
            }
            Ok(Action::Click { button, x, y })
        }
        "type" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing \"text\" argument".to_string())?;
            if text.len() > 64 * 1024 {
                return Err("text is over the 64 KiB limit".to_string());
            }
            Ok(Action::Type { text: text.to_string() })
        }
        "key" => {
            let raw = str_arg(args, "key")?;
            let keys = parse_key_combo(&raw)?;
            Ok(Action::Key { keys })
        }
        "scroll" => {
            let axis = match super::opt_str_arg(args, "axis") {
                None => enigo::Axis::Vertical,
                Some(a) => match a.to_ascii_lowercase().as_str() {
                    "vertical" | "v" => enigo::Axis::Vertical,
                    "horizontal" | "h" => enigo::Axis::Horizontal,
                    other => return Err(format!("unknown scroll axis {other:?}")),
                },
            };
            let delta = int_arg(args, "delta").unwrap_or(3);
            if delta == 0 {
                return Err("\"delta\" must be non-zero (positive = up)".to_string());
            }
            let x = int_arg(args, "x");
            let y = int_arg(args, "y");
            if !valid_coord(x) || !valid_coord(y) || (x.is_some() != y.is_some()) {
                return Err(coord_err(x, y));
            }
            Ok(Action::Scroll { axis, delta, x, y })
        }
        "move" => {
            let x = int_arg(args, "x").ok_or_else(|| "missing \"x\" argument".to_string())?;
            let y = int_arg(args, "y").ok_or_else(|| "missing \"y\" argument".to_string())?;
            if x < 0 || y < 0 {
                return Err(coord_err(Some(x), Some(y)));
            }
            Ok(Action::Move { x, y })
        }
        other => Err(format!(
            "unknown action {other:?} — expected one of: {ACTIONS}"
        )),
    }
}

/// Parse a key name or a "+"-joined combo (`cmd+shift+4`) into enigo keys.
/// The LAST component is the key that gets clicked; the leading ones are
/// modifiers (held while it is pressed).
fn parse_key_combo(raw: &str) -> Result<Vec<enigo::Key>, String> {
    let parts: Vec<&str> = raw.split('+').map(|p| p.trim()).filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Err("empty \"key\" argument".to_string());
    }
    let mut keys = Vec::with_capacity(parts.len());
    for (i, p) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        match key_from_name(p) {
            Some(k) => keys.push(k),
            None => {
                return Err(format!(
                    "unknown key {p:?}{} — expected a key name (enter, tab, esc, \
                     space, backspace, delete, up/down/left/right, home, end, \
                     pageup, pagedown, f1-f12, cmd, ctrl, alt, shift, volumeup, \
                     volumedown, mute) or a single character",
                    if last { "" } else { " (modifier)" }
                ))
            }
        }
    }
    Ok(keys)
}

/// Map a key name (case-insensitive) or a single character to an enigo key.
fn key_from_name(name: &str) -> Option<enigo::Key> {
    let n = name.trim().to_ascii_lowercase();
    match n.as_str() {
        "enter" | "return" => Some(enigo::Key::Return),
        "tab" => Some(enigo::Key::Tab),
        "esc" | "escape" => Some(enigo::Key::Escape),
        "space" => Some(enigo::Key::Space),
        "backspace" => Some(enigo::Key::Backspace),
        "delete" | "forward_delete" | "del" => Some(enigo::Key::Delete),
        "up" | "uparrow" => Some(enigo::Key::UpArrow),
        "down" | "downarrow" => Some(enigo::Key::DownArrow),
        "left" | "leftarrow" => Some(enigo::Key::LeftArrow),
        "right" | "rightarrow" => Some(enigo::Key::RightArrow),
        "home" => Some(enigo::Key::Home),
        "end" => Some(enigo::Key::End),
        "pageup" | "page_up" => Some(enigo::Key::PageUp),
        "pagedown" | "page_down" => Some(enigo::Key::PageDown),
        // Insert does not exist as an enigo key on macOS.
        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        "insert" => Some(enigo::Key::Insert),
        "cmd" | "command" | "super" | "win" | "windows" | "meta" => Some(enigo::Key::Meta),
        "ctrl" | "control" => Some(enigo::Key::Control),
        "alt" | "option" => Some(enigo::Key::Alt),
        "shift" => Some(enigo::Key::Shift),
        "volumeup" | "volume_up" => Some(enigo::Key::VolumeUp),
        "volumedown" | "volume_down" => Some(enigo::Key::VolumeDown),
        "mute" => Some(enigo::Key::VolumeMute),
        "f1" => Some(enigo::Key::F1),
        "f2" => Some(enigo::Key::F2),
        "f3" => Some(enigo::Key::F3),
        "f4" => Some(enigo::Key::F4),
        "f5" => Some(enigo::Key::F5),
        "f6" => Some(enigo::Key::F6),
        "f7" => Some(enigo::Key::F7),
        "f8" => Some(enigo::Key::F8),
        "f9" => Some(enigo::Key::F9),
        "f10" => Some(enigo::Key::F10),
        "f11" => Some(enigo::Key::F11),
        "f12" => Some(enigo::Key::F12),
        _ => {
            // A single character types itself (letters, digits, symbols).
            let mut chars = n.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(enigo::Key::Unicode(c)),
                _ => None,
            }
        }
    }
}

// ── The tool ────────────────────────────────────────────────────────────────

/// Simulate mouse/keyboard input (default policy: Deny — opt in via
/// `tool-policies.toml`).
#[derive(Default)]
pub struct Computer;

impl Computer {
    pub fn new() -> Self {
        Self
    }
}

impl Tool for Computer {
    fn name(&self) -> &'static str {
        "computer"
    }
    fn description(&self) -> &'static str {
        "Control the computer: open_app (launch/activate an app by name), \
         click, type, key, scroll, move. Strategies: keyboard-first is the most \
         reliable (open_app, then key/type — e.g. Spotlight/Start search, \
         Tab/Enter navigation); with a vision model, call the screenshot tool \
         first to SEE the screen, then click/move to located elements. \
         Disabled by default — the user must opt in. Args: \
         {\"action\": \"open_app\"|\"click\"|\"type\"|\"key\"|\"scroll\"|\"move\", ...}: \
         open_app {\"app\": string (app name, bundle id, or path)}; \
         click {\"button\"?: \"left\"|\"right\"|\"middle\", \"x\"?: int, \"y\"?: int}; \
         type {\"text\": string}; key {\"key\": string (name or \"mod+mod+key\" \
         combo, e.g. \"cmd+shift+4\")}; scroll {\"axis\"?: \"vertical\"|\"horizontal\", \
         \"delta\"?: int (>0 = up), \"x\"?: int, \"y\"?: int}; move {\"x\": int, \"y\": int}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "description": "open_app | click | type | key | scroll | move"},
                "app": {"type": "string", "description": "open_app: app name, bundle id, or path"},
                "button": {"type": "string", "description": "click: left (default) | right | middle"},
                "text": {"type": "string", "description": "type: the text to type"},
                "key": {"type": "string", "description": "key: key name or mod+combo (e.g. \"cmd+shift+4\")"},
                "axis": {"type": "string", "description": "scroll: vertical (default) | horizontal"},
                "delta": {"type": "integer", "description": "scroll: positive = up (default 3)"},
                "x": {"type": "integer", "description": "absolute screen x"},
                "y": {"type": "integer", "description": "absolute screen y"}
            },
            "required": ["action"]
        })
    }
    fn danger(&self) -> Danger {
        // Acts on the machine → default Deny (invisible until opted in).
        Danger::System
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        let action = parse_action(&args)?;
        // `open_app` is a plain process launch — no permission gate, and no
        // enigo instance (its X11 backend would fail on a Wayland-only
        // session, where launching apps still works).
        if let Action::OpenApp { app } = &action {
            open_app(app)?;
            return Ok(json!({ "action": "opened", "app": app }));
        }
        // Input-event actions need the platform's input permission (macOS
        // Accessibility).
        if !events_permitted() {
            return Err(tcc_error());
        }
        let mut enigo = enigo::Enigo::new(&enigo::Settings::default())
            .map_err(|e| format!("cannot initialise input simulation: {e}"))?;
        use enigo::{Direction, Keyboard, Mouse};
        match action {
            // Handled above (early return — no enigo instance for a launch).
            Action::OpenApp { .. } => {}
            Action::Click { button, x, y } => {
                if let (Some(x), Some(y)) = (x, y) {
                    enigo
                        .move_mouse(x, y, enigo::Coordinate::Abs)
                        .map_err(|e| format!("mouse move: {e}"))?;
                }
                enigo
                    .button(button, Direction::Click)
                    .map_err(|e| format!("mouse click: {e}"))?;
            }
            Action::Type { text } => {
                enigo.text(&text).map_err(|e| format!("typing: {e}"))?;
            }
            Action::Key { keys } => {
                // Modifiers (all but the last) are held while the final key is
                // clicked; release them in reverse order. NB: this resolves to
                // the SLICE method `split_last` (returns `(last, rest)`).
                let (final_key, mods) = keys.split_last().ok_or_else(|| "empty key combo".to_string())?;
                for m in mods {
                    enigo.key(*m, Direction::Press).map_err(|e| format!("key press: {e}"))?;
                }
                enigo
                    .key(*final_key, Direction::Click)
                    .map_err(|e| format!("key: {e}"))?;
                for m in mods.iter().rev() {
                    enigo.key(*m, Direction::Release).map_err(|e| format!("key release: {e}"))?;
                }
            }
            Action::Scroll { axis, delta, x, y } => {
                if let (Some(x), Some(y)) = (x, y) {
                    enigo
                        .move_mouse(x, y, enigo::Coordinate::Abs)
                        .map_err(|e| format!("mouse move: {e}"))?;
                }
                enigo
                    .scroll(delta, axis)
                    .map_err(|e| format!("scroll: {e}"))?;
            }
            Action::Move { x, y } => {
                enigo
                    .move_mouse(x, y, enigo::Coordinate::Abs)
                    .map_err(|e| format!("mouse move: {e}"))?;
            }
        }
        Ok(json!({ "action": "ok" }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_actions_and_validation() {
        // click defaults.
        assert_eq!(
            parse_action(&json!({"action": "click"})).unwrap(),
            Action::Click { button: enigo::Button::Left, x: None, y: None }
        );
        // click with coordinates + right button.
        assert_eq!(
            parse_action(&json!({"action": "CLICK", "button": "right", "x": 10, "y": 20})).unwrap(),
            Action::Click { button: enigo::Button::Right, x: Some(10), y: Some(20) }
        );
        // click with only x → error.
        assert!(parse_action(&json!({"action": "click", "x": 1})).is_err());
        // negative coordinates → error.
        assert!(parse_action(&json!({"action": "click", "x": -1, "y": 0})).is_err());
        // type.
        assert_eq!(
            parse_action(&json!({"action": "type", "text": "hello"})).unwrap(),
            Action::Type { text: "hello".into() }
        );
        assert!(parse_action(&json!({"action": "type"})).is_err());
        // move requires both coordinates.
        assert_eq!(
            parse_action(&json!({"action": "move", "x": 5, "y": 6})).unwrap(),
            Action::Move { x: 5, y: 6 }
        );
        assert!(parse_action(&json!({"action": "move", "x": 5})).is_err());
        // scroll defaults + axis + zero delta.
        assert_eq!(
            parse_action(&json!({"action": "scroll", "delta": -3})).unwrap(),
            Action::Scroll { axis: enigo::Axis::Vertical, delta: -3, x: None, y: None }
        );
        assert!(parse_action(&json!({"action": "scroll", "delta": 0})).is_err());
        assert_eq!(
            parse_action(&json!({"action": "scroll", "axis": "horizontal"})).unwrap(),
            Action::Scroll { axis: enigo::Axis::Horizontal, delta: 3, x: None, y: None }
        );
        // unknown action / missing action.
        assert!(parse_action(&json!({"action": "explode"})).is_err());
        assert!(parse_action(&json!({})).is_err());
    }

    #[test]
    fn parse_open_app() {
        assert_eq!(
            parse_action(&json!({"action": "open_app", "app": "WeChat"})).unwrap(),
            Action::OpenApp { app: "WeChat".into() }
        );
        // Aliases + localized names.
        assert_eq!(
            parse_action(&json!({"action": "open", "app": "微信"})).unwrap(),
            Action::OpenApp { app: "微信".into() }
        );
        // Missing app / over-long name.
        assert!(parse_action(&json!({"action": "open_app"})).is_err());
        assert!(parse_action(&json!({"action": "open_app", "app": "x".repeat(513)})).is_err());
    }

    #[test]
    fn parse_key_combos() {
        // Single names.
        assert_eq!(parse_key_combo("enter").unwrap(), vec![enigo::Key::Return]);
        assert_eq!(parse_key_combo("ESC").unwrap(), vec![enigo::Key::Escape]);
        assert_eq!(parse_key_combo("up").unwrap(), vec![enigo::Key::UpArrow]);
        assert_eq!(parse_key_combo("f5").unwrap(), vec![enigo::Key::F5]);
        // Single character.
        assert_eq!(parse_key_combo("a").unwrap(), vec![enigo::Key::Unicode('a')]);
        assert_eq!(parse_key_combo("5").unwrap(), vec![enigo::Key::Unicode('5')]);
        // Combo: modifiers held, final key clicked.
        assert_eq!(
            parse_key_combo("cmd+shift+4").unwrap(),
            vec![enigo::Key::Meta, enigo::Key::Shift, enigo::Key::Unicode('4')]
        );
        assert_eq!(
            parse_key_combo("ctrl+alt+delete").unwrap(),
            vec![enigo::Key::Control, enigo::Key::Alt, enigo::Key::Delete]
        );
        // Unknown key / empty.
        assert!(parse_key_combo("nosuchkey").is_err());
        assert!(parse_key_combo("cmd+nosuch").is_err());
        assert!(parse_key_combo("").is_err());
        assert!(parse_key_combo("+++").is_err());
    }

    #[test]
    fn computer_tool_is_denied_by_default() {
        // Danger::System → the registry hides it from the manifest until the
        // user opts in (tool-policies.toml).
        let mut reg = chatx_agent::tools::ToolRegistry::new();
        reg.register(std::sync::Arc::new(Computer::new()));
        assert_eq!(reg.policy("computer"), chatx_agent::tools::Policy::Deny);
        assert!(!reg.manifest().contains("computer"));
        // Opting in makes it visible + callable (the deny path errors).
        reg.set_policy("computer", chatx_agent::tools::Policy::Deny);
        let err = reg
            .execute("computer", json!({"action": "type", "text": "x"}), &|_, _| {
                chatx_agent::tools::Decision::Allow
            })
            .unwrap_err();
        assert!(err.contains("denied"), "{err}");
    }
}
