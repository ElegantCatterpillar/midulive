//! Screen and window capture with Windows.Graphics.Capture. With the shared
//! Direct3D 11 device each frame stays on the GPU; without it, frames are
//! copied to CPU memory as BGRA.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
    HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindow, IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Interface, PWSTR};

use crate::cv::PixelBuffer;
use crate::d3d::{self, FramePool, Gpu};

const MONITORINFOF_PRIMARY: u32 = 1;

#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    /// The number in the device name (`\\.\DISPLAY2` is 2).
    pub id: u32,
    /// Device name, such as `\\.\DISPLAY2`.
    pub name: String,
    /// Size in physical pixels.
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub id: u32,
    pub title: String,
    /// Executable name without extension.
    pub app: String,
    pub width: u32,
    pub height: u32,
}

fn monitors() -> Vec<(HMONITOR, Display)> {
    unsafe extern "system" fn push(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        // SAFETY: `data` is the `Vec` passed below, alive for the whole call.
        unsafe { (*(data.0 as *mut Vec<HMONITOR>)).push(monitor) };
        true.into()
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback only pushes into `handles`, which outlives the call.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(push),
            LPARAM(&mut handles as *mut _ as isize),
        )
    };
    handles
        .into_iter()
        .enumerate()
        .filter_map(|(ix, monitor)| {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            // SAFETY: `info` is a MONITORINFOEXW with its size set, as the API expects.
            unsafe { GetMonitorInfoW(monitor, &mut info as *mut _ as *mut MONITORINFO) }
                .as_bool()
                .then_some(())?;
            let name = wide_to_string(&info.szDevice);
            let id = display_number(&name).unwrap_or(ix as u32 + 1);
            let rect = info.monitorInfo.rcMonitor;
            let (mut width, mut height) = (
                (rect.right - rect.left) as u32,
                (rect.bottom - rect.top) as u32,
            );
            // The monitor rectangle is scaled for processes that are not DPI aware;
            // the display mode is always in physical pixels.
            let mut mode = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            // SAFETY: `szDevice` is NUL-terminated and `mode` has its size set.
            if unsafe {
                EnumDisplaySettingsW(
                    windows::core::PCWSTR(info.szDevice.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut mode,
                )
            }
            .as_bool()
            {
                (width, height) = (mode.dmPelsWidth, mode.dmPelsHeight);
            }
            let primary = info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0;
            Some((
                monitor,
                Display {
                    id,
                    name,
                    width,
                    height,
                    primary,
                },
            ))
        })
        .collect()
}

fn display_number(name: &str) -> Option<u32> {
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    name[name.len() - digits..].parse().ok()
}

fn wide_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|c| *c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}

pub fn displays() -> Vec<Display> {
    monitors().into_iter().map(|(_, display)| display).collect()
}

/// Top-level windows a person would pick: visible, titled, not cloaked
/// (other virtual desktops, suspended apps) and not tool windows.
pub fn windows() -> Vec<Window> {
    unsafe extern "system" fn push(hwnd: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` is the `Vec` passed below, alive for the whole call.
        unsafe { (*(data.0 as *mut Vec<HWND>)).push(hwnd) };
        true.into()
    }
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into `handles`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(push), LPARAM(&mut handles as *mut _ as isize)) };
    let own = std::process::id();
    handles
        .into_iter()
        .filter_map(|hwnd| capturable(hwnd, own))
        .collect()
}

fn capturable(hwnd: HWND, own_pid: u32) -> Option<Window> {
    // SAFETY: plain queries on a window handle; a stale handle only makes them fail.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        if GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid()) {
            return None;
        }
        if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            4,
        );
        if cloaked != 0 {
            return None;
        }
        let mut title = [0u16; 512];
        let len = GetWindowTextW(hwnd, &mut title);
        if len <= 0 {
            return None;
        }
        let mut rect = RECT::default();
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
        .ok()?;
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        if width <= 0 || height <= 0 {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == own_pid {
            return None;
        }
        Some(Window {
            id: hwnd.0 as usize as u32,
            title: String::from_utf16_lossy(&title[..len as usize]),
            app: process_name(pid).unwrap_or_default(),
            width: width as u32,
            height: height as u32,
        })
    }
}

fn process_name(pid: u32) -> Option<String> {
    // SAFETY: the handle is closed before returning; the buffer outlives the call.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        ok.ok()?;
        let path = String::from_utf16_lossy(&path[..len as usize]);
        std::path::Path::new(&path)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// A display by its device name.
    Display(String),
    Window(u32),
}

/// A captured frame in CPU memory: BGRA, `stride` bytes per row.
pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: &'a [u8],
}

/// A captured frame: on the GPU when the shared device is in use.
pub enum Captured<'a> {
    Cpu(Frame<'a>),
    Gpu(PixelBuffer),
}

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const BUFFERS: i32 = 2;

/// A running capture. Use it from the thread that opened it.
pub struct Session {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: ID3D11Device,
    /// The shared device, or the session's own device and context.
    gpu: Result<(Arc<Gpu>, FramePool), ID3D11DeviceContext>,
    winrt_device: IDirect3DDevice,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    size: SizeInt32,
    closed: Arc<AtomicBool>,
}

/// Many capture failures share a message, so the HRESULT goes to the log.
fn err(e: windows::core::Error) -> String {
    log::debug!(
        "Capture call failed with HRESULT 0x{:08X}",
        e.code().0 as u32
    );
    e.message().to_string()
}

impl Session {
    pub fn open(target: &Target, cursor: bool) -> Result<Self, String> {
        // SAFETY: joining the multithreaded apartment; a thread already in one
        // keeps it, and the error is harmless.
        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err("Windows.Graphics.Capture is not supported on this system".into());
        }
        Self::open_item(capture_item(target)?, cursor)
    }

    /// Captures any item, such as a composition visual of this process.
    pub(crate) fn open_item(item: GraphicsCaptureItem, cursor: bool) -> Result<Self, String> {
        let (device, gpu) = match d3d::shared() {
            Some(shared) => (shared.device().clone(), Ok((shared, FramePool::default()))),
            None => {
                let (device, context) = create_device()?;
                (device, Err(context))
            }
        };
        let dxgi: IDXGIDevice = device.cast().map_err(err)?;
        // SAFETY: `dxgi` is a valid DXGI device.
        let winrt_device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .map_err(err)?
            .cast()
            .map_err(err)?;
        let size = item.Size().map_err(err)?;
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device, FORMAT, BUFFERS, size)
                .map_err(err)?;
        let session = pool.CreateCaptureSession(&item).map_err(err)?;
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        // Only Windows 11 lets the yellow capture border be hidden.
        let _ = session.SetIsBorderRequired(false);
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        item.Closed(&TypedEventHandler::new(move |_, _| {
            flag.store(true, Ordering::Relaxed);
            Ok(())
        }))
        .map_err(err)?;
        session.StartCapture().map_err(err)?;
        Ok(Self {
            item,
            pool,
            session,
            device,
            gpu,
            winrt_device,
            staging: None,
            size,
            closed,
        })
    }

    /// Asks Windows for at most one frame per `interval`. Without it frames
    /// are copied at the display's refresh rate (180 Hz on some monitors) even
    /// when only 60 are used. `false` before Windows 11 24H2, which lacks it.
    pub fn limit_rate(&self, interval: Duration) -> bool {
        let ticks = (interval.as_nanos() / 100).min(i64::MAX as u128) as i64;
        self.session.SetMinUpdateInterval(TimeSpan { Duration: ticks }).is_ok()
    }

    /// The window was closed or the display disconnected.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Hands the newest frame to `deliver`. `Ok(false)` when nothing new arrived.
    /// Fails once the shared device was replaced, so the capture reopens on
    /// the new one.
    pub fn next_frame(&mut self, deliver: impl FnOnce(Captured<'_>)) -> Result<bool, String> {
        if let Ok((gpu, _)) = &self.gpu
            && !d3d::shared().is_some_and(|current| Arc::ptr_eq(&current, gpu))
        {
            return Err("the Direct3D 11 device changed".into());
        }
        let mut newest = None;
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            newest = Some(frame);
        }
        let Some(frame) = newest else {
            return Ok(false);
        };
        let content = frame.ContentSize().map_err(err)?;
        let access: IDirect3DDxgiInterfaceAccess =
            frame.Surface().map_err(err)?.cast().map_err(err)?;
        // SAFETY: the surface of a capture frame is a D3D11 texture.
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(err)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture and descriptor.
        unsafe { texture.GetDesc(&mut desc) };
        let width = (content.Width.max(1) as u32).min(desc.Width);
        let height = (content.Height.max(1) as u32).min(desc.Height);
        match &mut self.gpu {
            Ok((gpu, pool)) => {
                let buffer = gpu
                    .copy_frame(&texture, (width, height), pool)
                    .ok_or("copying the frame on the GPU failed")?;
                deliver(Captured::Gpu(buffer));
            }
            Err(context) => {
                let context = context.clone();
                let staging = self.staging_for(desc.Width, desc.Height)?;
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                // SAFETY: both textures belong to `self.device` and have the same
                // size and format; the mapping is released before `staging` can be
                // replaced.
                unsafe {
                    context.CopyResource(&staging, &texture);
                    context
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(err)?;
                    let stride = mapped.RowPitch as usize;
                    let data = std::slice::from_raw_parts(
                        mapped.pData as *const u8,
                        stride * height as usize,
                    );
                    deliver(Captured::Cpu(Frame {
                        width,
                        height,
                        stride,
                        data,
                    }));
                    context.Unmap(&staging, 0);
                }
            }
        }
        drop(frame);
        // The window or display changed size: the pool follows from the next frame on.
        if content.Width > 0
            && content.Height > 0
            && (content.Width, content.Height) != (self.size.Width, self.size.Height)
        {
            self.size = content;
            self.pool
                .Recreate(&self.winrt_device, FORMAT, BUFFERS, content)
                .map_err(err)?;
        }
        Ok(true)
    }

    fn staging_for(&mut self, width: u32, height: u32) -> Result<ID3D11Texture2D, String> {
        if let Some((texture, w, h)) = &self.staging
            && (*w, *h) == (width, height)
        {
            return Ok(texture.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: valid descriptor; no initial data.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }.map_err(err)?;
        let texture = texture.ok_or("CreateTexture2D returned no texture")?;
        self.staging = Some((texture.clone(), width, height));
        Ok(texture)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        let _ = &self.item;
    }
}

fn capture_item(target: &Target) -> Result<GraphicsCaptureItem, String> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(err)?;
    match target {
        Target::Display(name) => {
            let (monitor, _) = monitors()
                .into_iter()
                .find(|(_, display)| display.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| format!("display {name} not found"))?;
            // SAFETY: `monitor` was just enumerated.
            unsafe { interop.CreateForMonitor(monitor) }.map_err(err)
        }
        Target::Window(id) => {
            let hwnd = HWND(*id as usize as *mut c_void);
            // SAFETY: `IsWindow` accepts any value and rejects stale handles.
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Err(format!("window {id} not found"));
            }
            // SAFETY: `hwnd` is a live window.
            unsafe { interop.CreateForWindow(hwnd) }.map_err(err)
        }
    }
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let (mut device, mut context) = (None, None);
    // SAFETY: out pointers are valid for the call.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(err)?;
    Ok((
        device.ok_or("no D3D11 device")?,
        context.ok_or("no D3D11 context")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn display_number_comes_from_the_device_name() {
        assert_eq!(display_number(r"\\.\DISPLAY12"), Some(12));
        assert_eq!(display_number("monitor"), None);
    }

    #[test]
    fn lists_the_primary_display() {
        let displays = displays();
        let primary = displays
            .iter()
            .find(|d| d.primary)
            .expect("a primary display");
        assert!(primary.width > 0 && primary.height > 0, "{primary:?}");
    }

    #[test]
    fn captures_a_frame_of_the_primary_display() {
        let _device = crate::d3d::device_test_lock();
        let primary = displays()
            .into_iter()
            .find(|d| d.primary)
            .expect("a primary display");
        let mut session =
            Session::open(&Target::Display(primary.name.clone()), true).expect("capture opens");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got = None;
        while got.is_none() && Instant::now() < deadline {
            session
                .next_frame(|captured| match captured {
                    Captured::Cpu(frame) => {
                        assert!(frame.stride >= frame.width as usize * 4);
                        assert!(
                            frame.data.len()
                                >= frame.stride * (frame.height as usize - 1)
                                    + frame.width as usize * 4
                        );
                        got = Some((frame.width, frame.height, false));
                    }
                    Captured::Gpu(buffer) => {
                        let lock = buffer.lock_read().expect("the frame reads back");
                        let plane = lock.plane(0).unwrap();
                        assert_eq!(
                            (plane.width, plane.height),
                            (buffer.width(), buffer.height())
                        );
                        got = Some((buffer.width() as u32, buffer.height() as u32, true));
                    }
                })
                .expect("frame reads");
            std::thread::sleep(Duration::from_millis(16));
        }
        let (width, height, on_gpu) = got.expect("a frame within 3 s");
        assert_eq!((width, height), (primary.width, primary.height));
        assert_eq!(
            on_gpu,
            crate::d3d::shared().is_some(),
            "frames stay on the GPU when the shared device exists"
        );
    }

    #[test]
    fn limits_the_capture_rate_where_windows_allows_it() {
        let _device = crate::d3d::device_test_lock();
        let primary = displays().into_iter().find(|d| d.primary).expect("a primary display");
        let session = Session::open(&Target::Display(primary.name.clone()), false).expect("capture opens");
        let interval = Duration::from_micros(16_667);
        if session.limit_rate(interval) {
            // TimeSpan counts 100 ns ticks.
            assert_eq!(session.session.MinUpdateInterval().unwrap().Duration, 166_670);
        } else {
            assert!(session.session.MinUpdateInterval().is_err(), "only older Windows refuses");
        }
    }
}
