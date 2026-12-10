//! Video files through the Media Foundation source reader.
//!
//! A `Reader` is one pass over a file from a start position: it decodes the
//! first video stream into top-down BGRA (with the reader's video processor)
//! and the first audio stream into interleaved float PCM at the requested
//! rate and channel count. Timestamps are positions in the file.

use crate::camera::copy_rows;
use crate::mf;
use std::cell::RefCell;
use std::time::Duration;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{HSTRING, Interface};

pub type Error = windows::core::Error;

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;

/// What a file holds, read once when it is opened.
pub struct Asset {
    path: String,
    duration: Option<Duration>,
    has_audio: bool,
    video_size: Option<(u32, u32)>,
}

impl Asset {
    pub fn open(path: &str) -> Result<Self, Error> {
        let reader = reader(path)?;
        // SAFETY: valid reader; the presentation attribute is a VT_UI8.
        let duration = unsafe { reader.GetPresentationAttribute(SOURCE, &MF_PD_DURATION) }
            .ok()
            .and_then(|value| u64::try_from(&value).ok())
            .map(|ticks| Duration::from_nanos(ticks.saturating_mul(100)));
        // SAFETY: valid reader.
        let has_audio = unsafe { reader.GetNativeMediaType(AUDIO, 0) }.is_ok();
        // SAFETY: valid reader; the frame size is a packed VT_UI8.
        let video_size = unsafe { reader.GetNativeMediaType(VIDEO, 0) }
            .and_then(|kind| unsafe { kind.GetUINT64(&MF_MT_FRAME_SIZE) })
            .ok()
            .map(|value| ((value >> 32) as u32, value as u32))
            .filter(|&(width, height)| width > 0 && height > 0);
        Ok(Self {
            path: path.to_string(),
            duration,
            has_audio,
            video_size,
        })
    }

    /// Length of the file, when it declares one.
    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }

    pub fn has_audio(&self) -> bool {
        self.has_audio
    }

    /// Size of the first video stream as it is decoded, if the file has one.
    pub fn video_size(&self) -> Option<(u32, u32)> {
        self.video_size
    }

    /// A pass from `start`, with images only if `with_video`.
    pub fn reader(
        &self,
        start: Duration,
        with_video: bool,
        rate: u32,
        channels: u32,
    ) -> Result<Reader, Error> {
        Reader::open(self, start, with_video, rate, channels)
    }
}

fn reader(path: &str) -> Result<IMFSourceReader, Error> {
    mf::startup()?;
    // SAFETY: Media Foundation calls with a valid attribute store and URL.
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or_else(fail)?;
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        MFCreateSourceReaderFromURL(&HSTRING::from(path), &attributes)
    }
}

fn fail() -> Error {
    Error::from_hresult(windows::Win32::Foundation::E_FAIL)
}

/// One decoded image, copied out only when it is shown.
pub struct VideoSample {
    pub pts: Duration,
    sample: IMFSample,
    width: u32,
    height: u32,
}

impl VideoSample {
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Copies the image as opaque top-down BGRA into `dst`, `stride` bytes per
    /// row (at least `width * 4`).
    pub fn copy_bgra(&self, dst: &mut [u8], stride: usize) -> Result<(), Error> {
        let row = self.width as usize * 4;
        let rows = self.height as usize;
        if stride < row || dst.len() < stride * rows.saturating_sub(1) + row {
            return Err(fail());
        }
        let mut packed = vec![0u8; row * rows];
        // SAFETY: the buffer stays locked while its rows are copied; the pitch
        // comes from the buffer (negative for bottom-up images).
        unsafe {
            let buffer = self.sample.ConvertToContiguousBuffer()?;
            if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
                let mut scan0 = std::ptr::null_mut();
                let mut pitch = 0i32;
                // A size that no longer matches the buffer must not read past it.
                if (two_d.GetContiguousLength()? as usize) < row * rows {
                    return Err(fail());
                }
                two_d.Lock2D(&mut scan0, &mut pitch)?;
                copy_rows(&mut packed, scan0, pitch as isize, row, rows);
                two_d.Unlock2D()?;
            } else {
                let mut data = std::ptr::null_mut();
                let mut len = 0u32;
                buffer.Lock(&mut data, None, Some(&mut len))?;
                let fits = (len as usize) >= row * rows && rows > 0;
                if fits {
                    // RGB32 without a 2D buffer is bottom-up.
                    let last = data.add(row * (rows - 1));
                    copy_rows(&mut packed, last, -(row as isize), row, rows);
                }
                buffer.Unlock()?;
                if !fits {
                    return Err(fail());
                }
            }
        }
        for (src, out) in packed.chunks_exact(row).zip(dst.chunks_mut(stride)) {
            out[..row].copy_from_slice(src);
            // RGB32 leaves the fourth byte undefined: make it opaque.
            for alpha in out[..row].iter_mut().skip(3).step_by(4) {
                *alpha = 255;
            }
        }
        Ok(())
    }
}

/// A block of decoded audio.
pub struct AudioSample {
    pub pts: Duration,
    /// Interleaved float PCM.
    pub data: Vec<f32>,
}

/// One pass over a file. Video and audio are read independently.
pub struct Reader {
    reader: IMFSourceReader,
    video: Option<RefCell<(u32, u32)>>,
    audio: bool,
    error: RefCell<Option<Error>>,
}

// SAFETY: the source reader is a free-threaded MTA object, used by one thread.
unsafe impl Send for Reader {}

impl Reader {
    fn open(
        asset: &Asset,
        start: Duration,
        with_video: bool,
        rate: u32,
        channels: u32,
    ) -> Result<Self, Error> {
        let reader = reader(&asset.path)?;
        // SAFETY: Media Foundation calls with valid media types.
        unsafe {
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            let video = if with_video && reader.SetStreamSelection(VIDEO, true).is_ok() {
                // A video stream that cannot be decoded still leaves its audio playable.
                let rgb = (|| {
                    let output = MFCreateMediaType()?;
                    output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
                    reader.SetCurrentMediaType(VIDEO, None, &output)?;
                    frame_size(&reader)
                })();
                match rgb {
                    Ok(size) => Some(RefCell::new(size)),
                    Err(_) => {
                        reader.SetStreamSelection(VIDEO, false)?;
                        None
                    }
                }
            } else {
                None
            };
            let audio = asset.has_audio && reader.SetStreamSelection(AUDIO, true).is_ok();
            if audio {
                let output = MFCreateMediaType()?;
                output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
                output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
                output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
                output.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4 * channels)?;
                output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 4 * channels * rate)?;
                output.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
                reader.SetCurrentMediaType(AUDIO, None, &output)?;
            }
            if video.is_none() && !audio {
                return Err(fail());
            }
            if !start.is_zero() {
                let ticks = i64::try_from(start.as_nanos() / 100).unwrap_or(i64::MAX);
                reader.SetCurrentPosition(&GUID_NULL_POSITION, &PROPVARIANT::from(ticks))?;
            }
            Ok(Self {
                reader,
                video,
                audio,
                error: RefCell::new(None),
            })
        }
    }

    pub fn has_audio(&self) -> bool {
        self.audio
    }

    /// The next image, or `None` at the end of the file (or without video).
    pub fn next_video(&self) -> Option<VideoSample> {
        let size = self.video.as_ref()?;
        let (flags, pts, sample) = self.read(VIDEO)?;
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            match frame_size(&self.reader) {
                Ok(new) => *size.borrow_mut() = new,
                Err(e) => {
                    self.error.replace(Some(e));
                    return None;
                }
            }
        }
        let (width, height) = *size.borrow();
        Some(VideoSample {
            pts,
            sample,
            width,
            height,
        })
    }

    /// The next block of audio, or `None` at the end of the file.
    pub fn next_audio(&self) -> Option<AudioSample> {
        if !self.audio {
            return None;
        }
        let (_, pts, sample) = self.read(AUDIO)?;
        let mut data = Vec::new();
        // SAFETY: the buffer stays locked while it is copied; float PCM is
        // 4-byte aligned.
        let copied = unsafe {
            sample.ConvertToContiguousBuffer().and_then(|buffer| {
                let mut bytes = std::ptr::null_mut();
                let mut len = 0u32;
                buffer.Lock(&mut bytes, None, Some(&mut len))?;
                let samples = std::slice::from_raw_parts(bytes.cast::<f32>(), len as usize / 4);
                data.extend_from_slice(samples);
                buffer.Unlock()
            })
        };
        if let Err(e) = copied {
            self.error.replace(Some(e));
            return None;
        }
        Some(AudioSample { pts, data })
    }

    /// Reads one sample of `stream`, skipping gaps; `None` at the end or on error.
    /// The flags include those of skipped gaps, so a media type change is never lost.
    fn read(&self, stream: u32) -> Option<(u32, Duration, IMFSample)> {
        let mut seen = 0u32;
        loop {
            let mut flags = 0u32;
            let mut time = 0i64;
            let mut sample = None;
            // SAFETY: synchronous read with valid out pointers.
            let read = unsafe {
                self.reader.ReadSample(
                    stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )
            };
            if let Err(e) = read {
                self.error.replace(Some(e));
                return None;
            }
            seen |= flags;
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                self.error.replace(Some(fail()));
                return None;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return None;
            }
            if let Some(sample) = sample {
                let pts =
                    Duration::from_nanos(u64::try_from(time).unwrap_or(0).saturating_mul(100));
                return Some((seen, pts, sample));
            }
        }
    }

    /// The error that ended the pass early, if any.
    pub fn finish(&self) -> Option<Error> {
        self.error.take()
    }
}

/// `GUID_NULL`: positions in 100-nanosecond units.
const GUID_NULL_POSITION: windows::core::GUID = windows::core::GUID::zeroed();

fn frame_size(reader: &IMFSourceReader) -> Result<(u32, u32), Error> {
    // SAFETY: valid reader with a selected video stream.
    let value = unsafe {
        reader
            .GetCurrentMediaType(VIDEO)?
            .GetUINT64(&MF_MT_FRAME_SIZE)?
    };
    Ok(((value >> 32) as u32, value as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2-second 160x90 clip with a tone, made with ffmpeg; `None` without it.
    fn clip(name: &str) -> Option<std::path::PathBuf> {
        let path = std::env::temp_dir().join(format!("midulive-media-test-{name}.mp4"));
        let made = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x90:rate=30:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=2",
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
        made.then_some(path)
    }

    #[test]
    fn reads_bgra_frames_and_resampled_audio_in_order() {
        let Some(path) = clip("full") else {
            return; // No ffmpeg on this machine.
        };
        let asset = Asset::open(path.to_str().unwrap()).unwrap();
        let duration = asset.duration().unwrap();
        assert!((1900..2200).contains(&duration.as_millis()), "{duration:?}");
        assert!(asset.has_audio());
        assert_eq!(asset.video_size(), Some((160, 90)));
        let reader = asset.reader(Duration::ZERO, true, 48_000, 2).unwrap();
        let (mut frames, mut last) = (0, None);
        while let Some(frame) = reader.next_video() {
            assert_eq!(frame.size(), (160, 90));
            assert!(last.is_none_or(|last| frame.pts > last));
            last = Some(frame.pts);
            if frames == 0 {
                let mut pixels = vec![0u8; 160 * 4 * 90];
                frame.copy_bgra(&mut pixels, 160 * 4).unwrap();
                assert!(pixels.iter().skip(3).step_by(4).all(|a| *a == 255));
                assert!(pixels.iter().any(|b| *b > 64), "not black");
            }
            frames += 1;
        }
        assert!((55..=61).contains(&frames), "{frames}");
        let mut samples = 0;
        while let Some(audio) = reader.next_audio() {
            samples += audio.data.len();
        }
        // About two seconds of 48 kHz stereo.
        assert!((180_000..200_000).contains(&samples), "{samples}");
        assert!(reader.finish().is_none());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_pass_from_the_middle_starts_near_that_position_without_video() {
        let Some(path) = clip("seek") else {
            return;
        };
        let asset = Asset::open(path.to_str().unwrap()).unwrap();
        let reader = asset
            .reader(Duration::from_secs(1), false, 48_000, 2)
            .unwrap();
        assert!(reader.next_video().is_none());
        let first = reader.next_audio().unwrap();
        assert!(
            first.pts >= Duration::from_millis(900) && first.pts <= Duration::from_millis(1100),
            "{:?}",
            first.pts
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_files_fail_to_open() {
        assert!(Asset::open("C:\\no\\such\\video.mp4").is_err());
    }
}
