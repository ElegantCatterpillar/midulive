//! Off-screen web pages with WebView2. The page draws into a composition
//! visual that is never shown; Windows.Graphics.Capture reads that visual, so
//! frames keep their alpha and stay on the GPU.
//!
//! A page and everything it owns belong to the thread that opened it, and
//! that thread must pump messages ([`wait`]) for the page to load and draw.

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, COREWEBVIEW2_PROCESS_FAILED_KIND,
    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE, COREWEBVIEW2_WEB_ERROR_STATUS,
    COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED, CreateCoreWebView2EnvironmentWithOptions,
    ICoreWebView2, ICoreWebView2CompositionController, ICoreWebView2Controller,
    ICoreWebView2Controller2, ICoreWebView2Controller3, ICoreWebView2Environment,
    ICoreWebView2Environment3, ICoreWebView2EnvironmentOptions,
};
use webview2_com::{
    CoreWebView2EnvironmentOptions, CreateCoreWebView2CompositionControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler,
    ProcessFailedEventHandler,
};
use windows::Graphics::Capture::GraphicsCaptureItem;
use windows::System::DispatcherQueueController;
use windows::UI::Composition::{Compositor, ContainerVisual};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassW,
    TranslateMessage, WINDOW_EX_STYLE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{BOOL, HSTRING, Interface, PCWSTR, w};

use crate::capture::Session;

/// Chromium flags that keep an invisible page drawing at full rate.
const BROWSER_ARGUMENTS: &str = "--disable-features=CalculateNativeWinOcclusion \
    --disable-background-timer-throttling --disable-renderer-backgrounding \
    --disable-backgrounding-occluded-windows";

const NAVIGATING: u8 = 0;
const LOADED: u8 = 1;
const FAILED: u8 = 2;

thread_local! {
    /// The composition visuals need a dispatcher queue on their thread; one
    /// per thread, kept for its life.
    static QUEUE: RefCell<Option<DispatcherQueueController>> = const { RefCell::new(None) };
}

/// Where a navigation stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Navigation {
    Pending,
    Loaded,
    Failed,
}

/// A web page drawing off-screen.
pub struct WebPage {
    window: HWND,
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
    // The visual tree must outlive the page that draws into it.
    _compositor: Compositor,
    visual: ContainerVisual,
    crashed: Arc<AtomicBool>,
    navigation: Arc<AtomicU8>,
}

impl WebPage {
    /// Opens a blank, transparent page of `width` x `height` pixels, one CSS
    /// pixel each. The
    /// browser profile lives in `data_dir`. `script` runs at the start of
    /// every document. Fails when the WebView2 runtime is missing or does not
    /// answer within `timeout`.
    pub fn open(
        width: u32,
        height: u32,
        data_dir: &Path,
        script: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let deadline = Instant::now() + timeout;
        init_thread()?;
        let window = create_window(width, height)?;
        let page = Self::build(window, width, height, data_dir, script, deadline);
        if page.is_err() {
            unsafe {
                let _ = DestroyWindow(window);
            }
        }
        page
    }

    fn build(
        window: HWND,
        width: u32,
        height: u32,
        data_dir: &Path,
        script: Option<&str>,
        deadline: Instant,
    ) -> Result<Self, String> {
        let err = |e: windows::core::Error| e.to_string();
        let environment = environment(data_dir, deadline)?;
        let environment: ICoreWebView2Environment3 = environment
            .cast()
            .map_err(|_| "the WebView2 runtime is too old".to_string())?;

        let (tx, rx) = mpsc::channel();
        let handler = CreateCoreWebView2CompositionControllerCompletedHandler::create(Box::new(
            move |result, controller| {
                let _ = tx.send(result.and_then(|()| {
                    controller.ok_or_else(|| {
                        windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER)
                    })
                }));
                Ok(())
            },
        ));
        unsafe { environment.CreateCoreWebView2CompositionController(window, &handler) }
            .map_err(err)?;
        let composition: ICoreWebView2CompositionController =
            wait_for(&rx, deadline)?.map_err(err)?;
        let controller: ICoreWebView2Controller = composition.cast().map_err(err)?;
        // Until the page is built, an error must close the browser it started.
        let mut close = CloseOnError(Some(controller.clone()));

        let compositor = Compositor::new().map_err(err)?;
        let visual = compositor.CreateContainerVisual().map_err(err)?;
        visual
            .SetSize(windows_numerics::Vector2 {
                X: width as f32,
                Y: height as f32,
            })
            .map_err(err)?;
        unsafe { composition.SetRootVisualTarget(&visual) }.map_err(err)?;

        let transparent = COREWEBVIEW2_COLOR {
            A: 0,
            R: 0,
            G: 0,
            B: 0,
        };
        if let Ok(controller) = controller.cast::<ICoreWebView2Controller2>() {
            unsafe { controller.SetDefaultBackgroundColor(transparent) }.map_err(err)?;
        }
        // One CSS pixel per captured pixel, whatever the display scale.
        if let Ok(controller) = controller.cast::<ICoreWebView2Controller3>() {
            unsafe {
                let _ = controller.SetShouldDetectMonitorScaleChanges(false);
                let _ = controller.SetRasterizationScale(1.0);
            }
        }
        unsafe {
            controller.SetBounds(RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            })
        }
        .map_err(err)?;
        unsafe { controller.SetIsVisible(true) }.map_err(err)?;
        let webview = unsafe { controller.CoreWebView2() }.map_err(err)?;

        let crashed = Arc::new(AtomicBool::new(false));
        let flag = crashed.clone();
        let failed = ProcessFailedEventHandler::create(Box::new(move |_, args| {
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            if let Some(args) = args {
                unsafe {
                    let _ = args.ProcessFailedKind(&mut kind);
                }
            }
            if [
                COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
            ]
            .contains(&kind)
            {
                flag.store(true, Ordering::Relaxed);
            }
            Ok(())
        }));
        let mut token = 0i64;
        unsafe { webview.add_ProcessFailed(&failed, &mut token) }.map_err(err)?;

        let navigation = Arc::new(AtomicU8::new(LOADED));
        let state = navigation.clone();
        let completed = NavigationCompletedEventHandler::create(Box::new(move |_, args| {
            let mut success = BOOL(0);
            let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
            if let Some(args) = args {
                unsafe {
                    let _ = args.IsSuccess(&mut success);
                    let _ = args.WebErrorStatus(&mut status);
                }
            }
            // A redirect or a newer navigation cancels the current one: not a failure.
            if !success.as_bool() && status == COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                return Ok(());
            }
            state.store(
                if success.as_bool() { LOADED } else { FAILED },
                Ordering::Relaxed,
            );
            Ok(())
        }));
        unsafe { webview.add_NavigationCompleted(&completed, &mut token) }.map_err(err)?;

        if let Some(script) = script {
            unsafe { webview.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(script), None) }
                .map_err(err)?;
        }

        close.0 = None;
        Ok(Self {
            window,
            controller,
            webview,
            _compositor: compositor,
            visual,
            crashed,
            navigation,
        })
    }

    /// Starts loading `url`; follow it with [`WebPage::navigation`].
    pub fn navigate(&self, url: &str) -> Result<(), String> {
        self.navigation.store(NAVIGATING, Ordering::Relaxed);
        unsafe { self.webview.Navigate(&HSTRING::from(url)) }.map_err(|e| e.to_string())
    }

    pub fn navigation(&self) -> Navigation {
        match self.navigation.load(Ordering::Relaxed) {
            NAVIGATING => Navigation::Pending,
            LOADED => Navigation::Loaded,
            _ => Navigation::Failed,
        }
    }

    /// True once the browser or the page's renderer died or hung; the page
    /// must be opened again.
    pub fn crashed(&self) -> bool {
        self.crashed.load(Ordering::Relaxed)
    }

    /// A hidden page stops drawing and running timers.
    pub fn set_visible(&self, visible: bool) {
        unsafe {
            let _ = self.controller.SetIsVisible(visible);
        }
    }

    /// Captures what the page draws, at its size.
    pub fn capture(&self) -> Result<Session, String> {
        let item =
            GraphicsCaptureItem::CreateFromVisual(&self.visual).map_err(|e| e.to_string())?;
        Session::open_item(item, false)
    }
}

impl Drop for WebPage {
    fn drop(&mut self) {
        unsafe {
            let _ = self.controller.Close();
            let _ = DestroyWindow(self.window);
        }
    }
}

/// Closes a WebView2 controller when dropped while still armed.
struct CloseOnError(Option<ICoreWebView2Controller>);

impl Drop for CloseOnError {
    fn drop(&mut self) {
        if let Some(controller) = &self.0 {
            unsafe {
                let _ = controller.Close();
            }
        }
    }
}

/// Runs this thread's pending messages, then waits up to `timeout` for more.
pub fn wait(timeout: Duration) {
    pump();
    unsafe {
        MsgWaitForMultipleObjectsEx(
            None,
            timeout.as_millis().min(u32::MAX as u128) as u32,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        );
    }
    pump();
}

fn pump() {
    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Pumps messages until `rx` has a value or `deadline` passes.
fn wait_for<T>(rx: &mpsc::Receiver<T>, deadline: Instant) -> Result<T, String> {
    loop {
        if let Ok(value) = rx.try_recv() {
            return Ok(value);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("the WebView2 runtime did not answer in time".into());
        }
        wait(left.min(Duration::from_millis(50)));
    }
}

/// COM in a single-threaded apartment plus a dispatcher queue, as WebView2
/// and the composition visuals need.
fn init_thread() -> Result<(), String> {
    QUEUE.with(|queue| {
        if queue.borrow().is_some() {
            return Ok(());
        }
        // An apartment set up earlier on this thread is fine.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let options = DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_STA,
        };
        let controller =
            unsafe { CreateDispatcherQueueController(options) }.map_err(|e| e.to_string())?;
        *queue.borrow_mut() = Some(controller);
        Ok(())
    })
}

fn environment(data_dir: &Path, deadline: Instant) -> Result<ICoreWebView2Environment, String> {
    let options = CoreWebView2EnvironmentOptions::default();
    unsafe { options.set_additional_browser_arguments(BROWSER_ARGUMENTS.to_string()) };
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let (tx, rx) = mpsc::channel();
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |result, environment| {
            let _ = tx.send(result.map(|()| environment));
            Ok(())
        },
    ));
    unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            &HSTRING::from(data_dir.as_os_str()),
            &options,
            &handler,
        )
    }
    .map_err(|e| format!("the WebView2 runtime is not available: {e}"))?;
    match wait_for(&rx, deadline)? {
        Ok(Some(environment)) => Ok(environment),
        Ok(None) => Err("the WebView2 runtime returned no environment".into()),
        Err(e) => Err(format!("the WebView2 runtime is not available: {e}")),
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// A popup that is never shown; WebView2 needs a parent window.
fn create_window(width: u32, height: u32) -> Result<HWND, String> {
    let class = w!("MidulivePage");
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        // Fails harmlessly when the class is already registered.
        RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0),
            class,
            w!("Midulive page"),
            WS_POPUP,
            0,
            0,
            width as i32,
            height as i32,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Captured;

    const PROBES: [(usize, usize); 3] = [(10, 10), (105, 50), (10, 90)];

    /// BGRA pixels at [`PROBES`] of the first frame whose top-left pixel is red.
    fn first_red_frame(page: &WebPage, timeout: Duration) -> Option<Vec<[u8; 4]>> {
        let probe = |data: &[u8], stride: usize| -> Vec<[u8; 4]> {
            PROBES
                .iter()
                .map(|&(x, y)| {
                    let at = y * stride + x * 4;
                    [data[at], data[at + 1], data[at + 2], data[at + 3]]
                })
                .collect()
        };
        let mut session = page.capture().expect("capture opens");
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            wait(Duration::from_millis(16));
            let mut pixels = None;
            session
                .next_frame(|captured| match captured {
                    Captured::Cpu(frame) => pixels = Some(probe(frame.data, frame.stride)),
                    Captured::Gpu(buffer) => {
                        let lock = buffer.lock_read().expect("the frame reads back");
                        let plane = lock.plane(0).unwrap();
                        pixels = Some(probe(plane.data, plane.stride));
                    }
                })
                .expect("frame reads");
            if let Some(pixels) = pixels.filter(|p| p[0][2] > 200) {
                return Some(pixels);
            }
        }
        None
    }

    #[test]
    fn draws_a_page_with_transparency() {
        let _device = crate::d3d::device_test_lock();
        let dir = std::env::temp_dir().join(format!("midulive-web-test-{}", std::process::id()));
        let page =
            WebPage::open(200, 100, &dir, None, Duration::from_secs(20)).expect("WebView2 opens");
        // Red on the left half, transparent on the right.
        page.navigate(
            "data:text/html,<style>html,body{margin:0;background:transparent}\
             div{width:100px;height:100px;background:%23ff0000}</style><div></div>",
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while page.navigation() == Navigation::Pending && Instant::now() < deadline {
            wait(Duration::from_millis(16));
        }
        assert_eq!(page.navigation(), Navigation::Loaded);
        let pixels =
            first_red_frame(&page, Duration::from_secs(5)).expect("a red frame within 5 s");
        assert_eq!(pixels[0], [0, 0, 255, 255], "opaque red on the left");
        assert_eq!(pixels[1][3], 0, "transparent on the right");
        assert_eq!(pixels[2], [0, 0, 255, 255]);
        assert!(!page.crashed());
        drop(page);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
