//! Scene compositor. It resolves the scene into layers (solid colors and live
//! frames with crop, "contain" fit and opacity), blends them into a canvas at
//! the target size and writes NV12 for the encoder or the preview. It draws
//! with Direct3D 11 (see `compose_gpu`) and falls back to the CPU path here,
//! which the GPU mirrors pixel for pixel.
//! Image files are decoded with WIC off the render thread; text and countdowns
//! are drawn with DirectWrite, like the chat highlight card (see `chat`).

#[path = "chat.rs"]
mod chat;
#[path = "chat_feed.rs"]
mod chat_feed;
#[path = "compose_gpu.rs"]
mod compose_gpu;
#[path = "twitch_alerts.rs"]
mod twitch_alerts;

use crate::config::{
    ChatHighlight, ChatMessage, ChatOverlayStyle, Countdown, CountdownFont, CountdownStyle,
    CountdownWeight, Mask, Scene, SourceKind, contain,
};
use crate::engine::gpu::Renderer;
use crate::engine::sys::{BufferPool, ColorMatrix, PixelBuffer};
use platform::cv::formats::{
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_OneComponent8,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use chat::{CHAT_EXIT, CHAT_RADIUS, ChatPose};

/// Frame of a source and, when its background is removed, the person mask.
pub struct SourceFrame {
    pub frame: PixelBuffer,
    pub person: Option<PixelBuffer>,
}

/// Pixels with alpha: premultiplied BGRA, top-down, `width * 4` bytes per row.
struct Raster {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

#[derive(Clone)]
enum Content {
    Color(u32),
    Frame(PixelBuffer),
    Raster(Arc<Raster>),
}

/// Image of a source, loaded once for the kind it was loaded for.
struct CachedImage {
    kind: SourceKind,
    raster: Option<Arc<Raster>>,
    /// Pending background load.
    loading: Option<mpsc::Receiver<Option<Raster>>>,
}

/// Images by source id, shared by the compositors of both canvases.
#[derive(Default)]
struct ImageCache {
    images: HashMap<u64, CachedImage>,
    /// Grows each time a background load finishes.
    loaded_seq: u64,
}

/// A drawn text card and what it was drawn from.
struct TextCard {
    text: String,
    font: platform::text::Font,
    rgb: u32,
    backdrop: Option<platform::text::Backdrop>,
    raster: Option<Arc<Raster>>,
}

/// A resolved layer: content plus its rectangle in canvas coordinates.
#[derive(Clone)]
pub struct Layer {
    content: Content,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    opacity: f32,
    /// Visible part of the frame, normalized (u0, v0, u1, v1).
    region: [f32; 4],
    fx: Fx,
}

/// Rounded box centered on its layer, in canvas pixels, with an inner border.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape {
    w: f32,
    h: f32,
    radius: f32,
    border: f32,
    border_rgb: u32,
}

/// Effects of a layer: clipped to `shape`, or, with `shadow` (blur, alpha),
/// drawn as the soft shadow of that shape. With `person` (a one-channel
/// mask over the whole frame), only the person is drawn, and the shadow is
/// the person's blurred silhouette instead of the shape.
#[derive(Clone, Debug, Default)]
struct Fx {
    shape: Option<Shape>,
    shadow: Option<(f32, f32)>,
    person: Option<PixelBuffer>,
}

const FULL_REGION: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
/// Consecutive failed GPU renders before the compositor stays on the CPU.
const GPU_FAILURES: u32 = 3;
/// How long the compositor stays on the CPU before trying the GPU again.
const GPU_RETRY: Duration = Duration::from_secs(5);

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
    /// Where the chat message sits on the canvas, in canvas pixels (x, y, w, h).
    pub chat_rect: Option<(f32, f32, f32, f32)>,
    canvas: (u32, u32),
    sizes_changed: bool,
    out_pool: Option<BufferPool>,
    preview_pool: Option<BufferPool>,
    /// RGB scratch canvas, reused between renders.
    rgb: Vec<u8>,
    cache: Rc<RefCell<ImageCache>>,
    /// `loaded_seq` of the cache when this compositor last composed.
    seen_loaded_seq: u64,
    /// Text and countdown cards by source id, redrawn only when they change.
    texts: HashMap<u64, TextCard>,
    /// Highlighted chat message, and since when it comes in.
    chat: Option<Arc<ChatHighlight>>,
    chat_since: Option<Instant>,
    /// The previous message while it goes away: since when, and from where.
    chat_leaving: Option<(Arc<ChatHighlight>, Instant, ChatPose)>,
    /// Instant of the frame being composed.
    clock: Instant,
    /// The rested state (fully in or fully out) is still to be composed.
    chat_settling: bool,
    /// Chat cards by source id: message, wrap width and drawn card.
    chats: HashMap<u64, ChatCard>,
    /// "Chat" sources by id.
    feeds: HashMap<u64, chat_feed::Feed>,
    /// The chat messages the feeds were last given, and whether live.
    feed_messages: Arc<Vec<ChatMessage>>,
    feed_live: bool,
    /// The Twitch alert on view and the cards drawn for it, by source id.
    alert: twitch_alerts::Shown,
    alerts: HashMap<u64, twitch_alerts::AlertCard>,
    /// Layers of the "Twitch alerts" sources, kept out of the shared output.
    twitch_layers: Vec<Layer>,
    /// Only test alerts among them: they go to the preview, not the stream.
    twitch_preview_only: bool,
    /// Direct3D 11 path; `None` draws on the CPU.
    gpu: Option<compose_gpu::GpuState>,
    /// Consecutive GPU renders that failed.
    gpu_failures: u32,
    /// When the GPU was last set up or given up; retried after `GPU_RETRY`.
    gpu_retry: Instant,
}

struct ChatCard {
    chat: Arc<ChatHighlight>,
    wrap: f32,
    raster: Option<Arc<Raster>>,
}

impl Compositor {
    pub fn new(_metal: MetalResources) -> Self {
        Self {
            native_sizes: HashMap::new(),
            chat_rect: None,
            canvas: (1920, 1080),
            sizes_changed: false,
            out_pool: None,
            preview_pool: None,
            rgb: Vec::new(),
            cache: Rc::default(),
            seen_loaded_seq: 0,
            texts: HashMap::new(),
            chat: None,
            chat_since: None,
            chat_leaving: None,
            clock: Instant::now(),
            chat_settling: false,
            chats: HashMap::new(),
            feeds: HashMap::new(),
            feed_messages: Arc::default(),
            feed_live: false,
            alert: Default::default(),
            alerts: HashMap::new(),
            twitch_layers: Vec::new(),
            twitch_preview_only: false,
            gpu: platform::d3d::shared().map(compose_gpu::GpuState::new),
            gpu_failures: 0,
            gpu_retry: Instant::now(),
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
        if !program {
            self.out_pool = None;
        }
        if !preview {
            self.preview_pool = None;
        }
        if !program && !preview {
            self.feeds.clear();
        }
    }

    pub fn finish_transition(&self) {}

    pub fn share_images(&mut self, other: &Compositor) {
        self.cache = other.cache.clone();
    }

    /// Both canvases are idle; images load again when they wake up.
    pub fn clear_images(&self) {
        self.cache.borrow_mut().images.clear();
    }

    pub fn retain_sources(&mut self, keep: &HashMap<u64, bool>, chat: Option<Arc<ChatHighlight>>) {
        let previous = self.native_sizes.len();
        self.native_sizes.retain(|id, _| keep.contains_key(id));
        self.cache
            .borrow_mut()
            .images
            .retain(|id, _| keep.get(id) == Some(&true));
        self.texts.retain(|id, _| keep.get(id) == Some(&true));
        self.chats.retain(|id, _| keep.get(id) == Some(&true));
        self.feeds.retain(|id, _| keep.get(id) == Some(&true));
        self.sizes_changed |= self.native_sizes.len() != previous;
        // A new message comes in once the previous one has gone away; the same
        // message with new details (its picture arrived) just redraws.
        let chat_changed = self.chat != chat;
        let same_message =
            matches!((&self.chat, &chat), (Some(old), Some(new)) if old.key == new.key);
        if chat_changed && !same_message {
            let pose = self.chat_entrance();
            if let Some(old) = self.chat.take().filter(|_| pose.opacity > 0.0) {
                self.chat_leaving = Some((old, self.clock, pose));
            }
            let free = self
                .chat_leaving
                .as_ref()
                .map_or(self.clock, |(_, since, _)| {
                    self.clock.max(*since + CHAT_EXIT)
                });
            self.chat_since = chat.is_some().then_some(free);
            self.chat_settling = true;
        }
        self.chat = chat;
    }

    fn note_size(&mut self, id: u64, size: (f32, f32)) {
        self.sizes_changed |= self.native_sizes.insert(id, size) != Some(size);
    }

    pub fn take_sizes_changed(&mut self) -> bool {
        std::mem::take(&mut self.sizes_changed)
    }

    /// Resolves the scene into layers (does not render yet).
    pub fn compose_at(
        &mut self,
        scene: &Scene,
        now_ms: u64,
        mut frame_for: impl FnMut(usize) -> Option<SourceFrame>,
    ) -> Vec<Layer> {
        self.chat_rect = None;
        self.twitch_layers.clear();
        self.twitch_preview_only = false;
        let mut layers = Vec::with_capacity(scene.sources.len());
        for (index, source) in scene.sources.iter().enumerate() {
            if !source.visible || source.w < 1.0 || source.h < 1.0 || source.opacity <= 0.001 {
                self.feeds.remove(&source.id);
                continue;
            }
            let content = match &source.kind {
                SourceKind::Color { rgb } => {
                    self.note_size(source.id, (source.w, source.h));
                    layers.push(Layer {
                        content: Content::Color(*rgb),
                        x: source.x,
                        y: source.y,
                        w: source.w,
                        h: source.h,
                        opacity: source.opacity,
                        region: FULL_REGION,
                        fx: Fx::default(),
                    });
                    continue;
                }
                SourceKind::Display { .. }
                | SourceKind::Window { .. }
                | SourceKind::Camera { .. }
                | SourceKind::Video { .. }
                | SourceKind::Browser(_) => {
                    frame_for(index).map(|s| (Content::Frame(s.frame), s.person))
                }
                SourceKind::Image { path } => {
                    let image = self.file_image(source.id, &source.kind, path);
                    self.seen_loaded_seq = self.cache.borrow().loaded_seq;
                    image.map(|i| (Content::Raster(i), None))
                }
                SourceKind::Text { text, size, rgb } => self
                    .text_card(source.id, text, text_font(*size), *rgb, None)
                    .map(|i| (Content::Raster(i), None)),
                SourceKind::Countdown(countdown) => {
                    let style = &countdown.style;
                    let text = countdown.display_text(now_ms);
                    self.text_card(
                        source.id,
                        &text,
                        countdown_font(style),
                        style.rgb,
                        backdrop(style),
                    )
                    .map(|i| (Content::Raster(i), None))
                }
                SourceKind::Chat(style) => {
                    self.push_chat(&mut layers, source, style);
                    continue;
                }
                SourceKind::ChatFeed(style) => {
                    self.note_size(source.id, (source.w, source.h));
                    let feed = self
                        .feeds
                        .entry(source.id)
                        .or_insert_with(|| chat_feed::Feed::new(style));
                    feed.draw(source, style, self.feed_live, &mut layers);
                    continue;
                }
                SourceKind::TwitchAlerts(style) => {
                    self.compose_twitch_alerts(source, style);
                    continue;
                }
            };
            let Some((content, person)) = content else {
                continue;
            };
            let (iw, ih) = match &content {
                Content::Frame(frame) => (frame.width() as f32, frame.height() as f32),
                Content::Raster(raster) => (raster.width as f32, raster.height as f32),
                Content::Color(_) => continue,
            };
            if iw < 1.0 || ih < 1.0 {
                continue;
            }
            // The uncropped size is the reference for the crop.
            self.note_size(source.id, (iw, ih));
            let ((x, y, w, h), _) = contain(source.rect(), source.crop.visible((iw, ih)));
            let region = source.crop.uv((iw, ih));
            // Same mask, border and shadow as the macOS shader.
            let effects = &source.effects;
            let person = person.filter(|_| effects.remove_background);
            let radius = match effects.mask {
                Mask::None => 0.0,
                Mask::Rounded => effects.radius.max(0.0),
                Mask::Circle => 1.0e6,
            };
            let border = effects.border_width.clamp(0.0, w.min(h) / 2.0);
            // A circle is a real circle, centered on the image (not a capsule).
            let (shape_w, shape_h) = if effects.mask == Mask::Circle {
                (w.min(h), w.min(h))
            } else {
                (w, h)
            };
            let shape = Shape {
                w: shape_w,
                h: shape_h,
                radius,
                border,
                border_rgb: effects.border_rgb,
            };
            if effects.shadow {
                let blur = (w.min(h) * 0.05).clamp(6.0, 48.0);
                let dy = blur * 0.45;
                // The person's silhouette casts its shadow in the same
                // rectangle; the shape, in one enlarged so the blur fits.
                let (sx, sy, sw, sh) = if person.is_some() {
                    (x, y + dy, w, h)
                } else {
                    (
                        x - blur * 1.5,
                        y - blur * 1.5 + dy,
                        w + blur * 3.0,
                        h + blur * 3.0,
                    )
                };
                layers.push(Layer {
                    content: Content::Color(0),
                    x: sx,
                    y: sy,
                    w: sw,
                    h: sh,
                    opacity: source.opacity,
                    region,
                    fx: Fx {
                        shape: Some(shape),
                        shadow: Some((blur, 0.5)),
                        person: person.clone(),
                    },
                });
            }
            let shaped = effects.mask != Mask::None || border > 0.0;
            layers.push(Layer {
                content,
                x,
                y,
                w,
                h,
                opacity: source.opacity,
                region,
                fx: Fx {
                    shape: shaped.then_some(shape),
                    shadow: None,
                    person,
                },
            });
        }
        self.chat_settling &= self.chat_animating();
        self.alert.settling &= self.alert.animating(self.clock);
        layers
    }

    /// The highlighted chat message of a "Chat individual" source, with its
    /// soft shadow, coming in or going away.
    fn push_chat(
        &mut self,
        layers: &mut Vec<Layer>,
        source: &crate::config::Source,
        style: &ChatOverlayStyle,
    ) {
        let Some((chat, pose)) = self.shown_chat() else {
            // It is gone (or there was none): its card is not needed.
            self.chats.remove(&source.id);
            return;
        };
        let wrap = source.w.max(120.0);
        let cached = self
            .chats
            .get(&source.id)
            .filter(|card| card.chat == chat && card.wrap == wrap)
            .map(|card| card.raster.clone());
        let raster = match cached {
            Some(raster) => raster,
            None => {
                let drawing = Instant::now();
                let raster =
                    chat::chat_card(&chat, style, wrap).and_then(|card| match card.draw() {
                        Ok(image) => Some(Arc::new(Raster {
                            width: image.width as usize,
                            height: image.height as usize,
                            data: image.data,
                        })),
                        Err(e) => {
                            log::warn!("Could not draw the chat message: {e}");
                            None
                        }
                    });
                self.chats.insert(
                    source.id,
                    ChatCard {
                        chat: chat.clone(),
                        wrap,
                        raster: raster.clone(),
                    },
                );
                // Drawing time is not taken from its entrance, so it does not start with a jump.
                if let Some(since) = &mut self.chat_since {
                    *since += drawing.elapsed();
                }
                raster
            }
        };
        let Some(raster) = raster else { return };
        let (iw, ih) = (raster.width as f32, raster.height as f32);
        if iw < 1.0 || ih < 1.0 {
            return;
        }
        self.note_size(source.id, (iw, ih));
        // Scaled down if it does not fit its rectangle; only moved while animating,
        // because resizing text every frame makes it shake.
        let fit = (source.w / iw).min(source.h / ih).min(1.0);
        let opacity = source.opacity * pose.opacity;
        let (w, h) = (iw * fit, ih * fit);
        // Landscape: at the bottom-left corner of its rectangle (grows upwards);
        // portrait: centered in it.
        let (x, y) = if self.canvas.1 > self.canvas.0 {
            (
                source.x + (source.w - w) / 2.0,
                source.y + (source.h - h) / 2.0,
            )
        } else {
            (source.x, source.y + source.h - h)
        };
        if self.chat.is_some() {
            self.chat_rect = Some((x, y, w, h));
        }
        let y = y + pose.drop * (h * 0.4).clamp(16.0, 64.0);
        // Soft shadow with the card's shape, so it reads over whatever it covers.
        let size = style.size.clamp(8.0, 400.0) * fit;
        let blur = (size * 0.6).clamp(6.0, 48.0);
        layers.push(Layer {
            content: Content::Color(0),
            x: x - blur * 1.5,
            y: y - blur * 1.5 + blur * 0.45,
            w: w + blur * 3.0,
            h: h + blur * 3.0,
            opacity,
            region: FULL_REGION,
            fx: Fx {
                shape: Some(Shape {
                    w,
                    h,
                    radius: size * CHAT_RADIUS,
                    border: 0.0,
                    border_rgb: 0,
                }),
                shadow: Some((blur, 0.45)),
                person: None,
            },
        });
        layers.push(Layer {
            content: Content::Raster(raster),
            x,
            y,
            w,
            h,
            opacity,
            region: FULL_REGION,
            fx: Fx::default(),
        });
    }

    /// How far the chat message has come in.
    fn chat_entrance(&self) -> ChatPose {
        self.chat_since.map_or(ChatPose::RESTED, |since| {
            ChatPose::entering(self.clock.saturating_duration_since(since))
        })
    }

    /// The chat message to draw and where: the one going away or, once it has
    /// left, the current one.
    fn shown_chat(&self) -> Option<(Arc<ChatHighlight>, ChatPose)> {
        if let Some((chat, since, from)) = &self.chat_leaving
            && let Some(pose) = from.leaving(self.clock.saturating_duration_since(*since))
        {
            return Some((chat.clone(), pose));
        }
        self.chat
            .as_ref()
            .map(|chat| (chat.clone(), self.chat_entrance()))
    }

    fn chat_animating(&self) -> bool {
        match &self.chat {
            Some(_) => self
                .chat_since
                .is_some_and(|since| self.clock < since + chat::CHAT_ENTRANCE),
            None => self
                .chat_leaving
                .as_ref()
                .is_some_and(|(_, since, _)| self.clock < *since + CHAT_EXIT),
        }
    }

    /// The card of a text source, drawn again only when its text or style changes.
    fn text_card(
        &mut self,
        id: u64,
        text: &str,
        font: platform::text::Font,
        rgb: u32,
        backdrop: Option<platform::text::Backdrop>,
    ) -> Option<Arc<Raster>> {
        if let Some(card) = self.texts.get(&id).filter(|card| {
            card.text == text && card.font == font && card.rgb == rgb && card.backdrop == backdrop
        }) {
            return card.raster.clone();
        }
        let raster = match platform::text::render(text, &font, rgb, backdrop.as_ref()) {
            Ok(image) => Some(Arc::new(Raster {
                width: image.width as usize,
                height: image.height as usize,
                data: image.data,
            })),
            Err(e) => {
                if !text.is_empty() {
                    log::warn!("Could not draw a text source: {e}");
                }
                None
            }
        };
        self.texts.insert(
            id,
            TextCard {
                text: text.to_owned(),
                font,
                rgb,
                backdrop,
                raster: raster.clone(),
            },
        );
        raster
    }

    /// The image of a file source: loaded in the background the first time,
    /// `None` while it loads or if the file cannot be read.
    fn file_image(&mut self, id: u64, kind: &SourceKind, path: &str) -> Option<Arc<Raster>> {
        let mut cache = self.cache.borrow_mut();
        let cache = &mut *cache;
        if let Some(entry) = cache.images.get_mut(&id).filter(|e| e.kind == *kind) {
            if let Some(loading) = &entry.loading {
                match loading.try_recv() {
                    Ok(raster) => entry.raster = raster.map(Arc::new),
                    Err(mpsc::TryRecvError::Empty) => return None,
                    // The loader died: like a file that cannot be read.
                    Err(mpsc::TryRecvError::Disconnected) => {}
                }
                entry.loading = None;
                cache.loaded_seq += 1;
            }
            return entry.raster.clone();
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let owned = path.to_owned();
        let spawned = std::thread::Builder::new()
            .name("midulive-image".into())
            .spawn(move || {
                let raster = match platform::wic::load(&owned) {
                    Ok(image) => Some(Raster {
                        width: image.width as usize,
                        height: image.height as usize,
                        data: image.data,
                    }),
                    Err(e) => {
                        log::warn!("Could not load an image source: {e}");
                        None
                    }
                };
                let _ = tx.send(raster);
            });
        cache.images.insert(
            id,
            CachedImage {
                kind: kind.clone(),
                raster: None,
                loading: spawned.is_ok().then_some(rx),
            },
        );
        None
    }

    pub fn waiting_for_images(&self) -> bool {
        self.cache
            .borrow()
            .images
            .values()
            .any(|e| e.loading.is_some())
    }

    /// Did an image arrive in the background that this canvas has not composed yet?
    pub fn has_fresh_images(&self) -> bool {
        self.cache.borrow().loaded_seq != self.seen_loaded_seq
    }

    /// Sets the time of the chat animations: `tick` is the instant of the frame.
    pub fn set_clock(&mut self, tick: Instant) {
        self.clock = tick;
    }

    /// The chat message is still coming in or going away: compose every frame.
    pub fn animating(&self) -> bool {
        self.chat_animating() || self.alert.animating(self.clock)
    }

    /// Gives the feeds the chat messages; returns whether to compose again.
    pub fn update_feeds(&mut self, messages: &Arc<Vec<ChatMessage>>, live: bool) -> bool {
        let changed = live != self.feed_live || !Arc::ptr_eq(messages, &self.feed_messages);
        if changed {
            self.feed_messages = messages.clone();
            self.feed_live = live;
        }
        let mut render = false;
        for feed in self.feeds.values_mut() {
            render |= feed.update(messages, live, changed);
        }
        render
    }

    /// The rested state (fully in or fully out) is still to be composed.
    pub fn needs_chat_settle(&self) -> bool {
        self.chat_settling || self.alert.settling
    }

    pub fn render(&mut self, layers: &[Layer], target: Target) -> Option<PixelBuffer> {
        self.render_mix(layers, None, 1.0, target)
    }

    /// Renders `first`, then `second` on top at `opacity`. Without `second`,
    /// `first` fades to black at `opacity`.
    fn render_mix(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
    ) -> Option<PixelBuffer> {
        let (w, h, format, matrix) = match target {
            Target::Program => {
                let (w, h) = self.canvas;
                (
                    w,
                    h,
                    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                    ColorMatrix::Bt709,
                )
            }
            Target::Preview(pw, ph) => (
                pw.max(16) & !1,
                ph.max(16) & !1,
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                ColorMatrix::Bt601,
            ),
        };
        let pool = match target {
            Target::Program => &mut self.out_pool,
            Target::Preview(..) => &mut self.preview_pool,
        };
        if pool.as_ref().is_none_or(|p| (p.width, p.height) != (w, h)) {
            *pool = BufferPool::new(w, h, format, matrix);
        }
        pool.as_ref()?;
        let canvas = (self.canvas.0 as f32, self.canvas.1 as f32);
        let video_range = format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        // The GPU path converts to NV12 in 2x2 blocks; other sizes stay on the CPU.
        let even = w >= 2 && h >= 2 && w % 2 == 0 && h % 2 == 0;
        if self.gpu.is_none() && self.gpu_retry.elapsed() >= GPU_RETRY {
            self.gpu_retry = Instant::now();
            self.gpu = platform::d3d::shared().map(compose_gpu::GpuState::new);
            if self.gpu.is_some() {
                self.gpu_failures = 0;
                log::info!("Direct3D 11 compositor available again");
            }
        }
        let mut out = None;
        if let Some(gpu) = self.gpu.as_mut().filter(|_| even) {
            let preview = matches!(target, Target::Preview(..));
            let bt601 = matrix == ColorMatrix::Bt601;
            // The program stays on the GPU for the encoder; the preview is
            // read back for the UI.
            let output = if !preview && gpu.device().nv12_frames() {
                compose_gpu::Output::Frame(w, h)
            } else {
                compose_gpu::Output::Buffer(out.insert(pool.as_ref()?.next_mut()?))
            };
            let drawn = gpu.render(
                canvas,
                first,
                second,
                opacity,
                preview,
                output,
                bt601,
                video_range,
            );
            if let Some(frame) = drawn {
                self.gpu_failures = 0;
                return frame.or_else(|| out.map(|out| out.into_shared()));
            }
            // One failure may be transient (a resize, a busy driver); this
            // frame goes to the CPU and only repeated failures turn the GPU off.
            self.gpu_failures += 1;
            if self.gpu_failures >= GPU_FAILURES {
                log::warn!(
                    "Direct3D 11 render failed repeatedly; compositing on the CPU and retrying later"
                );
                // A removed or reset device never recovers: get a new one.
                if let Some(gpu) = self.gpu.take() {
                    platform::d3d::discard(gpu.device());
                }
                self.gpu_retry = Instant::now();
            } else {
                log::warn!("Direct3D 11 render failed; compositing this frame on the CPU");
            }
        }
        let mut out = match out {
            Some(out) => out,
            None => pool.as_ref()?.next_mut()?,
        };
        let (tw, th) = (w as usize, h as usize);
        self.rgb.resize(tw * th * 3, 0);
        draw(&mut self.rgb, tw, th, canvas, first, 1.0, true);
        match second {
            Some(second) => draw(&mut self.rgb, tw, th, canvas, second, opacity, false),
            None if opacity < 1.0 => {
                let k = (opacity.clamp(0.0, 1.0) * 256.0) as u32;
                self.rgb
                    .iter_mut()
                    .for_each(|c| *c = ((*c as u32 * k) >> 8) as u8);
            }
            None => {}
        }
        {
            let mut lock = out.lock()?;
            write_luma(
                &self.rgb,
                tw,
                th,
                &mut lock.plane_mut(0)?,
                matrix,
                video_range,
            );
            write_chroma(
                &self.rgb,
                tw,
                th,
                &mut lock.plane_mut(1)?,
                matrix,
                video_range,
            );
        }
        Some(out.into_shared())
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
        self.submit_transition(layers, None, 1.0, target, preview_size)
    }

    pub fn submit_transition(
        &mut self,
        first: &[Layer],
        second: Option<&[Layer]>,
        opacity: f32,
        target: Target,
        preview_size: Option<(u32, u32)>,
    ) -> Option<PendingRender> {
        let buffer = self.render_mix(first, second, opacity, target)?;
        // The preview is the program output scaled down: cheaper than a second compose.
        let preview =
            preview_size.and_then(|(w, h)| self.render_preview_from_output(&buffer, w, h));
        Some(PendingRender { buffer, preview })
    }

    pub fn complete_render(
        &mut self,
        pending: PendingRender,
    ) -> Option<(PixelBuffer, Option<PixelBuffer>)> {
        Some((pending.buffer, pending.preview))
    }

    pub fn full_layer(&self, frame: PixelBuffer, opacity: f32) -> Layer {
        let (w, h) = (self.canvas.0 as f32, self.canvas.1 as f32);
        Layer {
            content: Content::Frame(frame),
            x: 0.0,
            y: 0.0,
            w,
            h,
            opacity,
            region: FULL_REGION,
            fx: Fx::default(),
        }
    }

    pub fn render_preview_from_output(
        &mut self,
        output: &PixelBuffer,
        pw: u32,
        ph: u32,
    ) -> Option<PixelBuffer> {
        let layer = self.full_layer(output.clone(), 1.0);
        self.render(&[layer], Target::Preview(pw, ph))
    }
}

/// Pixel size of an image on disk.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        return None;
    }
    platform::wic::size(path).map(|(w, h)| (w as f32, h as f32))
}

/// Font of a text source: bold system font, like on macOS.
fn text_font(size: f32) -> platform::text::Font {
    platform::text::Font {
        family: "Segoe UI".into(),
        weight: 700,
        size: size.clamp(4.0, 2000.0),
    }
}

/// Font of a countdown. Segoe UI and Consolas have tabular digits.
fn countdown_font(style: &CountdownStyle) -> platform::text::Font {
    let family = match style.font {
        CountdownFont::System | CountdownFont::Rounded => "Segoe UI",
        CountdownFont::Serif => "Cambria",
        CountdownFont::Mono => "Consolas",
    };
    let weight = match style.weight {
        CountdownWeight::Regular => 400,
        CountdownWeight::Semibold => 600,
        CountdownWeight::Bold => 700,
        CountdownWeight::Black => 900,
    };
    platform::text::Font {
        family: family.into(),
        weight,
        size: style.size.clamp(4.0, 2000.0),
    }
}

/// Rounded box behind a countdown, if it has one.
fn backdrop(style: &CountdownStyle) -> Option<platform::text::Backdrop> {
    style.background.then(|| platform::text::Backdrop {
        rgb: style.bg_rgb,
        opacity: style.bg_opacity.clamp(0.0, 1.0),
        radius: style.bg_radius,
        padding: style.bg_padding,
    })
}

/// Box size of a countdown: that of its widest text (full duration or final
/// text), in canvas pixels.
pub fn countdown_size(countdown: &Countdown) -> Option<(f32, f32)> {
    let (font, backdrop) = (countdown_font(&countdown.style), backdrop(&countdown.style));
    countdown
        .layout_texts()
        .iter()
        .filter_map(|text| platform::text::measure(text, &font, backdrop.as_ref()))
        .map(|(w, h)| (w as f32, h as f32))
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
}

/// Converts a frame to tightly packed BGRA (alpha 255), for painting it in the UI.
pub fn to_bgra(frame: &PixelBuffer) -> Option<Vec<u8>> {
    let (w, h) = (frame.width(), frame.height());
    let lock = frame.lock_read()?;
    let sampler = Sampler::new(frame, &lock)?;
    let mut out = vec![255u8; w * h * 4];
    for (y, row) in out.chunks_exact_mut(w * 4).enumerate() {
        for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let [r, g, b] = sampler.rgb(x, y);
            px[..3].copy_from_slice(&[b, g, r]);
        }
    }
    Some(out)
}

/// Reads RGB pixels from a locked frame of any supported format.
struct Sampler<'a> {
    format: u32,
    planes: [Option<platform::cv::Plane<'a>>; 2],
    /// YCbCr -> RGB: (r_cr, g_cb, g_cr, b_cb).
    coeffs: (f32, f32, f32, f32),
    video_range: bool,
}

impl<'a> Sampler<'a> {
    fn new(frame: &PixelBuffer, lock: &'a platform::cv::ReadLock<'_>) -> Option<Self> {
        let format = frame.pixel_format();
        let coeffs = if frame.is_bt601() {
            (1.402, 0.344_136, 0.714_136, 1.772)
        } else {
            (1.5748, 0.187_324, 0.468_124, 1.8556)
        };
        Some(Self {
            format,
            planes: [Some(lock.plane(0)?), lock.plane(1)],
            coeffs,
            video_range: format == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        })
    }

    #[inline]
    #[allow(non_upper_case_globals)]
    fn rgb(&self, x: usize, y: usize) -> [u8; 3] {
        let Some(p0) = &self.planes[0] else {
            return [0; 3];
        };
        match self.format {
            kCVPixelFormatType_32BGRA => {
                let i = y * p0.stride + x * 4;
                p0.data.get(i..i + 3).map_or([0; 3], |p| [p[2], p[1], p[0]])
            }
            kCVPixelFormatType_OneComponent8 => {
                let v = p0.data.get(y * p0.stride + x).copied().unwrap_or(0);
                [v; 3]
            }
            _ => {
                let Some(p1) = &self.planes[1] else {
                    return [0; 3];
                };
                let luma = p0.data.get(y * p0.stride + x).copied().unwrap_or(0) as f32;
                let i = (y / 2) * p1.stride + (x / 2) * 2;
                let (cb, cr) = p1
                    .data
                    .get(i..i + 2)
                    .map_or((128.0, 128.0), |c| (c[0] as f32, c[1] as f32));
                let (luma, cb, cr) = if self.video_range {
                    (
                        (luma - 16.0) / 219.0,
                        (cb - 128.0) / 224.0,
                        (cr - 128.0) / 224.0,
                    )
                } else {
                    (luma / 255.0, (cb - 128.0) / 255.0, (cr - 128.0) / 255.0)
                };
                let (r_cr, g_cb, g_cr, b_cb) = self.coeffs;
                let q = |v: f32| (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                [
                    q(luma + r_cr * cr),
                    q(luma - g_cb * cb - g_cr * cr),
                    q(luma + b_cb * cb),
                ]
            }
        }
    }
}

/// Blends `layers` into the RGB canvas `rgb` (`tw` x `th`). With `clear`, the
/// canvas starts from the color of the last opaque full-canvas color layer, or black.
fn draw(
    rgb: &mut [u8],
    tw: usize,
    th: usize,
    canvas: (f32, f32),
    layers: &[Layer],
    mul: f32,
    clear: bool,
) {
    let (cw, ch) = canvas;
    let mut layers = layers;
    if clear {
        let (first, color) = background(layers, canvas);
        let fill = [(color >> 16) as u8, (color >> 8) as u8, color as u8];
        rgb.as_chunks_mut::<3>()
            .0
            .iter_mut()
            .for_each(|p| p.copy_from_slice(&fill));
        layers = &layers[first..];
    }
    let (sx, sy) = (tw as f32 / cw.max(1.0), th as f32 / ch.max(1.0));
    for layer in layers {
        let alpha = ((layer.opacity * mul).clamp(0.0, 1.0) * 256.0) as u32;
        if alpha == 0 {
            continue;
        }
        // Destination pixels whose centers fall inside the layer.
        let (lx, ly, lw, lh) = (layer.x * sx, layer.y * sy, layer.w * sx, layer.h * sy);
        let x0 = (lx.round().max(0.0) as usize).min(tw);
        let x1 = ((lx + lw).round().max(0.0) as usize).min(tw);
        let y0 = (ly.round().max(0.0) as usize).min(th);
        let y1 = ((ly + lh).round().max(0.0) as usize).min(th);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        if layer.fx.shape.is_some() || layer.fx.person.is_some() {
            draw_shaped(rgb, tw, (x0, x1, y0, y1), (sx, sy), layer, alpha);
            continue;
        }
        let blend = |dst: &mut [u8], src: [u8; 3]| {
            if alpha >= 256 {
                dst.copy_from_slice(&src);
            } else {
                for (d, s) in dst.iter_mut().zip(src) {
                    *d = ((s as u32 * alpha + *d as u32 * (256 - alpha)) >> 8) as u8;
                }
            }
        };
        match &layer.content {
            Content::Color(c) => {
                let src = [(c >> 16) as u8, (c >> 8) as u8, *c as u8];
                for y in y0..y1 {
                    let row = &mut rgb[(y * tw + x0) * 3..(y * tw + x1) * 3];
                    row.as_chunks_mut::<3>()
                        .0
                        .iter_mut()
                        .for_each(|p| blend(p, src));
                }
            }
            Content::Frame(frame) => {
                let Some(lock) = frame.lock_read() else {
                    continue;
                };
                let Some(sampler) = Sampler::new(frame, &lock) else {
                    continue;
                };
                let (iw, ih) = (frame.width(), frame.height());
                let [u0, v0, u1, v1] = layer.region;
                let cols: Vec<usize> = (x0..x1).map(|x| pick(x, lx, lw, u0, u1, iw)).collect();
                for y in y0..y1 {
                    let src_y = pick(y, ly, lh, v0, v1, ih);
                    let row = &mut rgb[(y * tw + x0) * 3..(y * tw + x1) * 3];
                    for (p, &src_x) in row.as_chunks_mut::<3>().0.iter_mut().zip(&cols) {
                        blend(p, sampler.rgb(src_x, src_y));
                    }
                }
            }
            Content::Raster(raster) => {
                let (iw, ih) = (raster.width, raster.height);
                if iw == 0 || ih == 0 {
                    continue;
                }
                let [u0, v0, u1, v1] = layer.region;
                let cols: Vec<usize> = (x0..x1).map(|x| pick(x, lx, lw, u0, u1, iw)).collect();
                for y in y0..y1 {
                    let src_row = &raster.data[pick(y, ly, lh, v0, v1, ih) * iw * 4..][..iw * 4];
                    let row = &mut rgb[(y * tw + x0) * 3..(y * tw + x1) * 3];
                    for (p, &src_x) in row.as_chunks_mut::<3>().0.iter_mut().zip(&cols) {
                        let [b, g, r, a] = src_row[src_x * 4..][..4] else {
                            continue;
                        };
                        // Premultiplied "over": dst = src * k + dst * (1 - a * k).
                        let keep = 255 * 256 - a as u32 * alpha;
                        for (d, s) in p.iter_mut().zip([r, g, b]) {
                            *d = ((s as u32 * alpha + *d as u32 * keep / 255) >> 8).min(255) as u8;
                        }
                    }
                }
            }
        }
    }
}

/// Where drawing starts and the color below: an opaque color covering the whole
/// canvas hides everything under it. Without one, all layers over black.
fn background(layers: &[Layer], (cw, ch): (f32, f32)) -> (usize, u32) {
    layers
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, l)| match l.content {
            Content::Color(c)
                if l.fx.shape.is_none()
                    && l.opacity >= 1.0
                    && l.x <= 0.0
                    && l.y <= 0.0
                    && l.x + l.w >= cw
                    && l.y + l.h >= ch =>
            {
                Some((i + 1, c))
            }
            _ => None,
        })
        .unwrap_or((0, 0))
}

/// Slow path of `draw` for a layer with a shape or a person mask: per
/// pixel, the source keeps only the person, is clipped to the rounded box,
/// gets its border, or becomes its soft shadow. Mirrors the macOS shader;
/// `alpha` is the layer opacity in 0..=256.
fn draw_shaped(
    rgb: &mut [u8],
    tw: usize,
    (x0, x1, y0, y1): (usize, usize, usize, usize),
    (sx, sy): (f32, f32),
    layer: &Layer,
    alpha: u32,
) {
    let k = alpha as f32 / 256.0;
    let (lx, ly, lw, lh) = (layer.x * sx, layer.y * sy, layer.w * sx, layer.h * sy);
    let (cx, cy) = (layer.x + layer.w / 2.0, layer.y + layer.h / 2.0);
    let shape = layer.fx.shape;
    let border_rgb = unpack(shape.map_or(0, |s| s.border_rgb));
    let [u0, v0, u1, v1] = layer.region;
    let person = match &layer.fx.person {
        Some(mask) => match mask.lock_read() {
            Some(lock) => Some((mask, lock)),
            None => return,
        },
        None => None,
    };
    let person = match &person {
        Some((mask, lock)) => match Matte::new(mask, lock) {
            Some(matte) => Some(matte),
            None => return,
        },
        None => None,
    };
    // Shadow taps of the silhouette, `blur` canvas pixels apart.
    let step = layer.fx.shadow.map_or((0.0, 0.0), |(blur, _)| {
        (
            blur / layer.w.max(1e-3) * (u1 - u0),
            blur / layer.h.max(1e-3) * (v1 - v0),
        )
    });
    let frame = match &layer.content {
        Content::Frame(frame) => frame.lock_read().map(|lock| (frame, lock)),
        _ => None,
    };
    let sampler = frame.as_ref().and_then(|(f, lock)| Sampler::new(f, lock));
    if matches!(layer.content, Content::Frame(_)) && sampler.is_none() {
        return;
    }
    for y in y0..y1 {
        // Distances in canvas pixels, from the center of the layer.
        let py = (y as f32 + 0.5) / sy - cy;
        for x in x0..x1 {
            let px = (x as f32 + 0.5) / sx - cx;
            // Normalized source position of this pixel.
            let uv = (
                u0 + ((x as f32 + 0.5 - lx) / lw.max(1e-3)).clamp(0.0, 1.0) * (u1 - u0),
                v0 + ((y as f32 + 0.5 - ly) / lh.max(1e-3)).clamp(0.0, 1.0) * (v1 - v0),
            );
            // Premultiplied source color and alpha, in 0..=1.
            let (src, a) = match &layer.content {
                Content::Color(c) => (unpack(*c), 1.0),
                Content::Frame(frame) => {
                    let Some(sampler) = &sampler else { return };
                    let (iw, ih) = (frame.width(), frame.height());
                    let [r, g, b] =
                        sampler.rgb(pick(x, lx, lw, u0, u1, iw), pick(y, ly, lh, v0, v1, ih));
                    (unpack(u32::from_be_bytes([0, r, g, b])), 1.0)
                }
                Content::Raster(raster) => {
                    let (iw, ih) = (raster.width, raster.height);
                    if iw == 0 || ih == 0 {
                        return;
                    }
                    let i = (pick(y, ly, lh, v0, v1, ih) * iw + pick(x, lx, lw, u0, u1, iw)) * 4;
                    let [b, g, r, a] = raster.data[i..i + 4] else {
                        continue;
                    };
                    (unpack(u32::from_be_bytes([0, r, g, b])), a as f32 / 255.0)
                }
            };
            let (src, a) = match (&person, layer.fx.shadow) {
                (Some(matte), None) => {
                    let m = matte.at(uv);
                    (src.map(|c| c * m), a * m)
                }
                _ => (src, a),
            };
            let (src, a) = match (shape, layer.fx.shadow) {
                (_, Some((_, strength))) if person.is_some() => {
                    let matte = person.as_ref().map_or(0.0, |matte| {
                        let mut sum = 0.0;
                        for i in -1..=1 {
                            for j in -1..=1 {
                                let (di, dj) = (i as f32 * step.0, j as f32 * step.1);
                                sum += matte.at((uv.0 + di, uv.1 + dj));
                            }
                        }
                        sum / 9.0
                    });
                    let cover = matte * strength;
                    (src.map(|c| c * cover), a * cover)
                }
                (None, _) => (src, a),
                (Some(shape), Some((blur, strength))) => {
                    let d = rounded_box((px, py), (shape.w / 2.0, shape.h / 2.0), shape.radius);
                    let cover = (1.0 - smoothstep(-blur, blur, d)) * strength;
                    (src.map(|c| c * cover), a * cover)
                }
                (Some(shape), None) if shape.border > 0.0 => {
                    let d = rounded_box((px, py), (shape.w / 2.0, shape.h / 2.0), shape.radius);
                    let outer = (0.5 - d).clamp(0.0, 1.0);
                    let inner = (0.5 - (d + shape.border)).clamp(0.0, 1.0);
                    let ring = outer - inner;
                    let mut out = src;
                    for (o, b) in out.iter_mut().zip(border_rgb) {
                        *o = *o * inner + b * ring;
                    }
                    (out, a * inner + ring)
                }
                (Some(shape), None) => {
                    let d = rounded_box((px, py), (shape.w / 2.0, shape.h / 2.0), shape.radius);
                    let outer = (0.5 - d).clamp(0.0, 1.0);
                    (src.map(|c| c * outer), a * outer)
                }
            };
            if a <= 0.0 {
                continue;
            }
            let keep = 1.0 - a * k;
            let p = &mut rgb[(y * tw + x) * 3..][..3];
            for (dst, s) in p.iter_mut().zip(src) {
                *dst = q8(s * k * 255.0 + *dst as f32 * keep);
            }
        }
    }
}

/// Reads a one-channel person mask covering the whole frame.
struct Matte<'a> {
    plane: platform::cv::Plane<'a>,
}

impl<'a> Matte<'a> {
    fn new(mask: &PixelBuffer, lock: &'a platform::cv::ReadLock<'_>) -> Option<Self> {
        if mask.pixel_format() != kCVPixelFormatType_OneComponent8 {
            return None;
        }
        let plane = lock.plane(0)?;
        (plane.width > 0 && plane.height > 0).then_some(Self { plane })
    }

    /// The mask with contrast at the normalized position `(u, v)`, nearest
    /// pixel: what the model sees half-way (background showing through,
    /// doubtful objects) goes away, and the edge gets sharper.
    fn at(&self, (u, v): (f32, f32)) -> f32 {
        let (w, h) = (self.plane.width, self.plane.height);
        let x = ((u.clamp(0.0, 1.0) * w as f32) as usize).min(w - 1);
        let y = ((v.clamp(0.0, 1.0) * h as f32) as usize).min(h - 1);
        let value = self
            .plane
            .data
            .get(y * self.plane.stride + x)
            .copied()
            .unwrap_or(0);
        smoothstep(0.3, 0.7, value as f32 / 255.0)
    }
}

/// `0xRRGGBB` as [r, g, b] in 0..=1.
fn unpack(rgb: u32) -> [f32; 3] {
    [16, 8, 0].map(|shift| ((rgb >> shift) & 0xFF) as f32 / 255.0)
}

/// Signed distance from `p` to a box of half size `half` with corner radius `r`.
fn rounded_box((px, py): (f32, f32), (hw, hh): (f32, f32), r: f32) -> f32 {
    let r = r.clamp(0.0, hw.min(hh));
    let (qx, qy) = (px.abs() - hw + r, py.abs() - hh + r);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    outside + qx.max(qy).min(0.0) - r
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Nearest source pixel for destination pixel `d` of a layer spanning
/// `start..start + len`, whose visible part is `a..b` of `size` pixels.
fn pick(d: usize, start: f32, len: f32, a: f32, b: f32, size: usize) -> usize {
    let t = ((d as f32 + 0.5 - start) / len.max(1e-3)).clamp(0.0, 1.0);
    (((a + t * (b - a)) * size as f32) as usize).min(size - 1)
}

/// RGB -> (Y, Cb, Cr) in 0..=255 for the given matrix and range.
#[inline]
fn ycbcr([r, g, b]: [u8; 3], matrix: ColorMatrix, video_range: bool) -> (f32, f32, f32) {
    let (r, g, b) = (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0);
    let (y, cb, cr) = match matrix {
        ColorMatrix::Bt709 => {
            let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            (y, (b - y) / 1.8556, (r - y) / 1.5748)
        }
        ColorMatrix::Bt601 => {
            let y = 0.299 * r + 0.587 * g + 0.114 * b;
            (y, (b - y) / 1.772, (r - y) / 1.402)
        }
    };
    if video_range {
        (16.0 + y * 219.0, 128.0 + cb * 224.0, 128.0 + cr * 224.0)
    } else {
        (y * 255.0, 128.0 + cb * 255.0, 128.0 + cr * 255.0)
    }
}

fn q8(v: f32) -> u8 {
    (v + 0.5).clamp(0.0, 255.0) as u8
}

fn px(rgb: &[u8], i: usize) -> [u8; 3] {
    [rgb[i * 3], rgb[i * 3 + 1], rgb[i * 3 + 2]]
}

fn write_luma(
    rgb: &[u8],
    tw: usize,
    th: usize,
    plane: &mut platform::cv::PlaneMut<'_>,
    matrix: ColorMatrix,
    video_range: bool,
) {
    for y in 0..th.min(plane.height) {
        let row = &mut plane.data[y * plane.stride..][..tw.min(plane.width)];
        for (x, out) in row.iter_mut().enumerate() {
            *out = q8(ycbcr(px(rgb, y * tw + x), matrix, video_range).0);
        }
    }
}

/// Interleaved CbCr at half resolution, averaging each 2x2 block.
fn write_chroma(
    rgb: &[u8],
    tw: usize,
    th: usize,
    plane: &mut platform::cv::PlaneMut<'_>,
    matrix: ColorMatrix,
    video_range: bool,
) {
    for cy in 0..plane.height {
        let row = &mut plane.data[cy * plane.stride..][..plane.width * 2];
        for cx in 0..plane.width {
            let (mut cb, mut cr) = (0.0, 0.0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (x, y) = ((cx * 2 + dx).min(tw - 1), (cy * 2 + dy).min(th - 1));
                let (_, b, r) = ycbcr(px(rgb, y * tw + x), matrix, video_range);
                cb += b;
                cr += r;
            }
            row[cx * 2] = q8(cb / 4.0);
            row[cx * 2 + 1] = q8(cr / 4.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Source;
    use platform::cv::PixelBufferMut;

    fn bgra(w: u32, h: u32, b: u8, g: u8, r: u8) -> PixelBuffer {
        let mut frame =
            PixelBufferMut::new(w, h, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709).unwrap();
        {
            let mut lock = frame.lock().unwrap();
            let plane = lock.plane_mut(0).unwrap();
            plane
                .data
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .for_each(|p| p.copy_from_slice(&[b, g, r, 255]));
        }
        frame.into_shared()
    }

    /// A person mask: 255 (person) inside `x0..x1, y0..y1`, 0 outside.
    fn person_mask(w: u32, h: u32, (x0, x1, y0, y1): (usize, usize, usize, usize)) -> PixelBuffer {
        let mut mask =
            PixelBufferMut::new(w, h, kCVPixelFormatType_OneComponent8, ColorMatrix::Bt709)
                .unwrap();
        {
            let mut lock = mask.lock().unwrap();
            let plane = lock.plane_mut(0).unwrap();
            for y in 0..plane.height {
                for x in 0..plane.width {
                    let inside = (x0..x1).contains(&x) && (y0..y1).contains(&y);
                    plane.data[y * plane.stride + x] = if inside { 255 } else { 0 };
                }
            }
        }
        mask.into_shared()
    }

    fn luma_at(frame: &PixelBuffer, x: usize, y: usize) -> u8 {
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        plane.data[y * plane.stride + x]
    }

    fn compositor(w: u32, h: u32) -> Compositor {
        let mut comp = Compositor::new(MetalResources::prepare().unwrap());
        comp.set_canvas(w, h);
        comp
    }

    /// NV12 frame with a gradient in every plane.
    fn nv12_gradient(w: u32, h: u32) -> PixelBuffer {
        let mut frame = PixelBufferMut::new(
            w,
            h,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            ColorMatrix::Bt709,
        )
        .unwrap();
        {
            let mut lock = frame.lock().unwrap();
            for i in 0..2 {
                let plane = lock.plane_mut(i).unwrap();
                for y in 0..plane.height {
                    for x in 0..plane.stride {
                        plane.data[y * plane.stride + x] =
                            (16 + (x * 7 + y * 13 + i * 50) % 220) as u8;
                    }
                }
            }
        }
        frame.into_shared()
    }

    fn layer(content: Content, (x, y, w, h): (f32, f32, f32, f32), opacity: f32) -> Layer {
        Layer {
            content,
            x,
            y,
            w,
            h,
            opacity,
            region: FULL_REGION,
            fx: Fx::default(),
        }
    }

    /// A scene with every kind of content, shape, border and shadow.
    fn mixed_scene() -> Vec<Layer> {
        let raster = Raster {
            width: 16,
            height: 16,
            data: (0..16 * 16)
                .flat_map(|i| {
                    let a = (i * 3 % 256) as u8;
                    [a / 2, a / 3, a, a]
                })
                .collect(),
        };
        let shape = Shape {
            w: 60.0,
            h: 60.0,
            radius: 30.0,
            border: 4.0,
            border_rgb: 0xFF8800,
        };
        let mut video = layer(
            Content::Frame(nv12_gradient(64, 48)),
            (10.0, 8.0, 100.0, 60.0),
            0.7,
        );
        video.region = [0.1, 0.2, 0.9, 0.8];
        let mut shadow = layer(Content::Color(0), (75.0, 15.0, 70.0, 70.0), 1.0);
        shadow.fx = Fx {
            shape: Some(Shape {
                border: 0.0,
                ..shape
            }),
            shadow: Some((8.0, 0.6)),
            person: None,
        };
        let mut circle = layer(
            Content::Frame(bgra(32, 32, 200, 40, 90)),
            (80.0, 20.0, 60.0, 60.0),
            1.0,
        );
        circle.fx.shape = Some(shape);
        let mask = person_mask(16, 9, (5, 11, 2, 9));
        let mut person_shadow = layer(Content::Color(0), (20.0, 33.0, 64.0, 36.0), 1.0);
        person_shadow.fx = Fx {
            shape: Some(Shape {
                border: 0.0,
                ..shape
            }),
            shadow: Some((6.0, 0.5)),
            person: Some(mask.clone()),
        };
        let mut person = layer(
            Content::Frame(bgra(64, 36, 30, 220, 120)),
            (20.0, 30.0, 64.0, 36.0),
            1.0,
        );
        person.fx.person = Some(mask);
        vec![
            layer(Content::Color(0x203040), (0.0, 0.0, 160.0, 90.0), 1.0),
            video,
            shadow,
            circle,
            person_shadow,
            person,
            layer(
                Content::Raster(Arc::new(raster)),
                (5.0, 50.0, 48.0, 36.0),
                0.5,
            ),
        ]
    }

    /// Largest difference between two NV12 frames, and how many bytes
    /// differ by more than 2.
    fn nv12_diff(a: &PixelBuffer, b: &PixelBuffer) -> (u8, usize) {
        let (la, lb) = (a.lock_read().unwrap(), b.lock_read().unwrap());
        let mut worst = (0, 0);
        for i in 0..2 {
            let (pa, pb) = (la.plane(i).unwrap(), lb.plane(i).unwrap());
            for y in 0..pa.height {
                for x in 0..pa.width * (i + 1) {
                    let d = pa.data[y * pa.stride + x].abs_diff(pb.data[y * pb.stride + x]);
                    worst.0 = worst.0.max(d);
                    worst.1 += usize::from(d > 2);
                }
            }
        }
        worst
    }

    #[test]
    fn the_person_mask_removes_the_background() {
        let mut person = layer(
            Content::Frame(bgra(32, 18, 255, 255, 255)),
            (0.0, 0.0, 160.0, 90.0),
            1.0,
        );
        // The left half of the frame is the person.
        person.fx.person = Some(person_mask(16, 9, (0, 8, 0, 9)));
        let layers = [
            layer(Content::Color(0x000000), (0.0, 0.0, 160.0, 90.0), 1.0),
            person,
        ];
        let mut cpu = compositor(160, 90);
        cpu.gpu = None;
        let frame = cpu.render_mix(&layers, None, 1.0, Target::Program).unwrap();
        assert!(luma_at(&frame, 40, 45) > 200, "the person is drawn");
        assert!(
            luma_at(&frame, 120, 45) < 30,
            "the background shows through"
        );
    }

    #[test]
    fn gpu_matches_the_cpu() {
        let layers = mixed_scene();
        let fade = &layers[1..3];
        for target in [Target::Program, Target::Preview(120, 68)] {
            for (second, opacity) in [(None, 1.0), (Some(fade), 0.4), (None, 0.3)] {
                let mut gpu = compositor(160, 90);
                assert!(gpu.gpu.is_some(), "Direct3D 11 or WARP");
                let mut cpu = compositor(160, 90);
                cpu.gpu = None;
                let a = gpu.render_mix(&layers, second, opacity, target).unwrap();
                let b = cpu.render_mix(&layers, second, opacity, target).unwrap();
                assert!(gpu.gpu.is_some(), "the GPU path ran");
                let (worst, off) = nv12_diff(&a, &b);
                let total = (a.width() * a.height() * 3 / 2) as usize;
                // Rounding differs by a step or two; nearest sampling may pick
                // the neighbor texel on a few pixel edges.
                assert!(
                    off * 200 <= total,
                    "{target:?} {opacity}: {off} of {total} bytes off by more than 2 (worst {worst})"
                );
            }
        }
    }

    #[test]
    fn program_frames_stay_on_the_gpu() {
        let layers = mixed_scene();
        let mut comp = compositor(160, 90);
        let nv12 = comp.gpu.as_ref().is_some_and(|g| g.device().nv12_frames());
        if !nv12 {
            eprintln!("skipped: no NV12 render targets on this device");
            return;
        }
        let pending = comp
            .submit_frame(&layers, Target::Program, Some((120, 68)))
            .unwrap();
        let (program, preview) = comp.complete_render(pending).unwrap();
        let preview = preview.expect("a preview");
        assert!(program.gpu_image().is_some(), "the program is a GPU frame");
        assert!(!program.has_cpu_copy(), "the preview did not read it back");
        assert_eq!(
            program.pixel_format(),
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        );
        assert!(preview.has_cpu_copy(), "the preview is read back");
    }

    #[test]
    fn gpu_is_retried_after_a_delay() {
        let layers = mixed_scene();
        let mut comp = compositor(160, 90);
        comp.gpu = None;
        comp.gpu_retry = Instant::now();
        comp.render_mix(&layers, None, 1.0, Target::Program)
            .unwrap();
        assert!(comp.gpu.is_none(), "no retry before the delay");
        comp.gpu_retry = Instant::now().checked_sub(GPU_RETRY).unwrap();
        comp.render_mix(&layers, None, 1.0, Target::Program)
            .unwrap();
        assert!(comp.gpu.is_some(), "the GPU path is back");
    }

    #[test]
    fn unused_pools_go_and_used_ones_stay() {
        let mut comp = compositor(64, 36);
        let mut scene = Scene::new("Chat");
        scene.sources.push(Source::new(
            "Chat",
            SourceKind::ChatFeed(Default::default()),
            (64, 36),
        ));
        let layers = comp.compose_at(&scene, 0, |_| None);
        assert!(comp.render(&layers, Target::Program).is_some());
        assert!(comp.out_pool.is_some() && comp.feeds.len() == 1);
        comp.release_unused_pools(true, false);
        assert!(comp.out_pool.is_some(), "the program pool is in use");
        assert_eq!(comp.feeds.len(), 1, "the program still shows the feed");
        comp.release_unused_pools(false, false);
        assert!(comp.out_pool.is_none() && comp.feeds.is_empty());
    }

    /// The two layers of the chat message: its shadow and the card.
    fn chat_layers(comp: &mut Compositor, scene: &Scene) -> (Layer, Layer) {
        let mut layers = comp.compose_at(scene, 0, |_| None);
        assert_eq!(layers.len(), 2, "shadow and card");
        let card = layers.pop().unwrap();
        (layers.pop().unwrap(), card)
    }

    #[test]
    fn chat_enters_animated_and_centers_on_vertical() {
        use chat::CHAT_ENTRANCE;
        let mut comp = compositor(1920, 1080);
        let mut scene = Scene::new("Chat");
        scene.sources.push(Source::new(
            "Chat",
            SourceKind::Chat(Default::default()),
            (1920, 1080),
        ));
        let keep = HashMap::from([(scene.sources[0].id, true)]);
        let chat = ChatHighlight {
            name: "midu".into(),
            color: 0xFFD600,
            text: "Hola".into(),
            ..Default::default()
        };
        comp.retain_sources(&keep, Some(Arc::new(chat.clone())));
        assert!(comp.animating());
        let (_, entering) = chat_layers(&mut comp, &scene);
        assert!(
            entering.opacity < 0.5,
            "starts almost transparent: {}",
            entering.opacity
        );
        // It is in: in place, at the bottom-left corner.
        comp.clock = comp.chat_since.unwrap() + CHAT_ENTRANCE;
        assert!(!comp.animating());
        let (shadow, card) = chat_layers(&mut comp, &scene);
        let source = &scene.sources[0];
        assert_eq!((card.opacity, shadow.opacity), (1.0, 1.0));
        assert_eq!((card.x, card.y + card.h), (source.x, source.y + source.h));
        assert_eq!(comp.chat_rect, Some((card.x, card.y, card.w, card.h)));
        assert!(entering.y > card.y && entering.w == card.w, "it only rises");
        // The same message does not animate again, not even when its avatar arrives.
        comp.retain_sources(&keep, Some(Arc::new(chat.clone())));
        assert!(!comp.animating());
        let with_avatar = ChatHighlight {
            avatar: Some([0u8; 4].into()),
            ..chat.clone()
        };
        comp.retain_sources(&keep, Some(Arc::new(with_avatar)));
        assert!(!comp.animating());
        let other = ChatHighlight {
            key: 1,
            text: "Otro".into(),
            ..chat
        };
        comp.retain_sources(&keep, Some(Arc::new(other)));
        assert!(comp.animating());
        // Before it comes in, the previous one goes away from where it was.
        let (_, replaced) = chat_layers(&mut comp, &scene);
        assert_eq!((replaced.y, replaced.opacity), (card.y, 1.0));
        comp.clock += CHAT_EXIT;
        assert_eq!(chat_layers(&mut comp, &scene).1.opacity, 0.0);
        comp.clock = comp.chat_since.unwrap() + CHAT_ENTRANCE;
        let (_, card) = chat_layers(&mut comp, &scene);
        assert!(card.opacity == 1.0 && !comp.animating() && !comp.needs_chat_settle());
        // Removed, it leaves with the reverse animation and stops being drawn.
        comp.retain_sources(&keep, None);
        chat_layers(&mut comp, &scene);
        assert!(comp.animating() && comp.needs_chat_settle());
        comp.clock += CHAT_EXIT / 2;
        let (_, leaving) = chat_layers(&mut comp, &scene);
        assert!(
            leaving.opacity > 0.3 && leaving.opacity < 0.8 && leaving.y > card.y,
            "half gone: {}",
            leaving.opacity
        );
        comp.clock += CHAT_EXIT;
        assert!(
            !comp.animating() && comp.needs_chat_settle(),
            "the frame without it is pending"
        );
        assert!(comp.compose_at(&scene, 0, |_| None).is_empty() && !comp.needs_chat_settle());
        assert_eq!(comp.chat_rect, None);
        comp.retain_sources(
            &keep,
            Some(Arc::new(ChatHighlight {
                text: "Otro".into(),
                ..Default::default()
            })),
        );
        // Portrait: centered in its box.
        comp.set_canvas(1080, 1920);
        comp.chat_since = None;
        scene.sources[0] = Source {
            id: scene.sources[0].id,
            ..Source::new("Chat", SourceKind::Chat(Default::default()), (1080, 1920))
        };
        let (_, card) = chat_layers(&mut comp, &scene);
        let source = &scene.sources[0];
        assert!(((card.x + card.w / 2.0) - (source.x + source.w / 2.0)).abs() < 0.5);
        assert!(((card.y + card.h / 2.0) - (source.y + source.h / 2.0)).abs() < 0.5);
        // The card really is drawn: its middle is the dark box at 92 %.
        let frame = comp.render(&[card.clone()], Target::Program).unwrap();
        let (cx, cy) = ((card.x + card.w / 2.0) as usize, (card.y + 4.0) as usize);
        assert!(
            luma_at(&frame, cx, cy) < 40,
            "dark card: {}",
            luma_at(&frame, cx, cy)
        );
    }

    #[test]
    fn empty_scene_renders_video_range_black() {
        let mut comp = compositor(64, 32);
        let out = comp.render(&[], Target::Program).unwrap();
        assert_eq!((out.width(), out.height()), (64, 32));
        assert_eq!(
            out.pixel_format(),
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        );
        assert_eq!(luma_at(&out, 10, 10), 16);
    }

    #[test]
    fn full_canvas_color_becomes_the_background() {
        let mut comp = compositor(64, 32);
        let mut scene = Scene::new("s");
        scene.sources.push(Source::new(
            "white",
            SourceKind::Color { rgb: 0xffffff },
            (64, 32),
        ));
        let layers = comp.compose_at(&scene, 0, |_| None);
        let out = comp.render(&layers, Target::Program).unwrap();
        assert_eq!(luma_at(&out, 0, 0), 235);
        assert_eq!(luma_at(&out, 63, 31), 235);
    }

    /// A white 64x64 screen source filling a 64x64 canvas, with `effects`.
    fn screen_with(effects: crate::config::Effects) -> (Compositor, Scene) {
        let comp = compositor(64, 64);
        let mut scene = Scene::new("s");
        let mut source = Source::new(
            "screen",
            SourceKind::Display {
                display_id: 1,
                show_cursor: false,
                uuid: None,
            },
            (64, 64),
        );
        source.set_rect((0.0, 0.0, 64.0, 64.0));
        source.effects = effects;
        scene.sources.push(source);
        (comp, scene)
    }

    fn white_frame(size: u32) -> impl FnMut(usize) -> Option<SourceFrame> {
        move |_| {
            Some(SourceFrame {
                frame: bgra(size, size, 255, 255, 255),
                person: None,
            })
        }
    }

    #[test]
    fn circle_mask_clears_the_corners() {
        let (mut comp, scene) = screen_with(crate::config::Effects {
            mask: Mask::Circle,
            ..Default::default()
        });
        let layers = comp.compose_at(&scene, 0, white_frame(64));
        let out = comp.render(&layers, Target::Program).unwrap();
        assert_eq!(luma_at(&out, 32, 32), 235);
        assert_eq!(luma_at(&out, 32, 1), 235);
        for (x, y) in [(1, 1), (62, 1), (1, 62), (62, 62)] {
            assert_eq!(luma_at(&out, x, y), 16, "corner {x},{y}");
        }
    }

    #[test]
    fn border_draws_its_color_inside_the_edge() {
        let (mut comp, scene) = screen_with(crate::config::Effects {
            border_width: 4.0,
            border_rgb: 0xFF0000,
            ..Default::default()
        });
        let layers = comp.compose_at(&scene, 0, white_frame(64));
        let out = comp.render(&layers, Target::Program).unwrap();
        // Red in BT.709 video range has luma 16 + 219 * 0.2126 = 63.
        assert_eq!(luma_at(&out, 1, 32), 63);
        assert_eq!(luma_at(&out, 32, 62), 63);
        assert_eq!(luma_at(&out, 32, 32), 235);
    }

    #[test]
    fn shadow_darkens_around_the_source_only() {
        let (mut comp, mut scene) = screen_with(crate::config::Effects {
            shadow: true,
            ..Default::default()
        });
        scene.sources[0].set_rect((16.0, 16.0, 32.0, 32.0));
        let mut background = Source::new("bg", SourceKind::Color { rgb: 0xFFFFFF }, (64, 64));
        background.set_rect((0.0, 0.0, 64.0, 64.0));
        scene.sources.insert(0, background);
        let layers = comp.compose_at(&scene, 0, white_frame(32));
        assert_eq!(layers.len(), 3);
        let out = comp.render(&layers, Target::Program).unwrap();
        // Just below the source the shadow shows; far away it fades out.
        let below = luma_at(&out, 32, 50);
        assert!((120..220).contains(&below), "below was {below}");
        assert!(luma_at(&out, 32, 50) < luma_at(&out, 32, 13));
        assert_eq!(luma_at(&out, 1, 1), 235);
        assert_eq!(luma_at(&out, 32, 32), 235);
    }

    #[test]
    fn live_frame_is_contained_and_notes_its_size() {
        let mut comp = compositor(64, 32);
        let mut scene = Scene::new("s");
        let mut source = Source::new(
            "screen",
            SourceKind::Display {
                display_id: 1,
                show_cursor: false,
                uuid: None,
            },
            (64, 32),
        );
        source.set_rect((0.0, 0.0, 64.0, 32.0));
        scene.sources.push(source);
        let id = scene.sources[0].id;
        // A square white frame in a 2:1 box sits centered, black bars on the sides.
        let layers = comp.compose_at(&scene, 0, |_| {
            Some(SourceFrame {
                frame: bgra(8, 8, 255, 255, 255),
                person: None,
            })
        });
        assert_eq!(comp.native_sizes.get(&id), Some(&(8.0, 8.0)));
        assert!(comp.take_sizes_changed());
        let out = comp.render(&layers, Target::Program).unwrap();
        assert_eq!(luma_at(&out, 32, 16), 235);
        assert_eq!(luma_at(&out, 2, 16), 16);
        assert_eq!(luma_at(&out, 61, 16), 16);
    }

    #[test]
    fn remove_background_keeps_the_person_mask() {
        for remove in [false, true] {
            let mut comp = compositor(64, 32);
            let mut scene = Scene::new("s");
            let mut source = Source::new(
                "screen",
                SourceKind::Display {
                    display_id: 1,
                    show_cursor: false,
                    uuid: None,
                },
                (64, 32),
            );
            source.set_rect((0.0, 0.0, 64.0, 32.0));
            source.effects.remove_background = remove;
            source.effects.shadow = true;
            scene.sources.push(source);
            let layers = comp.compose_at(&scene, 0, |_| {
                Some(SourceFrame {
                    frame: bgra(64, 32, 255, 255, 255),
                    person: Some(person_mask(16, 9, (0, 8, 0, 9))),
                })
            });
            let masked: Vec<_> = layers.iter().filter(|l| l.fx.person.is_some()).collect();
            if !remove {
                assert!(masked.is_empty(), "the mask is only used when asked");
                continue;
            }
            assert_eq!(masked.len(), 2, "the frame and its shadow");
            let shadow = masked.iter().find(|l| l.fx.shadow.is_some()).unwrap();
            let frame = masked.iter().find(|l| l.fx.shadow.is_none()).unwrap();
            // The silhouette's shadow sits in the frame's rectangle, lower.
            assert_eq!((shadow.x, shadow.w, shadow.h), (frame.x, frame.w, frame.h));
            assert!(shadow.y > frame.y);
        }
    }

    #[test]
    fn preview_is_full_range_and_round_trips_to_bgra() {
        let mut comp = compositor(64, 32);
        let program = comp
            .render(
                &[comp.full_layer(bgra(64, 32, 0, 0, 255), 1.0)],
                Target::Program,
            )
            .unwrap();
        let preview = comp.render_preview_from_output(&program, 33, 17).unwrap();
        assert_eq!((preview.width(), preview.height()), (32, 16));
        assert_eq!(
            preview.pixel_format(),
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        );
        let pixels = to_bgra(&preview).unwrap();
        let [b, g, r] = [pixels[0], pixels[1], pixels[2]];
        assert!(r > 240 && g < 20 && b < 20, "expected red, got {r} {g} {b}");
    }

    /// A 24-bit BMP of one color.
    fn bmp(w: u32, h: u32, [r, g, b]: [u8; 3]) -> Vec<u8> {
        let stride = (w * 3).div_ceil(4) * 4;
        let size = 54 + stride * h;
        let mut out = b"BM".to_vec();
        for v in [size, 0, 54, 40] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&(w as i32).to_le_bytes());
        out.extend_from_slice(&(h as i32).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&[0; 24]);
        for _ in 0..h {
            let mut row: Vec<u8> = (0..w).flat_map(|_| [b, g, r]).collect();
            row.resize(stride as usize, 0);
            out.extend_from_slice(&row);
        }
        out
    }

    #[test]
    fn image_source_loads_in_the_background_and_is_contained() {
        let path = std::env::temp_dir().join(format!("midulive-comp-{}.bmp", std::process::id()));
        std::fs::write(&path, bmp(4, 4, [255, 255, 255])).unwrap();
        let path_str = path.to_str().unwrap().to_owned();
        assert_eq!(image_size(&path_str), Some((4.0, 4.0)));
        let mut comp = compositor(64, 32);
        let mut scene = Scene::new("s");
        let mut source = Source::new(
            "logo",
            SourceKind::Image {
                path: path_str.clone(),
            },
            (64, 32),
        );
        source.set_rect((0.0, 0.0, 64.0, 32.0));
        scene.sources.push(source);
        let id = scene.sources[0].id;
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let layers = loop {
            let layers = comp.compose_at(&scene, 0, |_| None);
            if !layers.is_empty() || Instant::now() > deadline {
                break layers;
            }
            assert!(comp.waiting_for_images());
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        std::fs::remove_file(&path).unwrap();
        assert_eq!(layers.len(), 1);
        assert!(!comp.waiting_for_images());
        assert!(!comp.has_fresh_images());
        assert_eq!(comp.native_sizes.get(&id), Some(&(4.0, 4.0)));
        let out = comp.render(&layers, Target::Program).unwrap();
        assert_eq!(luma_at(&out, 32, 16), 235);
        assert_eq!(luma_at(&out, 2, 16), 16);
    }

    #[test]
    fn text_source_is_drawn_once_and_contained() {
        let mut comp = compositor(200, 100);
        let mut scene = Scene::new("s");
        let kind = SourceKind::Text {
            text: "Hola".into(),
            size: 40.0,
            rgb: 0xFFFFFF,
        };
        let mut source = Source::new("title", kind, (200, 100));
        source.set_rect((0.0, 0.0, 200.0, 100.0));
        scene.sources.push(source);
        let id = scene.sources[0].id;
        let layers = comp.compose_at(&scene, 0, |_| None);
        assert_eq!(layers.len(), 1);
        let (w, h) = *comp.native_sizes.get(&id).unwrap();
        assert!(w > 40.0 && h >= 40.0, "{w}x{h}");
        let Content::Raster(first) = &layers[0].content else {
            panic!("text is a raster")
        };
        // Same text: the same card, not drawn again.
        let again = comp.compose_at(&scene, 0, |_| None);
        let Content::Raster(second) = &again[0].content else {
            panic!("text is a raster")
        };
        assert!(Arc::ptr_eq(first, second));
        // White text shows up on the black canvas somewhere in the box.
        let out = comp.render(&layers, Target::Program).unwrap();
        let lit = (0..200).any(|x| (0..100).any(|y| luma_at(&out, x, y) > 200));
        assert!(lit);
        // Removing the source forgets its card.
        comp.retain_sources(&HashMap::new(), None);
        assert!(comp.texts.is_empty());
    }

    #[test]
    fn countdown_box_fits_its_widest_text_and_background() {
        let mut countdown = Countdown::default();
        countdown.duration_secs = 300;
        countdown.style.background = false;
        let (w, h) = countdown_size(&countdown).unwrap();
        assert!(w > 0.0 && h > 0.0);
        countdown.style.background = true;
        let pad = countdown.style.bg_padding * 2.0;
        assert_eq!(countdown_size(&countdown), Some((w + pad, h + pad)));
        countdown.style.end_text = "We are live now!".into();
        let (wide, _) = countdown_size(&countdown).unwrap();
        assert!(wide > w + pad, "{wide}");
        // The drawn card matches the measured box.
        let mut comp = compositor(1920, 1080);
        let mut scene = Scene::new("s");
        scene.sources.push(Source::new(
            "clock",
            SourceKind::Countdown(countdown.clone()),
            (1920, 1080),
        ));
        let id = scene.sources[0].id;
        assert_eq!(comp.compose_at(&scene, 0, |_| None).len(), 1);
        assert_eq!(comp.native_sizes.get(&id), Some(&(w + pad, h + pad)));
    }

    #[test]
    fn missing_image_draws_nothing() {
        assert_eq!(image_size("Z:\\midulive\\missing.png"), None);
        let mut comp = compositor(16, 16);
        let mut scene = Scene::new("s");
        scene.sources.push(Source::new(
            "gone",
            SourceKind::Image {
                path: "Z:\\midulive\\missing.png".into(),
            },
            (16, 16),
        ));
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while {
            assert!(comp.compose_at(&scene, 0, |_| None).is_empty());
            comp.waiting_for_images()
        } {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn raster_blends_with_premultiplied_alpha() {
        let mut comp = compositor(16, 16);
        // White at half alpha, premultiplied, over black.
        let layer = Layer {
            content: Content::Raster(Arc::new(Raster {
                width: 1,
                height: 1,
                data: vec![128, 128, 128, 128],
            })),
            x: 0.0,
            y: 0.0,
            w: 16.0,
            h: 16.0,
            opacity: 1.0,
            region: FULL_REGION,
            fx: Fx::default(),
        };
        let out = comp.render(&[layer.clone()], Target::Program).unwrap();
        let y = luma_at(&out, 8, 8);
        assert!((120..=130).contains(&y), "half-alpha luma was {y}");
        // A transparent pixel leaves the background untouched.
        let clear = Layer {
            content: Content::Raster(Arc::new(Raster {
                width: 1,
                height: 1,
                data: vec![0, 0, 0, 0],
            })),
            ..layer
        };
        let white = comp.full_layer(bgra(16, 16, 255, 255, 255), 1.0);
        let out = comp.render(&[white, clear], Target::Program).unwrap();
        assert_eq!(luma_at(&out, 8, 8), 235);
    }

    #[test]
    fn fade_to_black_scales_the_frame() {
        let mut comp = compositor(16, 16);
        let white = [comp.full_layer(bgra(16, 16, 255, 255, 255), 1.0)];
        let pending = comp
            .submit_transition(&white, None, 0.5, Target::Program, None)
            .unwrap();
        let (out, _) = comp.complete_render(pending).unwrap();
        let y = luma_at(&out, 8, 8);
        assert!((120..=130).contains(&y), "half-faded luma was {y}");
    }
}
