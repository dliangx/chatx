//! Headless proof for the route-B GUI mini-program (`x.gui-demo`): open the
//! plugin, verify frames flow at the canvas size, click the "+ 1" button, and
//! verify the frame content changed — the full loop
//! host input → sandbox queue → Slint scene → software render → commit.
//!
//!   cargo run -p wasmhost --example run_gui_demo [path/to/app.wasm]
//!
//! (Defaults to `x-t/x.gui-demo/0.1.0/app.wasm` at the repo root.)

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn main() {
    let mut path = default_path();
    if let Some(p) = std::env::args().nth(1) {
        path = PathBuf::from(p);
    }
    if !path.exists() {
        eprintln!("missing {path:?} — run scripts/build_x.sh first");
        std::process::exit(2);
    }
    let bytes = std::fs::read(&path).unwrap_or_else(|e| {
        eprintln!("read failed: {e}");
        std::process::exit(2);
    });
    eprintln!("loaded {} ({} bytes)", path.display(), bytes.len());

    // Canvas 640×400 @ dpr 2.
    let inst = wasmhost::open("x.gui-demo", bytes, 640, 400, 20)
        .unwrap_or_else(|e| {
            eprintln!("open() failed: {e}");
            std::process::exit(1);
        });

    // Wait for the first frame committed by the plugin's `init`.
    let first = wait_frame(&inst, Duration::from_secs(15));
    let Some(f) = first else {
        eprintln!("no frame committed; settled_error = {:?}", inst.settled_error());
        std::process::exit(1);
    };
    eprintln!("first frame: {}x{} ({} bytes)", f.width, f.height, f.rgba.len());
    assert_eq!((f.width, f.height), (640, 400), "frame canvas size mismatch");

    // Click the "+ 1" button. Demo layout (x/gui-demo/ui.slint): the middle
    // button spans x = (w-90)/2 .. +90, y = 210 .. 254 logical px.
    let cx = f.width as i32 / 2;
    let cy = 232;
    inst.push_input(wasmhost::InputEvent::new(wasmhost::EV_TOUCH_DOWN, cx, cy, 0));
    std::thread::sleep(Duration::from_millis(80));
    inst.push_input(wasmhost::InputEvent::new(wasmhost::EV_TOUCH_UP, cx, cy, 0));

    // The counter text changes 0 → 1: the frame bytes must change within a
    // few seconds (the plugin commits every tick).
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut changed = false;
    let mut frames = 1usize;
    while Instant::now() < deadline && !changed && !inst.settled() {
        if let Some(nf) = inst.take_frame() {
            frames += 1;
            if nf.rgba != f.rgba {
                changed = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        changed,
        "frame never changed after the click — input injection failed; \
         settled_error = {:?}",
        inst.settled_error()
    );
    assert!(
        inst.settled_error().unwrap_or_default().is_empty(),
        "unexpected settled error: {:?}",
        inst.settled_error()
    );
    eprintln!("ok: {frames} frames observed; the click changed the rendered scene");

    inst.close().unwrap_or_else(|e| {
        eprintln!("close() failed: {e}");
        std::process::exit(1);
    });
    println!("PASS: gui-demo ran init → ticks → frame → click → frame change → destroy cleanly");
}

fn wait_frame(inst: &wasmhost::PluginInstance, timeout: Duration) -> Option<wasmhost::Frame> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(f) = inst.take_frame() {
            return Some(f);
        }
        std::thread::sleep(Duration::from_millis(10));
        if inst.settled() {
            break;
        }
    }
    inst.take_frame()
}

fn default_path() -> PathBuf {
    // crate dir = <root>/crates/wasmhost → root = ../..
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = here.parent().unwrap().parent().unwrap();
    root.join("x-t/x.gui-demo/0.1.0/app.wasm")
}
