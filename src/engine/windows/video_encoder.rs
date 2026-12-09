//! Video encoder over the Media Foundation H.264 transform.
//!
//! A worker thread owns the transform: `encode_at` only queues the frame, so
//! the render loop never waits for the encoder. Output (Annex B) becomes FLV
//! packets: an AVC sequence header whenever SPS/PPS change, then AVCC frames.
//! TODO(windows): hardware (async) MFT and HEVC.

use crate::config::{EncoderKind, H264Profile, RateControl};
use crate::engine::flv;
use crate::engine::flv::MediaPacket;
use crate::engine::sys::PixelBuffer;
use crate::i18n::tr;
use anyhow::{Result, anyhow, bail};
use platform::mf::{Encoded, H264Encoder, H264Settings};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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

/// Keyframe schedule shared by the qualities of one connection.
pub struct KeyframeClock {
    _private: (),
}

impl KeyframeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { _private: () })
    }
}

enum Job {
    Frame {
        frame: PixelBuffer,
        pts_ms: u64,
        duration_ms: u64,
        keyframe: bool,
    },
    Bitrate(u32),
}

struct Counters {
    encoded: AtomicU64,
    failed: AtomicU64,
}

pub struct VideoEncoder {
    jobs: Mutex<Option<SyncSender<Job>>>,
    worker: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
    keyframe_pending: AtomicBool,
    bitrate_kbps: AtomicU32,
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
        _keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        if cfg.kind == EncoderKind::HevcHardware {
            bail!(
                "{}",
                tr(
                    "HEVC aún no está disponible en Windows; usa H.264",
                    "HEVC is not available on Windows yet; use H.264"
                )
            );
        }
        let settings = settings(cfg);
        let counters = Arc::new(Counters {
            encoded: AtomicU64::new(0),
            failed: AtomicU64::new(0),
        });
        let (jobs, rx) = sync_channel::<Job>(2);
        let (ready_tx, ready_rx) = sync_channel::<std::result::Result<(), String>>(1);
        let worker_counters = counters.clone();
        let worker = std::thread::Builder::new()
            .name("midulive-mf-encode".into())
            .spawn(move || {
                let mut encoder = match H264Encoder::new(&settings) {
                    Ok(encoder) => {
                        let _ = ready_tx.send(Ok(()));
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
                    avcc: Vec::new(),
                };
                for job in rx {
                    match job {
                        Job::Frame {
                            frame,
                            pts_ms,
                            duration_ms,
                            keyframe,
                        } => {
                            let (time, duration) =
                                (pts_ms as i64 * 10_000, duration_ms.max(1) as i64 * 10_000);
                            match encoder.encode(&frame, time, duration, keyframe) {
                                Ok(units) => {
                                    worker_counters.encoded.fetch_add(1, Ordering::Relaxed);
                                    out.emit(units);
                                }
                                Err(e) => {
                                    let failed =
                                        worker_counters.failed.fetch_add(1, Ordering::Relaxed) + 1;
                                    if failed.is_power_of_two() {
                                        log::warn!("H.264 encode failed ({failed} so far): {e}");
                                    }
                                }
                            }
                        }
                        Job::Bitrate(kbps) => {
                            if !encoder.set_bitrate(kbps.saturating_mul(1000)) {
                                log::debug!("The H.264 encoder kept its bitrate");
                            }
                        }
                    }
                }
                match encoder.finish() {
                    Ok(units) => out.emit(units),
                    Err(e) => log::debug!("H.264 drain failed: {e}"),
                }
            })
            .map_err(|e| anyhow!("{e}"))?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = worker.join();
                bail!(
                    "{}: {e}",
                    tr(
                        "No se pudo crear el codificador H.264",
                        "Could not create the H.264 encoder"
                    )
                );
            }
            Err(_) => {
                let _ = worker.join();
                bail!(
                    "{}",
                    tr(
                        "No se pudo crear el codificador H.264",
                        "Could not create the H.264 encoder"
                    )
                );
            }
        }
        Ok(Self {
            jobs: Mutex::new(Some(jobs)),
            worker: Some(worker),
            counters,
            keyframe_pending: AtomicBool::new(true),
            bitrate_kbps: AtomicU32::new(cfg.bitrate_kbps),
        })
    }

    /// Software for now: the hardware transforms are asynchronous.
    pub fn hardware(&self) -> Option<bool> {
        Some(false)
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    pub fn set_bitrate(&self, kbps: u32) -> bool {
        if kbps == 0 {
            return false;
        }
        let sent = self.send(Job::Bitrate(kbps), true);
        if sent {
            self.bitrate_kbps.store(kbps, Ordering::Relaxed);
        }
        sent
    }

    pub fn request(&self, _need: KeyframeNeed) {
        self.keyframe_pending.store(true, Ordering::Relaxed);
    }

    /// Queues a frame. `false` when it was dropped (encoder busy or gone).
    pub fn encode_at(
        &self,
        frame: &PixelBuffer,
        pts_ms: u64,
        duration_ms: u64,
        _tick: FrameTick,
    ) -> bool {
        let keyframe = self.keyframe_pending.swap(false, Ordering::Relaxed);
        let sent = self.send(
            Job::Frame {
                frame: frame.clone(),
                pts_ms,
                duration_ms,
                keyframe,
            },
            false,
        );
        if !sent {
            self.counters.failed.fetch_add(1, Ordering::Relaxed);
            if keyframe {
                self.keyframe_pending.store(true, Ordering::Relaxed);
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

    fn send(&self, job: Job, wait: bool) -> bool {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(jobs) = jobs.as_ref() else {
            return false;
        };
        if wait {
            return jobs.send(job).is_ok();
        }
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

fn settings(cfg: &VideoEncoderConfig) -> H264Settings {
    let fps = cfg.fps.max(1);
    H264Settings {
        width: cfg.width & !1,
        height: cfg.height & !1,
        fps,
        bitrate_bps: cfg.bitrate_kbps.max(1).saturating_mul(1000),
        gop: fps.saturating_mul(cfg.keyframe_sec.max(1)),
        profile: match cfg.profile {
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
    /// Last sequence header sent.
    avcc: Vec<u8>,
}

impl Output {
    fn emit(&mut self, units: Vec<Encoded>) {
        for unit in units {
            let ts_ms = (unit.time.max(0) / 10_000) as u32;
            let Some(frame) = AnnexB::parse(&unit.data) else {
                continue;
            };
            if let Some(avcc) = frame.avcc.filter(|avcc| *avcc != self.avcc) {
                let mut header = flv::video_sequence_header_track(&avcc, false, self.track);
                header.ts_ms = ts_ms;
                (self.sink)(header);
                self.avcc = avcc;
            }
            if self.avcc.is_empty() || frame.body.is_empty() {
                continue;
            }
            let keyframe = frame.keyframe || unit.keyframe;
            let body = frame.body;
            if let Some(packet) =
                flv::video_frame_track(body.len(), keyframe, ts_ms, 0, false, self.track, |out| {
                    out.extend_from_slice(&body);
                    true
                })
            {
                (self.sink)(packet);
            }
        }
    }
}

/// One access unit converted from Annex B.
#[derive(Debug, PartialEq)]
struct AnnexB {
    /// `AVCDecoderConfigurationRecord`, when the unit carries SPS and PPS.
    avcc: Option<Vec<u8>>,
    /// NAL units with 4-byte big-endian lengths (no SPS, PPS or AUD).
    body: Vec<u8>,
    keyframe: bool,
}

impl AnnexB {
    fn parse(data: &[u8]) -> Option<Self> {
        let (mut sps, mut pps, mut body, mut keyframe) = (None, None, Vec::new(), false);
        for nal in nal_units(data) {
            match nal[0] & 0x1F {
                7 => sps = Some(nal),
                8 => pps = Some(nal),
                9 => {}
                kind => {
                    keyframe |= kind == 5;
                    body.extend_from_slice(&u32::try_from(nal.len()).ok()?.to_be_bytes());
                    body.extend_from_slice(nal);
                }
            }
        }
        let avcc = match (sps, pps) {
            (Some(sps), Some(pps)) if sps.len() >= 4 => {
                let mut record = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
                record.extend_from_slice(&u16::try_from(sps.len()).ok()?.to_be_bytes());
                record.extend_from_slice(sps);
                record.push(1);
                record.extend_from_slice(&u16::try_from(pps.len()).ok()?.to_be_bytes());
                record.extend_from_slice(pps);
                Some(record)
            }
            _ => None,
        };
        Some(Self {
            avcc,
            body,
            keyframe,
        })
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
        let unit = AnnexB::parse(&data).unwrap();
        assert!(unit.keyframe);
        assert_eq!(
            unit.avcc.unwrap(),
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
        let unit = AnnexB::parse(&[0, 0, 1, 0x41, 0x9A, 0, 0, 1, 0x41, 0x9B]).unwrap();
        assert!(!unit.keyframe);
        assert_eq!(unit.avcc, None);
        assert_eq!(unit.body, [0, 0, 0, 2, 0x41, 0x9A, 0, 0, 0, 2, 0x41, 0x9B]);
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

    #[test]
    fn encoder_sends_a_header_then_a_keyframe_and_drains_on_drop() {
        let packets = Arc::new(Mutex::new(Vec::new()));
        let sink_packets = packets.clone();
        let encoder = VideoEncoder::new(
            &config(),
            Box::new(move |p| sink_packets.lock().unwrap().push(p)),
        )
        .unwrap();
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
        drop(encoder);
        let packets = packets.lock().unwrap();
        assert!(packets[0].header, "first packet is the sequence header");
        assert!(packets[1].keyframe && !packets[1].header);
        assert_eq!(packets[1].ts_ms, 1000);
        assert!(packets.len() >= 11, "{}", packets.len());
    }

    #[test]
    fn hevc_reports_a_clear_error() {
        let cfg = VideoEncoderConfig {
            kind: EncoderKind::HevcHardware,
            ..config()
        };
        assert!(VideoEncoder::new(&cfg, Box::new(|_| {})).is_err());
    }
}
