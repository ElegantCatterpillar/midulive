//! Text and cards (rounded fills, images and text runs) drawn with DirectWrite
//! and Direct2D into a WIC bitmap.

use crate::wic::Image;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Factory, ID2D1RenderTarget,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory,
    IDWriteFactory, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
    WICBitmapCacheOnLoad,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::core::{HSTRING, w};

/// Largest side of a drawn card, so a huge size cannot exhaust memory.
const MAX_SIDE: f32 = 16384.0;

/// Font of a text: family name, weight (100..=950) and size in pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Font {
    pub family: String,
    pub weight: i32,
    pub size: f32,
}

/// Box drawn behind the text, with rounded corners and padding around it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Backdrop {
    pub rgb: u32,
    pub opacity: f32,
    pub radius: f32,
    pub padding: f32,
}

fn color(rgb: u32, alpha: f32) -> D2D1_COLOR_F {
    let channel = |shift: u32| ((rgb >> shift) & 0xFF) as f32 / 255.0;
    D2D1_COLOR_F {
        r: channel(16),
        g: channel(8),
        b: channel(0),
        a: alpha,
    }
}

/// Layout of `text` on one line, and its size.
fn layout(text: &str, font: &Font) -> windows::core::Result<(IDWriteTextLayout, f32, f32)> {
    let factory: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }?;
    let format = unsafe {
        factory.CreateTextFormat(
            &HSTRING::from(font.family.as_str()),
            None,
            DWRITE_FONT_WEIGHT(font.weight.clamp(1, 999)),
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            font.size,
            w!(""),
        )
    }?;
    unsafe { format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP) }?;
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let layout = unsafe { factory.CreateTextLayout(&utf16, &format, MAX_SIDE, MAX_SIDE) }?;
    let mut metrics = DWRITE_TEXT_METRICS::default();
    unsafe { layout.GetMetrics(&mut metrics) }?;
    Ok((
        layout,
        metrics.widthIncludingTrailingWhitespace,
        metrics.height,
    ))
}

/// Card size in whole pixels: the text box plus the backdrop padding.
fn card_size(width: f32, height: f32, backdrop: Option<&Backdrop>) -> Option<(u32, u32)> {
    let pad = backdrop.map_or(0.0, |b| b.padding.clamp(0.0, 1000.0).round());
    let (w, h) = (width.ceil() + pad * 2.0, height.ceil() + pad * 2.0);
    (width > 0.0 && height > 0.0 && w <= MAX_SIDE && h <= MAX_SIDE).then_some((w as u32, h as u32))
}

/// Pixel size of the card `render` would draw, or `None` for empty text.
pub fn measure(text: &str, font: &Font, backdrop: Option<&Backdrop>) -> Option<(u32, u32)> {
    if text.is_empty() {
        return None;
    }
    let (_, width, height) = layout(text, font).ok()?;
    card_size(width, height, backdrop)
}

/// Draws `text` in `rgb` with grayscale antialiasing, on its optional
/// backdrop, into premultiplied BGRA exactly the size `measure` reports.
pub fn render(
    text: &str,
    font: &Font,
    rgb: u32,
    backdrop: Option<&Backdrop>,
) -> Result<Image, String> {
    if text.is_empty() {
        return Err("empty text".into());
    }
    let (_, width, height) = layout(text, font).map_err(message)?;
    let (cw, ch) = card_size(width, height, backdrop)
        .ok_or_else(|| format!("unsupported text size {width}x{height}"))?;
    let pad = backdrop.map_or(0.0, |b| b.padding.clamp(0.0, 1000.0).round());
    let mut paints = Vec::new();
    if let Some(backdrop) = backdrop {
        paints.push(Paint::Fill {
            rect: Rect::new(0.0, 0.0, cw as f32, ch as f32),
            rgb: backdrop.rgb,
            alpha: backdrop.opacity,
            radius: backdrop.radius,
        });
    }
    paints.push(Paint::Text {
        text,
        font,
        rgb,
        x: pad,
        y: pad,
    });
    draw_card(cw, ch, &paints, 0.0)
}

fn message(e: windows::core::Error) -> String {
    e.message().to_string()
}

/// Rectangle in pixels, from the top-left corner of the card.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
}

/// One thing drawn on a card, in order.
pub enum Paint<'a> {
    /// Rounded rectangle of a solid color.
    Fill {
        rect: Rect,
        rgb: u32,
        alpha: f32,
        radius: f32,
    },
    /// Image stretched to `rect`, its corners rounded by `radius`.
    Image {
        image: &'a Image,
        rect: Rect,
        radius: f32,
    },
    /// One line of text whose layout box starts at (x, y).
    Text {
        text: &'a str,
        font: &'a Font,
        rgb: u32,
        x: f32,
        y: f32,
    },
}

/// Draws `paints` in order on a clear `width` x `height` card, in premultiplied
/// BGRA. With `shadow` > 0, images and text cast a soft black shadow of that
/// blur, slightly below them; fills do not.
pub fn draw_card(width: u32, height: u32, paints: &[Paint], shadow: f32) -> Result<Image, String> {
    if width == 0 || height == 0 || width as f32 > MAX_SIDE || height as f32 > MAX_SIDE {
        return Err(format!("unsupported card size {width}x{height}"));
    }
    let shadow = if shadow.is_finite() {
        shadow.clamp(0.0, 200.0)
    } else {
        0.0
    };
    let casts = |p: &&Paint| !matches!(p, Paint::Fill { .. });
    let data = if shadow > 0.0 && paints.iter().any(|p| casts(&p)) {
        let fills: Vec<&Paint> = paints.iter().filter(|p| !casts(p)).collect();
        let front: Vec<&Paint> = paints.iter().filter(casts).collect();
        let mut data = paint(width, height, &fills)?;
        let front = paint(width, height, &front)?;
        let cast = cast_shadow(&front, width as usize, height as usize, shadow);
        over(&mut data, &cast);
        over(&mut data, &front);
        data
    } else {
        paint(width, height, &paints.iter().collect::<Vec<_>>())?
    };
    Ok(Image {
        width,
        height,
        data,
    })
}

/// `src` over `dst`, both premultiplied BGRA of the same size.
fn over(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        let keep = 255 - s[3] as u32;
        for i in 0..4 {
            d[i] = (s[i] as u32 + (d[i] as u32 * keep + 127) / 255).min(255) as u8;
        }
    }
}

/// Black shadow of the alpha of `front`: blurred (three box passes, about a
/// gaussian of `blur / 2`), moved down by a quarter of `blur`, at 90%.
fn cast_shadow(front: &[u8], w: usize, h: usize, blur: f32) -> Vec<u8> {
    let mut alpha: Vec<f32> = front.chunks_exact(4).map(|p| p[3] as f32).collect();
    let radius = ((blur / 2.0).round() as usize).max(1);
    let mut line = Vec::new();
    for _ in 0..3 {
        for y in 0..h {
            line.clear();
            line.extend((0..w).map(|x| alpha[y * w + x]));
            box_blur(&line, radius, |x, v| alpha[y * w + x] = v);
        }
        for x in 0..w {
            line.clear();
            line.extend((0..h).map(|y| alpha[y * w + x]));
            box_blur(&line, radius, |y, v| alpha[y * w + x] = v);
        }
    }
    let dy = (blur * 0.25).round() as usize;
    let mut out = vec![0u8; w * h * 4];
    for y in dy..h {
        for x in 0..w {
            out[(y * w + x) * 4 + 3] = (alpha[(y - dy) * w + x] * 0.9).round().min(255.0) as u8;
        }
    }
    out
}

/// Mean of each value and its `radius` neighbours on each side (outside is 0).
fn box_blur(values: &[f32], radius: usize, mut put: impl FnMut(usize, f32)) {
    let n = values.len();
    let mut sum: f32 = values.iter().take(radius + 1).sum();
    let width = (radius * 2 + 1) as f32;
    for i in 0..n {
        put(i, sum / width);
        if let Some(v) = values.get(i + radius + 1) {
            sum += v;
        }
        if i >= radius {
            sum -= values[i - radius];
        }
    }
}

fn rounded(rect: Rect, radius: f32) -> D2D1_ROUNDED_RECT {
    let radius = radius.max(0.0).min(rect.w.min(rect.h) / 2.0);
    D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: rect.x,
            top: rect.y,
            right: rect.x + rect.w,
            bottom: rect.y + rect.h,
        },
        radiusX: radius,
        radiusY: radius,
    }
}

/// Draws `paints` on a clear bitmap and returns its premultiplied BGRA.
fn paint(width: u32, height: u32, paints: &[&Paint]) -> Result<Vec<u8>, String> {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let wic: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
            .map_err(message)?;
    let bitmap = unsafe {
        wic.CreateBitmap(
            width,
            height,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapCacheOnLoad,
        )
    }
    .map_err(message)?;
    let d2d: ID2D1Factory =
        unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }.map_err(message)?;
    let pixel_format = D2D1_PIXEL_FORMAT {
        format: DXGI_FORMAT_B8G8R8A8_UNORM,
        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
    };
    let properties = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
        pixelFormat: pixel_format,
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
    };
    let target =
        unsafe { d2d.CreateWicBitmapRenderTarget(&bitmap, &properties) }.map_err(message)?;
    unsafe {
        target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        target.BeginDraw();
        target.Clear(Some(&color(0, 0.0)));
    }
    let drawn = paints
        .iter()
        .try_for_each(|p| unsafe { paint_one(&target, p, pixel_format) });
    // EndDraw always runs, so the target is left in a valid state.
    let ended = unsafe { target.EndDraw(None, None) }.map_err(message);
    drawn?;
    ended?;
    let mut data = vec![0u8; width as usize * height as usize * 4];
    unsafe { bitmap.CopyPixels(std::ptr::null(), width * 4, &mut data) }.map_err(message)?;
    Ok(data)
}

unsafe fn paint_one(
    target: &ID2D1RenderTarget,
    paint: &Paint,
    pixel_format: D2D1_PIXEL_FORMAT,
) -> Result<(), String> {
    unsafe {
        match *paint {
            Paint::Fill {
                rect,
                rgb,
                alpha,
                radius,
            } => {
                let brush = target
                    .CreateSolidColorBrush(&color(rgb, alpha.clamp(0.0, 1.0)), None)
                    .map_err(message)?;
                target.FillRoundedRectangle(&rounded(rect, radius), &brush);
            }
            Paint::Image {
                image,
                rect,
                radius,
            } => {
                if image.width == 0 || image.height == 0 || rect.w <= 0.0 || rect.h <= 0.0 {
                    return Ok(());
                }
                let properties = D2D1_BITMAP_PROPERTIES {
                    pixelFormat: pixel_format,
                    dpiX: 96.0,
                    dpiY: 96.0,
                };
                let bitmap = target
                    .CreateBitmap(
                        D2D_SIZE_U {
                            width: image.width,
                            height: image.height,
                        },
                        Some(image.data.as_ptr().cast()),
                        image.width * 4,
                        &properties,
                    )
                    .map_err(message)?;
                let brush = target
                    .CreateBitmapBrush(&bitmap, None, None)
                    .map_err(message)?;
                // The brush maps the whole image onto `rect`.
                brush.SetTransform(&windows_numerics::Matrix3x2 {
                    M11: rect.w / image.width as f32,
                    M12: 0.0,
                    M21: 0.0,
                    M22: rect.h / image.height as f32,
                    M31: rect.x,
                    M32: rect.y,
                });
                target.FillRoundedRectangle(&rounded(rect, radius), &brush);
            }
            Paint::Text {
                text,
                font,
                rgb,
                x,
                y,
            } => {
                if text.is_empty() {
                    return Ok(());
                }
                let (layout, _, _) = layout(text, font).map_err(message)?;
                let brush = target
                    .CreateSolidColorBrush(&color(rgb, 1.0), None)
                    .map_err(message)?;
                target.DrawTextLayout(
                    windows_numerics::Vector2 { X: x, Y: y },
                    &layout,
                    &brush,
                    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bold(size: f32) -> Font {
        Font {
            family: "Segoe UI".into(),
            weight: 700,
            size,
        }
    }

    #[test]
    fn renders_text_with_the_measured_size() {
        let font = bold(40.0);
        let (w, h) = measure("Hola", &font, None).unwrap();
        assert!(w > 40 && h >= 40, "{w}x{h}");
        let image = render("Hola", &font, 0xFF0000, None).unwrap();
        assert_eq!((image.width, image.height), (w, h));
        let pixels = image.data.as_chunks::<4>().0;
        // Some pixels are solid red, the rest only red or clear, premultiplied.
        assert!(pixels.contains(&[0, 0, 255, 255]));
        assert!(pixels.iter().any(|p| p[3] == 0));
        assert!(
            pixels
                .iter()
                .all(|&[b, g, r, a]| b == 0 && g == 0 && r == a)
        );
    }

    #[test]
    fn longer_text_and_bigger_font_are_wider() {
        let (short, _) = measure("1", &bold(40.0), None).unwrap();
        let (long, _) = measure("1111", &bold(40.0), None).unwrap();
        let (big, _) = measure("1", &bold(80.0), None).unwrap();
        assert!(long > short * 3 && big > short, "{short} {long} {big}");
    }

    #[test]
    fn backdrop_pads_and_fills_the_corners_round() {
        let font = bold(40.0);
        let backdrop = Backdrop {
            rgb: 0x000000,
            opacity: 0.5,
            radius: 10.0,
            padding: 20.0,
        };
        let (w, h) = measure("0", &font, None).unwrap();
        assert_eq!(measure("0", &font, Some(&backdrop)), Some((w + 40, h + 40)));
        let image = render("0", &font, 0xFFFFFF, Some(&backdrop)).unwrap();
        let pixel = |x: u32, y: u32| {
            let i = (y * image.width + x) as usize * 4;
            image.data[i..i + 4].to_vec()
        };
        // Rounded corner stays clear; the padding is half-opaque black.
        assert_eq!(pixel(0, 0)[3], 0);
        assert_eq!(pixel(image.width / 2, 2), vec![0, 0, 0, 128]);
    }

    fn pixel(image: &Image, x: u32, y: u32) -> [u8; 4] {
        let i = (y * image.width + x) as usize * 4;
        image.data[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn card_draws_fills_images_and_text_in_order() {
        let red = Image {
            width: 2,
            height: 2,
            data: [0, 0, 255, 255].repeat(4),
        };
        let font = bold(20.0);
        let paints = [
            Paint::Fill {
                rect: Rect::new(0.0, 0.0, 100.0, 60.0),
                rgb: 0x0000FF,
                alpha: 1.0,
                radius: 20.0,
            },
            Paint::Image {
                image: &red,
                rect: Rect::new(10.0, 10.0, 40.0, 40.0),
                radius: 20.0,
            },
            Paint::Text {
                text: "W",
                font: &font,
                rgb: 0x00FF00,
                x: 60.0,
                y: 15.0,
            },
        ];
        let card = draw_card(100, 60, &paints, 0.0).unwrap();
        assert_eq!((card.width, card.height), (100, 60));
        // Rounded corner stays clear; the fill is blue around the image.
        assert_eq!(pixel(&card, 0, 0)[3], 0);
        assert_eq!(pixel(&card, 50, 2), [255, 0, 0, 255]);
        // The image is stretched into a circle: center red, its corner still blue.
        assert_eq!(pixel(&card, 30, 30), [0, 0, 255, 255]);
        assert_eq!(pixel(&card, 11, 11), [255, 0, 0, 255]);
        // Some text pixels are green.
        assert!(card.data.as_chunks::<4>().0.contains(&[0, 255, 0, 255]));
    }

    #[test]
    fn shadow_darkens_below_text_but_not_far_away() {
        let font = bold(30.0);
        let text = [Paint::Text {
            text: "I",
            font: &font,
            rgb: 0xFFFFFF,
            x: 40.0,
            y: 10.0,
        }];
        let plain = draw_card(100, 80, &text, 0.0).unwrap();
        let shaded = draw_card(100, 80, &text, 12.0).unwrap();
        let ink = |image: &Image| {
            image
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[3] > 0)
                .count()
        };
        assert!(ink(&shaded) > ink(&plain) * 2);
        // Black shadow with alpha only, away from the glyph; far corners stay clear.
        assert!(
            shaded
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .any(|&[b, g, r, a]| a > 0 && b == 0 && g == 0 && r == 0)
        );
        assert_eq!(pixel(&shaded, 0, 0)[3], 0);
        assert_eq!(pixel(&shaded, 99, 79)[3], 0);
    }

    #[test]
    fn card_rejects_empty_or_huge_sizes() {
        assert!(draw_card(0, 10, &[], 0.0).is_err());
        assert!(draw_card(10, 20000, &[], 0.0).is_err());
        assert_eq!(draw_card(3, 2, &[], 5.0).unwrap().data, vec![0; 24]);
    }

    #[test]
    fn empty_text_draws_nothing() {
        assert_eq!(measure("", &bold(40.0), None), None);
        assert!(render("", &bold(40.0), 0xFFFFFF, None).is_err());
    }
}
