//! Scene compositor. Not available on Windows yet: it resolves no layers and
//! renders solid black frames of the right size and format, so the preview,
//! the encoder and the recorder all receive valid buffers.
//! TODO(windows): Direct3D 11 compositor over shared NV12 textures.

use crate::config::{ChatHighlight, ChatMessage, Countdown, Scene, TwitchAlert};
use crate::engine::gpu::Renderer;
use crate::engine::sys::{BufferPool, ColorMatrix, PixelBuffer};
use platform::cv::formats::{
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

/// Frame of a source and, when its background is removed, the person mask.
pub struct SourceFrame {
    pub frame: PixelBuffer,
    pub person: Option<PixelBuffer>,
}

/// A resolved layer: content plus its rectangle in canvas coordinates.
#[derive(Clone)]
pub struct Layer {
    frame: PixelBuffer,
    opacity: f32,
}

/// Where a frame is rendered: the program output (full canvas, for the
/// encoder) or the preview (exact on-screen size).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Program,
    Preview(u32, u32),
}

/// GPU state shared by the compositors.
#[derive(Clone)]
pub struct MetalResources {
    _private: (),
}

impl MetalResources {
    pub fn prepare() -> Option<Self> {
        Some(Self { _private: () })
    }
}

/// A render already submitted; `complete_render` returns its frames.
pub struct PendingRender {
    buffer: PixelBuffer,
    preview: Option<PixelBuffer>,
}

/// What only goes to Twitch, on top of the shared output.
pub struct TwitchLayers {
    pub layers: Vec<Layer>,
    pub preview_only: bool,
}

pub struct Compositor {
    /// Natural size of each image or video source, by source id.
    pub native_sizes: HashMap<u64, (f32, f32)>,
    /// Where the chat sits on the canvas, normalized.
    pub chat_rect: Option<(f32, f32, f32, f32)>,
    canvas: (u32, u32),
    out_pool: Option<BufferPool>,
    preview_pool: Option<BufferPool>,
}

/// Fills an NV12 frame with black: luma at `black`, chroma at the midpoint.
fn fill_black(pool: &BufferPool, black: u8) -> Option<PixelBuffer> {
    let mut frame = pool.next_mut()?;
    {
        let mut lock = frame.lock()?;
        lock.plane_mut(0)?.data.fill(black);
        lock.plane_mut(1)?.data.fill(128);
    }
    Some(frame.into_shared())
}

impl Compositor {
    pub fn new(_metal: MetalResources) -> Self {
        Self {
            native_sizes: HashMap::new(),
            chat_rect: None,
            canvas: (1920, 1080),
            out_pool: None,
            preview_pool: None,
        }
    }

    pub fn renderer(&self) -> Renderer {
        Renderer::Pending
    }

    pub fn set_canvas(&mut self, width: u32, height: u32) {
        if self.canvas != (width, height) {
            self.canvas = (width, height);
            self.out_pool = None;
        }
    }

    pub fn release_unused_pools(&mut self, program: bool, preview: bool) {
        if program {
            self.out_pool = None;
        }
        if preview {
            self.preview_pool = None;
        }
    }

    pub fn finish_transition(&self) {}

    pub fn share_images(&mut self, _other: &Compositor) {}

    pub fn clear_images(&self) {}

    pub fn retain_sources(&mut self, _keep: &HashMap<u64, bool>, _chat: Option<Arc<ChatHighlight>>) {}

    pub fn set_twitch_alert(&mut self, _alert: Option<Arc<TwitchAlert>>) {}

    pub fn take_twitch_layers(&mut self) -> Option<TwitchLayers> {
        None
    }

    pub fn shows_twitch_alert(&self) -> bool {
        false
    }

    pub fn take_sizes_changed(&mut self) -> bool {
        false
    }

    pub fn compose_at(
        &mut self,
        _scene: &Scene,
        _now_ms: u64,
        _frame_for: impl FnMut(usize) -> Option<SourceFrame>,
    ) -> Vec<Layer> {
        Vec::new()
    }

    pub fn waiting_for_images(&self) -> bool {
        false
    }

    pub fn has_fresh_images(&self) -> bool {
        false
    }

    pub fn set_clock(&mut self, _tick: Instant) {}

    pub fn animating(&self) -> bool {
        false
    }

    pub fn update_feeds(&mut self, _messages: &Arc<Vec<ChatMessage>>, _live: bool) -> bool {
        false
    }

    pub fn needs_chat_settle(&self) -> bool {
        false
    }

    pub fn render(&mut self, _layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        match target {
            Target::Program => {
                let (w, h) = self.canvas;
                if self.out_pool.as_ref().is_none_or(|p| (p.width, p.height) != (w, h)) {
                    self.out_pool =
                        BufferPool::new(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, ColorMatrix::Bt709);
                }
                fill_black(self.out_pool.as_ref()?, 16)
            }
            Target::Preview(pw, ph) => {
                let (pw, ph) = (pw.max(16) & !1, ph.max(16) & !1);
                if self.preview_pool.as_ref().is_none_or(|p| (p.width, p.height) != (pw, ph)) {
                    self.preview_pool =
                        BufferPool::new(pw, ph, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, ColorMatrix::Bt601);
                }
                fill_black(self.preview_pool.as_ref()?, 0)
            }
        }
    }

    pub fn render_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        let pending = self.submit_frame(layers, target, preview_size)?;
        self.complete_render(pending)
    }

    pub fn submit_frame(
        &mut self,
        layers: &[Layer],
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let buffer = self.render(layers, target)?;
        let preview = preview_size.and_then(|(w, h)| self.render(&[], Target::Preview(w, h)));
        Some(PendingRender { buffer, preview })
    }

    pub fn submit_transition(
        &mut self,
        first: &[Layer],
        _second: Option<&[Layer]>,
        _opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        self.submit_frame(first, target, preview_size)
    }

    pub fn complete_render(&mut self, pending: PendingRender) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        Some((pending.buffer, pending.preview))
    }

    pub fn full_layer(&self, frame: PixelBuffer, opacity: f32) -> Layer {
        Layer { frame, opacity }
    }

    pub fn render_preview_from_output(&mut self, output: &PixelBuffer, pw: u32, ph: u32) -> Option<PixelBuffer> {
        let layer = self.full_layer(output.clone(), 1.0);
        self.render(&[layer], Target::Preview(pw, ph))
    }
}

/// Pixel size of an image on disk. TODO(windows): WIC.
pub fn image_size(_path: &str) -> Option<(f32, f32)> {
    None
}

/// Box size of a countdown. TODO(windows): DirectWrite text measuring.
pub fn countdown_size(_countdown: &Countdown) -> Option<(f32, f32)> {
    None
}
