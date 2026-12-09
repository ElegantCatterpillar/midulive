//! Image files decoded with the Windows Imaging Component (WIC).

use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapFrameDecode,
    IWICImagingFactory, WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::core::HSTRING;

/// Largest side accepted, so a huge file cannot exhaust memory.
const MAX_SIDE: u32 = 16384;

/// A decoded image: premultiplied BGRA, top-down, `width * 4` bytes per row.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

fn factory() -> windows::core::Result<IWICImagingFactory> {
    // WIC works in any apartment; a thread that is already STA keeps it.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
}

fn first_frame(path: &str) -> windows::core::Result<IWICBitmapFrameDecode> {
    let factory = factory()?;
    let decoder = unsafe {
        factory.CreateDecoderFromFilename(
            &HSTRING::from(path),
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )
    }?;
    unsafe { decoder.GetFrame(0) }
}

/// Pixel size of the image file at `path`, or `None` if it cannot be read.
pub fn size(path: &str) -> Option<(u32, u32)> {
    let frame = first_frame(path).ok()?;
    let (mut w, mut h) = (0, 0);
    unsafe { frame.GetSize(&mut w, &mut h) }.ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// Decodes the first frame of the image file at `path`.
pub fn load(path: &str) -> Result<Image, String> {
    convert(first_frame(path).map_err(|e| e.message().to_string())?)
}

/// Decodes the first frame of an image file already in memory.
pub fn decode(bytes: &[u8]) -> Result<Image, String> {
    let message = |e: windows::core::Error| e.message().to_string();
    if bytes.is_empty() {
        return Err("empty image".into());
    }
    let factory = factory().map_err(message)?;
    let stream = unsafe { factory.CreateStream() }.map_err(message)?;
    unsafe { stream.InitializeFromMemory(bytes) }.map_err(message)?;
    let decoder = unsafe {
        factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
    }
    .map_err(message)?;
    convert(unsafe { decoder.GetFrame(0) }.map_err(message)?)
}

fn convert(frame: IWICBitmapFrameDecode) -> Result<Image, String> {
    let source = unsafe { WICConvertBitmapSource(&GUID_WICPixelFormat32bppPBGRA, &frame) }
        .map_err(|e| e.message().to_string())?;
    let (mut width, mut height) = (0, 0);
    unsafe { source.GetSize(&mut width, &mut height) }.map_err(|e| e.message().to_string())?;
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return Err(format!("unsupported image size {width}x{height}"));
    }
    let mut data = vec![0u8; width as usize * height as usize * 4];
    unsafe { source.CopyPixels(std::ptr::null(), width * 4, &mut data) }
        .map_err(|e| e.message().to_string())?;
    Ok(Image {
        width,
        height,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// A PNG of RGBA rows, stored without compression.
    fn png(width: u32, rows: &[&[u8]]) -> Vec<u8> {
        let mut raw = Vec::new();
        for row in rows {
            raw.push(0);
            raw.extend_from_slice(row);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &x in &raw {
            a = (a + x as u32) % 65521;
            b = (b + a) % 65521;
        }
        let mut zlib = vec![0x78, 0x01, 1];
        zlib.extend_from_slice(&(raw.len() as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(raw.len() as u16)).to_le_bytes());
        zlib.extend_from_slice(&raw);
        zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&(rows.len() as u32).to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, body) in [
            (&b"IHDR"[..], ihdr),
            (&b"IDAT"[..], zlib),
            (&b"IEND"[..], Vec::new()),
        ] {
            out.extend_from_slice(&(body.len() as u32).to_be_bytes());
            let mut chunk = kind.to_vec();
            chunk.extend_from_slice(&body);
            out.extend_from_slice(&chunk);
            out.extend_from_slice(&crc32(&chunk).to_be_bytes());
        }
        out
    }

    fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("midulive-wic-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn decodes_png_into_premultiplied_bgra() {
        // Opaque red, then white at half alpha.
        let path = temp_file(
            "alpha.png",
            &png(2, &[&[255, 0, 0, 255, 255, 255, 255, 128]]),
        );
        let path_str = path.to_str().unwrap();
        assert_eq!(size(path_str), Some((2, 1)));
        let image = load(path_str).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(&image.data[..4], &[0, 0, 255, 255]);
        assert_eq!(&image.data[4..], &[128, 128, 128, 128]);
    }

    #[test]
    fn decodes_from_memory() {
        let image = decode(&png(1, &[&[0, 255, 0, 255]])).unwrap();
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.data, vec![0, 255, 0, 255]);
        assert!(decode(b"not an image").is_err());
        assert!(decode(&[]).is_err());
    }

    #[test]
    fn missing_or_invalid_files_fail() {
        assert_eq!(size("Z:\\midulive\\does-not-exist.png"), None);
        assert!(load("Z:\\midulive\\does-not-exist.png").is_err());
        let path = temp_file("junk.png", b"not an image");
        let path_str = path.to_str().unwrap();
        let (sized, loaded) = (size(path_str), load(path_str));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(sized, None);
        assert!(loaded.is_err());
    }
}
