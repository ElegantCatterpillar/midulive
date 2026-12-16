//! Media Foundation encoders: H.264 or HEVC video and AAC audio, fed from CPU
//! memory. Video prefers the hardware transform (asynchronous, driven by
//! events) and falls back to the software one (synchronous).

use crate::cv::{PixelBuffer, Plane};
use crate::d3d::{Gpu, Targets};
use std::mem::ManuallyDrop;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{E_FAIL, ERROR_TIMEOUT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, HRESULT, Interface};

pub type Error = windows::core::Error;

/// How long a hardware encoder may take to ask for the next frame. A healthy
/// one answers within a few milliseconds; past this it is stuck.
const FRAME_TIMEOUT: Duration = Duration::from_secs(1);
/// How long it may take to return everything it holds at the end.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
/// Pause between looks at an empty event queue.
const POLL_INTERVAL: Duration = Duration::from_micros(250);

/// Starts Media Foundation once and keeps a multithreaded apartment alive for
/// the whole process, so encoders can be called from any thread.
pub(crate) fn startup() -> Result<(), Error> {
    static STARTED: OnceLock<Result<(), Error>> = OnceLock::new();
    STARTED
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("midulive-mta".into())
                .spawn(move || {
                    // SAFETY: COM and Media Foundation start on this thread and are
                    // never shut down: the thread parks forever to keep the MTA alive.
                    let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }
                        .and_then(|()| unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) });
                    let _ = tx.send(result);
                    loop {
                        std::thread::park();
                    }
                });
            if spawned.is_err() {
                return Err(Error::from_hresult(windows::Win32::Foundation::E_FAIL));
            }
            rx.recv()
                .unwrap_or_else(|_| Err(Error::from_hresult(windows::Win32::Foundation::E_FAIL)))
        })
        .clone()
}

fn type_info(major: GUID, subtype: GUID) -> MFT_REGISTER_TYPE_INFO {
    MFT_REGISTER_TYPE_INFO {
        guidMajorType: major,
        guidSubtype: subtype,
    }
}

fn enum_flags(hardware: bool) -> MFT_ENUM_FLAG {
    if hardware {
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER
    } else {
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER
    }
}

/// Transforms that convert `input` into `output`, best first. With `adapter`
/// (a LUID packed as `Gpu::adapter` does), only those that run on that adapter.
fn enumerate(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    input: &MFT_REGISTER_TYPE_INFO,
    output: &MFT_REGISTER_TYPE_INFO,
    adapter: Option<u64>,
) -> Result<Vec<IMFActivate>, Error> {
    let attributes = match adapter {
        Some(luid) => {
            let mut attributes = None;
            // SAFETY: valid out pointer; the blob is the LUID struct's bytes.
            unsafe {
                MFCreateAttributes(&mut attributes, 1)?;
                let attributes = attributes.as_ref().ok_or_else(invalid)?;
                attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid.to_le_bytes())?;
            }
            attributes
        }
        None => None,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: valid pointers; on success we own `count` activation objects.
    unsafe {
        MFTEnum2(
            category,
            flags,
            Some(input),
            Some(output),
            attributes.as_ref(),
            &mut list,
            &mut count,
        )
    }?;
    let mut found = Vec::new();
    if !list.is_null() {
        // SAFETY: MFTEnum2 returned an array of `count` entries.
        let activates = unsafe { std::slice::from_raw_parts_mut(list, count as usize) };
        found.extend(activates.iter_mut().filter_map(Option::take));
        // SAFETY: the array was allocated by MFTEnum2; its entries were moved out above.
        unsafe { CoTaskMemFree(Some(list as *const _)) };
    }
    Ok(found)
}

/// First transform that converts `input` into `output`: a hardware one
/// (unlocked for asynchronous use) when `hardware`, else a synchronous one.
/// A hardware one on `adapter` is tried first, so on a PC with two GPUs the
/// encoder runs where the frames are drawn and they are not copied across.
fn find_transform(
    category: GUID,
    major: GUID,
    input: GUID,
    output: GUID,
    hardware: bool,
    adapter: Option<u64>,
) -> Result<IMFTransform, Error> {
    let (input, output) = (type_info(major, input), type_info(major, output));
    let flags = enum_flags(hardware);
    let mut candidates = match adapter.filter(|_| hardware) {
        // An adapter filter Windows does not support only loses the preference.
        Some(adapter) => {
            enumerate(category, flags, &input, &output, Some(adapter)).unwrap_or_default()
        }
        None => Vec::new(),
    };
    candidates.extend(enumerate(category, flags, &input, &output, None)?);
    let mut result = Err(Error::from_hresult(MF_E_TOPO_CODEC_NOT_FOUND));
    for activate in candidates {
        // SAFETY: valid activation object.
        result = unsafe { activate.ActivateObject::<IMFTransform>() };
        if result.is_ok() {
            break;
        }
    }
    let mft = result?;
    if hardware {
        // SAFETY: valid transform; an asynchronous MFT must be unlocked before use.
        unsafe {
            mft.GetAttributes()?
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
        }?;
    }
    Ok(mft)
}

fn pack(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

/// One encoded unit taken from a transform.
#[derive(Debug)]
pub struct Encoded {
    pub data: Vec<u8>,
    /// Presentation time in 100 ns units.
    pub time: i64,
    pub keyframe: bool,
}

/// A transform with one input and one output stream. Synchronous ones are
/// polled; asynchronous (hardware) ones say through events when they want
/// input or have output.
struct Transform {
    mft: IMFTransform,
    /// Event queue of an asynchronous transform.
    events: Option<IMFMediaEventGenerator>,
    /// Inputs the asynchronous transform asked for and has not received yet.
    wanted: u32,
    provides_samples: bool,
    output_size: u32,
}

impl Transform {
    fn new(mft: IMFTransform) -> Self {
        // SAFETY: valid transform.
        let asynchronous = unsafe { mft.GetAttributes() }
            .and_then(|attributes| unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) })
            .is_ok_and(|value| value != 0);
        let events = asynchronous
            .then(|| mft.cast::<IMFMediaEventGenerator>().ok())
            .flatten();
        let mut transform = Self {
            mft,
            events,
            wanted: 0,
            provides_samples: false,
            output_size: 0,
        };
        transform.refresh_output_info();
        transform
    }

    fn refresh_output_info(&mut self) {
        // SAFETY: valid transform.
        if let Ok(info) = unsafe { self.mft.GetOutputStreamInfo(0) } {
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            self.provides_samples = info.dwFlags & provides != 0;
            self.output_size = info.cbSize.max(64 * 1024);
        }
    }

    fn message(&self, message: MFT_MESSAGE_TYPE) -> Result<(), Error> {
        // SAFETY: valid transform.
        unsafe { self.mft.ProcessMessage(message, 0) }
    }

    fn start(&mut self) -> Result<(), Error> {
        self.refresh_output_info();
        self.message(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING)?;
        self.message(MFT_MESSAGE_NOTIFY_START_OF_STREAM)
    }

    /// Waits until an asynchronous transform asks for input, handling its output meanwhile.
    fn wait_for_room(&mut self, out: &mut Vec<Encoded>) -> Result<(), Error> {
        if let Some(events) = self.events.clone() {
            let deadline = Instant::now() + FRAME_TIMEOUT;
            while self.wanted == 0 {
                self.next_event(&events, Some(deadline), out)?;
            }
        }
        Ok(())
    }

    /// Feeds one sample, first draining output if the transform is full.
    fn push(&mut self, sample: &IMFSample, out: &mut Vec<Encoded>) -> Result<(), Error> {
        if let Some(events) = self.events.clone() {
            let deadline = Instant::now() + FRAME_TIMEOUT;
            while self.wanted == 0 {
                self.next_event(&events, Some(deadline), out)?;
            }
            // SAFETY: valid transform and sample; the transform asked for input.
            unsafe { self.mft.ProcessInput(0, sample, 0) }?;
            self.wanted -= 1;
            return Ok(());
        }
        // SAFETY: valid transform and sample.
        match unsafe { self.mft.ProcessInput(0, sample, 0) } {
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.pull(out)?;
                // SAFETY: as above.
                unsafe { self.mft.ProcessInput(0, sample, 0) }
            }
            other => other,
        }
    }

    /// Takes every output the transform has ready.
    fn pull(&mut self, out: &mut Vec<Encoded>) -> Result<(), Error> {
        if let Some(events) = self.events.clone() {
            // Takes what is ready, but never for longer than a frame's budget.
            let until = Instant::now() + FRAME_TIMEOUT;
            while Instant::now() < until && self.next_event(&events, None, out)? != Event::None {}
            return Ok(());
        }
        while self.output(out)? {}
        Ok(())
    }

    /// Handles one event of an asynchronous transform. With a `deadline` it
    /// waits for one until then; without, it returns `Event::None` at once.
    /// An error event, or one with a failed status, is an error.
    fn next_event(
        &mut self,
        events: &IMFMediaEventGenerator,
        deadline: Option<Instant>,
        out: &mut Vec<Encoded>,
    ) -> Result<Event, Error> {
        // Never a blocking `GetEvent`: a stuck driver would hold the thread
        // (and whoever joins it on stop) forever.
        let event = poll_until(deadline, || {
            // SAFETY: valid event generator.
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => Ok(Some(event)),
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => Ok(None),
                Err(e) => Err(e),
            }
        })?;
        let Some(event) = event else {
            return Ok(Event::None);
        };
        // SAFETY: valid event.
        let (kind, status) = unsafe { (event.GetType()?, event.GetStatus()?) };
        if let Some(e) = event_failure(kind, status) {
            return Err(e);
        }
        let kind = kind as i32;
        if kind == METransformNeedInput.0 {
            self.wanted += 1;
        } else if kind == METransformHaveOutput.0 {
            self.output(out)?;
        } else if kind == METransformDrainComplete.0 {
            return Ok(Event::Drained);
        }
        Ok(Event::Other)
    }

    /// Takes one output sample. `false` when the transform needs more input.
    fn output(&mut self, out: &mut Vec<Encoded>) -> Result<bool, Error> {
        loop {
            let sample = if self.provides_samples {
                None
            } else {
                Some(memory_sample(self.output_size)?)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: valid transform and one output buffer description.
            let result = unsafe { self.mft.ProcessOutput(0, &mut buffers, &mut status) };
            // SAFETY: each field is taken once, so the references are released once.
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) });
            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        out.push(read_sample(&sample)?);
                    }
                    return Ok(true);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // SAFETY: valid transform.
                    let kind = unsafe { self.mft.GetOutputAvailableType(0, 0) }?;
                    unsafe { self.mft.SetOutputType(0, &kind, 0) }?;
                    self.refresh_output_info();
                    // An asynchronous transform allows one ProcessOutput per
                    // METransformHaveOutput, and this one spent it on the change: it
                    // sends the event again. Asking now fails with E_UNEXPECTED on Intel.
                    if self.events.is_some() {
                        return Ok(false);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Asks for everything the transform still holds.
    fn drain(&mut self, out: &mut Vec<Encoded>) -> Result<(), Error> {
        self.message(MFT_MESSAGE_NOTIFY_END_OF_STREAM)?;
        self.message(MFT_MESSAGE_COMMAND_DRAIN)?;
        if let Some(events) = self.events.clone() {
            let deadline = Instant::now() + DRAIN_TIMEOUT;
            while self.next_event(&events, Some(deadline), out)? != Event::Drained {}
            return Ok(());
        }
        self.pull(out)
    }

    fn flush(&self) {
        let _ = self.message(MFT_MESSAGE_COMMAND_FLUSH);
    }
}

/// Calls `poll` until it returns something. Without a `deadline` it calls it
/// once; with one, it keeps trying until then and fails with a timeout, also
/// when it is called again after the deadline (callers loop over events).
fn poll_until<T>(
    deadline: Option<Instant>,
    mut poll: impl FnMut() -> Result<Option<T>, Error>,
) -> Result<Option<T>, Error> {
    loop {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Error::from_hresult(ERROR_TIMEOUT.to_hresult()));
        }
        if let Some(found) = poll()? {
            return Ok(Some(found));
        }
        if deadline.is_none() {
            return Ok(None);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// The error an event carries: `MEError`, or any event whose status failed.
fn event_failure(kind: u32, status: HRESULT) -> Option<Error> {
    if kind == MEError.0 as u32 {
        return Some(Error::from_hresult(if status.is_err() {
            status
        } else {
            E_FAIL
        }));
    }
    status.is_err().then(|| Error::from_hresult(status))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    /// Nothing was waiting.
    None,
    Drained,
    Other,
}

fn memory_sample(size: u32) -> Result<IMFSample, Error> {
    // SAFETY: plain object creation.
    let buffer = unsafe { MFCreateMemoryBuffer(size) }?;
    let sample = unsafe { MFCreateSample() }?;
    unsafe { sample.AddBuffer(&buffer) }?;
    Ok(sample)
}

/// Sample with `len` bytes written by `fill`.
fn filled_sample(len: usize, fill: impl FnOnce(&mut [u8])) -> Result<IMFSample, Error> {
    let size = u32::try_from(len)
        .map_err(|_| Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG))?;
    // SAFETY: plain object creation.
    let buffer = unsafe { MFCreateMemoryBuffer(size) }?;
    let mut data: *mut u8 = std::ptr::null_mut();
    // SAFETY: the locked buffer holds at least `len` bytes until Unlock.
    unsafe { buffer.Lock(&mut data, None, None) }?;
    fill(unsafe { std::slice::from_raw_parts_mut(data, len) });
    unsafe { buffer.Unlock() }?;
    unsafe { buffer.SetCurrentLength(size) }?;
    let sample = unsafe { MFCreateSample() }?;
    unsafe { sample.AddBuffer(&buffer) }?;
    Ok(sample)
}

fn read_sample(sample: &IMFSample) -> Result<Encoded, Error> {
    // SAFETY: valid sample; the locked bytes are copied before Unlock.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }?;
    let mut data: *mut u8 = std::ptr::null_mut();
    let mut len = 0u32;
    unsafe { buffer.Lock(&mut data, None, Some(&mut len)) }?;
    let bytes = if data.is_null() {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(data, len as usize) }.to_vec()
    };
    unsafe { buffer.Unlock() }?;
    let time = unsafe { sample.GetSampleTime() }.unwrap_or(0);
    let keyframe = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
    Ok(Encoded {
        data: bytes,
        time,
        keyframe,
    })
}

// ---------- Video (H.264 / HEVC) ----------

#[derive(Clone, Debug)]
pub struct VideoSettings {
    /// HEVC instead of H.264.
    pub hevc: bool,
    /// Try the hardware encoder first (falls back to software).
    pub hardware: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    /// Frames between keyframes.
    pub gop: u32,
    /// `eAVEncH264VProfile` (66 baseline, 77 main, 100 high) or
    /// `eAVEncH265VProfile` (1 = Main 4:2:0 8-bit).
    pub profile: u32,
    pub cbr: bool,
    /// Constant quality 0..=100; replaces the bitrate modes when set.
    pub quality: Option<u32>,
    pub low_latency: bool,
}

/// H.264 or HEVC encoder fed with NV12 frames. Output is Annex B.
pub struct VideoEncoder {
    transform: Transform,
    codec: Option<ICodecAPI>,
    width: u32,
    height: u32,
    hardware: bool,
    /// The device frames are handed over on, when the encoder takes them as
    /// Direct3D 11 surfaces.
    d3d: Option<(Arc<Gpu>, IMFDXGIDeviceManager)>,
    /// Render targets for frames scaled to the encoder's size on the GPU.
    scaler: Option<Targets>,
}

impl VideoEncoder {
    /// The hardware encoder when asked for and available, else the software one.
    pub fn new(s: &VideoSettings) -> Result<Self, Error> {
        Self::with_gpu(s, None)
    }

    /// Like `new`, but a hardware encoder that accepts Direct3D 11 surfaces
    /// of `gpu` takes its frames there, without a copy to CPU memory.
    pub fn with_gpu(s: &VideoSettings, gpu: Option<Arc<Gpu>>) -> Result<Self, Error> {
        startup()?;
        if s.hardware {
            // Frames are uploaded into NV12 textures the device must be
            // able to create, which `nv12_frames` checks.
            let gpu = gpu.filter(|gpu| {
                gpu.nv12_frames() || {
                    log::info!("Hardware video encoder without GPU frames: no NV12 textures");
                    false
                }
            });
            if let Some(gpu) = gpu {
                match Self::open(s, true, Some(gpu)) {
                    Ok(encoder) => return Ok(encoder),
                    Err(e) => log::info!("Hardware video encoder without GPU frames: {e}"),
                }
            }
            match Self::open(s, true, None) {
                Ok(encoder) => return Ok(encoder),
                Err(e) => log::info!("No hardware video encoder, using software: {e}"),
            }
        }
        Self::open(s, false, None)
    }

    /// `true` when the hardware encoder is in use.
    pub fn hardware(&self) -> bool {
        self.hardware
    }

    /// `true` when frames go to the encoder as GPU surfaces.
    pub fn gpu_input(&self) -> bool {
        self.d3d.is_some()
    }

    /// Hands `gpu`'s device to `mft`, which must accept Direct3D 11.
    fn share_device(
        mft: &IMFTransform,
        gpu: Arc<Gpu>,
    ) -> Result<(Arc<Gpu>, IMFDXGIDeviceManager), Error> {
        // SAFETY: plain attribute reads, object creation and messages on live objects.
        unsafe {
            if mft
                .GetAttributes()?
                .GetUINT32(&MF_SA_D3D11_AWARE)
                .unwrap_or(0)
                == 0
            {
                return Err(Error::from_hresult(MF_E_UNSUPPORTED_D3D_TYPE));
            }
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(invalid)?;
            manager.ResetDevice(gpu.device(), token)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            Ok((gpu, manager))
        }
    }

    fn open(s: &VideoSettings, hardware: bool, gpu: Option<Arc<Gpu>>) -> Result<Self, Error> {
        let format = if s.hevc {
            MFVideoFormat_HEVC
        } else {
            MFVideoFormat_H264
        };
        let mft = find_transform(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFMediaType_Video,
            MFVideoFormat_NV12,
            format,
            hardware,
            gpu.as_ref().and_then(|gpu| gpu.adapter()),
        )?;
        // The device goes in before the media types, which may depend on it.
        let d3d = gpu.map(|gpu| Self::share_device(&mft, gpu)).transpose()?;
        let codec = mft.cast::<ICodecAPI>().ok();
        if let Some(codec) = &codec {
            // Best effort: encoders support different subsets of these properties.
            let mode = match (s.quality, s.cbr) {
                (Some(_), _) => eAVEncCommonRateControlMode_Quality,
                (None, true) => eAVEncCommonRateControlMode_CBR,
                (None, false) => eAVEncCommonRateControlMode_PeakConstrainedVBR,
            };
            set(
                codec,
                CODECAPI_AVEncCommonRateControlMode,
                VARIANT::from(mode.0 as u32),
            );
            match s.quality {
                Some(q) => {
                    set(
                        codec,
                        CODECAPI_AVEncCommonQuality,
                        VARIANT::from(q.min(100)),
                    );
                }
                None => {
                    set(
                        codec,
                        CODECAPI_AVEncCommonMeanBitRate,
                        VARIANT::from(s.bitrate_bps),
                    );
                    set(
                        codec,
                        CODECAPI_AVEncCommonMaxBitRate,
                        VARIANT::from(s.bitrate_bps.saturating_mul(3) / 2),
                    );
                }
            }
            set(codec, CODECAPI_AVEncMPVGOPSize, VARIANT::from(s.gop.max(1)));
            set(
                codec,
                CODECAPI_AVEncMPVDefaultBPictureCount,
                VARIANT::from(0u32),
            );
            set(
                codec,
                CODECAPI_AVEncCommonLowLatency,
                VARIANT::from(s.low_latency),
            );
            // The newer switch, the one hardware encoders honor: without it
            // they queue frames and apply a forced keyframe late.
            set(
                codec,
                CODECAPI_AVLowLatencyMode,
                VARIANT::from(s.low_latency),
            );
        }
        // SAFETY: media types are plain attribute stores.
        unsafe {
            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output.SetGUID(&MF_MT_SUBTYPE, &format)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, s.bitrate_bps)?;
            output.SetUINT64(&MF_MT_FRAME_SIZE, pack(s.width, s.height))?;
            output.SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps.max(1), 1))?;
            output.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, s.profile)?;
            set_bt709(&output)?;
            mft.SetOutputType(0, &output, 0)?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, pack(s.width, s.height))?;
            input.SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps.max(1), 1))?;
            input.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, s.width)?;
            set_bt709(&input)?;
            mft.SetInputType(0, &input, 0)?;
        }
        let mut transform = Transform::new(mft);
        transform.start()?;
        Ok(Self {
            transform,
            codec,
            width: s.width,
            height: s.height,
            hardware,
            d3d,
            scaler: None,
        })
    }

    /// Changes the average bitrate on the fly. `false` if the encoder refuses.
    pub fn set_bitrate(&self, bps: u32) -> bool {
        self.codec.as_ref().is_some_and(|codec| {
            set(codec, CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bps))
                && set(
                    codec,
                    CODECAPI_AVEncCommonMaxBitRate,
                    VARIANT::from(bps.saturating_mul(3) / 2),
                )
        })
    }

    /// Encodes one NV12 frame (times in 100 ns units) and returns the output ready so far.
    pub fn encode(
        &mut self,
        frame: &PixelBuffer,
        time: i64,
        duration: i64,
        keyframe: bool,
    ) -> Result<Vec<Encoded>, Error> {
        let sample = match self.d3d.as_ref().map(|(gpu, _)| gpu.clone()) {
            Some(gpu) => self.surface_sample(&gpu, frame)?,
            None => {
                let mut sample = None;
                self.nv12(frame, |len, fill| {
                    sample = Some(filled_sample(len, fill)?);
                    Ok(())
                })?;
                sample.ok_or_else(invalid)?
            }
        };
        // SAFETY: valid sample.
        unsafe {
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration.max(1))?;
        }
        let mut out = Vec::new();
        // Asked for only once the transform wants this input: an asynchronous
        // encoder applies it to the next frame it takes, and while it waits
        // for room it is still taking earlier ones.
        self.transform.wait_for_room(&mut out)?;
        if keyframe && let Some(codec) = &self.codec {
            set(codec, CODECAPI_AVEncVideoForceKeyFrame, VARIANT::from(1u32));
        }
        self.transform.push(&sample, &mut out)?;
        self.transform.pull(&mut out)?;
        Ok(out)
    }

    /// Writes `frame` as contiguous NV12 of the encoder's size: `fill` gets
    /// the length and a writer for a buffer of that length.
    fn nv12(
        &self,
        frame: &PixelBuffer,
        fill: impl FnOnce(usize, &mut dyn FnMut(&mut [u8])) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let (w, h) = (self.width as usize, self.height as usize);
        let lock = frame.lock_read().ok_or_else(invalid)?;
        let (luma, chroma) = (
            lock.plane(0).ok_or_else(invalid)?,
            lock.plane(1).ok_or_else(invalid)?,
        );
        fill(w * h + w * h.div_ceil(2), &mut |dst| {
            let (y_dst, uv_dst) = dst.split_at_mut(w * h);
            scale_plane(y_dst, w, &luma, 1);
            scale_plane(uv_dst, w.div_ceil(2), &chroma, 2);
        })
    }

    /// A sample holding `frame` in a texture of `gpu`. An NV12 frame of the
    /// encoder's size already on `gpu` is copied there; any other is
    /// converted on the CPU and uploaded.
    fn surface_sample(&mut self, gpu: &Gpu, frame: &PixelBuffer) -> Result<IMFSample, Error> {
        let size = (self.width, self.height);
        // A copy, because the pooled frame is drawn again while the encoder
        // may still hold the sample. A frame of another size is scaled on
        // the GPU, which also filters it.
        let texture = match frame.gpu_image() {
            Some(image) if image.size() == size => gpu.copy_texture(image),
            Some(_) => gpu.scale_frame(frame, size, &mut self.scaler),
            None => None,
        };
        let texture: ID3D11Texture2D = match texture {
            Some(texture) => texture,
            None => {
                let mut texture = None;
                self.nv12(frame, |len, write| {
                    let mut data = vec![0; len];
                    write(&mut data);
                    texture = gpu.upload_nv12(size, &data);
                    Ok(())
                })?;
                texture.ok_or_else(invalid)?
            }
        };
        // SAFETY: plain object creation on a live texture of the encoder's device.
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false)?;
            let length = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
            buffer.SetCurrentLength(length)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            Ok(sample)
        }
    }

    /// Everything the encoder still holds (end of stream).
    pub fn finish(&mut self) -> Result<Vec<Encoded>, Error> {
        let mut out = Vec::new();
        self.transform.drain(&mut out)?;
        Ok(out)
    }

    /// Parameter sets in Annex B, when the encoder publishes them on its output type.
    pub fn sequence_header(&self) -> Option<Vec<u8>> {
        // SAFETY: valid transform; the blob is copied into our buffer.
        unsafe {
            let kind = self.transform.mft.GetOutputCurrentType(0).ok()?;
            let size = kind.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
            let mut blob = vec![0u8; size as usize];
            kind.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
                .ok()?;
            Some(blob)
        }
    }
}

/// Copies `src` into `dst` (`width` pixels of `bpp` bytes per row), with
/// nearest sampling when the sizes differ.
fn scale_plane(dst: &mut [u8], width: usize, src: &Plane, bpp: usize) {
    let row_len = width * bpp;
    if row_len == 0 || src.width == 0 || src.height == 0 {
        return;
    }
    let height = dst.len() / row_len;
    for (y, row) in dst.chunks_exact_mut(row_len).enumerate() {
        let sy = (y * src.height / height.max(1)).min(src.height - 1);
        let line = src.row(sy, src.width * bpp);
        if src.width == width {
            let n = row.len().min(line.len());
            row[..n].copy_from_slice(&line[..n]);
            continue;
        }
        for (x, px) in row.chunks_exact_mut(bpp).enumerate() {
            let at = (x * src.width / width) * bpp;
            if let Some(from) = line.get(at..at + bpp) {
                px.copy_from_slice(from);
            }
        }
    }
}

fn invalid() -> Error {
    Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG)
}

fn set(codec: &ICodecAPI, api: GUID, value: VARIANT) -> bool {
    // SAFETY: valid codec interface and variant.
    let result = unsafe { codec.SetValue(&api, &value) };
    if let Err(e) = &result {
        log::debug!("Encoder property {api:?} not applied: {e}");
    }
    result.is_ok()
}

// ---------- AAC ----------

/// AAC-LC encoder fed with interleaved float PCM. Output is raw AAC.
pub struct AacTransform {
    transform: Transform,
    rate: u32,
    channels: u32,
    /// Frames fed so far; the input timestamps come from it.
    frames: u64,
}

impl AacTransform {
    /// `rate` must be 44100 or 48000. The bitrate is rounded to the nearest
    /// one the encoder supports (96, 128, 160 or 192 kbps).
    pub fn new(rate: u32, channels: u32, bitrate_bps: u32) -> Result<Self, Error> {
        startup()?;
        let mft = find_transform(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFMediaType_Audio,
            MFAudioFormat_PCM,
            MFAudioFormat_AAC,
            false,
            None,
        )?;
        let bytes_per_second = [12_000u32, 16_000, 20_000, 24_000]
            .into_iter()
            .min_by_key(|b| (b * 8).abs_diff(bitrate_bps))
            .unwrap_or(16_000);
        // SAFETY: media types are plain attribute stores.
        unsafe {
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * channels * 2)?;
            mft.SetInputType(0, &input, 0)?;

            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_second)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
            mft.SetOutputType(0, &output, 0)?;
        }
        let mut transform = Transform::new(mft);
        transform.start()?;
        Ok(Self {
            transform,
            rate,
            channels,
            frames: 0,
        })
    }

    fn time(&self, frames: u64) -> i64 {
        (frames * 10_000_000 / u64::from(self.rate.max(1))) as i64
    }

    /// Encodes interleaved 16-bit PCM and returns the AAC packets ready so far.
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<Encoded>, Error> {
        let mut out = Vec::new();
        if pcm.is_empty() {
            return Ok(out);
        }
        let sample = filled_sample(pcm.len() * 2, |dst| {
            for (d, s) in dst.as_chunks_mut::<2>().0.iter_mut().zip(pcm) {
                *d = s.to_le_bytes();
            }
        })?;
        let frames = (pcm.len() / self.channels.max(1) as usize) as u64;
        let start = self.time(self.frames);
        self.frames += frames;
        // SAFETY: valid sample.
        unsafe {
            sample.SetSampleTime(start)?;
            sample.SetSampleDuration(self.time(self.frames) - start)?;
        }
        self.transform.push(&sample, &mut out)?;
        self.transform.pull(&mut out)?;
        Ok(out)
    }

    /// Drops whatever the encoder holds.
    pub fn flush(&mut self) {
        self.transform.flush();
        self.frames = 0;
    }
}

/// Marks a video type as BT.709 limited range, the way the compositor writes
/// program frames, so players decode the colours it meant.
///
/// # Safety
/// `kind` must be a live media type.
unsafe fn set_bt709(kind: &IMFMediaType) -> Result<(), Error> {
    unsafe {
        kind.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cv::{
        ColorMatrix, PixelBufferMut, formats::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    };
    use windows::Win32::Foundation::{E_UNEXPECTED, S_OK};

    #[test]
    fn waiting_for_an_event_gives_up_at_the_deadline() {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(20);
        let waited = poll_until(Some(deadline), || Ok(None::<u32>));
        let error = waited.expect_err("a transform that never answers must time out");
        assert_eq!(error.code(), ERROR_TIMEOUT.to_hresult());
        assert!(started.elapsed() >= Duration::from_millis(20));
    }

    #[test]
    fn a_stream_of_events_still_stops_at_the_deadline() {
        // Events that never let the caller finish (no input asked, no drain)
        // must not keep it waiting past its deadline.
        let deadline = Instant::now() + Duration::from_millis(20);
        let started = Instant::now();
        let error = loop {
            match poll_until(Some(deadline), || Ok(Some(()))) {
                Ok(_) => assert!(
                    started.elapsed() < Duration::from_secs(1),
                    "never timed out"
                ),
                Err(e) => break e,
            }
        };
        assert_eq!(error.code(), ERROR_TIMEOUT.to_hresult());
    }

    #[test]
    fn waiting_for_an_event_returns_it_when_it_comes() {
        let mut polls = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        let waited = poll_until(Some(deadline), || {
            polls += 1;
            Ok((polls == 3).then_some(7u32))
        });
        assert_eq!(waited.unwrap(), Some(7));
        assert_eq!(polls, 3);
    }

    #[test]
    fn without_a_deadline_an_empty_queue_returns_at_once() {
        let mut polls = 0;
        let waited = poll_until(None, || {
            polls += 1;
            Ok(None::<u32>)
        });
        assert_eq!(waited.unwrap(), None);
        assert_eq!(polls, 1);
    }

    #[test]
    fn error_events_and_failed_statuses_stop_the_encoder() {
        let error = MEError.0 as u32;
        let input = METransformNeedInput.0 as u32;
        assert_eq!(event_failure(error, S_OK).map(|e| e.code()), Some(E_FAIL));
        assert_eq!(
            event_failure(error, MF_E_HW_MFT_FAILED_START_STREAMING).map(|e| e.code()),
            Some(MF_E_HW_MFT_FAILED_START_STREAMING)
        );
        assert_eq!(
            event_failure(input, E_UNEXPECTED).map(|e| e.code()),
            Some(E_UNEXPECTED)
        );
        assert!(event_failure(input, S_OK).is_none());
    }

    fn settings(hevc: bool, hardware: bool) -> VideoSettings {
        VideoSettings {
            hevc,
            hardware,
            width: 320,
            height: 180,
            fps: 30,
            bitrate_bps: 800_000,
            gop: 30,
            profile: if hevc { 1 } else { 100 },
            cbr: true,
            quality: None,
            low_latency: true,
        }
    }

    /// Encodes ten frames; `None` when this machine has no such encoder.
    fn encode_ten(hevc: bool, hardware: bool) -> Option<(bool, Vec<Encoded>)> {
        let mut encoder = match VideoEncoder::new(&settings(hevc, hardware)) {
            Ok(encoder) => encoder,
            Err(e) if e.code() == MF_E_TOPO_CODEC_NOT_FOUND => return None,
            Err(e) => panic!("video encoder: {e}"),
        };
        let frame = PixelBufferMut::new(
            320,
            180,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            ColorMatrix::Bt709,
        )
        .unwrap()
        .into_shared();
        let mut out = Vec::new();
        for i in 0..10 {
            out.extend(
                encoder
                    .encode(&frame, i * 333_333, 333_333, i == 0)
                    .unwrap(),
            );
        }
        out.extend(encoder.finish().unwrap());
        Some((encoder.hardware(), out))
    }

    fn assert_keyframe_first(out: &[Encoded]) {
        let first = out.first().expect("at least one frame");
        assert!(first.keyframe);
        assert!(first.data.starts_with(&[0, 0, 0, 1]) || first.data.starts_with(&[0, 0, 1]));
        assert_eq!(first.time, 0);
        assert_eq!(out.len(), 10, "every frame comes out after the drain");
    }

    #[test]
    fn h264_first_frame_is_an_annex_b_keyframe() {
        let (hardware, out) = encode_ten(false, false).expect("software H.264 ships with Windows");
        assert!(!hardware);
        assert_keyframe_first(&out);
    }

    /// Reads H.264 SPS bits after removing emulation prevention bytes.
    struct Bits {
        data: Vec<u8>,
        pos: usize,
    }

    impl Bits {
        fn new(nal: &[u8]) -> Self {
            let mut data = Vec::with_capacity(nal.len());
            for &b in nal {
                if b == 3 && data.ends_with(&[0, 0]) {
                    continue;
                }
                data.push(b);
            }
            Self { data, pos: 0 }
        }

        fn u(&mut self, n: usize) -> u32 {
            let mut v = 0;
            for _ in 0..n {
                let bit = (self.data[self.pos / 8] >> (7 - self.pos % 8)) & 1;
                v = (v << 1) | u32::from(bit);
                self.pos += 1;
            }
            v
        }

        fn ue(&mut self) -> u32 {
            let mut zeros = 0;
            while self.u(1) == 0 {
                zeros += 1;
            }
            (1 << zeros) - 1 + self.u(zeros)
        }
    }

    /// The H.264 SPS VUI colour fields: (full range, primaries, transfer, matrix).
    fn h264_colour(stream: &[u8]) -> Option<(u32, u32, u32, u32)> {
        let start = stream
            .windows(4)
            .position(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 7)?;
        let mut b = Bits::new(&stream[start + 4..]);
        let profile = b.u(8);
        b.u(16); // constraint flags and level
        b.ue(); // seq_parameter_set_id
        if matches!(
            profile,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            if b.ue() == 3 {
                b.u(1);
            }
            b.ue();
            b.ue();
            b.u(1);
            assert_eq!(b.u(1), 0, "no scaling matrices expected");
        }
        b.ue(); // log2_max_frame_num_minus4
        match b.ue() {
            0 => {
                b.ue();
            }
            1 => {
                b.u(1);
                b.ue();
                b.ue();
                for _ in 0..b.ue() {
                    b.ue();
                }
            }
            _ => {}
        }
        b.ue(); // max_num_ref_frames
        b.u(1);
        b.ue();
        b.ue();
        if b.u(1) == 0 {
            b.u(1);
        }
        b.u(1);
        if b.u(1) == 1 {
            for _ in 0..4 {
                b.ue();
            }
        }
        if b.u(1) == 0 {
            return None; // no VUI
        }
        if b.u(1) == 1 && b.u(8) == 255 {
            b.u(32);
        }
        if b.u(1) == 1 {
            b.u(1);
        }
        if b.u(1) == 0 {
            return None; // no video signal type
        }
        b.u(3);
        let full = b.u(1);
        if b.u(1) == 0 {
            return None; // no colour description
        }
        Some((full, b.u(8), b.u(8), b.u(8)))
    }

    /// The software encoder that ships with Windows ignores these attributes,
    /// so only hardware streams carry them.
    #[test]
    fn hardware_h264_streams_say_they_are_bt709_limited_range() {
        if let Some((_, out)) = encode_ten(false, true) {
            assert_eq!(h264_colour(&out[0].data), Some((0, 1, 1, 1)));
        }
    }

    /// On a PC with two GPUs the encoder must be the one on the adapter that
    /// draws the frames; the filter must also leave out other adapters.
    #[test]
    fn hardware_encoders_are_found_on_the_adapter_the_gpu_uses() {
        startup().unwrap();
        let (input, output) = (
            type_info(MFMediaType_Video, MFVideoFormat_NV12),
            type_info(MFMediaType_Video, MFVideoFormat_H264),
        );
        let find = |adapter| {
            enumerate(
                MFT_CATEGORY_VIDEO_ENCODER,
                enum_flags(true),
                &input,
                &output,
                adapter,
            )
        };
        let Some(adapter) = crate::d3d::shared().and_then(|gpu| gpu.adapter()) else {
            return;
        };
        if find(None).unwrap().is_empty() {
            return; // no hardware encoder on this machine
        }
        assert!(!find(Some(adapter)).unwrap().is_empty());
        assert!(
            find(Some(adapter ^ 0x5A5A_0000_0000))
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[test]
    fn hardware_encoders_report_themselves_and_keep_every_frame() {
        for hevc in [false, true] {
            if let Some((_, out)) = encode_ten(hevc, true) {
                assert_keyframe_first(&out);
            }
        }
    }

    #[test]
    fn hardware_encoders_take_gpu_frames_without_a_readback() {
        let Some(gpu) = crate::d3d::shared().filter(|gpu| gpu.nv12_frames()) else {
            eprintln!("skipped: no NV12 render targets on this device");
            return;
        };
        let mut encoder = match VideoEncoder::with_gpu(&settings(false, true), Some(gpu.clone())) {
            Ok(encoder) if encoder.gpu_input() => encoder,
            _ => {
                eprintln!("skipped: no hardware encoder that takes Direct3D 11 surfaces");
                return;
            }
        };
        let cpu = PixelBufferMut::new(
            320,
            180,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            ColorMatrix::Bt709,
        )
        .unwrap()
        .into_shared();
        let (mut targets, mut pool) = (None, crate::d3d::FramePool::default());
        let mut frames = Vec::new();
        let mut out = Vec::new();
        for i in 0..10 {
            // Odd frames come from the CPU and are uploaded.
            let frame = if i % 2 == 0 {
                let color = 0x102030 * (i as u32 + 1);
                let frame = gpu
                    .render_frame(&mut targets, color, &[], (320, 180), false, true, &mut pool)
                    .unwrap();
                frames.push(frame.clone());
                frame
            } else {
                cpu.clone()
            };
            out.extend(
                encoder
                    .encode(&frame, i * 333_333, 333_333, i == 0)
                    .unwrap(),
            );
        }
        out.extend(encoder.finish().unwrap());
        assert_keyframe_first(&out);
        assert!(
            frames.iter().all(|frame| !frame.has_cpu_copy()),
            "no frame was read back"
        );
    }

    #[test]
    fn gpu_frames_of_another_size_are_scaled_without_a_readback() {
        let Some(gpu) = crate::d3d::shared().filter(|gpu| gpu.nv12_frames()) else {
            eprintln!("skipped: no NV12 render targets on this device");
            return;
        };
        let mut encoder = match VideoEncoder::with_gpu(&settings(false, true), Some(gpu.clone())) {
            Ok(encoder) if encoder.gpu_input() => encoder,
            _ => {
                eprintln!("skipped: no hardware encoder that takes Direct3D 11 surfaces");
                return;
            }
        };
        let (mut targets, mut pool) = (None, crate::d3d::FramePool::default());
        let mut frames = Vec::new();
        let mut out = Vec::new();
        for i in 0..10 {
            // Larger and smaller than the encoder's 320x180.
            let size = if i % 2 == 0 { (1280, 720) } else { (160, 90) };
            let frame = gpu
                .render_frame(
                    &mut targets,
                    0x102030 * (i as u32 + 1),
                    &[],
                    size,
                    false,
                    true,
                    &mut pool,
                )
                .unwrap();
            frames.push(frame.clone());
            out.extend(
                encoder
                    .encode(&frame, i * 333_333, 333_333, i == 0)
                    .unwrap(),
            );
        }
        out.extend(encoder.finish().unwrap());
        assert_keyframe_first(&out);
        assert_eq!(out.len(), 10);
        assert!(
            frames.iter().all(|frame| !frame.has_cpu_copy()),
            "no frame was read back"
        );
    }

    #[test]
    fn forced_keyframes_land_on_the_frame_that_asked() {
        for hevc in [false, true] {
            let mut s = settings(hevc, true);
            s.gop = 300;
            let Ok(mut encoder) = VideoEncoder::new(&s) else {
                continue;
            };
            let frame = PixelBufferMut::new(
                320,
                180,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                ColorMatrix::Bt709,
            )
            .unwrap()
            .into_shared();
            let mut out = Vec::new();
            for i in 0..40i64 {
                out.extend(
                    encoder
                        .encode(&frame, i * 333_333, 333_333, matches!(i, 0 | 12 | 25))
                        .unwrap(),
                );
            }
            out.extend(encoder.finish().unwrap());
            let keys: Vec<i64> = out
                .iter()
                .filter(|e| e.keyframe)
                .map(|e| e.time / 333_333)
                .collect();
            assert_eq!(
                keys,
                [0, 12, 25],
                "hevc={hevc} hardware={}",
                encoder.hardware()
            );
        }
    }

    #[test]
    fn hevc_first_frame_carries_vps_sps_pps() {
        let Some((_, out)) = encode_ten(true, false) else {
            return; // The HEVC extension is not installed.
        };
        assert_keyframe_first(&out);
        let first = &out[0].data;
        let types: Vec<u8> = first
            .windows(4)
            .filter(|w| w[..3] == [0, 0, 1])
            .map(|w| (w[3] >> 1) & 0x3F)
            .collect();
        for kind in [32, 33, 34] {
            assert!(types.contains(&kind), "NAL type {kind} in {types:?}");
        }
    }

    #[test]
    fn aac_returns_packets_for_a_second_of_silence() {
        let mut encoder = AacTransform::new(48_000, 2, 128_000).expect("AAC encoder");
        let mut packets = 0;
        for _ in 0..47 {
            packets += encoder.encode(&[0i16; 2048]).unwrap().len();
        }
        assert!(packets >= 40, "{packets}");
    }
}
