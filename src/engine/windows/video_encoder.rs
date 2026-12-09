//! Video encoder. Not available on Windows yet: creating one fails, so
//! streaming and recording report the error instead of starting.
//! TODO(windows): Media Foundation H.264 / HEVC encoder (hardware MFT).

use crate::config::{EncoderKind, H264Profile, RateControl};
use crate::engine::flv::MediaPacket;
use crate::engine::sys::PixelBuffer;
use crate::i18n::tr;
use anyhow::{Result, bail};
use std::sync::Arc;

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

pub struct VideoEncoder {
    _private: (),
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, (cfg.width, cfg.height), sink)
    }

    pub fn new_track(cfg: &VideoEncoderConfig, track: u8, input_size: (u32, u32), sink: PacketSink) -> Result<Self> {
        Self::new_in_group(cfg, track, input_size, sink, KeyframeClock::new())
    }

    pub fn new_in_group(
        _cfg: &VideoEncoderConfig,
        _track: u8,
        _input_size: (u32, u32),
        _sink: PacketSink,
        _keyframes: Arc<KeyframeClock>,
    ) -> Result<Self> {
        bail!("{}", tr("El codificador de vídeo aún no está disponible en Windows", "The video encoder is not available on Windows yet"))
    }

    pub fn hardware(&self) -> Option<bool> {
        None
    }

    pub fn bitrate_kbps(&self) -> u32 {
        0
    }

    pub fn set_bitrate(&self, _kbps: u32) -> bool {
        false
    }

    pub fn request(&self, _need: KeyframeNeed) {}

    pub fn encode_at(&self, _frame: &PixelBuffer, _pts_ms: u64, _duration_ms: u64, _tick: FrameTick) -> bool {
        false
    }

    pub fn frames_encoded(&self) -> u64 {
        0
    }

    pub fn frames_failed(&self) -> u64 {
        0
    }
}
