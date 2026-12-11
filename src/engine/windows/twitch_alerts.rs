//! "Twitch alerts" source: subscriptions and gifts.
//!
//! Its layers stay out of the canvas's shared output: `compose_at` sets them
//! apart and the render loop puts them on top of a copy of the frame that only
//! the Twitch encoders get (and the preview, where the interface marks them).

use super::chat::{
    CHAT_BACKGROUND, CHAT_ENTRANCE, CHAT_EXIT, CHAT_RADIUS, Card, ChatPose, block, chat_initial,
    chat_lines, rich_text, ui_font,
};
use super::{Compositor, Content, FULL_REGION, Fx, Layer, Raster, Shape, TwitchLayers};
use crate::config::{CountdownFont, Source, TwitchAlert, TwitchAlertEvent, TwitchAlertStyle};
use platform::text::{Font, Rect};
use std::sync::Arc;
use std::time::Instant;

/// The alert on view and its animation (the same as the chat highlight's).
#[derive(Default)]
pub(super) struct Shown {
    current: Option<Arc<TwitchAlert>>,
    /// When it starts coming in (once the previous one has gone away).
    since: Option<Instant>,
    /// The one going away, since when and from where.
    leaving: Option<(Arc<TwitchAlert>, Instant, ChatPose)>,
    /// The rested state (fully in or fully out) is still to be composed.
    pub(super) settling: bool,
}

impl Shown {
    fn entrance(&self, clock: Instant) -> ChatPose {
        self.since.map_or(ChatPose::RESTED, |since| {
            ChatPose::entering(clock.saturating_duration_since(since))
        })
    }

    /// The one to paint and where: the one going away or, once it leaves the
    /// spot, the current one.
    fn shown(&self, clock: Instant) -> Option<(Arc<TwitchAlert>, ChatPose)> {
        if let Some((alert, since, from)) = &self.leaving
            && let Some(pose) = from.leaving(clock.saturating_duration_since(*since))
        {
            return Some((alert.clone(), pose));
        }
        self.current
            .as_ref()
            .map(|alert| (alert.clone(), self.entrance(clock)))
    }

    pub(super) fn animating(&self, clock: Instant) -> bool {
        match &self.current {
            Some(_) => self
                .since
                .is_some_and(|since| clock < since + CHAT_ENTRANCE),
            None => self
                .leaving
                .as_ref()
                .is_some_and(|(_, since, _)| clock < *since + CHAT_EXIT),
        }
    }

    fn set(&mut self, alert: Option<Arc<TwitchAlert>>, clock: Instant) {
        if self.current == alert {
            return;
        }
        // The same alert with its picture downloaded does not come in again.
        let same = matches!((&self.current, &alert), (Some(old), Some(new)) if old.key == new.key);
        if !same {
            let pose = self.entrance(clock);
            if let Some(old) = self.current.take().filter(|_| pose.opacity > 0.0) {
                self.leaving = Some((old, clock, pose));
            }
            let free = self
                .leaving
                .as_ref()
                .map_or(clock, |(_, since, _)| clock.max(*since + CHAT_EXIT));
            self.since = alert.is_some().then_some(free);
            self.settling = true;
        }
        self.current = alert;
    }
}

/// An alert card already drawn for a source: alert, wrap width and image.
pub(super) struct AlertCard {
    alert: Arc<TwitchAlert>,
    wrap: f32,
    raster: Option<Arc<Raster>>,
}

impl Compositor {
    /// Shows (or removes) an alert in the "Twitch alerts" sources.
    pub fn set_twitch_alert(&mut self, alert: Option<Arc<TwitchAlert>>) {
        self.alert.set(alert, self.clock);
    }

    /// The Twitch layers of the last compose (and forgets them).
    pub fn take_twitch_layers(&mut self) -> Option<TwitchLayers> {
        let layers = std::mem::take(&mut self.twitch_layers);
        let preview_only = std::mem::take(&mut self.twitch_preview_only);
        (!layers.is_empty()).then_some(TwitchLayers {
            layers,
            preview_only,
        })
    }

    /// There is an alert to paint (or going away).
    pub fn shows_twitch_alert(&self) -> bool {
        self.alert.shown(self.clock).is_some()
    }

    pub(super) fn compose_twitch_alerts(&mut self, source: &Source, style: &TwitchAlertStyle) {
        let shown = self
            .alert
            .shown(self.clock)
            .filter(|(alert, _)| alert.test || style.shows(alert.event));
        let Some((alert, pose)) = shown else {
            // It is gone (or there was none): its card is not needed.
            self.alerts.remove(&source.id);
            return;
        };
        let wrap = source.w.max(160.0);
        let cached = self
            .alerts
            .get(&source.id)
            .filter(|card| card.alert == alert && card.wrap == wrap)
            .map(|card| card.raster.clone());
        let raster = match cached {
            Some(raster) => raster,
            None => {
                let drawing = Instant::now();
                let raster = alert_card(&alert, style, wrap).and_then(|card| match card.draw() {
                    Ok(image) => Some(Arc::new(Raster {
                        width: image.width as usize,
                        height: image.height as usize,
                        data: image.data,
                    })),
                    Err(e) => {
                        log::warn!("Could not draw the Twitch alert: {e}");
                        None
                    }
                });
                self.alerts.insert(
                    source.id,
                    AlertCard {
                        alert: alert.clone(),
                        wrap,
                        raster: raster.clone(),
                    },
                );
                // Drawing time is not taken from its entrance, so it does not start with a jump.
                if let Some(since) = &mut self.alert.since {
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
        // Centered in its rectangle; scaled down if it does not fit.
        let fit = (source.w / iw).min(source.h / ih).min(1.0);
        let (w, h) = (iw * fit, ih * fit);
        let x = source.x + (source.w - w) / 2.0;
        let y = source.y + (source.h - h) / 2.0 + pose.drop * (h * 0.4).clamp(16.0, 64.0);
        let opacity = source.opacity * pose.opacity;
        let size = style.size.clamp(8.0, 400.0) * fit;
        let blur = (size * 0.6).clamp(6.0, 48.0);
        self.twitch_layers.push(Layer {
            content: Content::Color(0),
            x: x - blur * 1.5,
            y: y - blur * 1.5 + blur * 0.45,
            w: w + blur * 3.0,
            h: h + blur * 3.0,
            opacity: opacity * style.bg_opacity.clamp(0.0, 1.0),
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
        self.twitch_layers.push(Layer {
            content: Content::Raster(raster),
            x,
            y,
            w,
            h,
            opacity,
            region: FULL_REGION,
            fx: Fx::default(),
        });
        self.twitch_preview_only |= alert.test;
    }
}

/// Font of the alert: the closest Windows family to the chosen design.
fn alert_font(font: CountdownFont, size: f32, weight: i32) -> Font {
    let family = match font {
        CountdownFont::System | CountdownFont::Rounded => "Segoe UI",
        CountdownFont::Serif => "Cambria",
        CountdownFont::Mono => "Consolas",
    };
    Font {
        family: family.into(),
        weight,
        size,
    }
}

/// The alert card: the author's picture (or a circle of their color with their
/// initial), their name and what they did, and below it their message in lines
/// of at most `max_width` pixels.
fn alert_card(alert: &TwitchAlert, style: &TwitchAlertStyle, max_width: f32) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0);
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.9).round();
    let (beside, below) = ((size * 0.45).round(), (size * 0.4).round());
    let name_font = alert_font(style.font, size, 700);
    let title_font = alert_font(style.font, size * 0.62, 600);
    let text_size = size * 0.72;
    let text_font = alert_font(style.font, text_size, 500);
    let initial_font = ui_font(700, size * 0.95);
    let name = block(alert.name.trim(), &name_font, style.rgb)?;
    let icon = match alert.event {
        TwitchAlertEvent::Subscription | TwitchAlertEvent::Resubscription => "⭐",
        TwitchAlertEvent::Gift => "🎁",
    };
    let title = block(
        &format!("{icon} {}", alert.title.trim()),
        &title_font,
        style.rgb,
    );
    let (name_w, name_h) = (name.w.ceil(), name.h.ceil());
    let (title_w, title_h) = title
        .as_ref()
        .map_or((0.0, 0.0), |title| (title.w.ceil(), title.h.ceil()));
    let header_h = avatar.max(name_h + title_h);
    let header_w = avatar + beside + name_w.max(title_w);
    let (text, emotes) = if style.message {
        rich_text(&alert.text, &alert.emotes)
    } else {
        Default::default()
    };
    let inner = (max_width - pad_x * 2.0).max(size * 4.0);
    let lines = chat_lines(&text, text_size, inner, 0.0, |text| {
        block(text, &text_font, style.rgb)
    });
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f32::max);
    let lines_h: f32 = lines.iter().map(|line| line.height).sum();
    let spacing = if lines.is_empty() { 0.0 } else { below };
    let (w, h) = (
        (header_w.max(lines_w) + pad_x * 2.0).ceil(),
        (header_h + spacing + lines_h + pad_y * 2.0).ceil(),
    );
    let alpha = style.bg_opacity.clamp(0.0, 1.0);
    let mut card = Card {
        size: (w, h),
        fills: vec![(
            Rect::new(0.0, 0.0, w, h),
            style.bg_rgb,
            alpha,
            size * CHAT_RADIUS,
        )],
        images: Vec::new(),
        texts: Vec::new(),
        shadow: 0.0,
    };
    let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
    let circle = Rect::new(pad_x, circle_top, avatar, avatar);
    card.fills.push((circle, alert.color, 1.0, avatar / 2.0));
    let picture = alert
        .avatar
        .as_deref()
        .and_then(|bytes| platform::wic::decode(bytes).ok());
    if let Some(image) = picture {
        card.images.push((image, circle, avatar / 2.0));
    } else if let Some(letter) =
        chat_initial(&alert.name).and_then(|c| block(&c, &initial_font, CHAT_BACKGROUND))
    {
        let x = pad_x + ((avatar - letter.w) / 2.0).round();
        let y = circle_top + ((avatar - letter.h) / 2.0).round();
        card.texts.push((letter, x, y));
    }
    // Name and title, together and centered beside the circle.
    let left = pad_x + avatar + beside;
    let top = pad_y + ((header_h - name_h - title_h) / 2.0).round();
    card.texts.push((name, left, top));
    if let Some(title) = title {
        card.texts.push((title, left, top + name_h));
    }
    card.add_lines(lines, emotes, pad_x, pad_y + header_h + spacing);
    Some(card)
}

#[cfg(test)]
mod tests {
    use super::super::{MetalResources, Target};
    use super::*;
    use crate::config::{Scene, SourceKind};
    use std::time::Duration;

    fn alert(key: u64) -> Arc<TwitchAlert> {
        Arc::new(TwitchAlert {
            key,
            name: "midudev".into(),
            color: 0xFF4500,
            title: "Suscripción de nivel 1 · 5 meses".into(),
            text: "¡Gracias por los directos!".into(),
            ..Default::default()
        })
    }

    fn scene() -> Scene {
        let mut scene = Scene::new("Prueba");
        scene.sources.push(Source::new(
            "Color",
            SourceKind::Color { rgb: 0x202020 },
            (1920, 1080),
        ));
        let kind = SourceKind::TwitchAlerts(TwitchAlertStyle::default());
        scene
            .sources
            .push(Source::new("Alertas", kind, (1920, 1080)));
        scene
    }

    fn compositor() -> Compositor {
        let mut comp = Compositor::new(MetalResources::prepare().unwrap());
        comp.set_canvas(1920, 1080);
        comp
    }

    fn alert_size(alert: &TwitchAlert, style: &TwitchAlertStyle, max: f32) -> (f32, f32) {
        alert_card(alert, style, max).expect("card").size
    }

    #[test]
    fn alerts_stay_out_of_the_common_frame() {
        let mut comp = compositor();
        let scene = scene();
        let start = Instant::now();
        comp.set_clock(start);
        assert_eq!(
            comp.compose_at(&scene, 0, |_| None).len(),
            1,
            "without an alert, only the color"
        );
        assert!(comp.take_twitch_layers().is_none());

        comp.set_twitch_alert(Some(alert(1)));
        assert!(comp.animating(), "it comes in animated");
        assert!(comp.needs_chat_settle());
        comp.set_clock(start + Duration::from_secs(1));
        let layers = comp.compose_at(&scene, 0, |_| None);
        assert_eq!(layers.len(), 1, "the alert stays out of the common frame");
        let twitch = comp.take_twitch_layers().expect("Twitch layers");
        assert_eq!(twitch.layers.len(), 2, "shadow and card");
        assert!(!twitch.preview_only);
        assert!(comp.take_twitch_layers().is_none(), "taken once");
        assert!(!comp.needs_chat_settle(), "at rest after composing it");

        // Rendered on top of the common output, as in the render loop.
        let out = comp.render(&layers, Target::Program).unwrap();
        let mut variant = vec![comp.full_layer(out, 1.0)];
        variant.extend(twitch.layers);
        assert!(comp.render(&variant, Target::Program).is_some());

        // Removed, it goes away animated and is no longer painted.
        comp.set_twitch_alert(None);
        assert!(comp.shows_twitch_alert());
        comp.set_clock(start + Duration::from_secs(3));
        comp.compose_at(&scene, 0, |_| None);
        assert!(comp.take_twitch_layers().is_none());
        assert!(!comp.shows_twitch_alert());
        assert!(comp.alerts.is_empty(), "its card is dropped");
    }

    #[test]
    fn test_alerts_are_preview_only_and_ignore_the_filters() {
        let mut comp = compositor();
        let mut scene = scene();
        let SourceKind::TwitchAlerts(style) = &mut scene.sources[1].kind else {
            unreachable!()
        };
        style.subscriptions = false;
        let start = Instant::now();
        comp.set_clock(start);
        comp.set_twitch_alert(Some(alert(1)));
        comp.set_clock(start + Duration::from_secs(1));
        comp.compose_at(&scene, 0, |_| None);
        assert!(
            comp.take_twitch_layers().is_none(),
            "this source does not show subscriptions"
        );

        comp.set_twitch_alert(Some(Arc::new(TwitchAlert {
            test: true,
            ..(*alert(2)).clone()
        })));
        comp.set_clock(start + Duration::from_secs(2));
        comp.compose_at(&scene, 0, |_| None);
        assert!(
            comp.take_twitch_layers()
                .expect("the test one is seen")
                .preview_only
        );
    }

    #[test]
    fn card_grows_with_the_message() {
        let style = TwitchAlertStyle::default();
        let (w, h) = alert_size(&alert(1), &style, 800.0);
        assert!(w > 200.0 && w <= 800.0, "{w}");
        let quiet = TwitchAlertStyle {
            message: false,
            ..style.clone()
        };
        let (_, short) = alert_size(&alert(1), &quiet, 800.0);
        assert!(short < h, "shorter without a message: {short} vs {h}");
        let long = TwitchAlert {
            text: "Un mensaje muy largo que no cabe en una sola línea de la tarjeta de la alerta"
                .repeat(2),
            ..(*alert(1)).clone()
        };
        let (lw, lh) = alert_size(&long, &style, 800.0);
        assert!(lw <= 800.0 && lh > h, "split into lines: {lw}x{lh}");
    }
}
