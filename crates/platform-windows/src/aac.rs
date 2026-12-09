//! AAC-LC encoder. Not available on Windows yet: `new` always fails, so the
//! audio mixer reports the error instead of sending audio.
//! TODO(windows): Media Foundation AAC encoder (MFT).

/// Returned when no encoder exists on this system (`kAudio_UnimplementedError`).
pub const UNIMPLEMENTED: i32 = -4;

pub struct AacEncoder {
    _private: (),
}

impl AacEncoder {
    pub fn new(
        _sample_rate: u32,
        _output_rate: u32,
        _channels: u32,
        _frames_per_packet: u32,
        _bitrate_bps: u32,
    ) -> Result<Self, i32> {
        Err(UNIMPLEMENTED)
    }

    pub fn leading_frames(&self) -> u32 {
        0
    }

    pub fn encode(&mut self, _pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        Err(UNIMPLEMENTED)
    }

    pub fn reset(&mut self) {}
}
