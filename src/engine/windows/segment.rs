//! Background removal. Not available on Windows yet: the output slot never
//! receives a masked frame.
//! TODO(windows): person segmentation (Windows ML or an ONNX model).

use crate::engine::capture::{FrameSlot, MaskedSlot};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub struct Segmenter {
    pub output: Arc<MaskedSlot>,
    /// "Fast" quality (less CPU) instead of "balanced".
    pub fast: bool,
}

impl Segmenter {
    pub fn start(_input: Arc<FrameSlot>, fast: bool, _active: Arc<AtomicBool>) -> Self {
        Self { output: Arc::new(MaskedSlot::default()), fast }
    }
}
