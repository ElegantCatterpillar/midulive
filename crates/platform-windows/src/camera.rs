//! Video capture devices through the Media Foundation source reader.
//!
//! The reader decodes and converts whatever the camera sends (MJPG, YUY2,
//! NV12...) into top-down BGRA frames.

use crate::capture::Frame;
use crate::mf;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, Interface, PWSTR};

pub type Error = windows::core::Error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Symbolic link of the device: stable while it stays plugged in the same port.
    pub id: String,
    pub name: String,
}

/// Cameras connected now.
pub fn cameras() -> Vec<Device> {
    match activates() {
        Ok(list) => list
            .iter()
            .filter_map(|a| {
                Some(Device {
                    id: string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)?,
                    name: string(a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)?,
                })
            })
            .collect(),
        Err(e) => {
            log::warn!("Could not list cameras: {e}");
            Vec::new()
        }
    }
}

fn video_attributes(count: u32) -> Result<IMFAttributes, Error> {
    let mut attributes = None;
    // SAFETY: plain attribute store; the out pointer is valid.
    unsafe {
        MFCreateAttributes(&mut attributes, count)?;
        let attributes = attributes.ok_or_else(fail)?;
        attributes.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        Ok(attributes)
    }
}

fn activates() -> Result<Vec<IMFActivate>, Error> {
    mf::startup()?;
    let attributes = video_attributes(1)?;
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: on success `array` holds `count` owned references, allocated
    // with CoTaskMemAlloc; each one is moved out before the array is freed.
    unsafe {
        MFEnumDeviceSources(&attributes, &mut array, &mut count)?;
        let list = (0..count as usize)
            .filter_map(|i| std::ptr::read(array.add(i)))
            .collect();
        CoTaskMemFree(Some(array as *const _));
        Ok(list)
    }
}

fn string(attributes: &IMFActivate, key: &GUID) -> Option<String> {
    let mut value = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: the string is allocated by the callee and freed here.
    unsafe {
        attributes
            .GetAllocatedString(key, &mut value, &mut len)
            .ok()?;
        let text = value.to_string().ok();
        CoTaskMemFree(Some(value.0 as *const _));
        text
    }
}

fn fail() -> Error {
    Error::from_hresult(windows::Win32::Foundation::E_FAIL)
}

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// An open camera; frames come from `read`.
pub struct Camera {
    id: String,
    source: IMFMediaSource,
    reader: IMFSourceReader,
    width: u32,
    height: u32,
    fps: f64,
    pixels: Vec<u8>,
}

// SAFETY: the reader and source are free-threaded MTA objects (see
// `mf::startup`) and are only used through `&mut self`.
unsafe impl Send for Camera {}

/// A native format the camera offers.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Mode {
    width: u32,
    height: u32,
    fps: f64,
}

/// Picks the format closest to the canvas: the tallest one that fits its
/// height (or the shortest above it), preferring at least 25 fps, then the
/// frame rate closest to the canvas's.
fn best_mode(modes: &[Mode], canvas_height: u32, fps: f64) -> Option<usize> {
    let key = |m: &Mode| {
        let fits = m.height <= canvas_height;
        let size = if fits {
            i64::from(m.height)
        } else {
            -i64::from(m.height)
        };
        let smooth = m.fps >= 25.0;
        let rate = -((m.fps - fps).abs() * 100.0) as i64;
        (smooth, fits, size, rate)
    };
    (0..modes.len()).max_by_key(|&i| key(&modes[i]))
}

fn unpack(value: u64) -> (u32, u32) {
    ((value >> 32) as u32, value as u32)
}

impl Camera {
    /// Opens the camera with `id` at the format that best matches a canvas
    /// `canvas_height` pixels tall running at `fps`.
    pub fn open(id: &str, canvas_height: u32, fps: f64) -> Result<Self, Error> {
        mf::startup()?;
        let wide: Vec<u16> = id.encode_utf16().chain([0]).collect();
        // SAFETY: Media Foundation calls with valid attribute stores and
        // types; `wide` outlives the SetString call that copies it.
        unsafe {
            let attributes = video_attributes(2)?;
            attributes.SetString(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                windows::core::PCWSTR(wide.as_ptr()),
            )?;
            let source = MFCreateDeviceSource(&attributes)?;
            let opened = Self::reader(&source, canvas_height, fps);
            let (reader, mode) = match opened {
                Ok(opened) => opened,
                Err(e) => {
                    let _ = source.Shutdown();
                    return Err(e);
                }
            };
            Ok(Self {
                id: id.to_string(),
                source,
                reader,
                width: mode.width,
                height: mode.height,
                fps: mode.fps,
                pixels: Vec::new(),
            })
        }
    }

    unsafe fn reader(
        source: &IMFMediaSource,
        canvas_height: u32,
        fps: f64,
    ) -> Result<(IMFSourceReader, Mode), Error> {
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes = attributes.ok_or_else(fail)?;
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromMediaSource(source, &attributes)?;

            let mut natives = Vec::new();
            let mut modes = Vec::new();
            while let Ok(native) = reader.GetNativeMediaType(STREAM, natives.len() as u32) {
                let (width, height) = unpack(native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
                let (num, den) = unpack(native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0));
                let fps = if den == 0 {
                    0.0
                } else {
                    f64::from(num) / f64::from(den)
                };
                modes.push(Mode { width, height, fps });
                natives.push(native);
            }
            let best = best_mode(&modes, canvas_height, fps).ok_or_else(fail)?;
            reader.SetCurrentMediaType(STREAM, None, &natives[best])?;

            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            reader.SetCurrentMediaType(STREAM, None, &output)?;

            let current = reader.GetCurrentMediaType(STREAM)?;
            let (width, height) = unpack(current.GetUINT64(&MF_MT_FRAME_SIZE)?);
            Ok((
                reader,
                Mode {
                    width,
                    height,
                    fps: modes[best].fps,
                },
            ))
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn fps(&self) -> f64 {
        self.fps
    }

    /// Waits for the next frame and hands it to `deliver`. Returns `false`
    /// when the reader produced no frame this time (a gap in the stream).
    pub fn read(&mut self, deliver: impl FnOnce(Frame<'_>)) -> Result<bool, Error> {
        let mut flags = 0u32;
        let mut sample = None;
        // SAFETY: synchronous read with valid out pointers.
        unsafe {
            self.reader
                .ReadSample(STREAM, 0, None, Some(&mut flags), None, Some(&mut sample))?;
        }
        let ended = MF_SOURCE_READERF_ERROR.0 as u32 | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;
        if flags & ended != 0 {
            return Err(Error::from_hresult(MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED));
        }
        let Some(sample) = sample else {
            return Ok(false);
        };
        let row = self.width as usize * 4;
        let rows = self.height as usize;
        self.pixels.resize(row * rows, 0);
        // SAFETY: the buffer stays locked while its rows are copied; the
        // pitch comes from the buffer itself (negative for bottom-up images).
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
                let mut scan0 = std::ptr::null_mut();
                let mut pitch = 0i32;
                two_d.Lock2D(&mut scan0, &mut pitch)?;
                copy_rows(&mut self.pixels, scan0, pitch as isize, row, rows);
                two_d.Unlock2D()?;
            } else {
                let mut data = std::ptr::null_mut();
                let mut len = 0u32;
                buffer.Lock(&mut data, None, Some(&mut len))?;
                if (len as usize) >= row * rows {
                    // RGB32 without a 2D buffer is bottom-up.
                    let last = data.add(row * (rows - 1));
                    copy_rows(&mut self.pixels, last, -(row as isize), row, rows);
                }
                buffer.Unlock()?;
            }
        }
        // RGB32 leaves the fourth byte undefined: make it opaque.
        for alpha in self.pixels.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        deliver(Frame {
            width: self.width,
            height: self.height,
            stride: row,
            data: &self.pixels,
        });
        Ok(true)
    }
}

/// Copies `rows` rows of `row` bytes from `scan0`, stepping `pitch` bytes.
///
/// # Safety
/// Every row `scan0 + y * pitch .. + row` must be readable.
pub(crate) unsafe fn copy_rows(
    dst: &mut [u8],
    scan0: *const u8,
    pitch: isize,
    row: usize,
    rows: usize,
) {
    for (y, out) in dst.chunks_exact_mut(row).take(rows).enumerate() {
        // SAFETY: guaranteed by the caller.
        let src = unsafe { std::slice::from_raw_parts(scan0.offset(y as isize * pitch), row) };
        out.copy_from_slice(src);
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        // SAFETY: shutting down releases the device for other apps.
        unsafe {
            let _ = self.source.Shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(width: u32, height: u32, fps: f64) -> Mode {
        Mode { width, height, fps }
    }

    #[test]
    fn picks_the_tallest_smooth_mode_that_fits_the_canvas() {
        let modes = [
            mode(640, 480, 30.0),
            mode(1920, 1080, 5.0),
            mode(1280, 720, 30.0),
            mode(1280, 720, 60.0),
            mode(3840, 2160, 30.0),
        ];
        assert_eq!(best_mode(&modes, 1080, 30.0), Some(2));
    }

    #[test]
    fn falls_back_to_the_smallest_mode_above_the_canvas() {
        let modes = [mode(3840, 2160, 30.0), mode(1920, 1080, 30.0)];
        assert_eq!(best_mode(&modes, 720, 30.0), Some(1));
    }

    #[test]
    fn prefers_the_frame_rate_of_the_canvas() {
        let modes = [mode(1280, 720, 30.0), mode(1280, 720, 60.0)];
        assert_eq!(best_mode(&modes, 720, 60.0), Some(1));
        assert_eq!(best_mode(&modes, 720, 30.0), Some(0));
    }

    #[test]
    fn cameras_have_ids_and_names() {
        for camera in cameras() {
            assert!(
                !camera.id.is_empty() && !camera.name.is_empty(),
                "{camera:?}"
            );
        }
    }

    #[test]
    fn first_camera_delivers_bgra_frames() {
        let Some(device) = cameras().into_iter().next() else {
            return;
        };
        let mut camera = match Camera::open(&device.id, 720, 30.0) {
            Ok(camera) => camera,
            // Busy in another app or blocked by privacy settings.
            Err(e) => {
                eprintln!("skipped: {e}");
                return;
            }
        };
        let (width, height) = camera.size();
        let mut got = None;
        for _ in 0..60 {
            if camera
                .read(|f| got = Some((f.width, f.height, f.data.len(), f.data[3])))
                .unwrap()
            {
                break;
            }
        }
        let (w, h, len, alpha) = got.expect("a frame");
        assert_eq!((w, h), (width, height));
        assert_eq!(len, w as usize * h as usize * 4);
        assert_eq!(alpha, 255);
    }
}
