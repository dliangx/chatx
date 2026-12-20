//! Fallback for iOS / Android: screen capture is done in the native shell
//! (ReplayKit / Broadcast extension on iOS, MediaProjection on Android) and
//! delivered through the bridge C-ABI (`screen::bridge::screen_frame_in`),
//! which funnels into the SAME consumer slot the desktop crate feeds.
//!
//! This `Screen` therefore reports "unsupported / handled natively" — the app
//! should not call `start()` on mobile; it only needs to install the sink via
//! the bridge.

/// A no-op screen handle. `start()` errors out with a platform hint.
#[derive(Default)]
pub struct Screen {
    running: bool,
}

impl Screen {
    pub fn new() -> Self {
        Screen { running: false }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn set_sink<F: Fn(Vec<u8>, u32, u32) + Send + 'static>(&self, sink: F) {
        let _ = sink;
    }

    pub fn start(&mut self) -> Result<(), String> {
        Err("Screen sharing on this platform is provided by native capture (iOS ReplayKit / Android MediaProjection)".to_string())
    }

    pub fn stop(&mut self) {
        self.running = false;
    }
}

/// One-shot capture is not available on mobile shells (screen capture happens
/// natively and funnels through the bridge; wiring it into the assistant is a
/// separate effort). The error guides the model/user.
pub fn capture_one_shot(_select: Option<&str>) -> Result<Capture, String> {
    Err("one-shot screenshot is a desktop capability (mobile screen capture runs natively in the shell)".to_string())
}

/// Mirror of the desktop [`Capture`] so callers can code against one type.
pub struct Capture {
    /// PNG file bytes (always empty on mobile — see [`capture_one_shot`]).
    pub png: Vec<u8>,
    /// Physical pixel width (0 on mobile).
    pub width: u32,
    /// Physical pixel height (0 on mobile).
    pub height: u32,
}

