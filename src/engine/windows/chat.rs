//! The chat highlight card ("Chat individual" sources), laid out like on macOS:
//! header with the author's picture (or a circle with their initial) and name,
//! then the message wrapped into lines with its emotes, on a dark rounded box.

use crate::config::{ChatHighlight, ChatOverlayStyle};
use platform::text::{Font, Paint, Rect};
use platform::wic::Image;
use std::time::Duration;

/// How long the chat message takes to come in.
pub(super) const CHAT_ENTRANCE: Duration = Duration::from_millis(700);
/// How long it takes to go away.
pub(super) const CHAT_EXIT: Duration = Duration::from_millis(300);
/// Background of the card (and color of the author's initial).
pub(super) const CHAT_BACKGROUND: u32 = 0x101116;
/// Corner radius of the card, relative to the font size.
pub(super) const CHAT_RADIUS: f32 = 0.55;
/// Stands in the text for an emote with an image.
const EMOTE: char = '\u{FFFC}';
/// At the start of the text, leaves room for whatever goes in front.
pub(super) const LEAD: char = '\u{FFFB}';

/// Where the chat message is while it comes in or goes away.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ChatPose {
    /// How far it still has to rise: from 1 (all the way down) to 0 (in place).
    pub drop: f32,
    pub opacity: f32,
}

impl ChatPose {
    pub const RESTED: Self = Self {
        drop: 0.0,
        opacity: 1.0,
    };

    /// Rises like a spring without bounce (starts and stops gently) and is
    /// fully visible after the first third, so it is seen rising.
    pub fn entering(elapsed: Duration) -> Self {
        const STIFFNESS: f32 = 8.0;
        let t = elapsed.as_secs_f32() / CHAT_ENTRANCE.as_secs_f32();
        if t >= 1.0 {
            return Self::RESTED;
        }
        let spring = |t: f32| (1.0 + STIFFNESS * t) * (-STIFFNESS * t).exp();
        Self {
            drop: (spring(t) - spring(1.0)) / (1.0 - spring(1.0)),
            opacity: crate::engine::core::ease(t * 3.0),
        }
    }

    /// Drops and fades from wherever it was; `None` once it is gone.
    pub fn leaving(self, elapsed: Duration) -> Option<Self> {
        let t = elapsed.as_secs_f32() / CHAT_EXIT.as_secs_f32();
        (t < 1.0).then(|| Self {
            drop: self.drop + (1.0 - self.drop) * t * t,
            opacity: self.opacity * (1.0 - crate::engine::core::ease(t)),
        })
    }
}

/// Splits `text` into lines no wider than `max` by `measure`. Words longer
/// than a line are split by characters. Each break is found by bisection:
/// measuring is the costly part, and a link or spam of hundreds of characters
/// must not cost one measure per character.
pub(super) fn wrap_lines(
    text: &str,
    max: f32,
    mut measure: impl FnMut(&str) -> f32,
) -> Vec<String> {
    // The largest `n` in `1..=len` for which `text(n)` fits; 0 if none does.
    let mut longest = |len: usize, text: &dyn Fn(usize) -> String| {
        let (mut lo, mut hi, mut mid) = (0, len, len);
        while lo < hi {
            if measure(&text(mid)) <= max {
                lo = mid
            } else {
                hi = mid - 1
            }
            mid = (lo + hi).div_ceil(2);
        }
        lo
    };
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut words: std::collections::VecDeque<String> =
            paragraph.split_whitespace().map(String::from).collect();
        while !words.is_empty() {
            let line = |n: usize| {
                words
                    .range(..n)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let fit = longest(words.len(), &line);
            if fit > 0 {
                lines.push(line(fit));
                words.drain(..fit);
                continue;
            }
            // Not even one word fits: as much of it as fits, the rest on the next line.
            let chars: Vec<char> = words.pop_front().unwrap_or_default().chars().collect();
            let fit = longest(chars.len(), &|n| chars[..n].iter().collect()).max(1);
            lines.push(chars.iter().take(fit).collect());
            if fit < chars.len() {
                words.push_front(chars[fit..].iter().collect());
            }
        }
    }
    lines
}

/// Segoe UI at `weight` and `size` pixels.
pub(super) fn ui_font(weight: i32, size: f32) -> Font {
    Font {
        family: "Segoe UI".into(),
        weight,
        size,
    }
}

/// A measured run of text: its layout box is `w` x `h`.
pub(super) struct Block {
    text: String,
    font: Font,
    rgb: u32,
    pub w: f32,
    pub h: f32,
}

pub(super) fn block(text: &str, font: &Font, rgb: u32) -> Option<Block> {
    if text.is_empty() {
        return None;
    }
    let (w, h) = platform::text::measure(text, font, None)?;
    Some(Block {
        text: text.to_owned(),
        font: font.clone(),
        rgb,
        w: w as f32,
        h: h as f32,
    })
}

/// Rounded boxes (the first one, the background), images and texts on top, in
/// pixels from the top-left corner.
pub(super) struct Card {
    pub size: (f32, f32),
    /// Drawn in order, before images and texts: (rect, rgb, alpha, radius).
    pub fills: Vec<(Rect, u32, f32, f32)>,
    /// (image, rect, radius).
    pub images: Vec<(Image, Rect, f32)>,
    /// Each text with the top-left corner of its box.
    pub texts: Vec<(Block, f32, f32)>,
    /// Blur of the shadow of images and texts (0 = no shadow).
    pub shadow: f32,
}

impl Card {
    pub fn pixel_size(&self) -> (u32, u32) {
        (self.size.0.ceil() as u32, self.size.1.ceil() as u32)
    }

    pub fn draw(&self) -> Result<Image, String> {
        let fills = self
            .fills
            .iter()
            .map(|&(rect, rgb, alpha, radius)| Paint::Fill {
                rect,
                rgb,
                alpha,
                radius,
            });
        let images = self
            .images
            .iter()
            .map(|(image, rect, radius)| Paint::Image {
                image,
                rect: *rect,
                radius: *radius,
            });
        let texts = self.texts.iter().map(|(block, x, y)| Paint::Text {
            text: &block.text,
            font: &block.font,
            rgb: block.rgb,
            x: *x,
            y: *y,
        });
        let paints: Vec<Paint> = fills.chain(images).chain(texts).collect();
        let (w, h) = self.pixel_size();
        platform::text::draw_card(w, h, &paints, self.shadow)
    }

    /// Lays out the lines of a message, with its emotes in order, from `top` down.
    pub fn add_lines(
        &mut self,
        lines: Vec<Line>,
        emotes: Vec<Option<Image>>,
        left: f32,
        mut top: f32,
    ) {
        let mut emotes = emotes.into_iter();
        for line in lines {
            for (x, part) in line.parts {
                let height = part.as_ref().map_or(line.emote, |block| block.h);
                let y = top + ((line.height - height) / 2.0).round();
                match part {
                    Some(block) => self.texts.push((block, left + x, y)),
                    None => {
                        let area = Rect::new(left + x, y, line.emote, line.emote);
                        self.images
                            .extend(emotes.next().flatten().map(|image| contained(image, area)));
                    }
                }
            }
            top += line.height;
        }
    }
}

/// `image` whole and centered in `area`, without distorting it.
pub(super) fn contained(image: Image, area: Rect) -> (Image, Rect, f32) {
    let (iw, ih) = (image.width.max(1) as f32, image.height.max(1) as f32);
    let scale = (area.w / iw).min(area.h / ih);
    let (w, h) = (iw * scale, ih * scale);
    let rect = Rect::new(
        area.x + (area.w - w) / 2.0,
        area.y + (area.h - h) / 2.0,
        w,
        h,
    );
    (image, rect, 0.0)
}

/// Initial of the author for their circle: the first letter or digit of the
/// name (without YouTube's @), uppercased.
pub(super) fn chat_initial(name: &str) -> Option<String> {
    let name = name.trim();
    let first = name
        .chars()
        .find(|c| c.is_alphanumeric())
        .or_else(|| name.chars().next())?;
    Some(first.to_uppercase().collect())
}

/// The message text with `EMOTE` in place of each emote with an image, and
/// those images in order. The ones that cannot be read stay as text; the ones
/// that have not arrived yet (no bytes), as a gap.
pub(super) fn rich_text(
    message: &str,
    emotes: &[(std::ops::Range<usize>, std::sync::Arc<[u8]>)],
) -> (String, Vec<Option<Image>>) {
    let (mut text, mut images, mut at) = (String::new(), Vec::new(), 0);
    let plain = |part: &str| part.replace([EMOTE, LEAD], "");
    for (range, bytes) in emotes {
        let (Some(before), true) = (
            message.get(at..range.start),
            message.is_char_boundary(range.end),
        ) else {
            continue;
        };
        let image = platform::wic::decode(bytes).ok();
        if image.is_none() && !bytes.is_empty() {
            continue;
        }
        text.push_str(&plain(before));
        text.push(EMOTE);
        images.push(image);
        at = range.end;
    }
    text.push_str(&plain(message.get(at..).unwrap_or_default()));
    (text, images)
}

/// The card of the highlighted message: header with the author's picture (or
/// a circle of their color with their initial) and their name in that color,
/// and below it the text wrapped into lines of at most `max_width` pixels, all
/// on a dark rounded box.
pub(super) fn chat_card(
    chat: &ChatHighlight,
    style: &ChatOverlayStyle,
    max_width: f32,
) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0);
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.2).round();
    // Between the circle and the name, and between the header and the message.
    let (beside, below) = ((size * 0.35).round(), (size * 0.35).round());
    let name_font = ui_font(700, size * 0.8);
    let initial_font = ui_font(700, size * 0.62);
    let text_font = ui_font(500, size);
    let inner = (max_width - pad_x * 2.0).max(size * 4.0);
    let (background, text_color) = chat
        .background
        .map_or((CHAT_BACKGROUND, 0xFFFFFF), |rgb| (rgb, chat.color));
    let name = block(chat.name.trim(), &name_font, chat.color);
    let (text, emotes) = rich_text(&chat.text, &chat.emotes);
    let lines = chat_lines(&text, size, inner, 0.0, |text| {
        block(text, &text_font, text_color)
    });
    if name.is_none() && lines.is_empty() {
        return None;
    }
    let (header_w, header_h) = name.as_ref().map_or((0.0, 0.0), |name| {
        (avatar + beside + name.w, avatar.max(name.h))
    });
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f32::max);
    let lines_h: f32 = lines.iter().map(|line| line.height).sum();
    let spacing = if name.is_some() && !lines.is_empty() {
        below
    } else {
        0.0
    };
    let (w, h) = (
        (header_w.max(lines_w) + pad_x * 2.0).ceil(),
        (header_h + spacing + lines_h + pad_y * 2.0).ceil(),
    );
    // A Super Chat keeps its own color, without transparency.
    let alpha = if chat.background.is_some() { 1.0 } else { 0.92 };
    let mut card = Card {
        size: (w, h),
        fills: vec![(
            Rect::new(0.0, 0.0, w, h),
            background,
            alpha,
            size * CHAT_RADIUS,
        )],
        images: Vec::new(),
        texts: Vec::new(),
        shadow: 0.0,
    };
    if let Some(name) = name {
        let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
        let circle = Rect::new(pad_x, circle_top, avatar, avatar);
        card.fills.push((circle, chat.color, 1.0, avatar / 2.0));
        let picture = chat
            .avatar
            .as_deref()
            .and_then(|bytes| platform::wic::decode(bytes).ok());
        if let Some(image) = picture {
            card.images.push((image, circle, avatar / 2.0));
        } else if let Some(letter) =
            chat_initial(&chat.name).and_then(|c| block(&c, &initial_font, background))
        {
            let x = pad_x + ((avatar - letter.w) / 2.0).round();
            let y = circle_top + ((avatar - letter.h) / 2.0).round();
            card.texts.push((letter, x, y));
        }
        let y = pad_y + ((header_h - name.h) / 2.0).round();
        card.texts.push((name, pad_x + avatar + beside, y));
    }
    card.add_lines(lines, emotes, pad_x, pad_y + header_h + spacing);
    Some(card)
}

fn emote_size(size: f32) -> f32 {
    (size * 1.35).round()
}

/// Line of a message: texts and emotes (`None`), each with its x.
pub(super) struct Line {
    parts: Vec<(f32, Option<Block>)>,
    pub width: f32,
    pub height: f32,
    /// Side of its emotes.
    emote: f32,
}

/// Splits the text of a message (see `rich_text`) into lines of at most `max`
/// pixels, with their texts (made by `block`, at font size `size`) and emotes
/// placed. If it starts with `LEAD`, leaves a gap of width `lead` there.
pub(super) fn chat_lines(
    text: &str,
    size: f32,
    max: f32,
    lead: f32,
    block: impl Fn(&str) -> Option<Block>,
) -> Vec<Line> {
    let (emote, space) = (emote_size(size), (size * 0.28).round());
    // Splits a line into texts and emotes (`None`), each with its x; and its width.
    let place = |line: &str| {
        let (line, mut x) = line
            .strip_prefix(LEAD)
            .map_or((line, 0.0), |rest| (rest, lead));
        let mut parts = Vec::new();
        for (i, part) in line.split(EMOTE).enumerate() {
            if i > 0 {
                parts.push((x, None));
                x += emote;
            }
            let word = part.trim();
            if part.starts_with(' ') {
                x += space;
            }
            if let Some(block) = block(word) {
                let width = block.w;
                parts.push((x, Some(block)));
                x += width;
                if part.ends_with(' ') {
                    x += space;
                }
            }
        }
        (parts, x)
    };
    wrap_lines(text, max, |line| place(line).1)
        .iter()
        .map(|line| {
            let (parts, width) = place(line);
            let height = parts
                .iter()
                .map(|(_, part)| part.as_ref().map_or(emote, |b| b.h))
                .fold(0.0, f32::max);
            Line {
                width: width.ceil(),
                height,
                parts,
                emote,
            }
        })
        .filter(|line| line.width > 0.0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// At 30 fps no frame jumps, neither when starting nor when stopping.
    #[test]
    fn chat_moves_in_small_steps() {
        let frame = Duration::from_secs(1) / 30;
        let poses: Vec<_> = (0..=22).map(|i| ChatPose::entering(frame * i)).collect();
        assert_eq!(
            (poses[0], poses[22]),
            (
                ChatPose {
                    drop: 1.0,
                    opacity: 0.0
                },
                ChatPose::RESTED
            )
        );
        let steps: Vec<_> = poses.windows(2).map(|p| p[0].drop - p[1].drop).collect();
        assert!(
            steps.iter().all(|step| (0.0..0.15).contains(step)),
            "{steps:?}"
        );
        assert!(
            steps.windows(2).all(|s| (s[0] - s[1]).abs() < 0.07),
            "{steps:?}"
        );
    }

    #[test]
    fn wraps_words_and_long_words() {
        let measure = |t: &str| t.chars().count() as f32 * 10.0;
        assert_eq!(
            wrap_lines("hola que tal estas", 90.0, measure),
            ["hola que", "tal estas"]
        );
        assert_eq!(
            wrap_lines("abcdefghijkl", 50.0, measure),
            ["abcde", "fghij", "kl"]
        );
        assert_eq!(wrap_lines("uno\ndos", 500.0, measure), ["uno", "dos"]);
        assert!(wrap_lines("   ", 50.0, measure).is_empty());
    }

    #[test]
    fn initial_skips_symbols_and_is_uppercase() {
        assert_eq!(chat_initial(" @midudev").as_deref(), Some("M"));
        assert_eq!(chat_initial("ñandú").as_deref(), Some("Ñ"));
        assert_eq!(chat_initial("   "), None);
    }

    #[test]
    fn chat_card_wraps_to_width() {
        let style = ChatOverlayStyle::default();
        let short = ChatHighlight {
            name: "midudev".into(),
            color: 0xFF4500,
            text: "Hola".into(),
            ..Default::default()
        };
        let long = ChatHighlight {
            text:
                "Este es un mensaje bastante largo que tiene que ocupar varias líneas en la tarjeta"
                    .into(),
            ..short.clone()
        };
        let (sw, sh) = chat_card(&short, &style, 600.0).unwrap().pixel_size();
        let (lw, lh) = chat_card(&long, &style, 600.0).unwrap().pixel_size();
        assert!(sw < 600 && lw <= 600, "{sw} {lw}");
        assert!(
            lh as f32 > sh as f32 * 1.5,
            "the long message takes several lines: {sh} -> {lh}"
        );
        assert!(chat_card(&ChatHighlight::default(), &style, 600.0).is_none());
    }

    #[test]
    fn card_draws_background_initial_and_emote() {
        // A 1x1 red BMP (bottom-up, 24 bpp) stands for an emote.
        let mut bmp = b"BM".to_vec();
        bmp.extend_from_slice(&58u32.to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&1i32.to_le_bytes());
        bmp.extend_from_slice(&1i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&[0; 24]);
        bmp.extend_from_slice(&[0, 0, 255, 0]);
        let chat = ChatHighlight {
            name: "midu".into(),
            color: 0x00FF00,
            text: "hola :) adios".into(),
            emotes: vec![(5..7, bmp.into())],
            ..Default::default()
        };
        let card = chat_card(&chat, &ChatOverlayStyle::default(), 800.0).unwrap();
        assert_eq!(card.images.len(), 1, "the emote replaces its text");
        assert_eq!(card.texts.len(), 4, "initial, name and the two words");
        let image = card.draw().unwrap();
        let (w, h) = card.pixel_size();
        assert_eq!((image.width, image.height), (w, h));
        let at = |x: u32, y: u32| {
            let i = (y * w + x) as usize * 4;
            [
                image.data[i],
                image.data[i + 1],
                image.data[i + 2],
                image.data[i + 3],
            ]
        };
        // Rounded corner stays clear; the middle of the top edge is the dark box.
        assert_eq!(at(0, 0)[3], 0);
        assert_eq!(at(w / 2, 1)[3], (0.92f32 * 255.0).round() as u8);
        // The emote is drawn red, in its contained square.
        let (_, rect, _) = &card.images[0];
        let center = at(
            (rect.x + rect.w / 2.0) as u32,
            (rect.y + rect.h / 2.0) as u32,
        );
        assert_eq!(center, [0, 0, 255, 255]);
    }
}
