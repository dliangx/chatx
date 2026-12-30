//! `x.gui-demo` — GUI mini-program example (route B: plugin-embedded Slint).
//!
//! Unlike the canvas plugins (`hello`), this mini-program's UI is a **real
//! Slint component tree** (`ui.slint`, compiled into the wasm at build time by
//! `build.rs`). At runtime the plugin hosts a headless Slint instance
//! (see `appsdk::gui`): host input events are injected into the scene via the
//! public `Window::dispatch_event` path, and every tick the rendered window is
//! snapshotted and shipped to the host through the existing `x_frame_commit`
//! ABI. The host side is unchanged from canvas plugins — one frame pump, one
//! overlay, same pattern for every mini-program.

slint::include_modules!();

use std::cell::RefCell;

thread_local! {
    static APP: RefCell<Option<Demo>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&Demo) -> R) -> Option<R> {
    APP.with(|a| a.borrow().as_ref().map(f))
}

#[unsafe(no_mangle)]
pub extern "C" fn init(width: u32, height: u32, _dpr_x10: u32) -> i32 {
    // Headless Slint platform (software rasterizer) + embedded fonts.
    appsdk::gui::init_platform();

    let app = match Demo::new() {
        Ok(a) => a,
        Err(e) => {
            appsdk::log(&format!("x.gui-demo: Demo::new failed: {e}"));
            return 1;
        }
    };
    // Canvas size handed over by the host (logical px).
    app.window().set_size(slint::LogicalSize::new(width as f32, height as f32));

    APP.with(|a| *a.borrow_mut() = Some(app));
    // First frame: let the scene settle, then snapshot → host.
    appsdk::gui::advance_time(0);
    with_app(|app| appsdk::gui::commit_frame(app.window()));
    appsdk::log(&format!("x.gui-demo: init ok ({width}x{height})"));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn tick(dt_ms: i64) -> i32 {
    // Advance Slint's mocked clock (timers/animations), inject host input,
    // ship the rendered frame.
    appsdk::gui::advance_time(dt_ms.max(0) as u64);
    with_app(|app| {
        appsdk::gui::pump_input(app.window());
        appsdk::gui::commit_frame(app.window());
    });
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn destroy() -> i32 {
    appsdk::log("x.gui-demo: destroy");
    APP.with(|a| *a.borrow_mut() = None);
    0
}
