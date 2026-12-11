//! The compositor's Direct3D 11 path: turns layers into quads for
//! `platform::d3d` and keeps the uploaded images between frames.

use super::{Content, Layer, Raster, background};
use platform::cv::{PixelBuffer, PixelBufferMut};
use platform::d3d::{Fill, FramePool, Gpu, Quad, Shape, Targets, Texture};
use std::collections::HashMap;
use std::sync::Arc;

/// Renders an image stays uploaded after it was last drawn.
const KEEP_RENDERS: u64 = 8;

pub(super) struct GpuState {
    gpu: Arc<Gpu>,
    program: Option<Targets>,
    preview: Option<Targets>,
    /// Program frames kept on the GPU (see `Output::Frame`).
    frames: FramePool,
    /// Uploaded rasters by address; the `Arc` keeps the address from being reused.
    rasters: HashMap<usize, (Arc<Raster>, Texture, u64)>,
    renders: u64,
}

/// Where a render goes.
pub(super) enum Output<'a> {
    /// Read back into this buffer.
    Buffer(&'a mut PixelBufferMut),
    /// Kept on the GPU as an NV12 frame of this size, read back only if
    /// someone reads its pixels. Needs `Gpu::nv12_frames`.
    Frame(u32, u32),
}

/// What a layer is drawn with.
enum Source {
    Color(u32),
    Frame(usize),
    Raster(usize),
}

impl GpuState {
    /// The device this state renders with.
    pub(super) fn device(&self) -> &Arc<Gpu> {
        &self.gpu
    }

    pub(super) fn new(gpu: Arc<Gpu>) -> Self {
        Self {
            gpu,
            program: None,
            preview: None,
            frames: FramePool::default(),
            rasters: HashMap::new(),
            renders: 0,
        }
    }

    /// Same contract as the CPU path of `render_mix`: `first`, then `second`
    /// on top at `opacity`, or `first` fading to black at `opacity`. Returns
    /// the frame for `Output::Frame`, `None` inside for `Output::Buffer`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render(
        &mut self,
        canvas: (f32, f32),
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        preview: bool,
        out: Output<'_>,
        bt601: bool,
        video_range: bool,
    ) -> Option<Option<PixelBuffer>> {
        self.renders += 1;
        let size = match &out {
            Output::Buffer(b) => (b.width() as u32, b.height() as u32),
            Output::Frame(w, h) => (*w, *h),
        };
        let (tw, th) = (size.0 as f32, size.1 as f32);
        let (skip, color) = background(first, canvas);
        let mut drawn: Vec<(&Layer, f32)> = first[skip..].iter().map(|l| (l, 1.0)).collect();
        if let Some(second) = second {
            drawn.extend(second.iter().map(|l| (l, opacity)));
        }

        // Upload first, so the quads can borrow every texture at once.
        let mut frames = Vec::new();
        let mut masks = Vec::with_capacity(drawn.len());
        let mut sources = Vec::with_capacity(drawn.len());
        // A layer that cannot be uploaded fails the whole call, so the CPU
        // path draws the frame instead of publishing it without that layer.
        for &(layer, _) in &drawn {
            masks.push(match &layer.fx.person {
                Some(mask) => {
                    let Some(texture) = self.gpu.upload_frame(mask) else {
                        log::warn!("Direct3D 11 could not upload a person mask");
                        return None;
                    };
                    Some(texture)
                }
                None => None,
            });
            sources.push(match &layer.content {
                Content::Color(c) => Some(Source::Color(*c)),
                Content::Frame(frame) => {
                    let Some(texture) = self.gpu.upload_frame(frame) else {
                        log::warn!("Direct3D 11 could not upload a frame");
                        return None;
                    };
                    frames.push(texture);
                    Some(Source::Frame(frames.len() - 1))
                }
                // An empty image draws nothing, as on the CPU.
                Content::Raster(raster) if raster.width == 0 || raster.height == 0 => None,
                Content::Raster(raster) => {
                    let Some(key) = self.raster(raster) else {
                        log::warn!("Direct3D 11 could not upload an image");
                        return None;
                    };
                    Some(Source::Raster(key))
                }
            });
        }

        let (sx, sy) = (tw / canvas.0.max(1.0), th / canvas.1.max(1.0));
        let mut quads = Vec::with_capacity(drawn.len() + 1);
        for ((&(layer, mul), source), mask) in drawn.iter().zip(&sources).zip(&masks) {
            let Some(source) = source else { continue };
            // Same quantized opacity as the CPU path.
            let alpha = ((layer.opacity * mul).clamp(0.0, 1.0) * 256.0) as u32;
            if alpha == 0 {
                continue;
            }
            let fill = match *source {
                Source::Color(c) => Fill::Color(c),
                Source::Frame(i) => Fill::Texture(&frames[i]),
                Source::Raster(key) => Fill::Texture(&self.rasters[&key].1),
            };
            let (lx, ly, lw, lh) = (layer.x * sx, layer.y * sy, layer.w * sx, layer.h * sy);
            let edge = |v: f32, max: f32| (v.round().max(0.0) as u32).min(max as u32);
            quads.push(Quad {
                fill,
                bounds: [
                    edge(lx, tw),
                    edge(ly, th),
                    edge(lx + lw, tw),
                    edge(ly + lh, th),
                ],
                rect: [lx, ly, lw, lh],
                region: layer.region,
                opacity: alpha as f32 / 256.0,
                shape: layer.fx.shape.map(|shape| Shape {
                    center: (layer.x + layer.w / 2.0, layer.y + layer.h / 2.0),
                    half: (shape.w / 2.0, shape.h / 2.0),
                    radius: shape.radius,
                    border: shape.border,
                    border_rgb: shape.border_rgb,
                    scale: (sx, sy),
                    shadow: layer.fx.shadow,
                }),
                person: mask.as_ref(),
            });
        }
        if second.is_none() && opacity < 1.0 {
            let k = (opacity.clamp(0.0, 1.0) * 256.0) as u32;
            quads.push(Quad {
                fill: Fill::Color(0),
                bounds: [0, 0, tw as u32, th as u32],
                rect: [0.0, 0.0, tw, th],
                region: super::FULL_REGION,
                opacity: 1.0 - k as f32 / 256.0,
                shape: None,
                person: None,
            });
        }

        let targets = if preview {
            &mut self.preview
        } else {
            &mut self.program
        };
        let done = match out {
            Output::Buffer(out) => self
                .gpu
                .render(targets, color, &quads, out, bt601, video_range)
                .map(|()| None),
            Output::Frame(..) => self
                .gpu
                .render_frame(
                    targets,
                    color,
                    &quads,
                    size,
                    bt601,
                    video_range,
                    &mut self.frames,
                )
                .map(Some),
        };
        let renders = self.renders;
        self.rasters
            .retain(|_, (_, _, last)| renders - *last <= KEEP_RENDERS);
        done
    }

    /// The uploaded texture of `raster`, uploading it on first use.
    fn raster(&mut self, raster: &Arc<Raster>) -> Option<usize> {
        let key = Arc::as_ptr(raster) as usize;
        if let Some(entry) = self.rasters.get_mut(&key) {
            entry.2 = self.renders;
            return Some(key);
        }
        let texture = self
            .gpu
            .upload_premultiplied(raster.width, raster.height, &raster.data)?;
        self.rasters
            .insert(key, (raster.clone(), texture, self.renders));
        Some(key)
    }
}
