//! Image picking for the AI assistant's attachments (Phase 3, D3).
//!
//! One blocking [`pick_images`] per platform (native dialogs, no extra deps):
//! macOS `osascript` / Windows PowerShell / Linux zenity. Returns the selected
//! image files, filtered to known image extensions; empty on cancel or on
//! platforms without a desktop picker (mobile shells attach through their own
//! UI).

use slint::ComponentHandle;
use std::path::Path;

/// Known image extensions the assistant accepts as attachments.
const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp", "tif", "tiff"];

// ── Pending attachments (Rust owns the list; the slint property mirrors it) ──

static PENDING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static WEAK_UI: std::sync::Mutex<Option<slint::Weak<crate::MainWindow>>> =
    std::sync::Mutex::new(None);

/// Register the UI handle the pending-attachment list publishes through.
pub fn set_ui(weak: slint::Weak<crate::MainWindow>) {
    *WEAK_UI.lock().unwrap() = Some(weak);
}

/// Add picked images to the pending list (deduplicated, order kept) and
/// publish to the UI.
pub fn add_pending(paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    {
        let mut pending = PENDING.lock().unwrap();
        for p in paths {
            if !pending.contains(&p) {
                pending.push(p);
            }
        }
    }
    publish();
}

/// Remove the pending attachment at `idx` (out of range → no-op).
pub fn remove_pending(idx: usize) {
    {
        let mut pending = PENDING.lock().unwrap();
        if idx < pending.len() {
            pending.remove(idx);
        }
    }
    publish();
}

/// Drain the pending list (the send path takes it) and publish the empty view.
pub fn take_pending() -> Vec<std::path::PathBuf> {
    let mut pending = PENDING.lock().unwrap();
    let paths = std::mem::take(&mut *pending);
    drop(pending);
    publish();
    paths.into_iter().map(std::path::PathBuf::from).collect()
}

/// Drop everything (new chat / reset).
pub fn clear() {
    {
        let mut pending = PENDING.lock().unwrap();
        pending.clear();
    }
    publish();
}

/// Push the current list into the slint property (best-effort: no UI yet →
/// no-op; the list is the source of truth either way).
fn publish() {
    let paths: Vec<String> = PENDING.lock().unwrap().clone();
    let Some(weak) = WEAK_UI.lock().unwrap().clone() else {
        return;
    };
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        let a = ui.global::<crate::AiAssistantState>();
        a.set_pending_attachments(slint::ModelRc::new(slint::VecModel::from(
            paths
                .into_iter()
                .map(slint::SharedString::from)
                .collect::<Vec<slint::SharedString>>(),
        )));
    });
}

/// True when `path` looks like an image file (extension check, case-insensitive).
pub fn is_image_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| IMAGE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Open the native image picker and return the selected files (empty on
/// cancel). Blocking — call it off the UI thread.
pub fn pick_images() -> Vec<String> {
    #[cfg(target_os = "macos")]
    let picked = pick_macos();
    #[cfg(target_os = "windows")]
    let picked = pick_windows();
    #[cfg(target_os = "linux")]
    let picked = pick_linux();
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    let picked: Vec<String> = Vec::new();
    picked
        .into_iter()
        .filter(|p| is_image_path(p))
        .collect()
}

#[cfg(target_os = "macos")]
fn pick_macos() -> Vec<String> {
    // `choose file … of type {"public.image"}` — the type filter is the OS's
    // own UTI check; multiple selections come back one per line. Cancel →
    // osascript exits non-zero ("User canceled") → empty.
    let out = std::process::Command::new("osascript")
        .arg("-e")
        .arg("set f to choose file with prompt \"Choose images to attach\" of type {\"public.image\"} with multiple selections allowed")
        .arg("-e")
        .arg("set out to \"\"")
        .arg("-e")
        .arg("repeat with x in f")
        .arg("-e")
        .arg("set out to out & (posix path of x) & linefeed")
        .arg("-e")
        .arg("end repeat")
        .arg("-e")
        .arg("return out")
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(target_os = "windows")]
fn pick_windows() -> Vec<String> {
    // PowerShell WinForms OpenFileDialog — the same approach the chat's file
    // picker uses (crates/camera/src/filepick.rs).
    let ps = "Add-Type -AssemblyName System.Windows.Forms; \
        $d = New-Object System.Windows.Forms.OpenFileDialog; \
        $d.Multiselect = $true; \
        $d.Filter = 'Images|*.jpg;*.jpeg;*.png;*.gif;*.webp;*.bmp;*.tif;*.tiff'; \
        if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult::OK]) { \
            [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
            ($d.FileNames -join \"`n\") \
        }";
    match std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", ps])
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(target_os = "linux")]
fn pick_linux() -> Vec<String> {
    // zenity (GNOME) first, then kdialog (KDE). Cancel → non-zero exit → empty.
    for (bin, args) in [
        (
            "zenity",
            vec!["--file-selection", "--multiple", "--separator=|",
                 "--title=Choose images to attach"],
        ),
        (
            "kdialog",
            vec!["--getopenfilename", "", "images (*.jpg *.jpeg *.png *.gif *.webp *.bmp)"],
        ),
    ] {
        if let Ok(o) = std::process::Command::new(bin).args(args).output() {
            if o.status.success() {
                let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !s.is_empty() {
                    return s.split('|').map(|p| p.trim().to_string()).collect();
                }
            }
        }
    }
    Vec::new()
}
