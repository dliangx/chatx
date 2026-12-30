fn main() {
    // Windows: embed icon + version info at compile time (no rcedit needed).
    #[cfg(windows)]
    {
        let icon = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("app-icon.ico");
        let mut res = winres::WindowsResource::new();
        res.set_icon(icon.to_str().unwrap());
        res.set("ProductName", "Chatx");
        res.set("FileDescription", "Chatx Desktop");
        res.set("LegalCopyright", "Chatx");
        res.compile().expect("failed to compile Windows resources");
    }

    // Gather X mini-program UI sources into the app's own UI tree (see
    // `sync_x_ui` below): x/<app>/**/*.slint -> ui/x-t/<app>/**/*.slint.
    sync_x_ui();

    let config = slint_build::CompilerConfiguration::new()
        .with_bundled_translations(concat!(env!("CARGO_MANIFEST_DIR"), "/lang/"))
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/main.slint", config).unwrap();

    // iOS ObjC shims: when the Xcode build script compiles the
    // `apps/platform/ios/Sources/*.m` files to `.o`s and points `CHATX_IOS_SHIM`
    // at them (space-separated), link each object into the final `chatx`
    // executable. A bare `.o` on the link line is included in full, so the
    // `bridge` crate's references to `chatx_screen_capture_{start,stop}` and
    // `chatx_notify_show` resolve, and the `.o`s' references to
    // `bridge_screen_frame_in` resolve back into `bridge` (both live in the
    // same final binary).
    println!("cargo:rerun-if-env-changed=CHATX_IOS_SHIM");
    if let Ok(shim) = std::env::var("CHATX_IOS_SHIM") {
        let shims: Vec<&str> = shim.split_whitespace().collect();
        if shims.is_empty() {
            return;
        }
        for obj in &shims {
            println!("cargo:rustc-link-arg={obj}");
            println!("cargo:rerun-if-changed={obj}");
        }

        // The shims are ObjC and pull in system frameworks. A bare `.o` does
        // not auto-link its framework dependencies, so declare them here for
        // the final binary only.
        let target = std::env::var("TARGET").unwrap_or_default();
        if target.contains("apple") {
            for fw in [
                "ReplayKit",
                "CoreMedia",
                "CoreVideo",
                "Foundation",
                "UserNotifications",
            ] {
                println!("cargo:rustc-link-lib=framework={fw}");
            }
        }
    }
}

/// Gather the X mini-program sources into the app's UI tree at compile time:
///
/// * `x/<app>/**/*.slint` -> `apps/chat/ui/x-t/<app>/**/*.slint`
/// * `x/<app>/icon.png`   -> `apps/chat/ui/x-t/<app>/icon.png`
/// * generated `apps/chat/ui/x-t/registry.slint` enumerates every
///   mini-program (id / name / embedded icon); `ui/discovery/discover.slint`
///   loops over it to render the X pull-down panel — so dropping a new
///   mini-program under `x/` automatically surfaces a tile, with no manual
///   UI list to keep in sync.
///
/// **The icon constraint**: every mini-program directory under `x/` (except
/// the SDK / management-server / cargo dirs) MUST ship `icon.png`; a missing
/// or non-PNG icon FAILS the build here with a clear message.
///
/// `x/` stays the single source of truth (the standalone x workspace keeps
/// building its own wasm from the same files); `ui/x-t/` is a generated,
/// gitignored mirror. The mirror is content-checked: a file is rewritten only
/// when its bytes differ, so an unchanged tree causes no mtime churn (and no
/// needless slint-build recompile). App directories that disappeared from `x/`
/// are pruned from the mirror.
fn sync_x_ui() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    // apps/chat -> repo root is two levels up.
    let repo = match manifest.parent().and_then(|p| p.parent()) {
        Some(p) => p.to_path_buf(),
        None => return,
    };
    let x_dir = repo.join("x");
    let out_root = manifest.join("ui").join("x-t");
    let _ = std::fs::create_dir_all(&out_root);

    // Directories under x/ that are *not* mini-programs: the plugin SDK, the
    // management-server skeleton, and cargo's build dir.
    const SKIP: &[&str] = &["appsdk", "x-m", "target"];

    let mut synced: Vec<String> = Vec::new();
    if x_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&x_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let app = entry.file_name().to_string_lossy().into_owned();
                if SKIP.contains(&app.as_str()) || app.starts_with('.') {
                    continue;
                }
                // The constraint: every mini-program ships a PNG icon.
                let icon = path.join("icon.png");
                require_icon_png(&icon, &app);
                synced.push(app.clone());
                // Mirror the icon (content-checked) and watch the source.
                let dst_icon = out_root.join(&app).join("icon.png");
                copy_if_changed(&icon, &dst_icon);
                println!("cargo:rerun-if-changed={}", icon.display());
                // Mirror the .slint sources, keeping each path relative to
                // x/<app>/ so the app's internal imports keep resolving.
                let mut slint_files = Vec::new();
                collect_slint(&path, &mut slint_files);
                for src in &slint_files {
                    let rel = src.strip_prefix(&path).unwrap_or(src);
                    let dst = out_root.join(&app).join(rel);
                    copy_if_changed(src, &dst);
                    println!("cargo:rerun-if-changed={}", src.display());
                }
            }
        }
    }

    // Prune mirror app-dirs whose source vanished from x/.
    if let Ok(entries) = std::fs::read_dir(&out_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.path().is_dir() && !synced.contains(&name) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    // The generated registry that discover.slint loops over.
    write_registry(&out_root, &synced);
}

/// The icon constraint: fail the build when `x/<app>/icon.png` is missing,
/// truncated, or not a PNG. Panicking inside build.rs aborts `cargo build`
/// with this message, so a mini-program cannot land without an icon.
fn require_icon_png(icon: &std::path::Path, app: &str) {
    use std::io::Read;
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut head = [0u8; 8];
    let why: &str = match std::fs::File::open(icon).and_then(|mut f| f.read_exact(&mut head)) {
        Ok(()) if head == PNG_MAGIC => return,
        Ok(()) => "not a PNG (bad magic)",
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "missing",
        Err(_) => "unreadable or truncated",
    };
    panic!(
        "x/{app}: invalid icon.png ({why}) — every X mini-program must \
         ship a PNG icon at x/{app}/icon.png (mirrored to \
         apps/chat/ui/x-t/{app}/icon.png and listed on the Discover page)"
    );
}

/// Generate `x-t/registry.slint`: the compile-time enumeration of every X
/// mini-program. `id` is the mini-program's app id (`x.<dir>`, matching the
/// `x-t/<app_id>/` artifact layout and `CHATX_X_APP`); `icon` is embedded by
/// slint-build from the mirrored PNG. Written content-checked (no mtime churn
/// when the set is unchanged).
fn write_registry(out_root: &std::path::Path, apps: &[String]) {
    let mut sorted = apps.to_vec();
    sorted.sort();
    let mut rows = String::new();
    for app in &sorted {
        rows.push_str(&format!(
            "        {{ id: \"x.{app}\", name: \"{app}\", icon: @image-url(\"{app}/icon.png\") }},\n"
        ));
    }
    let list = if rows.is_empty() {
        "    ".to_string()
    } else {
        rows
    };
    let content = format!(
        "// ─── GENERATED FILE — DO NOT EDIT ─────────────────────────────────────────────\n\
         // Produced by apps/chat/build.rs (sync_x_ui) on every build. It enumerates the X\n\
         // mini-programs mirrored under apps/chat/ui/x-t/ (one directory per x/<app>\n\
         // package). The icon constraint lives in build.rs: a mini-program directory\n\
         // without a valid PNG icon (x/<app>/icon.png) FAILS the build.\n\
         //\n\
         // Consumed by ui/discovery/discover.slint — the X pull-down panel loops over\n\
         // XTApps.apps and renders one tile per mini-program.\n\
         \n\
         export struct XTApp {{\n\
         // Mini-program app id (`x.<dir>` — matches x-t/<app_id>/ artifacts, the\n\
         // CHATX_X_APP override and the wasmhost instance name).\n\
         id: string,\n\
         // Display name (currently the x/ package dir name).\n\
         name: string,\n\
         // Icon, embedded at compile time from x-t/<dir>/icon.png.\n\
         icon: image,\n\
         }}\n\
         \n\
         export global XTApps {{\n\
         in-out property<[XTApp]> apps: [\n\
         {list}    ];\n\
         }}\n"
    );
    let path = out_root.join("registry.slint");
    if let Ok(old) = std::fs::read(&path) {
        if old == content.as_bytes() {
            return;
        }
    }
    let _ = std::fs::write(&path, content);
}

/// Recursively collect every `*.slint` file under `dir` (skipping `target/`).
fn collect_slint(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() == "target" {
                continue;
            }
            collect_slint(&path, out);
        } else if path.extension().map(|e| e == "slint").unwrap_or(false) {
            out.push(path);
        }
    }
}

/// Copy `src` to `dst` only when the bytes differ; creates parent dirs.
fn copy_if_changed(src: &std::path::Path, dst: &std::path::Path) {
    let Ok(new) = std::fs::read(src) else {
        return;
    };
    if let Ok(old) = std::fs::read(dst) {
        if old == new {
            return;
        }
    }
    if let Some(parent) = dst.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(dst, new);
}
