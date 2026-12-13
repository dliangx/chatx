//! Reveal (open with the system's default app) a local file path. Used
//! whenever the in-app viewer cannot handle a file (Office docs, chat files
//! of unsupported extension, …).
//!
//! Per-platform strategy — the file is opened with the OS default application
//! for its type; when nothing is associated, the containing folder is opened
//! instead (so the user can see exactly where the file lives):
//! - **Android** — JNI call into `NativeBridge.reveal(String path)` which
//!   wraps the path in a `content://com.chatx.fp/...` URI (or a `file://`
//!   fallback) and fires `Intent.createChooser(ACTION_VIEW)` (the system's
//!   app chooser).
//! - **iOS** — C-ABI call `chatx_open_reveal(ptr, len)` into the Swift shim
//!   (`shim/filepick.swift`), which presents `UIActivityViewController`
//!   on the foreground window with the file's `file://` URL.
//! - **macOS** — C-ABI call `chatx_open_reveal(ptr, len)` into the Swift
//!   shim, which opens the file with `NSWorkspace.shared.open` (the default
//!   app); when nothing is associated it falls back to
//!   `activateFileViewerSelecting` (Finder, file selected).
//! - **Windows** — `cmd /C start "" <path>` opens the file with the default
//!   associated app (the system shows its app picker when nothing is
//!   associated); falls back to `explorer /select,` (folder).
//! - **Linux** — `xdg-open <path>` opens the file with the default app; when
//!   nothing is registered for the type it falls back to `xdg-open` of the
//!   parent directory (folder).

#[cfg(target_os = "android")]
pub fn reveal(path: &str) -> bool {
    bridge::reveal_file(path)
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
pub fn reveal(path: &str) -> bool {
    unsafe extern "C" {
        fn chatx_open_reveal(ptr: *const u8, len: i32) -> i32;
    }
    let b = path.as_bytes();
    let r = unsafe { chatx_open_reveal(b.as_ptr(), b.len() as i32) };
    r == 0
}

#[cfg(target_os = "windows")]
pub fn reveal(path: &str) -> bool {
    // First: open the file with the system's default associated app. When
    // nothing is associated, `start` shows the system's "How do you want to
    // open this file?" picker. Only a failed spawn falls through to the
    // folder reveal.
    if std::process::Command::new("cmd.exe")
        .args(["/C", "start", "", path])
        .spawn()
        .is_ok()
    {
        return true;
    }
    tracing::warn!("[reveal] start failed — revealing the containing folder");
    // `explorer /select,path` opens Explorer with the file highlighted.
    match std::process::Command::new("explorer.exe")
        .arg(format!("/select,{path}"))
        .spawn()
    {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!("[reveal] explorer failed: {e:?}");
            false
        }
    }
}

#[cfg(target_os = "linux")]
pub fn reveal(path: &str) -> bool {
    // First: open the file with the default app for its type. xdg-open exits
    // non-zero when nothing is registered for the file's MIME type.
    if let Ok(status) = std::process::Command::new("xdg-open").arg(path).status() {
        if status.success() {
            return true;
        }
    }
    // Fallback: open the parent directory (xdg-open is desktop-agnostic);
    // per-DE "select this file" (nautilus --select / dolphin / nemo) is
    // left to the DE to decide what it does with the directory.
    let parent = std::path::Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".to_string());
    match std::process::Command::new("xdg-open").arg(parent).spawn() {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!("[reveal] xdg-open failed: {e:?}");
            false
        }
    }
}

#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
)))]
pub fn reveal(_path: &str) -> bool {
    tracing::warn!("[reveal] not supported on this platform");
    false
}
