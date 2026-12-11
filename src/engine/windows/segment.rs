//! Background removal without a green screen: a person segmentation model run
//! by Windows ML (on the GPU through DirectML, or on the CPU when there is no
//! usable GPU) computes a person mask for each new frame. The mask is smoothed
//! over time where the image is still. There is only a thread (and work) while
//! a visible source asks for it.

use crate::engine::capture::{FrameSlot, MaskedSlot};
use crate::engine::sys::{BufferPool, ColorMatrix, PixelBuffer};
use platform::cv::formats::{
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_OneComponent8,
};
use platform::ml::{self, Device, PersonSegmenter};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Size of the mask: the model's input and output.
const W: usize = ml::WIDTH;
const H: usize = ml::HEIGHT;

pub struct Segmenter {
    pub output: Arc<MaskedSlot>,
    /// "Fast" quality instead of "balanced". The Windows model is small enough
    /// for both, so it only matters on macOS.
    pub fast: bool,
    stop: Arc<AtomicBool>,
}

impl Segmenter {
    /// `active`: whether something uses the frames. While nothing does (hidden
    /// window, no stream or recording) no mask is computed.
    pub fn start(input: Arc<FrameSlot>, fast: bool, active: Arc<AtomicBool>) -> Self {
        let output = Arc::new(MaskedSlot::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (out, flag) = (output.clone(), stop.clone());
        if let Err(e) = std::thread::Builder::new()
            .name("midulive-segment".into())
            .spawn(move || {
                platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
                run(&input, &out, &flag, &active)
            })
        {
            log::warn!("Could not start the person segmentation: {e}");
        }
        Self { output, fast, stop }
    }
}

impl Drop for Segmenter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The model on the GPU, or on the CPU when the GPU cannot run it.
fn load() -> Option<PersonSegmenter> {
    match PersonSegmenter::new(Device::Gpu) {
        Ok(segmenter) => return Some(segmenter),
        Err(e) => log::warn!("Windows ML cannot use the GPU, segmenting on the CPU: {e}"),
    }
    match PersonSegmenter::new(Device::Cpu) {
        Ok(segmenter) => Some(segmenter),
        Err(e) => {
            log::warn!("Windows ML could not load the person segmentation model: {e}");
            None
        }
    }
}

fn run(input: &FrameSlot, output: &MaskedSlot, stop: &AtomicBool, active: &AtomicBool) {
    let mut segmenter: Option<PersonSegmenter> = None;
    let mut loaded = false;
    let mut image = Image::default();
    let mut matte = Matte::default();
    let mut generation = 0u64;
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        let Some((frame, next)) = input.wait_newer(generation, Duration::from_millis(200)) else {
            continue;
        };
        generation = next;
        if !active.load(Ordering::Relaxed) {
            continue;
        }
        // Loaded on first use, on this thread, which is the only one using it.
        if !loaded {
            loaded = true;
            segmenter = load();
        }
        let Some(model) = segmenter.as_mut() else {
            continue;
        };
        if !image.read(&frame) {
            continue;
        }
        match model.segment(&image.rgb) {
            Ok(mask) => {
                matte.update(mask, &image.luma);
                if let Some(mask) = matte.publishable() {
                    output.publish(frame, mask);
                }
            }
            Err(e) => {
                if !warned {
                    warned = true;
                    log::warn!("Windows ML could not segment the frame: {e}");
                }
            }
        }
    }
}

/// A frame scaled down to the model's size: RGB from 0 to 1 and its luma.
#[derive(Default)]
struct Image {
    rgb: Vec<f32>,
    luma: Vec<u8>,
    /// Source column of each grid column, for frames `columns_for` wide.
    columns: Vec<usize>,
    columns_for: usize,
}

impl Image {
    /// Samples `frame` on a `W`×`H` grid, averaging 2×2 pixels (less sensor
    /// noise). Reads NV12 or BGRA; returns false for anything else.
    fn read(&mut self, frame: &PixelBuffer) -> bool {
        let (fw, fh) = (frame.width(), frame.height());
        if fw < 2 || fh < 2 {
            return false;
        }
        let planar = frame.is_planar();
        if !planar && frame.pixel_format() != kCVPixelFormatType_32BGRA {
            return false;
        }
        let Some(lock) = frame.lock_read() else {
            return false;
        };
        let Some(luma_plane) = lock.plane(0) else {
            return false;
        };
        let bytes_per_pixel = if planar { 1 } else { 4 };
        let row_bytes = fw * bytes_per_pixel;
        if luma_plane.stride < row_bytes
            || luma_plane.data.len() < (fh - 1) * luma_plane.stride + row_bytes
        {
            return false;
        }
        let chroma = if planar {
            let Some(plane) = lock.plane(1) else {
                return false;
            };
            let (cw, ch) = (fw.div_ceil(2) * 2, fh.div_ceil(2));
            if plane.stride < cw || plane.data.len() < (ch - 1) * plane.stride + cw {
                return false;
            }
            Some(plane)
        } else {
            None
        };
        let to_rgb = Yuv::of(frame);

        if self.columns_for != fw {
            self.columns_for = fw;
            self.columns = (0..W).map(|x| column(x, fw)).collect();
        }
        self.rgb.resize(W * H * 3, 0.0);
        self.luma.resize(W * H, 0);
        for y in 0..H {
            let fy = ((2 * y + 1) * fh / (2 * H)).min(fh - 2);
            let (top, bottom) = (
                luma_plane.row(fy, row_bytes),
                luma_plane.row(fy + 1, row_bytes),
            );
            let uv = chroma
                .as_ref()
                .map(|plane| plane.row(fy / 2, fw.div_ceil(2) * 2));
            for (x, &fx) in self.columns.iter().enumerate() {
                let i = y * W + x;
                let rgb = &mut self.rgb[i * 3..i * 3 + 3];
                if let Some(uv) = uv {
                    let sum = top[fx] as u32
                        + top[fx + 1] as u32
                        + bottom[fx] as u32
                        + bottom[fx + 1] as u32;
                    let luma = (sum / 4) as u8;
                    let c = fx / 2 * 2;
                    self.luma[i] = luma;
                    rgb.copy_from_slice(&to_rgb.rgb(luma, uv[c], uv[c + 1]));
                } else {
                    let (a, b) = (&top[fx * 4..fx * 4 + 8], &bottom[fx * 4..fx * 4 + 8]);
                    let channel = |k: usize| {
                        (a[k] as u32 + a[k + 4] as u32 + b[k] as u32 + b[k + 4] as u32) as f32
                    };
                    let (blue, green, red) = (channel(0), channel(1), channel(2));
                    self.luma[i] = ((blue * 29.0 + green * 150.0 + red * 77.0) / 1024.0) as u8;
                    rgb.copy_from_slice(&[red / 1020.0, green / 1020.0, blue / 1020.0]);
                }
            }
        }
        true
    }
}

/// The left pixel of the 2×2 block sampled for grid column `x`.
fn column(x: usize, frame_width: usize) -> usize {
    ((2 * x + 1) * frame_width / (2 * W)).min(frame_width - 2)
}

/// YCbCr to RGB conversion of a frame.
struct Yuv {
    full_range: bool,
    /// Red from Cr, green from Cb and Cr, blue from Cb.
    rv: f32,
    gu: f32,
    gv: f32,
    bu: f32,
}

impl Yuv {
    fn of(frame: &PixelBuffer) -> Self {
        let full_range = frame.pixel_format() == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
        if frame.is_bt601() {
            Self {
                full_range,
                rv: 1.402,
                gu: 0.344_136,
                gv: 0.714_136,
                bu: 1.772,
            }
        } else {
            Self {
                full_range,
                rv: 1.5748,
                gu: 0.187_324,
                gv: 0.468_124,
                bu: 1.8556,
            }
        }
    }

    fn rgb(&self, y: u8, u: u8, v: u8) -> [f32; 3] {
        let (y, u, v) = if self.full_range {
            (
                y as f32 / 255.0,
                (u as f32 - 128.0) / 255.0,
                (v as f32 - 128.0) / 255.0,
            )
        } else {
            (
                (y as f32 - 16.0) / 219.0,
                (u as f32 - 128.0) / 224.0,
                (v as f32 - 128.0) / 224.0,
            )
        };
        [
            (y + self.rv * v).clamp(0.0, 1.0),
            (y - self.gu * u - self.gv * v).clamp(0.0, 1.0),
            (y + self.bu * u).clamp(0.0, 1.0),
        ]
    }
}

/// Weight of the new mask where the image is still: the model hesitates frame
/// to frame on ambiguous things (a microphone, an object with a face) and that
/// shows as flicker.
const STILL_WEIGHT: f32 = 0.2;
/// Luma difference (0-255) taken as sensor noise…
const LUMA_NOISE: f32 = 6.0;
/// …and from which it is real motion: there the new mask rules, with no trail.
const LUMA_MOTION: f32 = 30.0;

/// Temporal smoothing of the mask, at the model's resolution.
#[derive(Default)]
struct Matte {
    /// Smoothed mask (0..1).
    value: Vec<f32>,
    /// Luma of the previous frame, on the mask's grid.
    luma: Vec<u8>,
    pool: Option<BufferPool>,
}

impl Matte {
    fn update(&mut self, mask: &[f32], luma: &[u8]) {
        if self.value.len() != mask.len() {
            // First frame: no history to smooth.
            self.value = mask.to_vec();
            self.luma = luma.to_vec();
        } else {
            smooth(&mut self.value, &mut self.luma, mask, luma);
        }
    }

    /// The smoothed mask as a one-channel buffer.
    fn publishable(&mut self) -> Option<PixelBuffer> {
        if self.pool.is_none() {
            self.pool = BufferPool::new(
                W as u32,
                H as u32,
                kCVPixelFormatType_OneComponent8,
                ColorMatrix::Bt709,
            );
        }
        let mut target = self.pool.as_ref()?.next_mut()?;
        {
            let mut lock = target.lock()?;
            let plane = lock.plane_mut(0)?;
            let stride = plane.stride;
            for (row, values) in self.value.chunks_exact(W).enumerate() {
                let start = (row * stride).min(plane.data.len());
                let end = (start + W.min(stride)).min(plane.data.len());
                for (o, v) in plane.data[start..end].iter_mut().zip(values) {
                    *o = (v * 255.0 + 0.5) as u8;
                }
            }
        }
        Some(target.into_shared())
    }
}

/// Blends the new mask into the accumulated one: a lot where the image is
/// still (removes the flicker) and fully where it moves (no trail).
fn smooth(value: &mut [f32], prev_luma: &mut [u8], mask: &[f32], luma: &[u8]) {
    for i in 0..value.len() {
        let delta = luma[i].abs_diff(prev_luma[i]) as f32;
        prev_luma[i] = luma[i];
        let motion = ((delta - LUMA_NOISE) / (LUMA_MOTION - LUMA_NOISE)).clamp(0.0, 1.0);
        let weight = STILL_WEIGHT + (1.0 - STILL_WEIGHT) * motion;
        value[i] += (mask[i] - value[i]) * weight;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform::cv::formats::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;

    /// A microphone appears and disappears in alternate frames on a still image.
    #[test]
    fn still_flicker_settles_instead_of_blinking() {
        let (mut value, mut luma) = (vec![1.0], vec![100]);
        let mut seen = Vec::new();
        for i in 0..40 {
            let mask = if i % 2 == 0 { 0.0 } else { 1.0 };
            smooth(&mut value, &mut luma, &[mask], &[102]);
            seen.push(value[0]);
        }
        let tail = &seen[20..];
        let (lo, hi) = tail
            .iter()
            .fold((1.0f32, 0.0f32), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        assert!(hi - lo < 0.25, "swings between {lo} and {hi}");
    }

    #[test]
    fn motion_follows_the_new_mask_at_once() {
        let (mut value, mut luma) = (vec![1.0], vec![40]);
        smooth(&mut value, &mut luma, &[0.0], &[160]);
        assert!(value[0] < 0.01, "trail: {}", value[0]);
        assert_eq!(luma[0], 160);
    }

    #[test]
    fn sensor_noise_counts_as_still() {
        let (mut value, mut luma) = (vec![0.0], vec![50]);
        smooth(&mut value, &mut luma, &[1.0], &[54]);
        assert!((value[0] - STILL_WEIGHT).abs() < 1e-6);
    }

    /// A frame of `format` filled with one color: BGRA bytes, or Y, Cb, Cr.
    fn solid(format: u32, matrix: ColorMatrix, color: [u8; 3]) -> PixelBuffer {
        let mut frame = BufferPool::new(640, 360, format, matrix)
            .unwrap()
            .next_mut()
            .unwrap();
        {
            let mut lock = frame.lock().unwrap();
            if format == kCVPixelFormatType_32BGRA {
                let plane = lock.plane_mut(0).unwrap();
                for px in plane.data.chunks_exact_mut(4) {
                    px.copy_from_slice(&[color[0], color[1], color[2], 255]);
                }
            } else {
                lock.plane_mut(0).unwrap().data.fill(color[0]);
                let chroma = lock.plane_mut(1).unwrap();
                for uv in chroma.data.chunks_exact_mut(2) {
                    uv.copy_from_slice(&[color[1], color[2]]);
                }
            }
        }
        frame.into_shared()
    }

    fn close(actual: &[f32], expected: [f32; 3]) {
        for (a, e) in actual.iter().zip(expected) {
            assert!((a - e).abs() < 0.01, "{actual:?} is not {expected:?}");
        }
    }

    #[test]
    fn frames_become_the_models_rgb() {
        let mut image = Image::default();
        // BGRA orange.
        assert!(image.read(&solid(
            kCVPixelFormatType_32BGRA,
            ColorMatrix::Bt709,
            [0, 128, 255]
        )));
        assert_eq!(image.rgb.len(), W * H * 3);
        close(&image.rgb[..3], [1.0, 128.0 / 255.0, 0.0]);
        close(&image.rgb[image.rgb.len() - 3..], [1.0, 128.0 / 255.0, 0.0]);
        assert_eq!(image.luma[0], ((128 * 150 + 255 * 77) >> 8) as u8);

        // BT.709 video-range red: Y 63, Cb 102, Cr 240.
        let red = solid(
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            ColorMatrix::Bt709,
            [63, 102, 240],
        );
        assert!(image.read(&red));
        close(&image.rgb[..3], [1.0, 0.0, 0.0]);
        assert_eq!(image.luma[W * H - 1], 63);

        // Full-range mid gray.
        let gray = solid(
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            ColorMatrix::Bt709,
            [128, 128, 128],
        );
        assert!(image.read(&gray));
        close(&image.rgb[..3], [128.0 / 255.0; 3]);
    }

    #[test]
    fn masks_are_published_as_one_channel_buffers() {
        let mut matte = Matte::default();
        let mask: Vec<f32> = (0..W * H)
            .map(|i| if i % W < W / 2 { 1.0 } else { 0.0 })
            .collect();
        matte.update(&mask, &vec![80; W * H]);
        let published = matte.publishable().unwrap();
        assert_eq!((published.width(), published.height()), (W, H));
        assert_eq!(published.pixel_format(), kCVPixelFormatType_OneComponent8);
        let lock = published.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        let row = plane.row(H / 2, W);
        assert_eq!((row[0], row[W - 1]), (255, 0));
    }

    /// End to end: a frame in, a mask out, while something consumes frames.
    #[test]
    fn segments_published_frames_while_active() {
        let input = Arc::new(FrameSlot::default());
        let active = Arc::new(AtomicBool::new(true));
        let segmenter = Segmenter::start(input.clone(), false, active);
        let frame = solid(kCVPixelFormatType_32BGRA, ColorMatrix::Bt709, [90, 90, 90]);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while segmenter.output.get().is_none() && std::time::Instant::now() < deadline {
            input.publish(frame.clone());
            std::thread::sleep(Duration::from_millis(50));
        }
        let (_, mask) = segmenter.output.get().expect("a mask within 20 s");
        assert_eq!((mask.width(), mask.height()), (W, H));
    }
}
