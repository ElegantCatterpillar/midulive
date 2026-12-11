//! Microphone and system audio capture with WASAPI.
//!
//! Every stream delivers interleaved 32-bit float stereo at 48 kHz: the shared
//! mode engine converts the device format (`AUTOCONVERTPCM`). System audio uses
//! process loopback that excludes this process, like ScreenCaptureKit's
//! `excludesCurrentProcessAudio` on macOS; on systems without it (before
//! Windows 10 2004) it falls back to the default output's loopback.

use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, DEVICE_STATE_ACTIVE, EDataFlow,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    STGM_READ,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Error, HRESULT, IUnknown, Interface, PCWSTR, Ref, Result, implement};

/// Sample rate of every stream.
pub const RATE: u32 = 48_000;
/// Channels of every stream (interleaved).
pub const CHANNELS: usize = 2;
/// Id reported by the system audio stream.
pub const SYSTEM_ID: &str = "system";

/// Size of the shared-mode buffer: room for a late reader.
const BUFFER: Duration = Duration::from_millis(200);
/// How long process loopback activation may take.
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a pinned loopback looks for a new default output.
const DEFAULT_CHECK: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

/// Active microphones, in system order.
pub fn microphones() -> Vec<Device> {
    let list = || -> Result<Vec<Device>> {
        let collection =
            unsafe { enumerator()?.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
        let count = unsafe { collection.GetCount()? };
        Ok((0..count)
            .filter_map(|i| unsafe { collection.Item(i) }.ok())
            .filter_map(|device| describe(&device).ok())
            .collect())
    };
    list().unwrap_or_else(|e| {
        log::warn!("Could not list microphones: {e}");
        Vec::new()
    })
}

/// The microphone the system uses by default.
pub fn default_microphone() -> Option<Device> {
    let device = default_device(eCapture).ok()?;
    describe(&device).ok()
}

/// Id of the default microphone, cheaper than `default_microphone`.
pub fn default_microphone_id() -> Option<String> {
    default_device(eCapture)
        .ok()
        .and_then(|d| device_id(&d).ok())
}

/// Whether a microphone with this id is plugged in and enabled.
pub fn microphone_connected(id: &str) -> bool {
    open_device(id).is_ok_and(|d| active(&d))
}

/// A running capture stream. Stops when dropped.
pub struct Stream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    device: Option<IMMDevice>,
    id: String,
    /// Captures the output that was the default when it opened, which Windows
    /// does not follow when the user picks another one.
    pinned: bool,
    checked: Instant,
}

// SAFETY: WASAPI objects are free-threaded in the multithreaded apartment that
// `join_mta` enters, and `Stream` only uses them through `&mut self`.
unsafe impl Send for Stream {}

impl Stream {
    /// Opens the microphone `id`, or the default one.
    pub fn microphone(id: Option<&str>) -> Result<Self> {
        join_mta();
        let device = match id {
            Some(id) => open_device(id)?,
            None => default_device(eCapture)?,
        };
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
        let id = device_id(&device)?;
        Self::start(client, 0, Some(device), id, false)
    }

    /// Opens everything the system plays except this process.
    pub fn system() -> Result<Self> {
        join_mta();
        match process_loopback() {
            Ok(client) => Self::start(
                client,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                None,
                SYSTEM_ID.into(),
                false,
            ),
            Err(e) => {
                log::warn!("Process loopback unavailable ({e}); capturing the whole output");
                let device = default_device(eRender)?;
                let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
                Self::start(
                    client,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    Some(device),
                    SYSTEM_ID.into(),
                    true,
                )
            }
        }
    }

    fn start(
        client: IAudioClient,
        flags: u32,
        device: Option<IMMDevice>,
        id: String,
        pinned: bool,
    ) -> Result<Self> {
        let block = (CHANNELS * size_of::<f32>()) as u16;
        let format = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let flags =
            flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let buffer = (BUFFER.as_nanos() / 100) as i64;
        unsafe {
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer, 0, &format, None)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                device,
                id,
                pinned,
                checked: Instant::now(),
            })
        }
    }

    /// Id of the opened device, or `SYSTEM_ID`.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// False once the device was unplugged or disabled.
    pub fn connected(&self) -> bool {
        self.device.as_ref().is_none_or(active)
    }

    /// True once a pinned loopback's output stopped being the default, so the
    /// stream should be reopened on the new one. Looks at most once a second.
    pub fn default_moved(&mut self) -> bool {
        let Some(device) = self.device.as_ref().filter(|_| self.pinned) else {
            return false;
        };
        if self.checked.elapsed() < DEFAULT_CHECK {
            return false;
        }
        self.checked = Instant::now();
        let default = default_device(eRender).and_then(|d| device_id(&d)).ok();
        device_id(device).is_ok_and(|opened| moved(&opened, default.as_deref()))
    }

    /// Appends every captured frame to `out` and returns when the first one was
    /// captured, if anything was. Fails when the device goes away.
    pub fn read(&mut self, out: &mut Vec<f32>) -> Result<Option<Instant>> {
        let mut first: Option<u64> = None;
        loop {
            let pending = unsafe { self.capture.GetNextPacketSize()? };
            if pending == 0 {
                break;
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
            }
            let len = frames as usize * CHANNELS;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                out.resize(out.len() + len, 0.0);
            } else {
                // SAFETY: the buffer holds `frames` frames in the format given to
                // `Initialize` (float stereo) until `ReleaseBuffer`.
                let samples = unsafe { std::slice::from_raw_parts(data.cast::<f32>(), len) };
                out.extend_from_slice(samples);
            }
            unsafe { self.capture.ReleaseBuffer(frames)? };
            if first.is_none() && frames > 0 {
                first = Some(qpc);
            }
        }
        Ok(first.map(captured_at))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

/// Turns a capture time (QPC in 100 ns units, 0 if the driver gives none) into
/// an `Instant`.
fn captured_at(qpc_100ns: u64) -> Instant {
    let now = Instant::now();
    if qpc_100ns == 0 {
        return now;
    }
    let mut counter = 0i64;
    let mut frequency = 0i64;
    let ok = unsafe {
        QueryPerformanceCounter(&mut counter).is_ok()
            && QueryPerformanceFrequency(&mut frequency).is_ok()
    };
    if !ok || frequency <= 0 {
        return now;
    }
    let now_100ns = (counter as i128 * 10_000_000 / frequency as i128) as i64;
    let age = now_100ns
        .saturating_sub(qpc_100ns as i64)
        .clamp(0, 10_000_000);
    now.checked_sub(Duration::from_nanos(age as u64 * 100))
        .unwrap_or(now)
}

/// Joins the multithreaded apartment on the calling thread. A thread that is
/// already in another apartment keeps it; WASAPI works from either.
fn join_mta() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    // Threads that never initialized COM use the process MTA that `mf` keeps.
    crate::mf::startup()?;
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn default_device(flow: EDataFlow) -> Result<IMMDevice> {
    unsafe { enumerator()?.GetDefaultAudioEndpoint(flow, eConsole) }
}

fn open_device(id: &str) -> Result<IMMDevice> {
    let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
    unsafe { enumerator()?.GetDevice(PCWSTR(wide.as_ptr())) }
}

/// Whether the output a loopback opened (`opened`) is no longer the default.
fn moved(opened: &str, default: Option<&str>) -> bool {
    default.is_some_and(|default| default != opened)
}

fn active(device: &IMMDevice) -> bool {
    unsafe { device.GetState() }.is_ok_and(|state| state == DEVICE_STATE_ACTIVE)
}

fn device_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let raw = device.GetId()?;
        let id = raw.to_string();
        CoTaskMemFree(Some(raw.0 as *const _));
        id.map_err(|_| Error::from_hresult(windows::Win32::Foundation::E_FAIL))
    }
}

fn describe(device: &IMMDevice) -> Result<Device> {
    let id = device_id(device)?;
    let name = unsafe {
        let store = device.OpenPropertyStore(STGM_READ)?;
        let value = store.GetValue(&PKEY_Device_FriendlyName)?;
        let text = value.Anonymous.Anonymous.Anonymous.pwszVal;
        // `value` clears itself when dropped.
        if text.is_null() {
            String::new()
        } else {
            text.to_string().unwrap_or_default()
        }
    };
    Ok(Device { id, name })
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activation(Mutex<Option<mpsc::Sender<()>>>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activation_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> Result<()> {
        if let Some(done) = self.0.lock().ok().and_then(|mut done| done.take()) {
            let _ = done.send(());
        }
        Ok(())
    }
}

/// An audio client over everything the system plays except this process tree.
fn process_loopback() -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: unsafe { GetCurrentProcessId() },
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // `PROPVARIANT` clears itself on drop, which would free `params` (on the
    // stack): keep it from dropping.
    let mut prop = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    // SAFETY: a VT_BLOB that points at `params`, which outlives the activation
    // call.
    unsafe {
        let inner = &mut prop.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: (&raw mut params).cast(),
        };
    }
    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activation(Mutex::new(Some(tx))).into();
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop),
            &handler,
        )?
    };
    rx.recv_timeout(ACTIVATION_TIMEOUT)
        .map_err(|_| Error::from_hresult(windows::Win32::Foundation::E_FAIL))?;
    let mut result = HRESULT(0);
    let mut client: Option<IUnknown> = None;
    unsafe { operation.GetActivateResult(&mut result, &mut client)? };
    result.ok()?;
    client
        .ok_or_else(|| Error::from_hresult(windows::Win32::Foundation::E_FAIL))?
        .cast()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_microphone_is_listed() {
        let Some(default) = default_microphone() else {
            return; // No microphone on this machine.
        };
        assert!(
            microphones().iter().any(|d| d.id == default.id),
            "{default:?}"
        );
        assert!(microphone_connected(&default.id));
        assert!(!default.name.is_empty());
    }

    #[test]
    fn unknown_microphone_is_not_connected() {
        assert!(!microphone_connected("{0.0.1.00000000}.{not-a-device}"));
    }

    #[test]
    fn microphone_delivers_stereo_frames() {
        if default_microphone().is_none() {
            return;
        }
        let mut stream = Stream::microphone(None).expect("open the default microphone");
        let mut samples = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while samples.len() < RATE as usize / 10 * CHANNELS && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            let at = stream.read(&mut samples).expect("read");
            if let Some(at) = at {
                assert!(at <= Instant::now());
            }
        }
        assert!(
            samples.len() >= RATE as usize / 10 * CHANNELS,
            "{}",
            samples.len()
        );
        assert_eq!(samples.len() % CHANNELS, 0);
        assert!(stream.connected());
    }

    /// The whole-output loopback stays on the device that was the default when
    /// it opened, so it must reopen when the user picks another output.
    #[test]
    fn a_new_default_output_means_the_loopback_moved() {
        assert!(moved(
            "{0.0.0.00000000}.{speakers}",
            Some("{0.0.0.00000000}.{headset}")
        ));
        assert!(!moved(
            "{0.0.0.00000000}.{speakers}",
            Some("{0.0.0.00000000}.{speakers}")
        ));
        // With no default output there is nothing better to move to.
        assert!(!moved("{0.0.0.00000000}.{speakers}", None));
    }

    #[test]
    fn system_audio_opens_and_reads() {
        let mut stream = Stream::system().expect("open system audio");
        assert_eq!(stream.id(), SYSTEM_ID);
        let mut samples = Vec::new();
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(10));
            stream.read(&mut samples).expect("read");
        }
        assert_eq!(samples.len() % CHANNELS, 0);
        assert!(stream.connected());
        assert!(!stream.default_moved());
    }
}
