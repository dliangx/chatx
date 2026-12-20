//! Desktop screen-capture streaming on top of [`xcap`].
//!
//! - macOS       — ScreenCaptureKit / `AVCaptureScreenInput` + `CGDisplayStream`
//!   (xcap handles the entitlement / TCC prompt automatically)
//! - Windows     — Windows Graphics Capture
//! - Linux       — PipeWire / Wayland / X11 (xcap picks the backend)
//!
//! Frames are delivered to a sink installed via [`Screen::set_sink`] as
//! **RGBA8888** (`width * height * 4` bytes), which is the exact convention the
//! bridge's `sinks::screen` consumer and the mobile shells (`bridge_screen_frame_in`)
//! use. So the app registers ONE handler and both the desktop `screen` crate
//! (this file) and the native iOS/Android shunts funnel into it.
//!
//! iOS / Android do NOT compile this file — those platforms capture in the
//! native shell (ReplayKit / MediaProjection) and deliver through the bridge
//! C-ABI. See `fallback.rs`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, OnceLock};

use xcap::{Monitor, VideoRecorder};

/// Global sink. `bytes` is a freshly-allocated RGBA8888 buffer (`len == w*h*4`);
/// `w` / `h` are physical pixels. Called on the capture pump thread.
type FrameSink = Box<dyn Fn(Vec<u8>, u32, u32) + Send + 'static>;
static SINK: OnceLock<Mutex<Option<FrameSink>>> = OnceLock::new();

fn notify(bytes: Vec<u8>, w: u32, h: u32) {
    if let Some(slot) = SINK.get() {
        if let Ok(g) = slot.lock() {
            if let Some(cb) = g.as_ref() {
                cb(bytes, w, h);
            }
        }
    }
}

/// A desktop screen-capture session.
pub struct Screen {
    running: Arc<AtomicBool>,
    recorder: Option<VideoRecorder>,
    pump: Option<std::thread::JoinHandle<()>>,
}

impl Default for Screen {
    fn default() -> Self {
        Self::new()
    }
}

impl Screen {
    pub fn new() -> Self {
        Screen {
            running: Arc::new(AtomicBool::new(false)),
            recorder: None,
            pump: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Install the frame sink. Can be called any time; the next frame uses the
    /// newest closure. Frames are RGBA8888.
    pub fn set_sink<F: Fn(Vec<u8>, u32, u32) + Send + 'static>(&self, sink: F) {
        if let Some(slot) = SINK.get() {
            if let Ok(mut g) = slot.lock() {
                *g = Some(Box::new(sink));
            }
        } else {
            let _ = SINK.set(Mutex::new(Some(Box::new(sink))));
        }
    }

    /// Start streaming the primary display into the installed sink.
    /// Idempotent.
    pub fn start(&mut self) -> Result<(), String> {
        if self.running.load(Ordering::SeqCst) {
            return Ok(());
        }
        let monitors = Monitor::all().map_err(|e| format!("List displays: {e}"))?;
        let Some(primary) = monitors
            .iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .or_else(|| monitors.first())
        else {
            return Err("No displays found".to_string());
        };
        let (w, h) = (
            primary
                .width()
                .map_err(|e| format!("Primary display width: {e}"))?,
            primary
                .height()
                .map_err(|e| format!("Primary display height: {e}"))?,
        );
        let (recorder, rx) = primary
            .video_recorder()
            .map_err(|e| format!("Create screen capture stream: {e}"))?;

        let pump = std::thread::Builder::new()
            .name("chatx.screen".into())
            .spawn(move || pump_frames(rx))
            .map_err(|e| format!("Start capture thread: {e}"))?;

        recorder
            .start()
            .map_err(|e| format!("Start screen capture: {e}"))?;

        self.recorder = Some(recorder);
        self.pump = Some(pump);
        self.running.store(true, Ordering::SeqCst);
        tracing::debug!("[screen] capture started {w}x{h}");
        Ok(())
    }

    /// Stop the stream and the pump thread; idempotent.
    pub fn stop(&mut self) {
        if !self.running.swap(false, Ordering::SeqCst) {
            return;
        }
        if let Some(r) = self.recorder.take() {
            let _ = r.stop();
        }
        if let Some(p) = self.pump.take() {
            let _ = p.join();
        }
        tracing::debug!("[screen] capture stopped");
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.stop();
    }
}

fn pump_frames(rx: Receiver<xcap::Frame>) {
    while let Ok(frame) = rx.recv() {
        let w = frame.width;
        let h = frame.height;
        let bytes = frame.raw;
        // The pump thread owns the buffer; hand ownership to the sink.
        // `notify` may synchronously do non-trivial work (webrtc encode) — that
        // is the consumer's problem, not the capture loop's.
        notify(bytes, w, h);
    }
    // Receiver closed → recorder stopped; exit.
}

// ── One-shot capture (the AI assistant's `screenshot` tool) ────────────────

/// A single captured frame, PNG-encoded (RGBA source → 8-bit RGBA PNG).
pub struct Capture {
    /// PNG file bytes.
    pub png: Vec<u8>,
    /// Physical pixel width.
    pub width: u32,
    /// Physical pixel height.
    pub height: u32,
}

/// Capture ONE frame of a display as a PNG. Independent of the streaming
/// [`Screen`] (and its global sink — a call in progress is untouched): this
/// opens its own xcap recorder, grabs the first frame and stops it.
///
/// `select`: `None` = the primary display; a numeric string = the index into
/// [`Monitor::all`]; anything else = a case-insensitive name/friendly-name
/// substring.
///
/// Errors carry an actionable message for the TCC-denied case (macOS Screen
/// Recording): either no frame arrives within 10 s, or the frame is all-black.
pub fn capture_one_shot(select: Option<&str>) -> Result<Capture, String> {
    let monitors = Monitor::all().map_err(|e| format!("list displays: {e}"))?;
    let monitor = select_monitor(&monitors, select)?;
    let (recorder, rx) = monitor
        .video_recorder()
        .map_err(|e| format!("create screen capture stream: {e}"))?;
    recorder
        .start()
        .map_err(|e| format!("start screen capture: {e}"))?;
    // First frame, bounded wait. A denied Screen Recording permission shows up
    // here (no frames) or as an all-black frame below.
    let frame = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .map_err(|_| {
            "screen capture timed out waiting for the first frame — grant Screen \
             Recording permission (System Settings → Privacy & Security → Screen \
             Recording) and try again"
                .to_string()
        })?;
    let _ = recorder.stop();

    let (w, h) = (frame.width, frame.height);
    if frame.raw.len() != (w as usize) * (h as usize) * 4 {
        return Err(format!(
            "unexpected capture frame: {w}x{h} but {} bytes (expected RGBA8888)",
            frame.raw.len()
        ));
    }
    if frame.raw.iter().all(|&b| b == 0) {
        return Err(
            "screen capture produced an all-black frame — the display may be off, or \
             Screen Recording permission was denied (System Settings → Privacy & \
             Security → Screen Recording)"
                .to_string(),
        );
    }
    let png = encode_png_rgba(&frame.raw, w, h)?;
    tracing::debug!("[screen] one-shot capture {w}x{h} ({} png bytes)", png.len());
    Ok(Capture {
        png,
        width: w,
        height: h,
    })
}

/// Pick the monitor to capture (see [`capture_one_shot`]'s `select`).
fn select_monitor(monitors: &[xcap::Monitor], select: Option<&str>) -> Result<xcap::Monitor, String> {
    let Some(s) = select.map(str::trim).filter(|s| !s.is_empty()) else {
        return monitors
            .iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .or_else(|| monitors.first())
            .cloned()
            .ok_or_else(|| "no displays found".to_string());
    };
    if !monitors.is_empty() {
        if let Ok(idx) = s.parse::<usize>() {
            return monitors
                .get(idx)
                .cloned()
                .ok_or_else(|| format!("display index {idx} out of range ({} displays)", monitors.len()));
        }
    }
    let needle = s.to_lowercase();
    monitors
        .iter()
        .find(|m| {
            m.name()
                .map(|n| n.to_lowercase().contains(&needle))
                .unwrap_or(false)
                || m.friendly_name()
                    .map(|n| n.to_lowercase().contains(&needle))
                    .unwrap_or(false)
        })
        .cloned()
        .ok_or_else(|| format!("no display matching {s:?}"))
}

/// Encode RGBA8888 pixels as an 8-bit RGBA PNG.
fn encode_png_rgba(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let mut buf: Vec<u8> = Vec::new();
    let mut enc = png::Encoder::new(&mut buf, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
    writer
        .write_image_data(rgba)
        .map_err(|e| format!("png image data: {e}"))?;
    writer.finish().map_err(|e| format!("png finish: {e}"))?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_png_rgba_roundtrips() {
        // 2x1 RGBA: red, blue.
        let rgba = [255u8, 0, 0, 255, 0, 0, 255, 255];
        let png_bytes = encode_png_rgba(&rgba, 2, 1).unwrap();
        assert_eq!(&png_bytes[0..8], &[137, 80, 78, 71, 13, 10, 26, 10], "PNG signature");
        // Decode it back and verify the pixels.
        let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut out = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut out).unwrap();
        assert_eq!(info.width, 2);
        assert_eq!(info.height, 1);
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(&out[0..8], &rgba[..]);
    }

    #[test]
    fn select_monitor_primary_and_index() {
        // No monitors → primary selection errors clearly.
        let none: Vec<xcap::Monitor> = Vec::new();
        assert!(select_monitor(&none, None).is_err());
        assert!(select_monitor(&none, Some("0")).is_err());
    }
}

