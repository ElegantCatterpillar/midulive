//! Person segmentation with Windows ML.
//!
//! The model is MediaPipe's landscape selfie segmenter (Apache 2.0), converted
//! to ONNX and built into the binary. It takes a 256×144 RGB image and returns,
//! per pixel, the probability that it shows a person.

use windows::AI::MachineLearning::{
    LearningModel, LearningModelBinding, LearningModelDevice, LearningModelDeviceKind,
    LearningModelSession, TensorFloat,
};
use windows::Storage::Streams::{
    DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference,
};
use windows::core::{HSTRING, Interface, Result};

const MODEL: &[u8] = include_bytes!("../models/selfie_segmenter_landscape.onnx");
const INPUT: &str = "input_1";
const OUTPUT: &str = "segment_back";

/// Width of the image the model takes.
pub const WIDTH: usize = 256;
/// Height of the image the model takes.
pub const HEIGHT: usize = 144;

/// Where the model runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Device {
    Cpu,
    Gpu,
}

/// A loaded person segmentation model.
pub struct PersonSegmenter {
    session: LearningModelSession,
    device: Device,
    mask: Vec<f32>,
}

impl PersonSegmenter {
    /// Loads the model on `device`.
    pub fn new(device: Device) -> Result<Self> {
        let model = LearningModel::LoadFromStream(&model_stream()?)?;
        let kind = match device {
            Device::Cpu => LearningModelDeviceKind::Cpu,
            Device::Gpu => LearningModelDeviceKind::DirectXHighPerformance,
        };
        let session = LearningModelSession::CreateFromModelOnDevice(
            &model,
            &LearningModelDevice::Create(kind)?,
        )?;
        Ok(Self {
            session,
            device,
            mask: vec![0.0; WIDTH * HEIGHT],
        })
    }

    pub fn device(&self) -> Device {
        self.device
    }

    /// Segments one image: `rgb` holds `WIDTH × HEIGHT` pixels, row by row,
    /// as red, green and blue from 0 to 1. Returns the person probability of
    /// each pixel, from 0 to 1, in the same order.
    pub fn segment(&mut self, rgb: &[f32]) -> Result<&[f32]> {
        assert_eq!(
            rgb.len(),
            WIDTH * HEIGHT * 3,
            "the image must be {WIDTH}×{HEIGHT} RGB"
        );
        let shape = [1i64, HEIGHT as i64, WIDTH as i64, 3];
        let input = TensorFloat::CreateFromShapeArrayAndDataArray(&shape, rgb)?;
        let binding = LearningModelBinding::CreateFromSession(&self.session)?;
        binding.Bind(&HSTRING::from(INPUT), &input)?;
        let result = self.session.Evaluate(&binding, &HSTRING::new())?;
        let output: TensorFloat = result.Outputs()?.Lookup(&HSTRING::from(OUTPUT))?.cast()?;
        let values = output.GetAsVectorView()?;
        let read = values.GetMany(0, &mut self.mask)? as usize;
        if read != self.mask.len() {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_UNEXPECTED,
                format!("the model returned {read} values"),
            ));
        }
        Ok(&self.mask)
    }
}

/// The built-in model as a stream Windows ML can read.
fn model_stream() -> Result<RandomAccessStreamReference> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(MODEL)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    RandomAccessStreamReference::CreateFromStream(&stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A gray image with a skin-colored head and shoulders in the middle.
    fn portrait() -> Vec<f32> {
        let mut rgb = Vec::with_capacity(WIDTH * HEIGHT * 3);
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let (dx, dy) = (x as f32 - 128.0, y as f32);
                let head = (dx / 28.0).powi(2) + ((dy - 50.0) / 36.0).powi(2) < 1.0;
                let body = dy > 82.0 && dx.abs() < 20.0 + (dy - 82.0) * 1.2;
                let pixel = if head {
                    [0.86, 0.64, 0.52]
                } else if body {
                    [0.15, 0.2, 0.45]
                } else {
                    [0.55, 0.55, 0.55]
                };
                rgb.extend_from_slice(&pixel);
            }
        }
        rgb
    }

    fn check(device: Device) {
        let mut segmenter = match PersonSegmenter::new(device) {
            Ok(s) => s,
            Err(e) if device == Device::Gpu => {
                eprintln!("no DirectX device for Windows ML: {e}");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let image = portrait();
        segmenter.segment(&image).unwrap();
        let runs = 20;
        let start = Instant::now();
        for _ in 0..runs {
            segmenter.segment(&image).unwrap();
        }
        let per_frame = start.elapsed() / runs;
        let mask = segmenter.segment(&image).unwrap();
        assert_eq!(mask.len(), WIDTH * HEIGHT);
        assert!(mask.iter().all(|p| (0.0..=1.0).contains(p)));
        eprintln!("{device:?}: {per_frame:?} per frame");
        assert!(mask[50 * WIDTH + 128] > 0.5, "the head is a person");
        assert!(mask[5 * WIDTH + 5] < 0.5, "the corner is background");
    }

    #[test]
    fn segments_on_the_cpu() {
        check(Device::Cpu);
    }

    #[test]
    fn segments_on_the_gpu() {
        check(Device::Gpu);
    }
}
