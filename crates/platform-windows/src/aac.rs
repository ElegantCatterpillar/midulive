//! AAC-LC encoder over the Media Foundation AAC transform.
//!
//! Takes interleaved float PCM in blocks of `frames_per_packet` frames and
//! returns at most one raw AAC packet per call, like the macOS encoder.

use crate::mf::AacTransform;
use std::collections::VecDeque;

/// Returned when no encoder exists on this system (`kAudio_UnimplementedError`).
pub const UNIMPLEMENTED: i32 = -4;

pub struct AacEncoder {
    transform: AacTransform,
    channels: usize,
    resampler: Option<Resampler>,
    pcm: Vec<i16>,
    queue: VecDeque<Vec<u8>>,
    current: Vec<u8>,
}

// SAFETY: the transform lives in the process-wide multithreaded apartment
// (see `mf::startup`) and is only used through `&mut self`, one thread at a time.
unsafe impl Send for AacEncoder {}

impl AacEncoder {
    pub fn new(
        sample_rate: u32,
        output_rate: u32,
        channels: u32,
        _frames_per_packet: u32,
        bitrate_bps: u32,
    ) -> Result<Self, i32> {
        let transform = AacTransform::new(output_rate, channels, bitrate_bps).map_err(|e| {
            log::warn!("AAC encoder unavailable: {e}");
            e.code().0
        })?;
        let resampler = (sample_rate != output_rate)
            .then(|| Resampler::new(sample_rate, output_rate, channels as usize));
        Ok(Self {
            transform,
            channels: channels.max(1) as usize,
            resampler,
            pcm: Vec::new(),
            queue: VecDeque::new(),
            current: Vec::new(),
        })
    }

    /// Frames the encoder holds before its first packet comes out.
    pub fn leading_frames(&self) -> u32 {
        0
    }

    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        self.pcm.clear();
        match &mut self.resampler {
            Some(resampler) => resampler.process(pcm, &mut self.pcm),
            None => self.pcm.extend(pcm.iter().map(|&s| to_i16(s))),
        }
        self.pcm
            .truncate(self.pcm.len() / self.channels * self.channels);
        let packets = self.transform.encode(&self.pcm).map_err(|e| e.code().0)?;
        self.queue.extend(
            packets
                .into_iter()
                .map(|p| p.data)
                .filter(|d| !d.is_empty()),
        );
        Ok(match self.queue.pop_front() {
            Some(packet) => {
                self.current = packet;
                Some(&self.current)
            }
            None => None,
        })
    }

    pub fn reset(&mut self) {
        self.transform.flush();
        self.queue.clear();
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
    }
}

fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
}

/// Linear resampler that keeps its position between blocks.
struct Resampler {
    step: f64,
    channels: usize,
    /// Position of the next output frame, counted from the last input frame of
    /// the previous block (which `last` holds).
    position: f64,
    last: Vec<f32>,
}

impl Resampler {
    fn new(input_rate: u32, output_rate: u32, channels: usize) -> Self {
        Self {
            step: f64::from(input_rate) / f64::from(output_rate),
            channels,
            position: 1.0,
            last: vec![0.0; channels],
        }
    }

    fn reset(&mut self) {
        self.position = 1.0;
        self.last.fill(0.0);
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<i16>) {
        let ch = self.channels;
        let frames = input.len() / ch;
        // Frame `i` of the extended block: 0 is `last`, 1.. are the input frames.
        let frame = |i: usize, c: usize| {
            if i == 0 {
                self.last[c]
            } else {
                input[(i - 1) * ch + c]
            }
        };
        while self.position <= frames as f64 {
            let i = self.position.floor() as usize;
            let t = (self.position - i as f64) as f32;
            for c in 0..ch {
                let a = frame(i, c);
                let b = if i < frames { frame(i + 1, c) } else { a };
                out.push(to_i16(a + (b - a) * t));
            }
            self.position += self.step;
        }
        self.position -= frames as f64;
        if frames > 0 {
            self.last
                .copy_from_slice(&input[(frames - 1) * ch..frames * ch]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_keeps_the_output_rate_over_many_blocks() {
        let mut resampler = Resampler::new(48_000, 44_100, 2);
        let mut out = Vec::new();
        for _ in 0..47 {
            resampler.process(&[0.5; 2048], &mut out);
        }
        let frames = out.len() / 2;
        assert!(frames.abs_diff(1024 * 47 * 441 / 480) <= 2, "{frames}");
        assert!(out.iter().all(|&s| (0..=to_i16(0.5)).contains(&s)));
        assert_eq!(out.last(), Some(&to_i16(0.5)));
    }

    #[test]
    fn encoder_returns_one_packet_per_block_in_steady_state() {
        let mut encoder = AacEncoder::new(48_000, 48_000, 2, 1024, 128_000).expect("encoder");
        let mut packets = 0;
        for _ in 0..60 {
            if encoder.encode(&[0.1; 2048]).unwrap().is_some() {
                packets += 1;
            }
        }
        assert!(packets >= 57, "{packets}");
    }
}
