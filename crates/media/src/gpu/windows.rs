//! Windows H.264 codec backend — **Media Foundation** (hardware / GPU)
//! decode + encode, with a guaranteed [openh264] software fallback.
//!
//! Media Foundation is the standard GPU video API on Windows, supporting
//! Intel iGPU, AMD, and NVIDIA hardware encode/decode.
//!
//! **Decode** uses the MF H.264 decoder MFT:
//!   Annex-B NALs in → NV12 out → RGBA8888 (via [`nv12_to_rgba`]).
//!
//! **Encode** uses the MF H.264 encoder MFT:
//!   RGBA8888 in → NV12 (via [`rgba_to_nv12`]) → Annex-B NALs out.
//!
//! **Robustness:** the MF path is *opportunistic*. The moment a native call
//! fails (no hardware codec, driver bug, …) we permanently switch to
//! [openh264]. So a call always works — GPU when available, CPU otherwise.

use crate::encoder::{prepare_rgba, H264Encoder, OpenH264Encoder};
use crate::gpu::nv12::{nv12_size, nv12_to_rgba, rgba_to_nv12};
use crate::{H264Decoder, OpenH264Decoder};
use crate::error::Error;

use std::mem::ManuallyDrop;

use windows::core::{GUID, IUnknown};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

// ── COM / MF init (once per process) ───────────────────────────────────────

static MF_INIT: std::sync::Once = std::sync::Once::new();

fn mf_init() {
    MF_INIT.call_once(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    });
}

// ── Send wrapper for COM interfaces ────────────────────────────────────────
// COM interfaces are not `Send` by default (raw pointers). With
// `COINIT_MULTITHREADED` they are thread-safe, so we wrap them.

struct SendMft(IMFTransform);
unsafe impl Send for SendMft {}

impl SendMft {
    fn as_ref(&self) -> &IMFTransform {
        &self.0
    }
}

// ── H.264 **decode** (Media Foundation, GPU) ───────────────────────────────

const CLSID_H264_DEC: GUID = GUID {
    data1: 0x62BE_9DA4,
    data2: 0xAD08,
    data3: 0x40FF,
    data4: [0xB0, 0xC3, 0x8A, 0x43, 0xB2, 0x78, 0xBE, 0x03],
};

pub struct WinH264Decoder {
    mft: Option<SendMft>,
    native_dead: bool,
    fallback: OpenH264Decoder,
    scratch_nv12: Vec<u8>,
    scratch_rgba: Vec<u8>,
}

impl WinH264Decoder {
    pub fn new() -> Result<Self, String> {
        mf_init();
        let fallback = OpenH264Decoder::new().map_err(|e| e.to_string())?;

        let mft = unsafe {
            CoCreateInstance::<Option<&IUnknown>, IMFTransform>(&CLSID_H264_DEC, None, CLSCTX_INPROC_SERVER)
                .ok()
                .map(SendMft)
        };

        match mft {
            Some(mft) => {
                if let Err(e) = Self::configure_decoder(&mft.0) {
                    tracing::warn!("[media] MF decoder configure failed ({e}) — using openh264");
                    return Ok(Self {
                        mft: None,
                        native_dead: true,
                        fallback,
                        scratch_nv12: Vec::new(),
                        scratch_rgba: Vec::new(),
                    });
                }
                tracing::debug!("[media] H.264 decoder: Media Foundation (GPU, Windows)");
                Ok(Self {
                    mft: Some(mft),
                    native_dead: false,
                    fallback,
                    scratch_nv12: Vec::new(),
                    scratch_rgba: Vec::new(),
                })
            }
            None => {
                tracing::warn!("[media] MF H.264 decoder unavailable — using openh264 (software)");
                Ok(Self {
                    mft: None,
                    native_dead: true,
                    fallback,
                    scratch_nv12: Vec::new(),
                    scratch_rgba: Vec::new(),
                })
            }
        }
    }

    fn configure_decoder(mft: &IMFTransform) -> Result<(), Error> {
        // SAFETY: all COM/MF calls below are guarded by `mf_init()` having run
        // (COM + MF startup) and `mft` being a valid, live transform.
        unsafe {
            let in_type =
                MFCreateMediaType().map_err(|e| Error::other(format!("MFCreateMediaType: {e}")))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| Error::other(format!("SetGUID major: {e}")))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| Error::other(format!("SetGUID subtype: {e}")))?;
            let _ = in_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1);
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| Error::other(format!("SetInputType: {e}")))?;

            let out_type =
                MFCreateMediaType().map_err(|e| Error::other(format!("MFCreateMediaType: {e}")))?;
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| Error::other(format!("SetGUID major: {e}")))?;
            out_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| Error::other(format!("SetGUID subtype: {e}")))?;
            let _ = out_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1);
            mft.SetOutputType(0, &out_type, 0)
                .map_err(|e| Error::other(format!("SetOutputType: {e}")))?;

            Ok(())
        }
    }

    fn decode_frame(&mut self, annexb: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
        let mft = self.mft.as_ref()?.as_ref();
        unsafe {
            let buf = MFCreateMemoryBuffer(annexb.len() as u32).ok()?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut _len = 0u32;
            let mut _cur = 0u32;
            buf.Lock(&mut ptr, Some(std::ptr::addr_of_mut!(_len)), Some(std::ptr::addr_of_mut!(_cur))).ok()?;
            std::ptr::copy_nonoverlapping(annexb.as_ptr(), ptr, annexb.len());
            buf.SetCurrentLength(annexb.len() as u32).ok()?;
            buf.Unlock().ok()?;

            let sample = MFCreateSample().ok()?;
            sample.AddBuffer(&buf).ok()?;
            mft.ProcessInput(0, &sample, 0).ok()?;

            let mut out_data = MFT_OUTPUT_DATA_BUFFER::default();
            let mut status = 0u32;
            let out_bufs =
                std::slice::from_raw_parts_mut(std::ptr::addr_of_mut!(out_data), 1);
            if mft.ProcessOutput(0, out_bufs, &mut status).is_err() {
                return None;
            }
            let out_sample = ManuallyDrop::into_inner(out_data.pSample)?;
            let out_buf = out_sample.GetBufferByIndex(0).ok()?;

            let mut out_ptr: *mut u8 = std::ptr::null_mut();
            let mut _out_len = 0u32;
            let mut out_cur = 0u32;
            out_buf.Lock(&mut out_ptr, Some(std::ptr::addr_of_mut!(_out_len)), Some(std::ptr::addr_of_mut!(out_cur))).ok()?;

            let out_type = mft.GetOutputCurrentType(0).ok()?;
            let frame_size = out_type.GetUINT64(&MF_MT_FRAME_SIZE).ok()?;
            let w = (frame_size >> 32) as u32;
            let h = (frame_size & 0xFFFF_FFFF) as u32;
            if w == 0 || h == 0 {
                out_buf.Unlock().ok();
                return None;
            }

            let nv12_len = out_cur as usize;
            if self.scratch_nv12.len() < nv12_len {
                self.scratch_nv12.resize(nv12_len, 0);
            }
            std::ptr::copy_nonoverlapping(out_ptr, self.scratch_nv12.as_mut_ptr(), nv12_len);
            out_buf.Unlock().ok()?;

            let rgba_len = (w as usize) * (h as usize) * 4;
            if self.scratch_rgba.len() < rgba_len {
                self.scratch_rgba.resize(rgba_len, 0);
            }
            nv12_to_rgba(&self.scratch_nv12[..nv12_len], w, h, &mut self.scratch_rgba);

            Some((self.scratch_rgba[..rgba_len].to_vec(), w, h))
        }
    }
}

impl H264Decoder for WinH264Decoder {
    fn feed(&mut self, annexb: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
        if annexb.is_empty() {
            return None;
        }
        if self.native_dead {
            return self.fallback.feed(annexb).or_else(|| self.fallback.drain());
        }
        match self.decode_frame(annexb) {
            Some(r) => Some(r),
            None => {
                tracing::warn!("[media] MF decode failed — switching to openh264");
                self.native_dead = true;
                self.mft = None;
                self.fallback.feed(annexb).or_else(|| self.fallback.drain())
            }
        }
    }

    fn drain(&mut self) -> Option<(Vec<u8>, u32, u32)> {
        if self.native_dead {
            return self.fallback.drain();
        }
        None
    }

    fn close(&mut self) {
        self.mft = None;
        self.native_dead = true;
    }
}

impl Drop for WinH264Decoder {
    fn drop(&mut self) {
        self.close();
    }
}

// ── H.264 **encode** (Media Foundation, GPU) ───────────────────────────────

const CLSID_H264_ENC: GUID = GUID {
    data1: 0x2DB6_D5A8,
    data2: 0xB046,
    data3: 0x484C,
    data4: [0xBD, 0x9F, 0x24, 0x09, 0x91, 0x49, 0xB5, 0xD4],
};

pub struct WinH264Encoder {
    mft: Option<SendMft>,
    native_dead: bool,
    fallback: Option<OpenH264Encoder>,
    bitrate_bps: u32,
    max_w: u32,
    scratch_nv12: Vec<u8>,
}

impl WinH264Encoder {
    pub fn new(bitrate_bps: u32, max_w: u32) -> Result<Self, Error> {
        mf_init();
        let sw = OpenH264Encoder::with_cfg(bitrate_bps, max_w)?;

        let mft = unsafe {
            CoCreateInstance::<Option<&IUnknown>, IMFTransform>(&CLSID_H264_ENC, None, CLSCTX_INPROC_SERVER)
                .ok()
                .map(SendMft)
        };

        match mft {
            Some(mft) => {
                if let Err(e) = Self::configure_encoder(&mft.0) {
                    tracing::warn!("[media] MF encoder configure failed ({e}) — using openh264");
                    return Ok(Self {
                        mft: None,
                        native_dead: true,
                        fallback: Some(sw),
                        bitrate_bps,
                        max_w,
                        scratch_nv12: Vec::new(),
                    });
                }
                tracing::debug!("[media] H.264 encoder: Media Foundation (GPU, Windows)");
                Ok(Self {
                    mft: Some(mft),
                    native_dead: false,
                    fallback: Some(sw),
                    bitrate_bps,
                    max_w,
                    scratch_nv12: Vec::new(),
                })
            }
            None => {
                tracing::warn!("[media] MF H.264 encoder unavailable — using openh264 (software)");
                Ok(Self {
                    mft: None,
                    native_dead: true,
                    fallback: Some(sw),
                    bitrate_bps,
                    max_w,
                    scratch_nv12: Vec::new(),
                })
            }
        }
    }

    fn configure_encoder(mft: &IMFTransform) -> Result<(), Error> {
        // SAFETY: all COM/MF calls below are guarded by `mf_init()` having run
        // (COM + MF startup) and `mft` being a valid, live transform.
        unsafe {
            let in_type =
                MFCreateMediaType().map_err(|e| Error::other(format!("MFCreateMediaType: {e}")))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| Error::other(format!("SetGUID major: {e}")))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| Error::other(format!("SetGUID subtype: {e}")))?;
            let _ = in_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1);
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| Error::other(format!("SetInputType: {e}")))?;

            let out_type =
                MFCreateMediaType().map_err(|e| Error::other(format!("MFCreateMediaType: {e}")))?;
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| Error::other(format!("SetGUID major: {e}")))?;
            out_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| Error::other(format!("SetGUID subtype: {e}")))?;
            let _ = out_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1);
            mft.SetOutputType(0, &out_type, 0)
                .map_err(|e| Error::other(format!("SetOutputType: {e}")))?;

            Ok(())
        }
    }

    fn encode_frame(&mut self, rgba: &[u8], w: u32, h: u32) -> Option<()> {
        let mft = self.mft.as_ref()?.as_ref();
        unsafe {
            let nv12_len = nv12_size(w, h);
            if self.scratch_nv12.len() < nv12_len {
                self.scratch_nv12.resize(nv12_len, 0);
            }
            rgba_to_nv12(rgba, w, h, &mut self.scratch_nv12);

            let buf = MFCreateMemoryBuffer(nv12_len as u32).ok()?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut _len = 0u32;
            let mut _cur = 0u32;
            buf.Lock(&mut ptr, Some(std::ptr::addr_of_mut!(_len)), Some(std::ptr::addr_of_mut!(_cur))).ok()?;
            std::ptr::copy_nonoverlapping(self.scratch_nv12.as_ptr(), ptr, nv12_len);
            buf.SetCurrentLength(nv12_len as u32).ok()?;
            buf.Unlock().ok()?;

            let sample = MFCreateSample().ok()?;
            sample.AddBuffer(&buf).ok()?;
            mft.ProcessInput(0, &sample, 0).ok()?;
        }
        Some(())
    }

    fn drain_annexb(&mut self) -> Option<Vec<u8>> {
        let mft = self.mft.as_ref()?.as_ref();
        unsafe {
            let mut out_data = MFT_OUTPUT_DATA_BUFFER::default();
            let mut status = 0u32;
            let out_bufs =
                std::slice::from_raw_parts_mut(std::ptr::addr_of_mut!(out_data), 1);
            mft.ProcessOutput(0, out_bufs, &mut status).ok()?;
            let out_sample = ManuallyDrop::into_inner(out_data.pSample)?;
            let out_buf = out_sample.GetBufferByIndex(0).ok()?;

            let mut out_ptr: *mut u8 = std::ptr::null_mut();
            let mut _out_len = 0u32;
            let mut out_cur = 0u32;
            out_buf.Lock(&mut out_ptr, Some(std::ptr::addr_of_mut!(_out_len)), Some(std::ptr::addr_of_mut!(out_cur))).ok()?;

            let data = std::slice::from_raw_parts(out_ptr, out_cur as usize).to_vec();
            out_buf.Unlock().ok()?;

            if data.is_empty() {
                None
            } else {
                Some(data)
            }
        }
    }
}

impl H264Encoder for WinH264Encoder {
    fn submit(&mut self, rgba: &[u8], w: u32, h: u32) -> bool {
        if rgba.is_empty() || w == 0 || h == 0 {
            return false;
        }
        if self.native_dead {
            return self.fallback.as_mut().map_or(false, |fb| fb.submit(rgba, w, h));
        }
        let (rgba, w, h) = prepare_rgba(rgba, w, h, self.max_w);
        if self.encode_frame(&rgba, w, h).is_some() {
            return true;
        }
        tracing::warn!("[media] MF encode failed — switching to openh264");
        self.native_dead = true;
        self.mft = None;
        self.fallback.as_mut().map_or(false, |fb| fb.submit(&rgba, w, h))
    }

    fn poll(&mut self) -> Option<Vec<u8>> {
        if self.native_dead {
            return self.fallback.as_mut()?.poll();
        }
        self.drain_annexb()
    }

    fn close(&mut self) {
        self.mft = None;
        self.native_dead = true;
    }
}

impl Drop for WinH264Encoder {
    fn drop(&mut self) {
        self.close();
    }
}
