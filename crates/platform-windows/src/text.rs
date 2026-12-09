//! Single-line text drawn with DirectWrite and Direct2D into a WIC bitmap.

use crate::wic::Image;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Factory,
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
    let message = |e: windows::core::Error| e.message().to_string();
    let (layout, width, height) = layout(text, font).map_err(message)?;
    let (cw, ch) = card_size(width, height, backdrop)
        .ok_or_else(|| format!("unsupported text size {width}x{height}"))?;
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let wic: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
            .map_err(message)?;
    let bitmap =
        unsafe { wic.CreateBitmap(cw, ch, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad) }
            .map_err(message)?;
    let d2d: ID2D1Factory =
        unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }.map_err(message)?;
    let properties = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
    };
    let target =
        unsafe { d2d.CreateWicBitmapRenderTarget(&bitmap, &properties) }.map_err(message)?;
    let pad = backdrop.map_or(0.0, |b| b.padding.clamp(0.0, 1000.0).round());
    unsafe {
        target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        target.BeginDraw();
        target.Clear(Some(&color(0, 0.0)));
        if let Some(backdrop) = backdrop {
            let (w, h) = (cw as f32, ch as f32);
            let radius = backdrop.radius.max(0.0).min(w.min(h) / 2.0);
            let brush = target
                .CreateSolidColorBrush(&color(backdrop.rgb, backdrop.opacity.clamp(0.0, 1.0)), None)
                .map_err(message)?;
            let rect = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: w,
                    bottom: h,
                },
                radiusX: radius,
                radiusY: radius,
            };
            target.FillRoundedRectangle(&rect, &brush);
        }
        let brush = target
            .CreateSolidColorBrush(&color(rgb, 1.0), None)
            .map_err(message)?;
        target.DrawTextLayout(
            windows_numerics::Vector2 { X: pad, Y: pad },
            &layout,
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
        );
        target.EndDraw(None, None).map_err(message)?;
    }
    let mut data = vec![0u8; cw as usize * ch as usize * 4];
    unsafe { bitmap.CopyPixels(std::ptr::null(), cw * 4, &mut data) }.map_err(message)?;
    Ok(Image {
        width: cw,
        height: ch,
        data,
    })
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

    #[test]
    fn empty_text_draws_nothing() {
        assert_eq!(measure("", &bold(40.0), None), None);
        assert!(render("", &bold(40.0), 0xFFFFFF, None).is_err());
    }
}
