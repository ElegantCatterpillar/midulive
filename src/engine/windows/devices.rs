//! Screens, windows, cameras and microphones. Screens and windows come from
//! Windows.Graphics.Capture; cameras, microphones and system audio are not
//! available yet.
//! TODO(windows): Media Foundation for cameras, WASAPI for microphones and system audio.

use crate::config::VideoSettings;
use crate::engine::audio::AudioInput;
use crate::engine::capture::{DisplayRef, FrameSlot};
use platform::capture::{Session, Target};
use platform::cv::formats::kCVPixelFormatType_32BGRA;
use platform::cv::{ColorMatrix, PixelBufferMut};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
    let displays = platform::capture::displays()
        .into_iter()
        .map(|d| DisplayInfo {
            id: d.id,
            uuid: d.name,
            width: d.width,
            height: d.height,
        })
        .collect();
    let windows = platform::capture::windows()
        .into_iter()
        .map(|w| WindowInfo {
            id: w.id,
            title: w.title,
            app: w.app,
            width: w.width,
            height: w.height,
        })
        .collect();
    ShareableContent { displays, windows }
}

pub fn display_names() -> HashMap<u32, String> {
    HashMap::new()
}

pub fn main_display_id() -> u32 {
    platform::capture::displays()
        .into_iter()
        .find(|d| d.primary)
        .map_or(0, |d| d.id)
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
    Display {
        display: DisplayRef,
        cursor: bool,
    },
    Window(u32),
    /// System audio only.
    SystemAudio,
}

/// Captures on its own thread until dropped.
pub struct ScreenCapture {
    cancelled: Arc<AtomicBool>,
}

impl ScreenCapture {
    pub fn start(
        target: ScreenTarget,
        slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        video: &VideoSettings,
        active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        if audio.is_some() || matches!(target, ScreenTarget::SystemAudio) {
            log::warn!("System audio is not supported on Windows yet");
        }
        let (cursor, target) = match target {
            ScreenTarget::Display { display, cursor } => (cursor, Some(Wanted::Display(display))),
            ScreenTarget::Window(id) => (false, Some(Wanted::Window(id))),
            ScreenTarget::SystemAudio => (false, None),
        };
        if let (Some(slot), Some(target)) = (slot, target) {
            let frame_interval = Duration::from_secs_f64(1.0 / video.fps.max(1) as f64);
            let flag = cancelled.clone();
            let spawned = std::thread::Builder::new()
                .name("midulive-capture".into())
                .spawn(move || run(target, cursor, slot, frame_interval, active, flag));
            if let Err(e) = spawned {
                log::error!("Could not start the capture thread: {e}");
            }
        }
        Self { cancelled }
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

enum Wanted {
    Display(DisplayRef),
    Window(u32),
}

impl Wanted {
    fn resolve(&self) -> Option<Target> {
        match self {
            Wanted::Display(display) => {
                let displays = platform::capture::displays();
                let name_of = |id: u32| {
                    displays
                        .iter()
                        .find(|d| d.id == id)
                        .map(|d| d.name.clone())
                        .unwrap_or_default()
                };
                let id = display.resolve(displays.iter().map(|d| d.id), name_of)?;
                displays
                    .iter()
                    .find(|d| d.id == id)
                    .map(|d| Target::Display(d.name.clone()))
            }
            Wanted::Window(id) => Some(Target::Window(*id)),
        }
    }
}

/// Without a consumer one frame a second keeps the source warm.
const IDLE_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

fn run(
    wanted: Wanted,
    cursor: bool,
    slot: Arc<FrameSlot>,
    frame_interval: Duration,
    active: Option<Arc<AtomicBool>>,
    cancelled: Arc<AtomicBool>,
) {
    let mut warned = false;
    while !cancelled.load(Ordering::Relaxed) {
        let opened = wanted
            .resolve()
            .ok_or_else(|| "target not found".to_string())
            .and_then(|t| Session::open(&t, cursor));
        let mut session = match opened {
            Ok(session) => {
                warned = false;
                session
            }
            Err(e) => {
                if !warned {
                    log::warn!("Screen capture could not start, retrying: {e}");
                    warned = true;
                }
                sleep_unless(&cancelled, RETRY_INTERVAL);
                continue;
            }
        };
        while !cancelled.load(Ordering::Relaxed) && !session.is_closed() {
            let started = Instant::now();
            if let Err(e) = session.next_frame(|frame| deliver(&slot, frame)) {
                log::warn!("Screen capture failed, reopening: {e}");
                break;
            }
            let busy = active.as_ref().is_none_or(|a| a.load(Ordering::Relaxed));
            let interval = if busy { frame_interval } else { IDLE_INTERVAL };
            sleep_unless(&cancelled, interval.saturating_sub(started.elapsed()));
        }
    }
}

fn deliver(slot: &FrameSlot, frame: platform::capture::Frame<'_>) {
    let Some(mut buf) = PixelBufferMut::new(
        frame.width,
        frame.height,
        kCVPixelFormatType_32BGRA,
        ColorMatrix::Bt709,
    ) else {
        return;
    };
    {
        let Some(mut lock) = buf.lock() else { return };
        let Some(plane) = lock.plane_mut(0) else {
            return;
        };
        let row = frame.width as usize * 4;
        for (y, dst) in plane
            .data
            .chunks_exact_mut(plane.stride)
            .take(frame.height as usize)
            .enumerate()
        {
            let src = &frame.data[y * frame.stride..y * frame.stride + row];
            dst[..row].copy_from_slice(src);
        }
    }
    slot.schedule(Instant::now(), buf.into_shared());
}

/// Sleeps in short steps so a cancelled capture stops quickly.
fn sleep_unless(cancelled: &AtomicBool, total: Duration) {
    let deadline = Instant::now() + total;
    while !cancelled.load(Ordering::Relaxed) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

pub struct AvCapture {
    video: bool,
}

impl AvCapture {
    pub fn camera(
        device_id: &str,
        _slot: Arc<FrameSlot>,
        _canvas: (u32, u32),
        _active: Arc<AtomicBool>,
    ) -> Self {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_the_main_display() {
        let content = list_shareable();
        let main = main_display_id();
        assert!(
            content
                .displays
                .iter()
                .any(|d| d.id == main && d.width > 0 && !d.uuid.is_empty()),
            "{content:?}"
        );
    }

    #[test]
    fn screen_capture_delivers_frames_to_the_slot() {
        let main = list_shareable()
            .displays
            .into_iter()
            .find(|d| d.id == main_display_id())
            .expect("main display");
        let slot = Arc::new(FrameSlot::default());
        let target = ScreenTarget::Display {
            display: DisplayRef::of(main.id, Some(&main.uuid)),
            cursor: false,
        };
        let capture = ScreenCapture::start(
            target,
            Some(slot.clone()),
            None,
            &VideoSettings::default(),
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut frame = None;
        while frame.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            slot.present_through(Instant::now());
            frame = slot.get();
        }
        drop(capture);
        let frame = frame.expect("a frame within 5 s");
        assert_eq!(
            (frame.width() as u32, frame.height() as u32),
            (main.width, main.height)
        );
    }
}
