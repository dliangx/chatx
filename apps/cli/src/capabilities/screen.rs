//! Screen capability (Phase 2): `screenshot` — one-frame capture → PNG on
//! disk.
//!
//! The capture itself lives in the `screen` crate (xcap); this file is the
//! tool contract: args, output location, result shape. The PNG lands in
//! `<profile dir>/media/`; with a vision model present (Phase 3) the path
//! becomes an image turn the model can see. Under a text-only model the tool
//! still saves the picture — the user can look at it; the model explains that
//! it cannot see it (the note is the conversation layer's job, Phase 3).

use super::permissions;
use super::opt_str_arg;
use chatx_agent::tools::{Danger, Tool};
use serde_json::{json, Value};

/// Capture one screen frame as a PNG file.
#[derive(Default)]
pub struct Screenshot;

impl Screenshot {
    pub fn new() -> Self {
        Self
    }
}

impl Tool for Screenshot {
    fn name(&self) -> &'static str {
        "screenshot"
    }
    fn description(&self) -> &'static str {
        "Capture one frame of the screen as a PNG file (the primary display, \
         or the selected one). Returns {path, width, height}. Args: \
         {\"display\"?: string (numeric index or name substring; default: primary)}"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "display": {"type": "string", "description": "display index or name substring (default: primary)"}
            },
            "required": []
        })
    }
    fn danger(&self) -> Danger {
        // Privacy-sensitive read outside the sandbox → ask by default.
        Danger::Private
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        let select = opt_str_arg(&args, "display");
        let cap = ::screen::capture_one_shot(select.as_deref())?;
        let dir = permissions::media_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create media dir {}: {e}", dir.display()))?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let path = dir.join(format!("screenshot-{ts}.png"));
        std::fs::write(&path, &cap.png)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(json!({
            "path": path.display().to_string(),
            "width": cap.width,
            "height": cap.height,
            "bytes": cap.png.len(),
            // The visual strategy: the agent loop attaches these to the
            // tool-result turn, so a vision model (Gemma-3 + mmproj) SEES the
            // screen and can locate click coordinates. Text-only models get
            // the path as data (the conversation layer notes it).
            "images": [path.display().to_string()],
        }))
    }
}
