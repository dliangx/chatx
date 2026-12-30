//! GUI mini-program support (route B): run a **real Slint UI headlessly inside
//! the plugin's wasm** and ship frames to the host over the existing `x_` ABI.
//!
//! Enabled with the `slint` feature. The plugin compiles its own `.slint` at
//! build time (its `build.rs` runs `slint-build`); at runtime this module:
//!
//! * installs `i-slint-backend-testing` as the Slint **platform** — its windows
//!   are headless, and with `renderer_name: "software"` they embed a real
//!   software rasterizer, so `Window::take_snapshot()` yields pixels;
//! * maps host input events (`EV_TOUCH_*` / `EV_KEY_*`) onto the public
//!   `Window::dispatch_event` path (the documented way for a custom backend to
//!   forward user input);
//! * advances Slint's mocked clock once per host `tick`, so timers and
//!   animations stay in sync with the host's frame cadence;
//! * snapshots the window and commits the RGBA8 buffer via `x_frame_commit` —
//!   the host side is unchanged from canvas plugins.
//!
//! Version coupling: `slint`, `i-slint-backend-testing` and `i-slint-core` are
//! pinned to the same exact version (=1.18.1) so one `i-slint-core` is shared.

use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};

/// Install the headless Slint platform + embedded fonts. Call once from the
/// plugin's `init`, before creating any component.
pub fn init_platform() {
    let backend = TestingBackend::new(TestingBackendOptions {
        mock_time: true,
        threading: false,
        // Embed a real software rasterizer so `Window::take_snapshot` works.
        renderer_name: Some("software".into()),
        ..Default::default()
    });
    slint::platform::set_platform(Box::new(backend)).expect("slint platform already set");
    // Embedded font collection (Latin) so the software renderer has glyphs.
    // CJK: bundle a subset font and register it here (follow-up).
    i_slint_backend_testing::configure_test_fonts();
}

/// Advance Slint's mocked clock by `dt_ms` (drives timers, animations and
/// change handlers). Call once per host `tick`.
pub fn advance_time(dt_ms: u64) {
    i_slint_backend_testing::testing_backend::mock_elapsed_time(dt_ms);
}

/// Drain the host input queue and forward each event into the Slint scene via
/// the public `dispatch_event` path. Positions are canvas px == logical px
/// (the host overlay sends logical coordinates 1:1).
pub fn pump_input(window: &slint::Window) {
    use i_slint_core::items::PointerEventButton;
    use slint::platform::WindowEvent;

    while let Some(ev) = crate::poll_input() {
        let pos = slint::LogicalPosition::new(ev.x as f32, ev.y as f32);
        let event = match ev.kind {
            crate::EV_TOUCH_DOWN => WindowEvent::PointerPressed {
                position: pos,
                button: PointerEventButton::Left,
            },
            crate::EV_TOUCH_UP => WindowEvent::PointerReleased {
                position: pos,
                button: PointerEventButton::Left,
            },
            crate::EV_TOUCH_MOVE => WindowEvent::PointerMoved { position: pos },
            crate::EV_KEY_DOWN => WindowEvent::KeyPressed { text: key_text(ev.code).into() },
            crate::EV_KEY_UP => WindowEvent::KeyReleased { text: key_text(ev.code).into() },
            crate::EV_RESIZE => {
                // x/y carry the new width/height in canvas px.
                window.set_size(slint::LogicalSize::new(ev.x as f32, ev.y as f32));
                continue;
            }
            _ => continue,
        };
        // dispatch_event_with_result: never panic across the wasm ABI.
        let _ = window.dispatch_event_with_result(event);
    }
}

/// Snapshot the window and commit it as a frame (`x_frame_commit`). The host
/// copies the bytes synchronously during the import call, so no extra copy here.
pub fn commit_frame(window: &slint::Window) {
    if let Ok(buf) = window.take_snapshot() {
        let w = buf.width();
        let h = buf.height();
        let bytes = buf.as_bytes();
        // Safety: the host copies the bytes synchronously during the import
        // call; the buffer outlives the call.
        unsafe {
            crate::x_frame_commit(bytes.as_ptr() as u32, w, h, w * 4);
        }
    }
}

/// Best-effort key code → printable text (the host currently only sends touch).
fn key_text(code: i32) -> String {
    char::from_u32(code as u32).map(|c| c.to_string()).unwrap_or_default()
}
