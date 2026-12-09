//! "Chat" source: the latest messages in a column; new ones come in from below.
//!
//! Each message is drawn once, off the composition thread, and the ones that fit
//! are joined into one image. At rest it is one more layer; when messages
//! arrive, only that image moves. However fast the chat goes, at most one image
//! is prepared per `STEP`: the ones that arrive meanwhile come in together.

use super::chat::{Card, LEAD, Line, block, chat_lines, contained, rich_text};
use super::{Content, FULL_REGION, Fx, Layer, Raster, Shape};
use crate::config::{
    ChatBackground, ChatFeed, ChatHighlight, ChatMessage, CountdownFont, Platform, Source,
};
use crate::i18n::{is_english, tr};
use platform::text::{Font, Rect};
use platform::wic::Image;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

/// How long new messages take to come in.
const SLIDE: Duration = Duration::from_millis(250);

/// The least time between one batch of messages and the next.
const STEP: Duration = Duration::from_millis(500);
/// Added when the batch changed the whole column (less, in proportion): with a
/// very fast chat, it leaves time to read and does not draw what nobody sees.
const READ: Duration = Duration::from_millis(1000);

/// A "Chat" source on a canvas.
pub(super) struct Feed {
    style: ChatFeed,
    /// Size of the message column.
    size: (u32, u32),
    /// The messages changed since the last column was requested.
    stale: bool,
    /// The style or the size did, or a message on view was deleted: no waiting.
    urgent: bool,
    job: Option<Receiver<Column>>,
    column: Option<Column>,
    image: Option<Arc<Raster>>,
    since: Instant,
    /// The column at rest is still to be composed.
    moving: bool,
}

/// Messages prepared in the background. From top to bottom, the image holds the
/// ones going away, the ones that stay and the ones coming in.
struct Column {
    style: ChatFeed,
    size: (u32, u32),
    buffer: Option<Raster>,
    /// Height of the ones going away and of the ones coming in, with their gap.
    leaving: f32,
    entering: f32,
    /// Keys of the messages left on view.
    keys: Vec<u64>,
    /// They are the sample messages.
    sample: bool,
    /// Prepared with the interface in English (samples are in its language).
    english: bool,
    /// Already drawn, for the next column.
    rows: Vec<Row>,
}

impl Column {
    /// Was any of the messages it shows deleted? The ones only left behind
    /// (older than the oldest of their platform) do not count.
    fn lost(&self, messages: &[ChatMessage]) -> bool {
        !self.sample
            && self
                .rows
                .iter()
                .map(|row| &row.message)
                .filter(|shown| self.keys.contains(&shown.content.key))
                .any(|shown| {
                    let mut keys = messages
                        .iter()
                        .filter(|m| m.platform == shown.platform)
                        .map(|m| m.content.key);
                    keys.next().is_none_or(|oldest| {
                        oldest < shown.content.key && keys.all(|key| key != shown.content.key)
                    })
                })
    }
}

struct Row {
    message: ChatMessage,
    image: Option<Arc<Image>>,
}

impl Feed {
    pub fn new(style: &ChatFeed) -> Self {
        Self {
            style: style.clone(),
            size: (0, 0),
            stale: false,
            urgent: false,
            job: None,
            column: None,
            image: None,
            since: Instant::now(),
            moving: false,
        }
    }

    /// Picks up the column being prepared and asks for another if needed.
    /// Returns whether to compose again.
    pub fn update(&mut self, messages: &Arc<Vec<ChatMessage>>, live: bool, changed: bool) -> bool {
        self.stale |= changed;
        let mut arrived = false;
        match self.job.as_ref().map(Receiver::try_recv) {
            Some(Ok(mut column)) => {
                self.image = column.buffer.take().map(Arc::new);
                self.column = Some(column);
                self.job = None;
                self.since = Instant::now();
                self.moving = true;
                arrived = true;
            }
            Some(Err(TryRecvError::Disconnected)) => self.job = None,
            Some(Err(TryRecvError::Empty)) | None => {}
        }
        let column = self.column.as_ref();
        self.urgent |=
            self.stale && (changed || arrived) && column.is_some_and(|c| c.lost(messages));
        // When the language changes, the samples are redone even if nothing arrives.
        self.urgent |=
            self.job.is_none() && column.is_some_and(|c| c.sample && c.english != is_english());
        let pause = column.map_or(Duration::ZERO, |c| {
            STEP + READ.mul_f32((c.entering / c.size.1.max(1) as f32).min(1.0))
        });
        let due = self.urgent || (self.stale && self.since.elapsed() >= pause);
        if due && self.job.is_none() && !self.moving && self.size.0 > 0 && self.size.1 > 0 {
            (self.stale, self.urgent) = (false, false);
            self.prepare(messages.clone(), live);
        }
        self.moving
    }

    fn prepare(&mut self, messages: Arc<Vec<ChatMessage>>, live: bool) {
        let (style, size) = (self.style.clone(), self.size);
        let (mut shown, mut rows) = (None, Vec::new());
        if let Some(column) = &mut self.column
            && column.style == style
            && column.size.0 == size.0
        {
            shown = Some((column.keys.clone(), column.sample));
            rows = std::mem::take(&mut column.rows);
        }
        let (tx, rx) = sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("midulive-chat-feed".into())
            .spawn(move || {
                let _ = tx.send(build(style, size, &messages, live, shown, rows));
            });
        match spawned {
            Ok(_) => self.job = Some(rx),
            Err(e) => log::warn!("Could not prepare the chat column: {e}"),
        }
    }

    /// How far the new messages have come in: from 0 to 1, slowing down at the end.
    fn entrance(&self) -> f32 {
        if self.column.as_ref().is_none_or(|c| c.entering <= 0.0) {
            return 1.0;
        }
        let t = (self.since.elapsed().as_secs_f32() / SLIDE.as_secs_f32()).min(1.0);
        1.0 - (1.0 - t).powi(3)
    }

    /// Adds its layers. Live (`live`), it never draws the sample messages.
    pub fn draw(&mut self, source: &Source, style: &ChatFeed, live: bool, layers: &mut Vec<Layer>) {
        // In whole pixels: the text looks as sharp as it was drawn.
        let (mut x, mut y) = (source.x.round(), source.y.round());
        let (mut w, mut h) = (source.w.round(), source.h.round());
        if style.background == ChatBackground::Panel {
            layers.push(Layer {
                content: Content::Color(style.bg_rgb),
                x,
                y,
                w,
                h,
                opacity: source.opacity * style.bg_opacity,
                region: FULL_REGION,
                fx: Fx {
                    shape: Some(Shape {
                        w,
                        h,
                        radius: style.bg_radius,
                        border: 0.0,
                        border_rgb: 0,
                    }),
                    ..Fx::default()
                },
            });
            let pad = (style.size * 0.6).round();
            (x, y, w, h) = (x + pad, y + pad, w - pad * 2.0, h - pad * 2.0);
        }
        let size = (w.clamp(0.0, 8000.0) as u32, h.clamp(0.0, 8000.0) as u32);
        if self.size != size || self.style != *style {
            self.size = size;
            self.style = style.clone();
            self.urgent = true;
        }
        let entered = self.entrance();
        self.moving &= entered < 1.0;
        let (Some(column), Some(image)) = (&self.column, &self.image) else {
            return;
        };
        if live && column.sample {
            return;
        }
        let (iw, ih) = (image.width as f32, image.height as f32);
        let bottom = y + h;
        let top = bottom - ih + column.entering * (1.0 - entered);
        let stay = ih - column.entering;
        // Each stretch of the image with its opacity.
        let parts = if entered < 1.0 {
            [
                (0.0, column.leaving, 1.0 - entered),
                (column.leaving, stay, 1.0),
                (stay, ih, entered),
            ]
        } else {
            [(column.leaving, ih, 1.0), (0.0, 0.0, 0.0), (0.0, 0.0, 0.0)]
        };
        for (from, to, opacity) in parts {
            // Nothing leaves its box.
            let (from, to) = (from.max(y - top), to.min(bottom - top));
            if to <= from {
                continue;
            }
            layers.push(Layer {
                content: Content::Raster(image.clone()),
                x,
                y: top + from,
                w: iw,
                h: to - from,
                opacity: source.opacity * opacity,
                region: [0.0, from / ih, 1.0, to / ih],
                fx: Fx::default(),
            });
        }
    }
}

/// Joins the latest messages that fit in `size`. `shown` are the keys of the
/// previous column (and whether they were samples); without it, they appear
/// without animation.
fn build(
    style: ChatFeed,
    size: (u32, u32),
    messages: &[ChatMessage],
    live: bool,
    shown: Option<(Vec<u64>, bool)>,
    mut cache: Vec<Row>,
) -> Column {
    let wanted = |message: &&ChatMessage| style.platforms.includes(message.platform);
    let sample = !live && !messages.iter().any(|m| wanted(&m));
    let english = is_english();
    let samples;
    let messages = if sample {
        samples = sample_messages();
        samples.as_slice()
    } else {
        messages
    };
    let shown = shown
        .filter(|(_, was_sample)| *was_sample == sample)
        .map(|(keys, _)| keys);
    let newest = shown
        .as_ref()
        .map(|keys| keys.iter().copied().max().unwrap_or(0));
    let (width, limit, gap) = (
        size.0 as usize,
        size.1 as usize,
        style.gap.max(0.0).round() as usize,
    );

    // From newest to oldest: the ones that fit and, if any comes in, the ones going away.
    let (mut column, mut rows, mut keys) = (Vec::new(), Vec::new(), Vec::new());
    let (mut height, mut entering, mut leaving) = (0, 0, 0);
    let mut full = false;
    let mut logos = Logos::default();
    for message in messages.iter().rev().filter(wanted) {
        let key = message.content.key;
        let was_shown = shown.as_ref().is_some_and(|keys| keys.contains(&key));
        if full && !was_shown {
            continue;
        }
        let row = match cache.iter().position(|row| row.message == *message) {
            Some(i) => cache.swap_remove(i),
            None => {
                let logo = if style.logos {
                    logos.get(message.platform)
                } else {
                    None
                };
                let image = message_card(message, &style, width as f32, logo).and_then(|card| {
                    card.draw()
                        .map_err(|e| log::warn!("Could not draw a chat message: {e}"))
                        .ok()
                });
                Row {
                    message: message.clone(),
                    image: image.map(Arc::new),
                }
            }
        };
        if let Some(image) = row.image.clone() {
            let h = (image.height as usize).min(limit);
            full |= !keys.is_empty() && height + h > limit;
            if !full {
                height += h + gap;
                entering += if newest.is_some_and(|newest| key > newest) {
                    h + gap
                } else {
                    0
                };
                keys.push(key);
                column.push((image, h));
            } else if was_shown && entering > 0 {
                leaving += h + gap;
                column.push((image, h));
            }
        }
        rows.push(row);
        if full && entering == 0 {
            break;
        }
    }
    let buffer = stack(&column, width, height + leaving, gap);
    Column {
        style,
        size,
        buffer,
        leaving: leaving as f32,
        entering: entering as f32,
        keys,
        sample,
        english,
        rows,
    }
}

/// One image with those of `rows`, the first one at the very bottom.
fn stack(rows: &[(Arc<Image>, usize)], width: usize, height: usize, gap: usize) -> Option<Raster> {
    if width == 0 || height == 0 {
        return None;
    }
    let mut data = vec![0u8; width * height * 4];
    let mut bottom = height;
    for (image, h) in rows {
        let top = bottom.checked_sub(*h)?;
        let iw = image.width as usize;
        let len = iw.min(width) * 4;
        for y in 0..*h {
            let row = image.data.get(y * iw * 4..)?.get(..len)?;
            let start = (top + y) * width * 4;
            data.get_mut(start..start + len)?.copy_from_slice(row);
        }
        bottom = top.saturating_sub(gap);
    }
    Some(Raster {
        width,
        height,
        data,
    })
}

/// Font of the messages: the closest Windows family to the chosen design.
fn feed_font(font: CountdownFont, bold: bool, size: f32) -> Font {
    let family = match font {
        CountdownFont::System | CountdownFont::Rounded => "Segoe UI",
        CountdownFont::Serif => "Cambria",
        CountdownFont::Mono => "Consolas",
    };
    Font {
        family: family.into(),
        weight: if bold { 700 } else { 400 },
        size,
    }
}

/// A message: the logo of its platform, the name and the text right after it,
/// in lines of at most `width` pixels.
fn message_card(
    message: &ChatMessage,
    style: &ChatFeed,
    width: f32,
    logo: Option<Image>,
) -> Option<Card> {
    let chat = &message.content;
    let size = style.size.clamp(4.0, 400.0);
    // A Super Chat always keeps its color.
    let fill = match (chat.background, style.background) {
        (Some(rgb), _) => Some((rgb, 1.0)),
        (None, ChatBackground::Bubbles) => Some((style.bg_rgb, style.bg_opacity)),
        (None, _) => None,
    };
    let (text_rgb, name_rgb) = match chat.background {
        Some(_) => (chat.color, chat.color),
        None => (style.rgb, style.name_rgb.unwrap_or(chat.color)),
    };
    let shadow = if style.shadow && chat.background.is_none() {
        size * 0.2
    } else {
        0.0
    };
    // Without a background, only the room so the shadow is not cut.
    let (pad_x, pad_y) = match fill {
        Some(_) => ((size * 0.5).round(), (size * 0.32).round()),
        None => (shadow.ceil(), (shadow * 0.75).ceil()),
    };
    let (font, bold) = (
        feed_font(style.font, false, size),
        feed_font(style.font, true, size),
    );
    let name = block(chat.name.trim(), &bold, name_rgb);
    let logo_size = (size * 0.9).round();
    let name_x = if logo.is_some() {
        logo_size + (size * 0.3).round()
    } else {
        0.0
    };
    let (name_w, name_h) = name
        .as_ref()
        .map_or((0.0, 0.0), |name| (name.w.ceil(), name.h.ceil()));
    let lead = name_x + name_w + (size * 0.12).round();

    let (text, emotes) = rich_text(&chat.text, &chat.emotes);
    let inner = (width - pad_x * 2.0).max(size);
    let mut lines: Vec<Line> = chat_lines(&format!("{LEAD} {text}"), size, inner, lead, |text| {
        block(text, &font, text_rgb)
    });
    let first = lines.first_mut()?;
    first.height = first
        .height
        .max(name_h)
        .max(if logo.is_some() { logo_size } else { 0.0 });
    let first = first.height;
    let w = (lines.iter().map(|line| line.width).fold(0.0, f32::max) + pad_x * 2.0)
        .min(width)
        .ceil();
    let h = (lines.iter().map(|line| line.height).sum::<f32>() + pad_y * 2.0).ceil();

    let fills = fill.map(|(rgb, alpha)| (Rect::new(0.0, 0.0, w, h), rgb, alpha, style.bg_radius));
    let mut card = Card {
        size: (w, h),
        fills: fills.into_iter().collect(),
        images: Vec::new(),
        texts: Vec::new(),
        shadow,
    };
    // Centered on the first line.
    let top = |height: f32| pad_y + ((first - height) / 2.0).round();
    if let Some(logo) = logo {
        let area = Rect::new(pad_x, top(logo_size), logo_size, logo_size);
        card.images.push(contained(logo, area));
    }
    if let Some(name) = name {
        let y = top(name_h);
        card.texts.push((name, pad_x + name_x, y));
    }
    card.add_lines(lines, emotes, pad_x, pad_y);
    Some(card)
}

/// The logos already decoded.
#[derive(Default)]
struct Logos(Vec<(Platform, Option<Image>)>);

impl Logos {
    fn get(&mut self, platform: Platform) -> Option<Image> {
        let copy = |image: &Image| Image {
            width: image.width,
            height: image.height,
            data: image.data.clone(),
        };
        if let Some((_, logo)) = self.0.iter().find(|(p, _)| *p == platform) {
            return logo.as_ref().map(copy);
        }
        let file: &[u8] = match platform {
            Platform::Twitch => include_bytes!("../../../resources/platforms/twitch.png"),
            Platform::YouTube => include_bytes!("../../../resources/platforms/youtube.png"),
            _ => return None,
        };
        let logo = platform::wic::decode(file).ok();
        let copied = logo.as_ref().map(copy);
        self.0.push((platform, logo));
        copied
    }
}

/// What is seen when placing the source and choosing its style if the chat is
/// empty, in the language of the interface. Never goes out live or recorded.
fn sample_messages() -> Vec<ChatMessage> {
    [
        (
            Platform::Twitch,
            "ana_dev",
            0xFF8FB1,
            tr("¡Hola a todos! 👋", "Hi everyone! 👋"),
        ),
        (
            Platform::YouTube,
            "@carlos",
            0x7FB2FF,
            tr("¿Qué toca hoy?", "What's on today?"),
        ),
        (
            Platform::Twitch,
            "lucia",
            0x6FE3C1,
            tr("Qué ganas de empezar 🔥", "Can't wait to get started 🔥"),
        ),
        (
            Platform::YouTube,
            "@pablo",
            0xFFC46B,
            tr(
                "Se ve y se oye perfecto, gracias por el directo",
                "Looks and sounds perfect, thanks for the stream",
            ),
        ),
        (
            Platform::Twitch,
            "marta",
            0xC4A1FF,
            tr("Saludos desde Barcelona", "Greetings from Barcelona"),
        ),
        (
            Platform::YouTube,
            tr("@ejemplo", "@example"),
            0xFF9D7A,
            tr(
                "Así se verá tu chat. Estos mensajes no salen en el directo.",
                "This is how your chat will look. These messages never go out on stream.",
            ),
        ),
    ]
    .into_iter()
    .zip(1..)
    .map(|((platform, name, color, text), key)| ChatMessage {
        platform,
        content: ChatHighlight {
            key,
            name: name.into(),
            color,
            text: text.into(),
            ..Default::default()
        },
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChatPlatforms, SourceKind};

    fn message(key: u64, platform: Platform, text: &str) -> ChatMessage {
        let content = ChatHighlight {
            key,
            name: "ana".into(),
            color: 0xFF8FB1,
            text: text.into(),
            ..Default::default()
        };
        ChatMessage { platform, content }
    }

    fn twitch(keys: std::ops::Range<u64>) -> Vec<ChatMessage> {
        keys.map(|key| message(key, Platform::Twitch, "hola"))
            .collect()
    }

    /// A column from the previous one, on the same thread.
    fn next(
        previous: Option<Column>,
        style: &ChatFeed,
        messages: &[ChatMessage],
        live: bool,
    ) -> Column {
        let (shown, rows) =
            previous.map_or((None, Vec::new()), |c| (Some((c.keys, c.sample)), c.rows));
        build(style.clone(), (400, 300), messages, live, shown, rows)
    }

    #[test]
    fn column_shows_the_latest_messages_of_the_chosen_platforms() {
        let mut messages = twitch(1..40);
        messages.push(message(40, Platform::YouTube, "hola"));
        let mut style = ChatFeed::default();
        let both = next(None, &style, &messages, true);
        assert_eq!(both.keys.first(), Some(&40), "the latest, at the bottom");
        assert!(
            both.keys.len() > 2 && both.keys.len() < 20,
            "only the ones that fit: {:?}",
            both.keys
        );
        assert!(
            both.entering == 0.0 && both.leaving == 0.0,
            "appearing is not animated"
        );
        let buffer = both.buffer.as_ref().unwrap();
        assert!(buffer.width == 400 && buffer.height <= 300 + style.gap as usize);
        style.platforms = ChatPlatforms::YouTube;
        assert_eq!(next(None, &style, &messages, true).keys, [40]);
        style.platforms = ChatPlatforms::Twitch;
        assert_eq!(next(None, &style, &messages, true).keys.first(), Some(&39));
    }

    #[test]
    fn new_messages_enter_and_old_ones_leave() {
        let style = ChatFeed::default();
        let first = next(None, &style, &twitch(1..40), true);
        let visible = first.keys.len();
        let row = first.buffer.as_ref().unwrap().height as f32 / visible as f32;
        let second = next(Some(first), &style, &twitch(1..42), true);
        assert_eq!((second.entering, second.leaving), (row * 2.0, row * 2.0));
        assert_eq!(
            second.keys,
            (42 - visible as u64..42).rev().collect::<Vec<_>>()
        );
        // Each message is drawn once: the next column reuses the others.
        assert!(second.rows.len() >= visible);
        // Deleting one (moderation) rearranges without animation.
        let mut left = twitch(1..42);
        left.remove(38);
        let third = next(Some(second), &style, &left, true);
        assert!(third.entering == 0.0 && third.leaving == 0.0 && !third.keys.contains(&39));
    }

    #[test]
    fn deleted_messages_leave_at_once() {
        let style = ChatFeed::default();
        let messages = twitch(10..40);
        let column = next(None, &style, &messages, true);
        let shown = column.keys[1];
        assert!(!column.lost(&messages) && !column.lost(&twitch(10..80)));
        assert!(
            !column.lost(&twitch(60..90)),
            "the ones left behind are in no hurry"
        );
        assert!(
            column.lost(
                &messages
                    .iter()
                    .filter(|m| m.content.key != shown)
                    .cloned()
                    .collect::<Vec<_>>()
            )
        );
        assert!(column.lost(&[]), "chat cleared");
    }

    #[test]
    fn samples_never_go_live() {
        let style = ChatFeed::default();
        let idle = next(None, &style, &[], false);
        assert!(idle.sample && !idle.keys.is_empty());
        let live = next(Some(idle), &style, &[], true);
        assert!(!live.sample && live.keys.is_empty() && live.buffer.is_none());
        // Nor the sample column that was already prepared.
        let mut feed = Feed::new(&style);
        let source = Source::new("Chat", SourceKind::ChatFeed(style.clone()), (1920, 1080));
        let empty = Arc::new(Vec::new());
        let mut layers = Vec::new();
        feed.draw(&source, &style, false, &mut layers);
        settle(&mut feed, &empty, false);
        feed.draw(&source, &style, false, &mut layers);
        assert_eq!(layers.len(), 1, "at rest it is a single layer");
        layers.clear();
        feed.draw(&source, &style, true, &mut layers);
        assert!(layers.is_empty());
    }

    /// Waits for the column being prepared in the background.
    fn settle(feed: &mut Feed, messages: &Arc<Vec<ChatMessage>>, live: bool) {
        let start = Instant::now();
        while !feed.update(messages, live, false) {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "the column does not arrive"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn idle_feed_does_not_ask_for_frames() {
        let style = ChatFeed::default();
        let source = Source::new("Chat", SourceKind::ChatFeed(style.clone()), (1920, 1080));
        let (messages, more) = (Arc::new(twitch(1..5)), Arc::new(twitch(1..6)));
        let mut feed = Feed::new(&style);
        let mut layers = Vec::new();
        feed.draw(&source, &style, true, &mut layers);
        settle(&mut feed, &messages, true);
        feed.draw(&source, &style, true, &mut layers);
        assert!(
            !feed.update(&messages, true, false) && feed.job.is_none(),
            "at rest it neither prepares nor composes anything"
        );
        // A new message is animated and goes back to rest.
        feed.update(&more, true, true);
        settle(&mut feed, &more, true);
        layers.clear();
        feed.draw(&source, &style, true, &mut layers);
        assert!(
            layers.len() == 2 && feed.moving,
            "the ones that stay and the one coming in"
        );
        let (x, y, w, h) = source.rect();
        for layer in &layers {
            assert!(
                layer.x >= x
                    && layer.y >= y
                    && layer.x + layer.w <= x + w
                    && layer.y + layer.h <= y + h + 0.01
            );
        }
        feed.since -= SLIDE;
        feed.draw(&source, &style, true, &mut layers);
        assert!(!feed.update(&more, true, false));
    }

    #[test]
    fn bubbles_have_their_box_and_logo() {
        let style = ChatFeed::default();
        let column = next(None, &style, &twitch(1..3), true);
        let image = column.buffer.as_ref().unwrap();
        // The newest bubble sits at the bottom-left, on its dark box.
        let row = image.height - 3;
        let i = (row * image.width + image.width / 4) * 4;
        let alpha = image.data[i + 3];
        assert_eq!(alpha, (style.bg_opacity * 255.0).round() as u8);
        // Without logos the cards are narrower: the logo takes room.
        let plain = ChatFeed {
            logos: false,
            ..style.clone()
        };
        let card = |style: &ChatFeed, logo| {
            message_card(&twitch(1..2)[0], style, 400.0, logo)
                .unwrap()
                .size
                .0
        };
        let logo = Logos::default().get(Platform::Twitch);
        assert!(logo.is_some(), "the Twitch logo decodes");
        assert!(card(&plain, None) < card(&style, logo));
    }
}
