//! Video file source. Not available on Windows yet: the player keeps its
//! control (audio input, looping) but never publishes frames.
//! TODO(windows): Media Foundation source reader.

use crate::engine::audio::AudioInput;
use crate::engine::capture::FrameSlot;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Settings that change without restarting playback.
pub struct VideoControl {
    pub audio: Arc<AudioInput>,
    pub looping: AtomicBool,
}

impl Default for VideoControl {
    fn default() -> Self {
        Self { audio: Arc::new(AudioInput::default()), looping: AtomicBool::new(true) }
    }
}

/// Plays while it exists.
pub struct VideoPlayer {
    control: Arc<VideoControl>,
}

impl VideoPlayer {
    pub fn start(path: &str, _slot: Arc<FrameSlot>, control: Arc<VideoControl>, _active: Arc<AtomicBool>, _fps: u32) -> Self {
        log::warn!("Video sources are not supported on Windows yet: {path}");
        Self { control }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.control.audio.clear();
    }
}
