//! Screens, windows, cameras and microphones. Not available on Windows yet:
//! the lists are empty and captures never deliver frames or audio.
//! TODO(windows): Windows.Graphics.Capture for screens and windows,
//! Media Foundation for cameras, WASAPI for microphones and system audio.

use crate::config::VideoSettings;
use crate::engine::audio::AudioInput;
use crate::engine::capture::{DisplayRef, FrameSlot};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Windows has no screen-recording permission to ask for.
pub fn screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

pub fn list_shareable() -> ShareableContent {
    ShareableContent::default()
}

pub fn display_names() -> HashMap<u32, String> {
    HashMap::new()
}

pub fn main_display_id() -> u32 {
    0
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    Vec::new()
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    Vec::new()
}

pub fn default_microphone() -> Option<DeviceInfo> {
    None
}

/// Device names come from the system on Windows; ids carry no readable name.
pub fn name_from_unique_id(_id: &str) -> Option<String> {
    None
}

#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display { display: DisplayRef, cursor: bool },
    Window(u32),
    /// System audio only.
    SystemAudio,
}

pub struct ScreenCapture {
    _private: (),
}

impl ScreenCapture {
    pub fn start(
        target: ScreenTarget,
        _slot: Option<Arc<FrameSlot>>,
        _audio: Option<Arc<AudioInput>>,
        _video: &VideoSettings,
        _active: Option<Arc<AtomicBool>>,
    ) -> Self {
        log::warn!("Screen capture is not supported on Windows yet: {target:?}");
        Self { _private: () }
    }
}

pub struct AvCapture {
    video: bool,
}

impl AvCapture {
    pub fn camera(device_id: &str, _slot: Arc<FrameSlot>, _canvas: (u32, u32), _active: Arc<AtomicBool>) -> Self {
        log::warn!("Cameras are not supported on Windows yet: {device_id}");
        Self { video: true }
    }

    pub fn microphone(_device_id: Option<&str>, _input: Arc<AudioInput>) -> Self {
        log::warn!("Microphones are not supported on Windows yet");
        Self { video: false }
    }

    /// Nothing is ever opened, so there is nothing to reopen.
    pub fn needs_restart(&self, _follow_default: bool) -> bool {
        false
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}
