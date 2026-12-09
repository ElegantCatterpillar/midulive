//! Video file source: decodes a file with the Media Foundation source reader
//! on its own thread and publishes each frame at its time. The audio enters
//! the mixer as one more input, on the same clock as the image.

use super::audio::{AudioInput, BLOCK_FRAMES, SAMPLE_RATE};
use super::capture::FrameSlot;
use super::devices::bgra_image;
use platform::media::{Asset, Reader, VideoSample};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Decoding lead. Both tracks keep their presentation time.
const VIDEO_LEAD: Duration = Duration::from_millis(45);
const AUDIO_LEAD: Duration = Duration::from_millis(110);
/// Audio delivered ahead below which it is refilled.
const AUDIO_REFILL: Duration = Duration::from_millis(80);
/// Longest wait between loop turns (to notice cancellation).
const MAX_WAIT: Duration = Duration::from_millis(20);
/// Longer than this (about 115 days) only a damaged file declares.
const MAX_DURATION_SECS: f64 = 1.0e7;
const CHANNELS: usize = 2;

/// Settings that change without restarting playback.
pub struct VideoControl {
    pub audio: Arc<AudioInput>,
    pub looping: AtomicBool,
}

impl Default for VideoControl {
    fn default() -> Self {
        Self {
            audio: Arc::new(AudioInput::default()),
            looping: AtomicBool::new(true),
        }
    }
}

/// Plays while it exists; dropping it stops playback.
pub struct VideoPlayer {
    cancelled: Arc<AtomicBool>,
    control: Arc<VideoControl>,
}

impl VideoPlayer {
    /// `active`: whether anyone uses the frames. While not (hidden window, no
    /// stream or recording) the clock and the audio keep going but images are
    /// not decoded; when it comes back, playback resumes where it is.
    pub fn start(
        path: &str,
        slot: Arc<FrameSlot>,
        control: Arc<VideoControl>,
        active: Arc<AtomicBool>,
        fps: u32,
    ) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (path, stop, ctl) = (path.to_string(), cancelled.clone(), control.clone());
        let spawned = std::thread::Builder::new()
            .name("midulive-video".into())
            .spawn(move || play(&path, &slot, &ctl, &stop, &active, fps));
        if let Err(e) = spawned {
            log::warn!("Could not start the video thread: {e}");
        }
        Self { cancelled, control }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.control.audio.clear();
    }
}

/// How (a stretch of) a pass ended.
enum PassEnd {
    /// Reached the end of the file. `produced`: an image or audio came out.
    Finished { produced: bool },
    /// Whether the frames are used changed: the pass goes on at `at` (file
    /// position) with or without images. `audio_at`: audio delivered so far.
    Switch { at: Duration, audio_at: Duration },
}

fn play(
    path: &str,
    slot: &FrameSlot,
    control: &VideoControl,
    cancelled: &AtomicBool,
    active: &AtomicBool,
    fps: u32,
) {
    if path.is_empty() {
        return;
    }
    // A drive that is not mounted yet (or a file still syncing) does not leave
    // the source empty forever: wait for it to appear.
    let mut warned = false;
    while !std::path::Path::new(path).is_file() {
        if !warned {
            warned = true;
            log::warn!("Video not found; waiting for it to appear");
        }
        if sleep_unless(cancelled, Duration::from_secs(2)) {
            return;
        }
    }
    let asset = loop {
        match Asset::open(path) {
            Ok(asset) => break asset,
            Err(e) => {
                log::warn!("Could not open the video: {e}");
                if sleep_unless(cancelled, Duration::from_secs(5)) {
                    return;
                }
            }
        }
    };
    // An absurd duration (damaged file) would overflow `origin + duration`:
    // it is treated as unknown.
    let duration = asset
        .duration()
        .filter(|d| !d.is_zero() && d.as_secs_f64() < MAX_DURATION_SECS)
        .unwrap_or_default();
    // With an unknown duration a pass can't resume midway: always with images,
    // and the pass is not cut even if nobody uses the frames.
    let always = AtomicBool::new(true);
    let active = if duration.is_zero() { &always } else { active };
    let has_audio = asset.has_audio();
    let mut origin = super::sys::video_ticks(Instant::now(), fps).2;
    let mut failures = 0;
    // Where the current pass continues after a switch (position, audio delivered).
    let mut resume: Option<(Duration, Duration)> = None;
    while !cancelled.load(Ordering::Relaxed) {
        if let Some(ahead) = origin.checked_duration_since(Instant::now())
            && ahead > VIDEO_LEAD
        {
            std::thread::sleep((ahead - VIDEO_LEAD).min(MAX_WAIT));
            continue;
        }
        let with_video = active.load(Ordering::Relaxed);
        let (start, audio_from) = resume.take().unwrap_or_default();
        let end = if !start.is_zero() && start >= duration {
            PassEnd::Finished { produced: true }
        } else if !with_video && !has_audio {
            wait_inactive(origin, duration, active, cancelled)
        } else {
            match open(&asset, start, with_video) {
                Some(pass) => run_pass(
                    &pass, origin, audio_from, slot, control, cancelled, active, with_video,
                ),
                None => PassEnd::Finished { produced: false },
            }
        };
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        match end {
            PassEnd::Switch { at, audio_at } => {
                let now = if active.load(Ordering::Relaxed) {
                    "resumes"
                } else {
                    "stops being decoded"
                };
                log::info!("Video: the image {now} at {:.2} s", at.as_secs_f64());
                resume = Some((at, audio_at));
                continue;
            }
            // Resumed midway, there may be nothing left to read: not a failure.
            PassEnd::Finished { produced: false } if start.is_zero() => {
                // A file that can't be read now may come back: retry more and
                // more spaced (up to 30 s) instead of freezing the source.
                failures += 1;
                if failures == 3 {
                    log::warn!("Could not play the video; will keep retrying");
                }
                if failures >= 3 {
                    let wait = Duration::from_secs((1u64 << (failures - 3).min(5)).min(30));
                    if sleep_unless(cancelled, wait) {
                        return;
                    }
                    origin = super::sys::video_ticks(Instant::now(), fps).2;
                    continue;
                }
            }
            PassEnd::Finished { produced: true } if failures >= 3 => {
                log::info!("Video playback recovered");
                failures = 0;
            }
            PassEnd::Finished { .. } => failures = 0,
        }
        // Without looping: the last frame stays until looping is on again or
        // the source is removed.
        let paused = !control.looping.load(Ordering::Relaxed);
        while !control.looping.load(Ordering::Relaxed) {
            if sleep_unless(cancelled, Duration::from_millis(50)) {
                return;
            }
        }
        // The next turn starts right where the last one ends; if late, from now.
        let next = origin + duration;
        let now = Instant::now();
        origin = if paused
            || duration.is_zero()
            || now.saturating_duration_since(next) > Duration::from_millis(250)
        {
            super::sys::video_ticks(now, fps).2
        } else {
            next
        };
    }
}

/// Sleeps in short steps; `true` if cancelled meanwhile.
fn sleep_unless(cancelled: &AtomicBool, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// No image to decode and no audio: only the clock runs until the end of the
/// pass or until the frames are used again.
fn wait_inactive(
    origin: Instant,
    duration: Duration,
    active: &AtomicBool,
    cancelled: &AtomicBool,
) -> PassEnd {
    while !cancelled.load(Ordering::Relaxed) {
        let elapsed = origin.elapsed();
        if active.load(Ordering::Relaxed) {
            return PassEnd::Switch {
                at: elapsed,
                audio_at: elapsed,
            };
        }
        if elapsed >= duration {
            break;
        }
        std::thread::sleep(MAX_WAIT);
    }
    PassEnd::Finished { produced: true }
}

/// Reader from `start` (file position), with images only if `with_video`.
fn open(asset: &Asset, start: Duration, with_video: bool) -> Option<Reader> {
    // Interleaved float32 PCM at 48 kHz stereo: the mixer's format.
    match asset.reader(start, with_video, SAMPLE_RATE, CHANNELS as u32) {
        Ok(pass) => Some(pass),
        Err(error) => {
            log::warn!("Could not read the video: {error}");
            None
        }
    }
}

/// The frame as a pixel buffer for the compositor.
fn image(sample: &VideoSample) -> Option<platform::cv::PixelBuffer> {
    let (width, height) = sample.size();
    bgra_image(width, height, |data, stride| {
        sample.copy_bgra(data, stride).is_ok()
    })
}

/// Plays (what is left of) a pass with the clock starting at `origin`. Audio
/// before `audio_from` was already delivered and is skipped. If whether the
/// frames are used changes (`active` differs from `with_video`), it stops to
/// continue in another reader (see `PassEnd::Switch`).
#[allow(clippy::too_many_arguments)]
fn run_pass(
    pass: &Reader,
    origin: Instant,
    audio_from: Duration,
    slot: &FrameSlot,
    control: &VideoControl,
    cancelled: &AtomicBool,
    active: &AtomicBool,
    with_video: bool,
) -> PassEnd {
    let mut next_frame = pass.next_video();
    let mut audio: Vec<f32> = Vec::new();
    let mut audio_pos = 0usize; // samples (not frames) of `audio` already delivered
    let mut audio_at = audio_from; // time of the first pending frame of `audio`
    let mut audio_done = !pass.has_audio();
    let mut produced = false;
    let frame_secs = 1.0 / SAMPLE_RATE as f64;
    while !cancelled.load(Ordering::Relaxed) {
        if active.load(Ordering::Relaxed) != with_video {
            let at = origin.elapsed();
            return PassEnd::Switch {
                at,
                audio_at: audio_at.max(at),
            };
        }
        let elapsed = origin.elapsed();
        // Audio: deliver what falls before `elapsed + AUDIO_LEAD`.
        let horizon = elapsed + AUDIO_LEAD;
        while !audio_done {
            if audio_pos >= audio.len() {
                match pass.next_audio() {
                    Some(sample) => {
                        audio_at = sample.pts;
                        let keep_from = elapsed
                            .saturating_sub(Duration::from_secs_f64(
                                BLOCK_FRAMES as f64 * frame_secs,
                            ))
                            .max(audio_from);
                        let length = ((sample.data.len() / CHANNELS) as f64 * frame_secs)
                            .min(MAX_DURATION_SECS);
                        if audio_at.saturating_add(Duration::from_secs_f64(length)) <= keep_from {
                            continue;
                        }
                        audio = sample.data;
                        audio_pos = 0;
                        if audio_at < keep_from {
                            let frames =
                                ((keep_from - audio_at).as_secs_f64() / frame_secs) as usize;
                            audio_pos = (frames * CHANNELS).min(audio.len()) & !1;
                            audio_at +=
                                Duration::from_secs_f64((audio_pos / CHANNELS) as f64 * frame_secs);
                        }
                        continue;
                    }
                    None => {
                        audio_done = true;
                        break;
                    }
                }
            }
            if audio_at >= horizon {
                break;
            }
            let frames_due = ((horizon - audio_at).as_secs_f64() / frame_secs).ceil() as usize;
            let take = (frames_due * CHANNELS).min(audio.len() - audio_pos) & !1;
            if take == 0 {
                break;
            }
            control.audio.push_interleaved(
                &audio[audio_pos..audio_pos + take],
                CHANNELS,
                origin.checked_add(audio_at),
            );
            audio_pos += take;
            audio_at = audio_at.saturating_add(Duration::from_secs_f64(
                (take / CHANNELS) as f64 * frame_secs,
            ));
            produced = true;
        }
        // If the reader stalls, serve the PCM first and skip images already
        // replaced. Bounds the video work between two audio deliveries.
        let video_budget = Instant::now() + Duration::from_millis(5);
        while let Some(sample) = next_frame.take() {
            let time = sample.pts;
            if time > origin.elapsed() + VIDEO_LEAD {
                next_frame = Some(sample);
                break;
            }
            next_frame = pass.next_video();
            if next_frame
                .as_ref()
                .is_none_or(|next| next.pts > origin.elapsed())
                && let Some(image) = image(&sample)
                && let Some(when) = origin.checked_add(time)
            {
                slot.schedule(when, image);
                produced = true;
            }
            if Instant::now() >= video_budget {
                break;
            }
        }
        if next_frame.is_none() && audio_done {
            break;
        }
        // Sleep until the next thing is due (a frame or a block of audio).
        let mut wake = MAX_WAIT;
        if let Some(sample) = &next_frame {
            wake = wake.min(sample.pts.saturating_sub(elapsed + VIDEO_LEAD));
        }
        if !audio_done {
            // Refill when the audio delivered ahead drops below `AUDIO_REFILL`
            // (it is delivered up to `AUDIO_LEAD`).
            wake = wake.min(audio_at.saturating_sub(origin.elapsed() + AUDIO_REFILL));
        }
        std::thread::sleep(wake.max(Duration::from_millis(1)));
    }
    if let Some(error) = pass.finish() {
        log::warn!("Error reading the video: {error}");
    }
    PassEnd::Finished { produced }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_frames_and_audio_from_a_file() {
        let dir = std::env::temp_dir().join(format!("midulive-player-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.mp4");
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x90:rate=30:duration=1",
            ])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1",
            ])
            .args([
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&path)
            .status()
            .is_ok_and(|status| status.success());
        if !made {
            return; // No ffmpeg on this machine.
        }
        let slot = Arc::new(FrameSlot::default());
        let control = Arc::new(VideoControl::default());
        control.looping.store(false, Ordering::Relaxed);
        let active = Arc::new(AtomicBool::new(true));
        let player = VideoPlayer::start(
            path.to_str().unwrap(),
            slot.clone(),
            control.clone(),
            active,
            30,
        );
        // Generous under a loaded test run: the first pass also starts Media Foundation.
        let deadline = Instant::now() + Duration::from_secs(10);
        let frame = loop {
            slot.present_through(Instant::now());
            match slot.get() {
                Some(frame) => break Some(frame),
                None if Instant::now() >= deadline => break None,
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        drop(player);
        assert!(frame.is_some(), "no frame published");
        let _ = std::fs::remove_dir_all(dir);
    }
}
