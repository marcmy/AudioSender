//! Opening output devices. All platform differences are handled by cpal.

use super::playout::{playout, Playout, PlayoutShared, RingWriter};
use super::unique_labels;
use crate::time::now_us;
use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, ErrorKind, FromSample, SampleFormat, SizedSample, SupportedBufferSize};
use std::any::Any;
use std::sync::{Arc, Mutex};

/// Frames per callback requested when the user has no preference: 2.7 ms at 48 kHz. Windows
/// ignores this and uses the driver's period, usually 10 ms.
const PREFERRED_FRAMES: u32 = 128;

#[derive(Clone, Debug, PartialEq)]
pub struct OutputInfo {
    pub device: String,
    pub sample_rate: u32,
    pub channels: u16,
}

/// Set by the device when the stream has to be opened again.
pub type Failure = Arc<Mutex<Option<String>>>;

/// A running output stream. Dropping it stops playback.
pub struct OpenOutput {
    pub info: OutputInfo,
    _stream: Box<dyn Any>,
    failure: Failure,
}

impl OpenOutput {
    pub fn new(info: OutputInfo, stream: Box<dyn Any>, failure: Failure) -> Self {
        Self { info, _stream: stream, failure }
    }

    pub fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap().clone()
    }
}

pub trait OutputBackend: Send + Sync {
    fn devices(&self) -> Result<Vec<String>>;
    /// `None` uses the system default.
    fn open(
        &self,
        device: Option<&str>,
        buffer_frames: Option<u32>,
        shared: Arc<PlayoutShared>,
    ) -> Result<(RingWriter, OpenOutput)>;
}

pub fn system() -> Arc<dyn OutputBackend> {
    Arc::new(Cpal)
}

struct Cpal;

pub(crate) fn name_of(device: &cpal::Device) -> String {
    device.description().map_or_else(|_| "Unknown".into(), |d| d.name().to_owned())
}

fn named_devices() -> Result<Vec<(String, cpal::Device)>> {
    let devices: Vec<_> = cpal::default_host().output_devices()?.collect();
    Ok(unique_labels(devices.iter().map(name_of)).into_iter().zip(devices).collect())
}

/// Chooses a buffer size the device accepts.
pub(crate) fn buffer_size(supported: &SupportedBufferSize, wanted: Option<u32>) -> BufferSize {
    let frames = wanted.unwrap_or(PREFERRED_FRAMES);
    match *supported {
        SupportedBufferSize::Range { min, max } if min <= max => {
            BufferSize::Fixed(frames.clamp(min, max))
        }
        _ => BufferSize::Default,
    }
}

impl OutputBackend for Cpal {
    fn devices(&self) -> Result<Vec<String>> {
        Ok(named_devices()?.into_iter().map(|d| d.0).collect())
    }

    fn open(
        &self,
        name: Option<&str>,
        buffer_frames: Option<u32>,
        shared: Arc<PlayoutShared>,
    ) -> Result<(RingWriter, OpenOutput)> {
        let device = match name {
            Some(name) => named_devices()?
                .into_iter()
                .find(|d| d.0 == name)
                .map(|d| d.1)
                .with_context(|| format!("Output device '{name}' is not available"))?,
            None => cpal::default_host()
                .default_output_device()
                .context("There is no audio output device")?,
        };
        // The rate and channel count the device is running at. Asking for anything else would
        // make the system convert (slower) or reconfigure the device for every application.
        let supported = device.default_output_config()?;
        let mut config = supported.config();
        config.buffer_size = buffer_size(supported.buffer_size(), buffer_frames);

        let build = |config| -> Result<_> {
            let (writer, playout) = playout(shared.clone(), supported.sample_rate());
            let failure = Failure::default();
            let stream = match supported.sample_format() {
                SampleFormat::F32 => start::<f32>(&device, config, playout, failure.clone()),
                SampleFormat::I16 => start::<i16>(&device, config, playout, failure.clone()),
                SampleFormat::I32 => start::<i32>(&device, config, playout, failure.clone()),
                SampleFormat::U16 => start::<u16>(&device, config, playout, failure.clone()),
                SampleFormat::U8 => start::<u8>(&device, config, playout, failure.clone()),
                other => anyhow::bail!("Sample format {other} is not supported"),
            }?;
            Ok((writer, stream, failure))
        };
        let (writer, stream, failure) = build(config).or_else(|e| {
            log::warn!("Output refused {:?} ({e}); using its default", config.buffer_size);
            build(cpal::StreamConfig { buffer_size: BufferSize::Default, ..config })
        })?;
        let info = OutputInfo {
            device: name_of(&device),
            sample_rate: supported.sample_rate(),
            channels: supported.channels(),
        };
        Ok((writer, OpenOutput::new(info, Box::new(stream), failure)))
    }
}

fn start<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut playout: Playout,
    failure: Failure,
) -> Result<cpal::Stream> {
    let channels = config.channels as usize;
    let stream = device.build_output_stream(
        config,
        move |out: &mut [T], info: &cpal::OutputCallbackInfo| {
            let t = info.timestamp();
            let device_latency = t.playback.duration_since(t.callback);
            playout.render(out, channels, now_us(), device_latency.as_micros() as u64);
        },
        move |error| match error.kind() {
            ErrorKind::Xrun => {}
            ErrorKind::RealtimeDenied => log::warn!("Audio thread has normal priority: {error}"),
            // Includes a changed default device, which may need a different sample rate.
            _ => *failure.lock().unwrap() = Some(error.to_string()),
        },
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_request_respects_device_limits() {
        let range = SupportedBufferSize::Range { min: 256, max: 4096 };
        assert_eq!(buffer_size(&range, None), BufferSize::Fixed(256));
        assert_eq!(buffer_size(&range, Some(512)), BufferSize::Fixed(512));
        assert_eq!(buffer_size(&range, Some(9999)), BufferSize::Fixed(4096));
        assert_eq!(buffer_size(&SupportedBufferSize::Unknown, Some(64)), BufferSize::Default);
    }
}
