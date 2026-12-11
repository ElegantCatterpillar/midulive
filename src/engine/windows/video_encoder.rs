//! Video encoder over the Media Foundation H.264 / HEVC transforms (hardware
//! when there is one, else software).
//!
//! A worker thread owns the transform: `encode_at` only queues the frame, so
//! the render loop never waits for the encoder. Output (Annex B) becomes FLV
//! packets: a sequence header (avcC / hvcC) whenever the parameter sets
//! change, then frames with length-prefixed NAL units.

use crate::config::{EncoderKind, H264Profile, RateControl};
use crate::engine::flv;
use crate::engine::flv::MediaPacket;
use crate::engine::sys::PixelBuffer;
use crate::i18n::tr;
use anyhow::{Result, anyhow, bail};
use platform::mf::{self, Encoded, VideoSettings};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

#[derive(Clone, Debug)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub rate_control: RateControl,
    /// `true` when live (low latency); `false` when recording locally.
    pub real_time: bool,
    /// Constant quality (0.0..=1.0); replaces CBR/ABR when set.
    pub quality: Option<f32>,
}

pub type PacketSink = Box<dyn Fn(MediaPacket) + Send + Sync>;

/// What a keyframe is needed for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyframeNeed {
    Now,
    Recovery,
}

/// Asks for a keyframe on a track (`None`: all of them).
pub type KeyframeRequester = Arc<dyn Fn(Option<u8>, KeyframeNeed) + Send + Sync>;

/// Canvas tick of a frame.
#[derive(Clone, Copy, Debug)]
pub struct FrameTick {
    pub index: u64,
    pub fps: u32,
    pub align: u64,
}

/// A recovery request only brings the keyframe forward if the next GOP would
/// take longer than this (long keyframe intervals).
const RECOVERY_MAX_WAIT_SEC: u64 = 3;
/// No previous GOP.
const NO_GOP: u64 = u64::MAX;

/// When each keyframe goes. The qualities of one connection share it: the
/// first encoder that reaches a tick decides for all of them. Otherwise a
/// request that arrives while a tick is being encoded (from a destination's
/// thread) would land on that tick in some qualities and on the next in others.
pub struct KeyframeClock(Mutex<ClockState>);

struct ClockState {
    now: bool,
    recovery: bool,
    /// GOP (tick / ticks per GOP) of the last scheduled keyframe.
    last_gop: u64,
    last_key_tick: u64,
    /// Last decided tick and whether it carried a keyframe.
    decided: Option<(u64, bool)>,
}

impl KeyframeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(ClockState {
            now: true,
            recovery: false,
            last_gop: NO_GOP,
            last_key_tick: NO_GOP,
            decided: None,
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ClockState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn request(&self, need: KeyframeNeed) {
        let mut state = self.state();
        match need {
            KeyframeNeed::Now => state.now = true,
            KeyframeNeed::Recovery => state.recovery = true,
        }
    }

    /// Does this tick carry a keyframe? At the start of each GOP, when one was
    /// asked for right away, or when a recovery would wait too long for the next GOP.
    fn decide(&self, tick: FrameTick, keyframe_sec: u32) -> bool {
        let mut state = self.state();
        if let Some((index, keyframe)) = state.decided
            && index == tick.index
        {
            return keyframe;
        }
        if !tick.index.is_multiple_of(tick.align.max(1)) {
            return false;
        }
        let fps = u64::from(tick.fps.max(1));
        let gop_ticks = (fps * u64::from(keyframe_sec.max(1))).max(1);
        let gop = tick.index / gop_ticks;
        let scheduled = std::mem::replace(&mut state.last_gop, gop) != gop;
        let now = std::mem::take(&mut state.now);
        let recovery = state.recovery && {
            let max_wait = RECOVERY_MAX_WAIT_SEC * fps;
            let until_next = gop_ticks - tick.index % gop_ticks;
            let last = state.last_key_tick;
            until_next > max_wait && (last == NO_GOP || tick.index.saturating_sub(last) >= max_wait)
        };
        let keyframe = scheduled || now || recovery;
        if keyframe {
            state.recovery = false;
            state.last_key_tick = tick.index;
        }
        state.decided = Some((tick.index, keyframe));
        keyframe
    }
}

/// Failed frames in a row before the encoder is rebuilt.
const REBUILD_AFTER: u32 = 3;

/// When a failing encoder is rebuilt. The first rebuild keeps the settings;
/// if that one fails too, later ones use the software encoder. Each rebuild
/// waits for twice as many failures as the one before, so an encoder that
/// cannot be fixed is not recreated on every frame.
#[derive(Default)]
struct Recovery {
    /// Failed frames since the last success or rebuild.
    failures: u32,
    /// Rebuilds since the last frame that encoded.
    rebuilds: u32,
}

impl Recovery {
    fn succeeded(&mut self) {
        *self = Self::default();
    }

    /// Counts a failed frame; `true` when the encoder should be rebuilt now.
    fn failed(&mut self) -> bool {
        self.failures += 1;
        if self.failures < REBUILD_AFTER << self.rebuilds.min(5) {
            return false;
        }
        self.failures = 0;
        self.rebuilds += 1;
        true
    }

    /// Whether this rebuild should skip the hardware encoder.
    fn software(&self) -> bool {
        self.rebuilds > 1
    }
}

enum Job {
    Frame {
        frame: PixelBuffer,
        pts_ms: u64,
        duration_ms: u64,
        keyframe: bool,
    },
}

struct Counters {
    encoded: AtomicU64,
    failed: AtomicU64,
}

pub struct VideoEncoder {
    jobs: Mutex<Option<SyncSender<Job>>>,
    worker: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
    keyframes: Arc<KeyframeClock>,
    keyframe_sec: u32,
    bitrate_kbps: AtomicU32,
    /// Bitrate the worker applies before its next frame; 0 = none. Kept out
    /// of the job queue so a change never waits behind queued frames.
    pending_kbps: Arc<AtomicU32>,
    hardware: bool,
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, (cfg.width, cfg.height), sink)
    }

    pub fn new_track(
        cfg: &VideoEncoderConfig,
        track: u8,
        input_size: (u32, u32),
        sink: PacketSink,
    ) -> Result<Self> {
        Self::new_in_group(cfg, track, input_size, sink, KeyframeClock::new())
    }

    pub fn new_in_group(
        cfg: &VideoEncoderConfig,
        track: u8,
        _input_size: (u32, u32),
        sink: PacketSink,
        keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        let settings = settings(cfg);
        let counters = Arc::new(Counters {
            encoded: AtomicU64::new(0),
            failed: AtomicU64::new(0),
        });
        let (jobs, rx) = sync_channel::<Job>(2);
        let (ready_tx, ready_rx) = sync_channel::<std::result::Result<bool, String>>(1);
        let worker_counters = counters.clone();
        let pending_kbps = Arc::new(AtomicU32::new(0));
        let worker_pending = pending_kbps.clone();
        let worker = std::thread::Builder::new()
            .name("midulive-mf-encode".into())
            .spawn(move || {
                let mut encoder =
                    match mf::VideoEncoder::with_gpu(&settings, platform::d3d::shared()) {
                        Ok(encoder) => {
                            let _ = ready_tx.send(Ok(encoder.hardware()));
                            encoder
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e.to_string()));
                            return;
                        }
                    };
                let mut out = Output {
                    sink,
                    track,
                    hevc: settings.hevc,
                    config: Vec::new(),
                };
                let mut recovery = Recovery::default();
                // The next frame must be a keyframe: the encoder was rebuilt,
                // or the keyframe asked for was lost.
                let mut owe_keyframe = false;
                for job in rx {
                    match job {
                        Job::Frame {
                            frame,
                            pts_ms,
                            duration_ms,
                            keyframe,
                        } => {
                            let kbps = worker_pending.swap(0, Ordering::Relaxed);
                            if kbps != 0 && !encoder.set_bitrate(kbps.saturating_mul(1000)) {
                                log::debug!("The video encoder kept its bitrate");
                            }
                            let (time, duration) =
                                (pts_ms as i64 * 10_000, duration_ms.max(1) as i64 * 10_000);
                            let keyframe = keyframe || std::mem::take(&mut owe_keyframe);
                            match encoder.encode(&frame, time, duration, keyframe) {
                                Ok(units) => {
                                    worker_counters.encoded.fetch_add(1, Ordering::Relaxed);
                                    recovery.succeeded();
                                    out.emit(units);
                                }
                                Err(e) => {
                                    let failed =
                                        worker_counters.failed.fetch_add(1, Ordering::Relaxed) + 1;
                                    if failed.is_power_of_two() {
                                        log::warn!("Video encode failed ({failed} so far): {e}");
                                    }
                                    // Otherwise the stream waits a whole GOP to recover.
                                    owe_keyframe = keyframe;
                                    if recovery.failed()
                                        && let Some(fresh) = rebuild(&settings, recovery.software())
                                    {
                                        encoder = fresh;
                                        owe_keyframe = true;
                                    }
                                }
                            }
                        }
                    }
                }
                match encoder.finish() {
                    Ok(units) => out.emit(units),
                    Err(e) => log::debug!("Video drain failed: {e}"),
                }
            })
            .map_err(|e| anyhow!("{e}"))?;
        let hardware = match ready_rx.recv() {
            Ok(Ok(hardware)) => hardware,
            Ok(Err(e)) => {
                let _ = worker.join();
                bail!(
                    "{}: {e}",
                    tr(
                        "No se pudo crear el codificador de video",
                        "Could not create the video encoder"
                    )
                );
            }
            Err(_) => {
                let _ = worker.join();
                bail!(
                    "{}",
                    tr(
                        "No se pudo crear el codificador de video",
                        "Could not create the video encoder"
                    )
                );
            }
        };
        Ok(Self {
            jobs: Mutex::new(Some(jobs)),
            worker: Some(worker),
            counters,
            keyframes,
            keyframe_sec: cfg.keyframe_sec,
            bitrate_kbps: AtomicU32::new(cfg.bitrate_kbps),
            pending_kbps,
            hardware,
        })
    }

    pub fn hardware(&self) -> Option<bool> {
        Some(self.hardware)
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    pub fn set_bitrate(&self, kbps: u32) -> bool {
        if kbps == 0 {
            return false;
        }
        if self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            return false;
        }
        // A worker that already exited would never apply it.
        if self.worker.as_ref().is_none_or(|w| w.is_finished()) {
            return false;
        }
        self.pending_kbps.store(kbps, Ordering::Relaxed);
        self.bitrate_kbps.store(kbps, Ordering::Relaxed);
        true
    }

    pub fn request(&self, need: KeyframeNeed) {
        self.keyframes.request(need);
    }

    /// Queues a frame. `false` when it was dropped (encoder busy or gone).
    pub fn encode_at(
        &self,
        frame: &PixelBuffer,
        pts_ms: u64,
        duration_ms: u64,
        tick: FrameTick,
    ) -> bool {
        let keyframe = self.keyframes.decide(tick, self.keyframe_sec);
        let sent = self.send(Job::Frame {
            frame: frame.clone(),
            pts_ms,
            duration_ms,
            keyframe,
        });
        if !sent {
            self.counters.failed.fetch_add(1, Ordering::Relaxed);
            if keyframe {
                self.keyframes.request(KeyframeNeed::Now);
            }
        }
        sent
    }

    pub fn frames_encoded(&self) -> u64 {
        self.counters.encoded.load(Ordering::Relaxed)
    }

    pub fn frames_failed(&self) -> u64 {
        self.counters.failed.load(Ordering::Relaxed)
    }

    /// Never blocks: a full queue drops the frame.
    fn send(&self, job: Job) -> bool {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(jobs) = jobs.as_ref() else {
            return false;
        };
        match jobs.try_send(job) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        }
    }
}

impl Drop for VideoEncoder {
    /// Waits for the worker, which drains the encoder into the sink.
    fn drop(&mut self) {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// A new encoder for one that keeps failing; `software` skips the hardware one.
fn rebuild(settings: &VideoSettings, software: bool) -> Option<mf::VideoEncoder> {
    let mut settings = settings.clone();
    settings.hardware &= !software;
    match mf::VideoEncoder::with_gpu(&settings, platform::d3d::shared()) {
        Ok(encoder) => {
            let kind = if encoder.hardware() {
                "hardware"
            } else {
                "software"
            };
            log::warn!("Video encoder rebuilt ({kind})");
            Some(encoder)
        }
        Err(e) => {
            log::warn!("Could not rebuild the video encoder: {e}");
            None
        }
    }
}

fn settings(cfg: &VideoEncoderConfig) -> VideoSettings {
    let fps = cfg.fps.max(1);
    let hevc = cfg.kind.is_hevc();
    VideoSettings {
        hevc,
        hardware: cfg.kind != EncoderKind::H264Software,
        width: cfg.width & !1,
        height: cfg.height & !1,
        fps,
        bitrate_bps: cfg.bitrate_kbps.max(1).saturating_mul(1000),
        // Keyframes are asked for by `KeyframeClock` on canvas ticks. The
        // encoder only adds one if a second more passes without any (e.g. the
        // canvas stops composing): with its own count, each quality would put
        // it on a different frame.
        gop: fps.saturating_mul(cfg.keyframe_sec.max(1) + 1),
        profile: match cfg.profile {
            _ if hevc => 1, // Main 4:2:0 8-bit.
            H264Profile::Baseline => 66,
            H264Profile::Main => 77,
            H264Profile::High => 100,
        },
        cbr: cfg.rate_control == RateControl::Cbr,
        quality: cfg
            .quality
            .map(|q| (q.clamp(0.0, 1.0) * 100.0).round() as u32),
        low_latency: cfg.real_time,
    }
}

/// Turns encoder output into FLV packets.
struct Output {
    sink: PacketSink,
    track: u8,
    hevc: bool,
    /// Last decoder configuration record sent (avcC or hvcC).
    config: Vec<u8>,
}

impl Output {
    fn emit(&mut self, units: Vec<Encoded>) {
        for unit in units {
            let ts_ms = (unit.time.max(0) / 10_000) as u32;
            let Some(frame) = AnnexB::parse(&unit.data, self.hevc) else {
                continue;
            };
            if let Some(config) = frame.config.filter(|config| *config != self.config) {
                let mut header = flv::video_sequence_header_track(&config, self.hevc, self.track);
                header.ts_ms = ts_ms;
                (self.sink)(header);
                self.config = config;
            }
            if self.config.is_empty() || frame.body.is_empty() {
                continue;
            }
            let keyframe = frame.keyframe || unit.keyframe;
            let body = frame.body;
            if let Some(packet) = flv::video_frame_track(
                body.len(),
                keyframe,
                ts_ms,
                0,
                self.hevc,
                self.track,
                |out| {
                    out.extend_from_slice(&body);
                    true
                },
            ) {
                (self.sink)(packet);
            }
        }
    }
}

/// One access unit converted from Annex B.
#[derive(Debug, PartialEq)]
struct AnnexB {
    /// Decoder configuration record (avcC or hvcC), when the unit carries the
    /// parameter sets.
    config: Option<Vec<u8>>,
    /// NAL units with 4-byte big-endian lengths (no parameter sets or AUD).
    body: Vec<u8>,
    keyframe: bool,
}

impl AnnexB {
    fn parse(data: &[u8], hevc: bool) -> Option<Self> {
        let (mut vps, mut sps, mut pps, mut body, mut keyframe) =
            (None, None, None, Vec::new(), false);
        for nal in nal_units(data) {
            let kind = if hevc {
                nal_kind_hevc(nal)?
            } else {
                Kind::from_h264(nal[0] & 0x1F)
            };
            match kind {
                Kind::Vps => vps = Some(nal),
                Kind::Sps => sps = Some(nal),
                Kind::Pps => pps = Some(nal),
                Kind::Delimiter => {}
                Kind::Slice { key } => {
                    keyframe |= key;
                    body.extend_from_slice(&u32::try_from(nal.len()).ok()?.to_be_bytes());
                    body.extend_from_slice(nal);
                }
            }
        }
        let config = match (hevc, vps, sps, pps) {
            (false, _, Some(sps), Some(pps)) => avcc(sps, pps),
            (true, Some(vps), Some(sps), Some(pps)) => hvcc(vps, sps, pps),
            _ => None,
        };
        Some(Self {
            config,
            body,
            keyframe,
        })
    }
}

enum Kind {
    Vps,
    Sps,
    Pps,
    Delimiter,
    Slice { key: bool },
}

impl Kind {
    fn from_h264(kind: u8) -> Self {
        match kind {
            7 => Kind::Sps,
            8 => Kind::Pps,
            9 => Kind::Delimiter,
            kind => Kind::Slice { key: kind == 5 },
        }
    }
}

fn nal_kind_hevc(nal: &[u8]) -> Option<Kind> {
    if nal.len() < 2 {
        return None;
    }
    Some(match (nal[0] >> 1) & 0x3F {
        32 => Kind::Vps,
        33 => Kind::Sps,
        34 => Kind::Pps,
        35 => Kind::Delimiter,
        kind => Kind::Slice {
            key: (16..=23).contains(&kind),
        },
    })
}

/// `AVCDecoderConfigurationRecord`.
fn avcc(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 {
        return None;
    }
    let mut record = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    record.extend_from_slice(&u16::try_from(sps.len()).ok()?.to_be_bytes());
    record.extend_from_slice(sps);
    record.push(1);
    record.extend_from_slice(&u16::try_from(pps.len()).ok()?.to_be_bytes());
    record.extend_from_slice(pps);
    Some(record)
}

/// `HEVCDecoderConfigurationRecord` (ISO/IEC 14496-15), with the profile,
/// level, chroma format and bit depths read from the SPS.
fn hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let info = SpsInfo::parse(sps)?;
    let mut record = vec![1];
    record.extend_from_slice(&info.profile_tier_level);
    record.extend_from_slice(&[
        0xF0,
        0x00, // min_spatial_segmentation_idc = 0
        0xFC, // parallelismType = 0
        0xFC | info.chroma_format,
        0xF8 | info.luma_depth_minus8,
        0xF8 | info.chroma_depth_minus8,
        0x00,
        0x00, // avgFrameRate unknown
        (info.sub_layers << 3) | (u8::from(info.temporal_nesting) << 2) | 3,
        3, // numOfArrays
    ]);
    for (kind, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        record.push(0x80 | kind); // array_completeness = 1
        record.extend_from_slice(&[0, 1]);
        record.extend_from_slice(&u16::try_from(nal.len()).ok()?.to_be_bytes());
        record.extend_from_slice(nal);
    }
    Some(record)
}

/// What the hvcC record needs from an HEVC SPS.
#[derive(Debug, PartialEq)]
struct SpsInfo {
    /// general_profile_space .. general_level_idc (12 bytes).
    profile_tier_level: [u8; 12],
    sub_layers: u8,
    temporal_nesting: bool,
    chroma_format: u8,
    luma_depth_minus8: u8,
    chroma_depth_minus8: u8,
}

impl SpsInfo {
    fn parse(nal: &[u8]) -> Option<Self> {
        let rbsp = unescape(nal.get(2..)?);
        let mut bits = Bits::new(&rbsp);
        bits.read(4)?; // sps_video_parameter_set_id
        let max_sub_layers_minus1 = bits.read(3)? as u8;
        let temporal_nesting = bits.read(1)? == 1;
        let mut profile_tier_level = [0u8; 12];
        for byte in &mut profile_tier_level {
            *byte = bits.read(8)? as u8;
        }
        let mut present = Vec::new();
        for _ in 0..max_sub_layers_minus1 {
            present.push((bits.read(1)? == 1, bits.read(1)? == 1));
        }
        if max_sub_layers_minus1 > 0 {
            for _ in max_sub_layers_minus1..8 {
                bits.read(2)?;
            }
        }
        for (profile, level) in present {
            if profile {
                bits.skip(88)?;
            }
            if level {
                bits.skip(8)?;
            }
        }
        bits.ue()?; // sps_seq_parameter_set_id
        let chroma_format = bits.ue()?;
        if chroma_format == 3 {
            bits.read(1)?;
        }
        bits.ue()?; // pic_width_in_luma_samples
        bits.ue()?; // pic_height_in_luma_samples
        if bits.read(1)? == 1 {
            for _ in 0..4 {
                bits.ue()?; // conformance window offsets
            }
        }
        let luma_depth_minus8 = bits.ue()?;
        let chroma_depth_minus8 = bits.ue()?;
        Some(Self {
            profile_tier_level,
            sub_layers: max_sub_layers_minus1 + 1,
            temporal_nesting,
            chroma_format: u8::try_from(chroma_format).ok().filter(|c| *c <= 3)?,
            luma_depth_minus8: u8::try_from(luma_depth_minus8).ok().filter(|d| *d <= 7)?,
            chroma_depth_minus8: u8::try_from(chroma_depth_minus8).ok().filter(|d| *d <= 7)?,
        })
    }
}

/// Removes emulation prevention bytes (`00 00 03` -> `00 00`).
fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &byte in data {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// Big-endian bit reader with Exp-Golomb codes.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn read(&mut self, n: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..n {
            let byte = *self.data.get(self.at / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.at % 8)) & 1);
            self.at += 1;
        }
        Some(value)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.at += n;
        (self.at <= self.data.len() * 8).then_some(())
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.read(zeros)?)
    }
}

/// NAL units of an Annex B stream (start codes of 3 or 4 bytes), never empty.
fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&next| {
            let mut end = next - 3;
            while end > 0 && data[end - 1] == 0 {
                end -= 1;
            }
            end
        })
        .chain(std::iter::once(data.len()))
        .collect();
    starts
        .into_iter()
        .zip(ends)
        .filter_map(move |(s, e)| data.get(s..e))
        .filter(|nal| !nal.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::sys::ColorMatrix;
    use platform::cv::{PixelBufferMut, formats::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};

    /// Failures in a row until the next rebuild, and whether it is software.
    fn next_rebuild(recovery: &mut Recovery) -> (u32, bool) {
        let mut failures = 1;
        while !recovery.failed() {
            failures += 1;
        }
        (failures, recovery.software())
    }

    #[test]
    fn a_failing_encoder_is_rebuilt_then_falls_back_to_software() {
        let mut recovery = Recovery::default();
        assert_eq!(next_rebuild(&mut recovery), (REBUILD_AFTER, false));
        assert_eq!(next_rebuild(&mut recovery), (REBUILD_AFTER * 2, true));
        assert_eq!(next_rebuild(&mut recovery), (REBUILD_AFTER * 4, true));
    }

    #[test]
    fn a_frame_that_encodes_forgets_earlier_failures() {
        let mut recovery = Recovery::default();
        next_rebuild(&mut recovery);
        for _ in 1..REBUILD_AFTER {
            assert!(!recovery.failed());
        }
        recovery.succeeded();
        assert_eq!(next_rebuild(&mut recovery), (REBUILD_AFTER, false));
    }

    #[test]
    fn annex_b_becomes_avcc_with_a_decoder_record() {
        let sps = [0x67, 0x64, 0x00, 0x1F, 0xAC];
        let pps = [0x68, 0xEE, 0x3C];
        let idr = [0x65, 0x88, 0x84, 0x00, 0x00];
        let mut data = vec![0, 0, 0, 1, 0x09, 0xF0];
        for nal in [&sps[..], &pps, &idr] {
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(nal);
        }
        let unit = AnnexB::parse(&data, false).unwrap();
        assert!(unit.keyframe);
        assert_eq!(
            unit.config.unwrap(),
            [
                &[1, 0x64, 0x00, 0x1F, 0xFF, 0xE1, 0, 5][..],
                &sps,
                &[1, 0, 3],
                &pps
            ]
            .concat()
        );
        // Trailing zeros belong to the NAL (they are not followed by a start code).
        assert_eq!(unit.body, [&[0, 0, 0, 5][..], &idr].concat());
    }

    #[test]
    fn inter_frames_have_no_record_and_are_not_keyframes() {
        let unit = AnnexB::parse(&[0, 0, 1, 0x41, 0x9A, 0, 0, 1, 0x41, 0x9B], false).unwrap();
        assert!(!unit.keyframe);
        assert_eq!(unit.config, None);
        assert_eq!(unit.body, [0, 0, 0, 2, 0x41, 0x9A, 0, 0, 0, 2, 0x41, 0x9B]);
    }

    #[test]
    fn qualities_sharing_a_clock_put_keyframes_on_the_same_tick() {
        let clock = KeyframeClock::new();
        let tick = |index| FrameTick {
            index,
            fps: 30,
            align: 1,
        };
        // The first tick of each GOP carries one, for every quality.
        assert!(clock.decide(tick(0), 2) && clock.decide(tick(0), 2));
        assert!(!clock.decide(tick(1), 2));
        // A request after the first quality decided tick 1 waits for tick 2 in all of them.
        clock.request(KeyframeNeed::Now);
        assert!(!clock.decide(tick(1), 2));
        assert!(clock.decide(tick(2), 2) && clock.decide(tick(2), 2));
        assert!(!clock.decide(tick(3), 2));
        assert!(clock.decide(tick(60), 2), "the next GOP starts at 2 s");
        // A recovery waits for the next GOP when it is close.
        clock.request(KeyframeNeed::Recovery);
        assert!(!clock.decide(tick(61), 2));
    }

    #[test]
    fn keyframe_intervals_above_ten_seconds_are_kept() {
        let clock = KeyframeClock::new();
        let tick = |index| FrameTick {
            index,
            fps: 30,
            align: 1,
        };
        assert!(clock.decide(tick(0), 20));
        assert!(!clock.decide(tick(300), 20), "no keyframe at 10 s");
        assert!(clock.decide(tick(600), 20), "the next GOP starts at 20 s");
    }

    fn config() -> VideoEncoderConfig {
        VideoEncoderConfig {
            width: 320,
            height: 180,
            fps: 30,
            bitrate_kbps: 800,
            keyframe_sec: 2,
            kind: EncoderKind::H264Software,
            profile: H264Profile::High,
            rate_control: RateControl::Cbr,
            real_time: true,
            quality: None,
        }
    }

    /// Encodes ten frames and returns the packets, or `None` when this
    /// machine has no such encoder.
    fn encode_ten(kind: EncoderKind) -> Option<(Option<bool>, Vec<MediaPacket>)> {
        let packets = Arc::new(Mutex::new(Vec::new()));
        let sink_packets = packets.clone();
        let cfg = VideoEncoderConfig { kind, ..config() };
        let encoder = VideoEncoder::new(
            &cfg,
            Box::new(move |p| sink_packets.lock().unwrap().push(p)),
        )
        .ok()?;
        let frame = PixelBufferMut::new(
            320,
            180,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            ColorMatrix::Bt709,
        )
        .unwrap()
        .into_shared();
        let tick = FrameTick {
            index: 0,
            fps: 30,
            align: 1,
        };
        for i in 0..10u64 {
            while !encoder.encode_at(&frame, 1000 + i * 33, 33, tick) {
                std::thread::yield_now();
            }
        }
        let hardware = encoder.hardware();
        drop(encoder);
        let packets = std::mem::take(&mut *packets.lock().unwrap());
        Some((hardware, packets))
    }

    fn assert_header_then_keyframe(packets: &[MediaPacket]) {
        assert!(packets[0].header, "first packet is the sequence header");
        assert!(packets[1].keyframe && !packets[1].header);
        assert_eq!(packets[1].ts_ms, 1000);
        assert!(packets.len() >= 11, "{}", packets.len());
    }

    #[test]
    fn encoder_sends_a_header_then_a_keyframe_and_drains_on_drop() {
        let (hardware, packets) = encode_ten(EncoderKind::H264Software).expect("software H.264");
        assert_eq!(hardware, Some(false));
        assert_header_then_keyframe(&packets);
    }

    #[test]
    fn hevc_sends_an_hvcc_header_then_a_keyframe() {
        let Some((_, packets)) = encode_ten(EncoderKind::HevcHardware) else {
            return; // Neither a hardware HEVC encoder nor the HEVC extension.
        };
        assert_header_then_keyframe(&packets);
        // Enhanced RTMP: FourCC `hvc1` right after the first byte.
        assert_eq!(&packets[0].data[1..5], b"hvc1");
        assert_eq!(&packets[1].data[1..5], b"hvc1");
    }

    #[test]
    fn hvcc_reads_profile_level_and_format_from_the_sps() {
        // SPS of a 320x180 Main 4:2:0 8-bit stream (level 2.1), as encoded by MF.
        let sps = [
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x3F, 0xA0, 0x0A, 0x08, 0x02, 0xD1, 0x65, 0x95, 0x9A, 0x49, 0x32,
            0xBC, 0x04, 0x04, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0x78, 0x20,
        ];
        let info = SpsInfo::parse(&sps).unwrap();
        assert_eq!(
            info,
            SpsInfo {
                profile_tier_level: [0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x3F],
                sub_layers: 1,
                temporal_nesting: true,
                chroma_format: 1,
                luma_depth_minus8: 0,
                chroma_depth_minus8: 0,
            }
        );
        let record = hvcc(&[0x40, 0x01, 0x0C], &sps, &[0x44, 0x01, 0xC1]).unwrap();
        assert_eq!(
            &record[..13],
            &[1, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x3F]
        );
        assert_eq!(record[16], 0xFD, "4:2:0");
        assert_eq!(
            record[21], 0x0F,
            "one temporal layer, nested, 4-byte lengths"
        );
        assert_eq!(record[22], 3);
        assert_eq!(&record[23..28], &[0xA0, 0, 1, 0, 3]);
    }

    #[test]
    fn hevc_idr_is_a_keyframe_and_parameter_sets_leave_the_body() {
        let mut data = Vec::new();
        for nal in [
            &[0x46u8, 0x01, 0x50][..],
            &[0x40, 0x01, 0x0C],
            &[0x26, 0x01, 0xAF],
        ] {
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(nal);
        }
        let unit = AnnexB::parse(&data, true).unwrap();
        assert!(unit.keyframe);
        assert_eq!(unit.config, None, "no SPS/PPS, no record");
        assert_eq!(unit.body, [0, 0, 0, 3, 0x26, 0x01, 0xAF]);
    }
}
