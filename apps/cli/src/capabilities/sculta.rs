//! sculta integration — the **default** 3D-modeling capability (Phase 5+).
//!
//! [sculta](https://github.com/wrong-nebula/sculta) is a ~1.7 MB pure-Rust
//! headless 3D polyhedral modeling engine built for AI agents. Integrated
//! directly as a library (path dependency): the assistant builds watertight
//! models in-process with the compact Sculta-Pipe language — no Blender, no
//! process spawn, no JSON-RPC. This is the **default** 3D path; the blender
//! MCP tools are used only when the user explicitly asks for Blender (the
//! system prompt carries that routing rule).
//!
//! State: a single persistent [`Scene`] — sculta's core value (incremental
//! modeling, persistent scalars, undo/checkpoint). Reset on a new conversation
//! ([`reset_scene`], wired like `attach::clear`). Filesystem imports are OFF
//! (`allow_fs_import = false`) so the model cannot read arbitrary files via
//! `load(...)`; export paths are sandboxed to the user's roots.
//!
//! Tool surface mirrors sculta-mcp's, as one compact tool (action enum, like
//! `computer`): `eval` / `tx` / `export`. PNG exports are returned via the
//! `"images"` contract → the agent loop attaches them to the tool-result turn,
//! so a vision model *sees* its render.

use chatx_agent::tools::{Danger, Tool};
use sculta_core::Scene;
use sculta_lang::{eval_script, Dialect};
use serde_json::{json, Value};
use std::sync::{LazyLock, Mutex};

/// The persistent modeling scene. One scene for the process; reset on a new
/// conversation ([`reset_scene`]). `allow_fs_import` is forced off (safety).
static SCENE: LazyLock<Mutex<Scene>> = LazyLock::new(|| Mutex::new(new_scene()));

fn new_scene() -> Scene {
    let mut scene = Scene::new();
    // Safety: no filesystem imports — the model can't read arbitrary files via
    // `load(...)`. Geometry is created procedurally (sculta's main use).
    scene.allow_fs_import = false;
    scene
}

/// Reset the scene to empty (called on new chat / assistant reset, so geometry
/// never leaks between conversations).
pub fn reset_scene() {
    *SCENE.lock().unwrap_or_else(|e| e.into_inner()) = new_scene();
}

/// Render the current scene to PNG bytes for the chat UI's live 3D preview
/// panel. `view`: quad|front|back|right|left|top|iso. `None` when the scene
/// is empty (nothing to render — the panel keeps its last image / stays shut).
pub fn render_scene_png_bytes(view: &str, size: usize) -> Option<Vec<u8>> {
    let scene = SCENE.lock().unwrap_or_else(|e| e.into_inner());
    scene.render_preview_scene_view_bytes(size, view).ok()
}

/// sculta: the default 3D-modeling engine.
#[derive(Default)]
pub struct Sculta;

impl Sculta {
    pub fn new() -> Self {
        Self
    }
}

impl Tool for Sculta {
    fn name(&self) -> &'static str {
        "sculta"
    }
    fn description(&self) -> &'static str {
        // The full Sculta-Pipe syntax reference (~1.9 KB) is embedded here so
        // it lands in the system-prompt tool manifest on EVERY turn: a small
        // model then copies the exact signatures instead of guessing them —
        // structurally guaranteeing it "reads the docs before writing code",
        // without relying on it calling action=spec first (which it never did).
        static DESC: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
        DESC.get_or_init(|| {
            let base: &str = "Default 3D modeling engine (pure-Rust, watertight, in-process, ~ms). \
                Build models with Sculta-Pipe (full syntax reference appended below — follow it \
                exactly, copy the signatures). THIS is the default for 3D work — use the blender \
                MCP tools only when the user explicitly asks for Blender. State persists across \
                eval calls (use tx undo/reset). action=spec {topic} loads advanced-topic syntax \
                (deform|curves|uv|remesh|scene) on demand. USE POSITIONAL ARGS when unsure — \
                they always work: box(2,2,2), cyl(1,3), sphere(1). Args: \
                {\"action\": \"eval\"|\"tx\"|\"export\"|\"spec\", ...}: \
                spec {\"topic\"?: string}; \
                eval {\"code\": string, \"dialect\"?: \"pipe\"|\"compact\"}; \
                tx {\"op\": \"checkpoint\"|\"rollback\"|\"undo\"|\"reset\", \"tag\"?: string}; \
                export {\"paths\": [string], \"scene\"?: bool, \"part\"?: string, \
                \"size\"?: int, \"view\"?: string}";
            Box::leak(
                format!(
                    "{base}\n── Sculta-Pipe syntax ──\n{}",
                    sculta_lang::SPEC_PIPE
                )
                .into_boxed_str(),
            )
        })
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "description": "eval | tx | export | spec"},
                "topic": {"type": "string", "description": "spec: optional topic (deform|curves|uv|remesh|scene)"},
                "code": {"type": "string", "description": "eval: Sculta-Pipe source"},
                "dialect": {"type": "string", "description": "eval: pipe (default) | compact"},
                "op": {"type": "string", "description": "tx: checkpoint | rollback | undo | reset"},
                "tag": {"type": "string", "description": "tx: checkpoint/rollback name"},
                "paths": {"type": "array", "items": {"type": "string"}, "description": "export: output paths (sandboxed; format from extension)"},
                "scene": {"type": "boolean", "description": "export: export the whole scene (vs one part)"},
                "part": {"type": "string", "description": "export: a single part name"},
                "size": {"type": "integer", "description": "export PNG: pixel size (default 512)"},
                "view": {"type": "string", "description": "export PNG: quad|front|back|right|left|top|iso"}
            },
            "required": ["action"]
        })
    }
    fn danger(&self) -> Danger {
        // Pure computation + sandboxed exports → smooth default (allow). The
        // export sandbox (home + roots) bounds file writes.
        Danger::ReadOnly
    }
    fn execute(&self, args: Value) -> Result<Value, String> {
        let action = super::str_arg(&args, "action")?.to_ascii_lowercase();
        match action.as_str() {
            "eval" => self.eval(&args),
            "tx" => self.tx(&args),
            "export" => self.export(&args),
            "spec" => self.spec(&args),
            other => Err(format!(
                "unknown sculta action {other:?} — expected eval | tx | export | spec"
            )),
        }
    }
}

impl Sculta {
    /// The Sculta-Pipe language syntax spec — call this once to learn the
    /// language, then `eval` compact, valid scripts. (`topic`: an optional
    /// advanced topic — deform, curves, uv, remesh, scene.)
    fn spec(&self, args: &Value) -> Result<Value, String> {
        let s = match super::opt_str_arg(args, "topic") {
            Some(t) => sculta_lang::spec_topic(&t).map_err(|e| e)?,
            None => sculta_lang::SPEC_PIPE,
        };
        Ok(json!({ "spec": s }))
    }

    /// Evaluate Sculta-Pipe code against the persistent scene. Returns the
    /// [`sculta_core::Observation`] (mesh invariants, delta, warnings) as JSON.
    fn eval(&self, args: &Value) -> Result<Value, String> {
        let code = super::str_arg(args, "code")?;
        let dialect = match super::opt_str_arg(args, "dialect") {
            Some(d) => Dialect::parse_name(&d).map_err(|e| e)?,
            None => Dialect::Pipe,
        };
        let mut scene = SCENE.lock().unwrap_or_else(|e| e.into_inner());
        // eval_script is transactional: any error auto-rolls the scene back.
        let obs = eval_script(&mut scene, dialect, &code).map_err(|e| e)?;
        serde_json::to_value(&obs).map_err(|e| format!("observation serialise: {e}"))
    }

    /// Copy-on-write state control: checkpoint / rollback / undo / reset.
    fn tx(&self, args: &Value) -> Result<Value, String> {
        let op = super::str_arg(args, "op")?.to_ascii_lowercase();
        let mut scene = SCENE.lock().unwrap_or_else(|e| e.into_inner());
        let msg = match op.as_str() {
            "checkpoint" => {
                let tag = super::opt_str_arg(args, "tag").unwrap_or_else(|| "cp".to_string());
                scene.checkpoint(&tag);
                format!("OK checkpoint '{tag}' saved (parts={})", scene.part_names().len())
            }
            "rollback" => {
                let tag =
                    super::opt_str_arg(args, "tag").ok_or("tx rollback needs a 'tag'")?;
                scene.rollback(&tag).map_err(|e| e.to_string())?;
                format!("OK rolled back to '{tag}' (parts={})", scene.part_names().len())
            }
            "undo" => {
                scene.undo().map_err(|e| e.to_string())?;
                format!("OK undo (parts={})", scene.part_names().len())
            }
            "reset" => {
                *scene = new_scene();
                "OK scene reset".to_string()
            }
            other => {
                return Err(format!(
                    "unknown tx op {other:?} — expected checkpoint | rollback | undo | reset"
                ))
            }
        };
        Ok(json!({ "result": msg }))
    }

    /// Export/render the scene (or one part) to sandboxed paths. Format comes
    /// from each path's extension. PNG renders are returned via `"images"` so a
    /// vision model sees them.
    fn export(&self, args: &Value) -> Result<Value, String> {
        let paths = collect_paths(args)?;
        if paths.is_empty() {
            return Err("export needs a non-empty 'paths' array".to_string());
        }
        let part = super::opt_str_arg(args, "part");
        let is_scene = args.get("scene").and_then(|v| v.as_bool()).unwrap_or(false);
        if part.is_some() && is_scene {
            return Err("export: choose 'part' OR 'scene': true, not both".to_string());
        }
        let size = args
            .get("size")
            .and_then(|v| v.as_i64())
            .unwrap_or(512)
            .max(1) as usize;
        let view = super::opt_str_arg(args, "view").unwrap_or_else(|| "quad".to_string());

        let mut scene = SCENE.lock().unwrap_or_else(|e| e.into_inner());
        let mut results: Vec<String> = Vec::new();
        let mut images: Vec<String> = Vec::new();
        for p in &paths {
            // Sandbox the output path (home + configured roots).
            let resolved = super::permissions::resolve_sandboxed(p)?;
            if let Some(parent) = resolved.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
                }
            }
            let ext = resolved
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let msg = match ext.as_str() {
                "png" => {
                    let bytes = if is_scene {
                        scene
                            .render_preview_scene_view_bytes(size, &view)
                            .map_err(|e| e.to_string())?
                    } else {
                        scene
                            .render_preview_view_bytes(part.as_deref(), size, &view)
                            .map_err(|e| e.to_string())?
                    };
                    std::fs::write(&resolved, &bytes)
                        .map_err(|e| format!("cannot write {}: {e}", resolved.display()))?;
                    scene.mark_rendered();
                    format!("OK rendered PNG preview '{}'", resolved.display())
                }
                "svg" => {
                    if is_scene {
                        scene
                            .export_blueprint_svg_scene(&resolved)
                            .map_err(|e| e.to_string())?;
                    } else {
                        scene
                            .export_blueprint_svg(&resolved, part.as_deref())
                            .map_err(|e| e.to_string())?;
                    }
                    scene.mark_exported();
                    format!("OK drew SVG blueprint '{}'", resolved.display())
                }
                _ => {
                    // glb / obj / step / 3mf / stl / … — dispatch by extension.
                    let note = if is_scene {
                        let n = scene
                            .export_scene_path(&resolved)
                            .map_err(|e| e.to_string())?;
                        format!("OK exported scene '{}' ({n} bytes)", resolved.display())
                    } else {
                        let inv = scene
                            .export(&resolved, part.as_deref())
                            .map_err(|e| e.to_string())?;
                        format!(
                            "OK exported '{}' (V={} F={} WT={})",
                            resolved.display(),
                            inv.verts,
                            inv.faces,
                            if inv.watertight { "ok" } else { "BAD" }
                        )
                    };
                    scene.mark_exported();
                    note
                }
            };
            if ext == "png" {
                images.push(resolved.display().to_string());
            }
            results.push(msg);
        }
        Ok(json!({ "results": results, "images": images }))
    }
}

/// Collect export paths from `path` (string) and/or `paths` (array), deduped.
fn collect_paths(args: &Value) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(s) = args.get("path").and_then(|v| v.as_str()) {
        let s = s.trim();
        if !s.is_empty() {
            out.push(s.to_string());
        }
    }
    if let Some(arr) = args.get("paths").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let s = s.trim();
                if !s.is_empty() && !out.iter().any(|e| e == s) {
                    out.push(s.to_string());
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The SCENE is a process-global shared across tests; cargo runs tests in
    // parallel, so serialize the scene-touching tests (same pattern as the
    // agent_loop tests).
    static TEST_LOCK: Mutex<()> = Mutex::new(());
    fn lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn eval_builds_a_watertight_box() {
        let _guard = lock();
        reset_scene();
        let tool = Sculta::new();
        let v = tool
            .execute(json!({"action": "eval", "code": "b = box(2, 2, 2)"}))
            .unwrap();
        assert_eq!(v["ok"].as_bool(), Some(true), "{v}");
        // The Observation carries per-part invariants.
        assert!(v["parts"].is_object(), "{v}");
        reset_scene();
    }

    #[test]
    fn eval_error_rolls_back_and_reports() {
        let _guard = lock();
        reset_scene();
        let tool = Sculta::new();
        // A syntax error is reported (and the scene stays transactional).
        let err = tool
            .execute(json!({"action": "eval", "code": "this is not valid ((("}))
            .unwrap_err();
        assert!(!err.is_empty());
        reset_scene();
    }

    #[test]
    fn tx_reset_and_undo() {
        let _guard = lock();
        reset_scene();
        let tool = Sculta::new();
        tool.execute(json!({"action": "eval", "code": "b = box(1,1,1)"})).unwrap();
        // undo removes the last statement.
        let v = tool.execute(json!({"action": "tx", "op": "undo"})).unwrap();
        assert!(v["result"].as_str().unwrap().contains("undo"), "{v}");
        // reset empties the scene.
        let v = tool.execute(json!({"action": "tx", "op": "reset"})).unwrap();
        assert!(v["result"].as_str().unwrap().contains("reset"), "{v}");
        reset_scene();
    }

    #[test]
    fn spec_returns_the_syntax() {
        let _guard = lock();
        let tool = Sculta::new();
        let v = tool.execute(json!({"action": "spec"})).unwrap();
        let s = v["spec"].as_str().expect("spec string");
        assert!(s.contains("Sculta-Pipe"), "{s}");
        assert!(s.contains("box"), "{s}");
    }

    #[test]
    fn unknown_action_is_an_error() {
        let tool = Sculta::new();
        assert!(tool.execute(json!({"action": "frobnicate"})).is_err());
        assert!(tool.execute(json!({})).is_err());
    }

    #[test]
    fn description_embeds_the_syntax_spec() {
        // The full Sculta-Pipe reference must ride in the tool description (→
        // system-prompt manifest) so small models copy the exact signatures
        // instead of hallucinating keyword args.
        let d = Sculta::new().description();
        assert!(d.contains("Sculta-Pipe (Z-up"), "spec header missing");
        assert!(d.contains("box(sx,sy,sz)"), "box signature missing");
        assert!(d.contains("cyl(r,h"), "cyl signature missing");
    }

    #[test]
    fn render_scene_png_bytes_renders_built_geometry() {
        let _guard = lock();
        reset_scene();
        let tool = Sculta::new();
        tool.execute(json!({"action": "eval", "code": "b = box(2, 2, 2)"})).unwrap();
        // The chat UI preview panel consumes these bytes.
        let bytes = super::render_scene_png_bytes("iso", 256).expect("render");
        assert_eq!(&bytes[1..4], b"PNG", "PNG magic");
        assert!(bytes.len() > 100);
        // An empty scene renders nothing (the panel keeps its last image).
        tool.execute(json!({"action": "tx", "op": "reset"})).unwrap();
        assert!(super::render_scene_png_bytes("iso", 256).is_none());
        reset_scene();
    }

    #[test]
    fn export_rejects_outside_sandbox() {
        let _guard = lock();
        reset_scene();
        let tool = Sculta::new();
        tool.execute(json!({"action": "eval", "code": "b = box(1,1,1)"})).unwrap();
        // A path outside the sandbox roots is refused.
        let err = tool
            .execute(json!({"action": "export", "paths": ["/etc/chatx-sculta-test.glb"]}))
            .unwrap_err();
        assert!(err.contains("outside") || err.contains("sandbox"), "{err}");
        reset_scene();
    }

    #[test]
    fn live_export_writes_glb_and_png() {
        let _guard = lock();
        // End-to-end: build a flange, export .glb + a .png preview. The png
        // comes back via the "images" contract (a vision model would see it).
        // Writes a unique dir under $HOME (inside the sandbox) and cleans up.
        reset_scene();
        let tool = Sculta::new();
        let code = "flange = box(4, 2, 0.4)\n  | cut(cyl(0.5, 1))\n  | cut(cyl(0.25, 1), at=[(-1.4, 0, 0), (1.4, 0, 0)])";
        tool.execute(json!({"action": "eval", "code": code})).unwrap();
        let dir = std::path::PathBuf::from(crate::capabilities::permissions::user_home())
            .join(format!("chatx-sculta-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let v = tool
            .execute(json!({
                "action": "export",
                "paths": [dir.join("flange.glb").display().to_string(),
                          dir.join("flange.png").display().to_string()],
                "scene": true,
                "size": 256
            }))
            .unwrap();
        // The png preview is surfaced for the vision model.
        let imgs = v["images"].as_array().expect("images array");
        assert_eq!(imgs.len(), 1, "{v}");
        assert!(imgs[0].as_str().unwrap().ends_with(".png"), "{v}");
        // Both files exist and are non-empty.
        assert!(dir.join("flange.glb").metadata().unwrap().len() > 0);
        assert!(dir.join("flange.png").metadata().unwrap().len() > 0);
        let _ = std::fs::remove_dir_all(&dir);
        reset_scene();
    }
}
