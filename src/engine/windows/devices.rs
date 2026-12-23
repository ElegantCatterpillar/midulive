//! Screens, windows, cameras and microphones. Screens and windows come from
//! Windows.Graphics.Capture; microphones and system audio from WASAPI; cameras
//! from the Media Foundation source reader.

use crate::config::VideoSettings;
use crate::engine::audio::AudioInput;
use crate::engine::capture::{DisplayRef, FrameSlot};
use platform::capture::{Session, Target};
use platform::cv::formats::kCVPixelFormatType_32BGRA;
use platform::cv::{ColorMatrix, PixelBufferMut};
use platform::wasapi::{self, Stream};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Windows has no screen-recording permission to ask for.
pub fn screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

/// Settings → General → "Hide notifications" is macOS only: Windows Graphics
/// Capture has no per-process filter for screen captures, so this does nothing.
pub fn set_hide_notifications(_on: bool) {}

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
    platform::camera::cameras()
        .into_iter()
        .map(|d| DeviceInfo {
            id: d.id,
            name: d.name,
        })
        .collect()
}

fn device_info(device: wasapi::Device) -> DeviceInfo {
    DeviceInfo {
        id: device.id,
        name: device.name,
    }
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    wasapi::microphones().into_iter().map(device_info).collect()
}

pub fn default_microphone() -> Option<DeviceInfo> {
    wasapi::default_microphone().map(device_info)
}

/// Endpoint ids carry no readable name; the name comes from the device itself.
pub fn name_from_unique_id(id: &str) -> Option<String> {
    wasapi::microphones()
        .into_iter()
        .find(|d| d.id == id)
        .map(|d| d.name)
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
        if let Some(input) = audio {
            let flag = cancelled.clone();
            let spawned = std::thread::Builder::new()
                .name("midulive-system-audio".into())
                .spawn(move || run_system_audio(input, flag));
            if let Err(e) = spawned {
                log::error!("Could not start the system audio thread: {e}");
            }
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
                if !session.limit_rate(capture_floor(frame_interval)) {
                    log::debug!("This Windows copies capture frames at the display refresh rate");
                }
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
        // A session that closes or fails right after opening must not reopen in a tight loop.
        sleep_unless(&cancelled, RETRY_INTERVAL);
    }
}

pub(super) fn deliver(slot: &FrameSlot, captured: platform::capture::Captured<'_>) {
    let frame = match captured {
        platform::capture::Captured::Gpu(buffer) => {
            slot.schedule(Instant::now(), buffer);
            return;
        }
        platform::capture::Captured::Cpu(frame) => frame,
    };
    let row = frame.width as usize * 4;
    let image = bgra_image(frame.width, frame.height, |data, stride| {
        for (y, dst) in data
            .chunks_exact_mut(stride)
            .take(frame.height as usize)
            .enumerate()
        {
            dst[..row].copy_from_slice(&frame.data[y * frame.stride..y * frame.stride + row]);
        }
        true
    });
    if let Some(image) = image {
        slot.schedule(Instant::now(), image);
    }
}

/// A BGRA pixel buffer filled by `fill(data, stride)`; `None` if it can't be
/// created or `fill` fails.
pub(super) fn bgra_image(
    width: u32,
    height: u32,
    fill: impl FnOnce(&mut [u8], usize) -> bool,
) -> Option<platform::cv::PixelBuffer> {
    let mut buf =
        PixelBufferMut::new(width, height, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709)?;
    {
        let mut lock = buf.lock()?;
        let plane = lock.plane_mut(0)?;
        if !fill(plane.data, plane.stride) {
            return None;
        }
    }
    Some(buf.into_shared())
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

/// System audio for as long as the capture lives, reopened after errors.
fn run_system_audio(input: Arc<AudioInput>, cancelled: Arc<AtomicBool>) {
    let mut warned = false;
    while !cancelled.load(Ordering::Relaxed) {
        let mut stream = match Stream::system() {
            Ok(stream) => stream,
            Err(e) => {
                if !warned {
                    log::warn!("System audio could not start, retrying: {e}");
                    warned = true;
                }
                sleep_unless(&cancelled, RETRY_INTERVAL);
                continue;
            }
        };
        let opened = Instant::now();
        let pumped = pump(&mut stream, &input, &cancelled, || {});
        if opened.elapsed() >= RETRY_INTERVAL {
            warned = false; // It worked for a while: warn again next time.
        }
        if let Err(e) = pumped {
            if !warned {
                log::warn!("System audio failed, reopening: {e}");
                warned = true;
            }
            sleep_unless(&cancelled, reopen_delay(opened.elapsed()));
        }
    }
}

/// How long to wait before reopening a stream that failed after running for
/// `ran`: at once after a long run (the default device changed), but a stream
/// that keeps failing right away is retried at `RETRY_INTERVAL`.
fn reopen_delay(ran: Duration) -> Duration {
    if ran < RETRY_INTERVAL {
        RETRY_INTERVAL
    } else {
        Duration::ZERO
    }
}

/// How often a stream is drained; WASAPI buffers 200 ms.
const AUDIO_POLL: Duration = Duration::from_millis(10);

/// Moves captured audio into `input` until cancelled or the device fails.
fn pump(
    stream: &mut Stream,
    input: &AudioInput,
    cancelled: &AtomicBool,
    mut seen: impl FnMut(),
) -> Result<(), String> {
    let mut samples = Vec::new();
    while !cancelled.load(Ordering::Relaxed) {
        std::thread::sleep(AUDIO_POLL);
        samples.clear();
        let _at = stream.read(&mut samples).map_err(|e| e.to_string())?;
        if !samples.is_empty() {
            // Workaround en feat/windows: el timestamp de WASAPI dispara
            // fades/descartes en InputBuffer::append y rompe el audio.
            //input.push_interleaved(&samples, wasapi::CHANNELS, at); 
            input.push_interleaved(&samples, wasapi::CHANNELS, None);
            seen();
        }
        if !stream.connected() {
            return Err("device disconnected".into());
        }
        if stream.default_moved() {
            return Err("the default output changed".into());
        }
    }
    Ok(())
}

/// How long after a failed open the microphone is tried again.
const REOPEN_AFTER: Duration = Duration::from_secs(3);
/// Without samples for this long, the capture counts as stuck and reopens.
const STALLED_AFTER: Duration = Duration::from_secs(3);

/// What the microphone thread shares with `needs_restart`.
#[derive(Default)]
struct MicState {
    /// Id of the open device; `None` while opening or after it stopped.
    opened: Mutex<Option<String>>,
    /// When opening failed or the stream stopped (ms since `epoch`), 0 if never.
    settled: AtomicU64,
    /// Last time samples arrived (ms since `epoch`).
    seen: AtomicU64,
}

pub struct AvCapture {
    video: bool,
    wanted: Option<String>,
    epoch: Instant,
    state: Arc<MicState>,
    cancelled: Arc<AtomicBool>,
}

impl AvCapture {
    pub fn camera(
        device_id: &str,
        slot: Arc<FrameSlot>,
        // Canvas height and frame rate, as on macOS.
        canvas: (u32, u32),
        active: Arc<AtomicBool>,
    ) -> Self {
        let capture = Self {
            video: true,
            wanted: Some(device_id.to_string()).filter(|s| !s.is_empty()),
            epoch: Instant::now(),
            state: Arc::default(),
            cancelled: Arc::default(),
        };
        let wanted = capture.wanted.clone();
        let cancelled = capture.cancelled.clone();
        let spawned = std::thread::Builder::new()
            .name("midulive-camera".into())
            .spawn(move || run_camera(wanted, canvas, slot, active, cancelled));
        if let Err(e) = spawned {
            log::error!("Could not start the camera thread: {e}");
        }
        capture
    }

    /// Opens `device_id`, or the default microphone when it is missing, on
    /// its own thread. `needs_restart` says when to open it again.
    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        let capture = Self {
            video: false,
            wanted: device_id.map(str::to_string),
            epoch: Instant::now(),
            state: Arc::default(),
            cancelled: Arc::default(),
        };
        let wanted = capture.wanted.clone();
        let state = capture.state.clone();
        let cancelled = capture.cancelled.clone();
        let epoch = capture.epoch;
        let spawned = std::thread::Builder::new()
            .name("midulive-mic".into())
            .spawn(move || run_mic(wanted, input, state, cancelled, epoch));
        if let Err(e) = spawned {
            log::error!("Could not start the microphone thread: {e}");
            capture.state.settled.store(1, Ordering::Relaxed);
        }
        capture
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Same rules as macOS: reopen after a failed open once a device exists,
    /// when the device went away or went silent, and when the chosen device
    /// (or, with `follow_default`, the default one) differs from the open one.
    pub fn needs_restart(&self, follow_default: bool) -> bool {
        if self.video {
            return false;
        }
        let now = self.now_ms();
        let opened = self.state.opened.lock().ok().and_then(|o| o.clone());
        let wanted_connected = self
            .wanted
            .as_deref()
            .is_some_and(wasapi::microphone_connected);
        let Some(opened) = opened else {
            let settled = self.state.settled.load(Ordering::Relaxed);
            let available = wanted_connected || wasapi::default_microphone_id().is_some();
            return settled != 0
                && now.saturating_sub(settled) >= REOPEN_AFTER.as_millis() as u64
                && available;
        };
        let silent = now.saturating_sub(self.state.seen.load(Ordering::Relaxed));
        if silent >= STALLED_AFTER.as_millis() as u64 {
            return true;
        }
        let preferred = match &self.wanted {
            Some(id) => wanted_connected.then(|| id.clone()),
            None => wasapi::default_microphone_id(),
        };
        let switch = preferred.is_some_and(|id| id != opened);
        switch && (self.wanted.is_some() || follow_default)
    }

    pub fn is_camera(&self) -> bool {
        self.video
    }
}

impl Drop for AvCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

/// The camera to open: `wanted` while it is listed, else the camera with the
/// name it had (its id is the port's symbolic link, so it changes when the
/// camera moves to another port); without `wanted`, the first camera.
fn pick_camera(
    list: &[platform::camera::Device],
    wanted: Option<&str>,
    name: Option<&str>,
) -> Option<platform::camera::Device> {
    let Some(wanted) = wanted else {
        return list.first().cloned();
    };
    list.iter()
        .find(|d| d.id == wanted)
        .or_else(|| name.and_then(|name| list.iter().find(|d| d.name == name)))
        .cloned()
}

/// Shows `wanted` (or the first camera) until cancelled, reopening it when it
/// goes away. Without a consumer it delivers one frame a second.
fn run_camera(
    wanted: Option<String>,
    (canvas_height, fps): (u32, u32),
    slot: Arc<FrameSlot>,
    active: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
) {
    let mut warned = false;
    let mut name = None::<String>;
    while !cancelled.load(Ordering::Relaxed) {
        let list = platform::camera::cameras();
        let device = pick_camera(&list, wanted.as_deref(), name.as_deref());
        let opened = device
            .ok_or_else(|| "no camera connected".to_string())
            .and_then(|device| {
                platform::camera::Camera::open(&device.id, canvas_height, f64::from(fps.max(1)))
                    .map(|camera| (camera, device))
                    .map_err(|e| e.to_string())
            });
        let mut camera = match opened {
            Ok((camera, device)) => {
                warned = false;
                name = Some(device.name);
                camera
            }
            Err(e) => {
                if !warned {
                    log::warn!("Camera could not start, retrying: {e}");
                    warned = true;
                }
                sleep_unless(&cancelled, RETRY_INTERVAL);
                continue;
            }
        };
        let mut last = None::<Instant>;
        while !cancelled.load(Ordering::Relaxed) {
            let busy = active.load(Ordering::Relaxed);
            let due = busy || last.is_none_or(|t| t.elapsed() >= IDLE_INTERVAL);
            let read = camera.read(|frame| {
                if due {
                    deliver(&slot, platform::capture::Captured::Cpu(frame));
                }
            });
            match read {
                Ok(true) if due => last = Some(Instant::now()),
                Ok(_) => {}
                Err(e) => {
                    log::warn!("Camera failed, reopening: {e}");
                    // Without a pause a camera that opens but fails every
                    // read would spin through open, read, close.
                    sleep_unless(&cancelled, RETRY_INTERVAL);
                    break;
                }
            }
        }
    }
}

fn run_mic(
    wanted: Option<String>,
    input: Arc<AudioInput>,
    state: Arc<MicState>,
    cancelled: Arc<AtomicBool>,
    epoch: Instant,
) {
    let now_ms = || epoch.elapsed().as_millis().max(1) as u64;
    let opened = wanted
        .as_deref()
        .and_then(|id| Stream::microphone(Some(id)).ok())
        .map_or_else(|| Stream::microphone(None), Ok);
    let mut stream = match opened {
        Ok(stream) => stream,
        Err(e) => {
            log::warn!("Microphone could not start: {e}");
            state.settled.store(now_ms(), Ordering::Relaxed);
            return;
        }
    };
    state.seen.store(now_ms(), Ordering::Relaxed);
    if let Ok(mut opened) = state.opened.lock() {
        *opened = Some(stream.id().to_string());
    }
    let result = pump(&mut stream, &input, &cancelled, || {
        state.seen.store(now_ms(), Ordering::Relaxed)
    });
    if let Err(e) = result {
        log::warn!("Microphone stopped: {e}");
    }
    if let Ok(mut opened) = state.opened.lock() {
        *opened = None;
    }
    // A stopped stream counts as a failed open: reopen once a device exists.
    state.settled.store(now_ms(), Ordering::Relaxed);
}

/// Windows delivers frames on vsync, so a floor of a full output interval
/// rounds up to two vsyncs at 75 Hz (37.5 fps). Half still keeps the rate.
fn capture_floor(frame_interval: Duration) -> Duration {
    frame_interval / 2
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames per second Windows delivers with `floor` on a `hz` display.
    fn delivered_fps(floor: Duration, hz: f64) -> f64 {
        let vsync = 1.0 / hz;
        let vsyncs = (floor.as_secs_f64() / vsync - 1e-9).ceil().max(1.0);
        1.0 / (vsyncs * vsync)
    }

    #[test]
    fn capture_floor_keeps_the_output_rate_on_every_refresh_rate() {
        for fps in [30.0, 60.0] {
            let floor = capture_floor(Duration::from_secs_f64(1.0 / fps));
            for hz in [59.94, 60.0, 75.0, 120.0, 144.0, 165.0, 180.0, 240.0] {
                let got = delivered_fps(floor, hz);
                assert!(got >= fps.min(hz) - 0.1, "{hz} Hz at {fps} fps delivers {got:.1} fps");
            }
        }
    }

    fn device(id: &str, name: &str) -> platform::camera::Device {
        platform::camera::Device {
            id: id.into(),
            name: name.into(),
        }
    }

    #[test]
    fn follows_a_camera_that_moved_to_another_port() {
        let list = [device("port-b", "StreamCam"), device("other", "Webcam")];
        let name = Some("StreamCam".to_string());
        let picked = pick_camera(&list, Some("port-a"), name.as_deref());
        assert_eq!(picked.map(|d| d.id), Some("port-b".to_string()));
    }

    #[test]
    fn keeps_the_wanted_camera_and_falls_back_to_the_first() {
        let list = [device("a", "One"), device("b", "Two")];
        assert_eq!(
            pick_camera(&list, Some("b"), None).map(|d| d.id),
            Some("b".to_string())
        );
        assert_eq!(
            pick_camera(&list, None, None).map(|d| d.id),
            Some("a".to_string())
        );
        assert_eq!(pick_camera(&list, Some("gone"), Some("Missing")), None);
    }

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

    #[test]
    fn system_audio_backs_off_only_when_it_keeps_failing() {
        assert_eq!(reopen_delay(Duration::from_millis(5)), RETRY_INTERVAL);
        assert_eq!(reopen_delay(Duration::from_secs(60)), Duration::ZERO);
    }

    #[test]
    fn camera_delivers_frames_to_the_slot() {
        let Some(first) = list_cameras().into_iter().next() else {
            return; // No camera on this machine.
        };
        let slot = Arc::new(FrameSlot::default());
        let active = Arc::new(AtomicBool::new(true));
        // An empty id means the first camera, like on macOS.
        let capture = AvCapture::camera("", slot.clone(), (720, 30), active);
        assert!(capture.is_camera());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut frame = None;
        while frame.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            slot.present_through(Instant::now());
            frame = slot.get();
        }
        drop(capture);
        let frame = frame.unwrap_or_else(|| panic!("a frame from {} within 5 s", first.name));
        assert!(frame.width() > 0 && frame.height() <= 720 * 2);
    }

    #[test]
    fn microphone_feeds_the_audio_input() {
        let Some(default) = default_microphone() else {
            return; // No microphone on this machine.
        };
        assert!(list_microphones().iter().any(|d| d.id == default.id));
        assert_eq!(name_from_unique_id(&default.id), Some(default.name.clone()));
        let input = Arc::new(AudioInput::default());
        let capture = AvCapture::microphone(None, input.clone());
        std::thread::sleep(Duration::from_millis(500));
        assert!(!capture.needs_restart(true));
        assert_eq!(
            capture.state.opened.lock().unwrap().as_deref(),
            Some(default.id.as_str())
        );
        assert!(capture.state.seen.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn missing_microphone_falls_back_to_the_default() {
        let Some(default) = default_microphone() else {
            return;
        };
        let input = Arc::new(AudioInput::default());
        let capture = AvCapture::microphone(Some("{0.0.1.00000000}.{gone}"), input);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            capture.state.opened.lock().unwrap().as_deref(),
            Some(default.id.as_str())
        );
        // The chosen one is not back, so there is nothing to switch to.
        assert!(!capture.needs_restart(false));
    }
}
