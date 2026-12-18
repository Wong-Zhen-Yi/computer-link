//! A retained ScreenCaptureKit stream, stopped when its pipeline is dropped.
use gstreamer::prelude::*;
use std::ffi::c_void;
use std::ptr::NonNull;

unsafe extern "C" {
    fn cl_audio_supported() -> bool;
    fn cl_audio_start(source: *mut c_void) -> *mut c_void;
    fn cl_audio_stop(capture: *mut c_void);
}

pub fn supported() -> bool {
    unsafe { cl_audio_supported() }
}

pub struct Capture(NonNull<c_void>);
// Only the owner may stop the stream. SCStream shutdown can run on any queue.
unsafe impl Send for Capture {}
impl Capture {
    pub fn start(element: gstreamer::Element) -> anyhow::Result<Self> {
        let src = element
            .downcast::<gstreamer_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("invalid desktop audio source"))?;
        NonNull::new(unsafe{cl_audio_start(src.as_ptr().cast())}).map(Self)
            .ok_or_else(||anyhow::anyhow!("ScreenCaptureKit audio unavailable. Check Screen & System Audio Recording permission"))
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        unsafe { cl_audio_stop(self.0.as_ptr()) }
    }
}
