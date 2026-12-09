//! Browser source. Not available on Windows yet: the capture exists but never
//! publishes frames.
//! TODO(windows): WebView2 offscreen capture.

use crate::config::BrowserSource;
use crate::engine::capture::FrameSlot;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub struct BrowserCapture {
    _private: (),
}

impl BrowserCapture {
    pub fn start(source: &BrowserSource, _slot: Arc<FrameSlot>, _active: Arc<AtomicBool>) -> Self {
        // The URL is not logged: overlay URLs often carry an access token.
        let _ = source;
        log::warn!("Browser sources are not supported on Windows yet");
        Self { _private: () }
    }
}
