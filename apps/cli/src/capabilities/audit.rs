//! Tool audit trail (design doc §5): every resolved tool call is appended as
//! one JSON line to `<profile dir>/tool-audit.log`. Auditing is mandatory —
//! the app installs this hook once at startup ([`install`]); there is no
//! per-tool off switch (the computer-operation tool especially must always
//! leave a trail).
//!
//! Audit failures are best-effort: a full disk or a locked file must never
//! break tool execution.

use chatx_agent::tools::{AuditRecord, ToolRegistry};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

/// The audit log file path (`<profile dir>/tool-audit.log`).
pub fn audit_file() -> PathBuf {
    chatx_core::identity::DeviceIdentity::profile_dir(
        &chatx_core::identity::DeviceIdentity::default_profile(),
    )
    .join("tool-audit.log")
}

/// Install the file-appender audit hook on `registry` (idempotent: the last
/// install wins).
pub fn install(registry: &ToolRegistry) {
    registry.set_audit_hook(Arc::new(|rec: &AuditRecord| {
        append_line(rec);
    }));
}

/// Append one record as a JSON line. Best-effort (see module docs).
fn append_line(rec: &AuditRecord) {
    let path = audit_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return;
    };
    let line = serde_json::to_string(rec).unwrap_or_else(|_| "{\"audit\":\"unserialisable\"}".into());
    let _ = writeln!(f, "{line}");
    let _ = f.flush();
}
