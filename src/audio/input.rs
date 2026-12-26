//! Microphones. All platform differences are handled by cpal.
//!
//! The audio callback mixes what the microphone hears down to mono and puts it, with the time it
//! was captured, into a lock-free ring. Everything else (resampling, encoding, sending) happens
//! on the thread that reads the ring, which the callback wakes.

use super::output::{buffer_size, name_of, Failure};
use super::unique_labels;
use crate::time::now_us;
use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample};
use rtrb::{Consumer, Producer, RingBuffer};
use std::any::Any;
use std::thread::Thread;

/// Two seconds at 48 kHz: far more than the reading thread ever falls behind.
const RING_SAMPLES: usize = 96_000;
const RING_MARKS: usize = 1024;
/// A block captured this much earlier or later than the samples before it imply follows a gap:
/// lost audio, or a sound system that restarted. Far above the jitter of callback times.
const DISCONTINUITY_US: u64 = 5_000;

#[derive(Clone, Debug, PartialEq)]
pub struct InputInfo {
    pub device: String,
    pub sample_rate: u32,
    pub channels: u16,
}

/// A running microphone. Dropping it stops recording.
pub struct OpenInput {
    pub info: InputInfo,
    _stream: Box<dyn Any>,
    failure: Failure,
}

impl OpenInput {
    pub fn new(info: InputInfo, stream: Box<dyn Any>, failure: Failure) -> Self {
        Self { info, _stream: stream, failure }
    }

    pub fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap().clone()
    }
}

pub trait InputBackend: Send + Sync {
    fn devices(&self) -> Result<Vec<String>>;
    /// `None` chooses with [`preferred_microphone`].
    fn open(&self, device: Option<&str>, writer: MicWriter) -> Result<OpenInput>;
}

pub fn system() -> std::sync::Arc<dyn InputBackend> {
    std::sync::Arc::new(Cpal)
}

/// The microphone to use when the user has not chosen one: the computer's own, if it has one.
/// Otherwise `None`, the system default.
///
/// Recording from a Bluetooth headset switches it to its call mode, which plays everything in
/// telephone quality, and macOS likes to make a connected headset the default.
pub fn preferred_microphone(devices: &[String]) -> Option<String> {
    let built_in = |name: &&String| {
        name.starts_with("Built-in")
            || (name.ends_with("Microphone")
                && (name.starts_with("MacBook") || name.starts_with("iMac")))
    };
    devices.iter().find(built_in).cloned()
}

// ---- Ring ------------------------------------------------------------------------------------

/// Where a block of samples starts, and when it was captured.
#[derive(Clone, Copy)]
struct Mark {
    start: u64,
    capture_us: u64,
}

/// `wake` is unparked whenever audio is written.
pub fn microphone_ring(wake: Option<Thread>) -> (MicWriter, MicReader) {
    let (samples_in, samples_out) = RingBuffer::new(RING_SAMPLES);
    let (marks_in, marks_out) = RingBuffer::new(RING_MARKS);
    let writer = MicWriter { samples: samples_in, marks: marks_in, position: 0, wake };
    let reader = MicReader { samples: samples_out, marks: marks_out, position: 0, mark: None };
    (writer, reader)
}

/// Audio-callback side of the ring.
pub struct MicWriter {
    samples: Producer<f32>,
    marks: Producer<Mark>,
    position: u64,
    wake: Option<Thread>,
}

impl MicWriter {
    /// Takes interleaved frames of `channels`, the first of them captured at `capture_us`.
    /// Returns false, dropping the whole block, if the reader has fallen behind.
    pub fn write<T: Sample>(&mut self, data: &[T], channels: usize, capture_us: u64) -> bool
    where
        f32: FromSample<T>,
    {
        let channels = channels.max(1);
        let frames = data.len() / channels;
        if frames == 0 || self.marks.slots() == 0 {
            return false;
        }
        let Ok(chunk) = self.samples.write_chunk_uninit(frames) else { return false };
        let _ = self.marks.push(Mark { start: self.position, capture_us });
        let scale = 1.0 / channels as f32;
        chunk.fill_from_iter(
            data.chunks_exact(channels)
                .map(|f| f.iter().map(|s| f32::from_sample(*s)).sum::<f32>() * scale),
        );
        self.position += frames as u64;
        if let Some(thread) = &self.wake {
            thread.unpark();
        }
        true
    }
}

/// Reading side of the ring.
pub struct MicReader {
    samples: Consumer<f32>,
    marks: Consumer<Mark>,
    position: u64,
    /// Latest mark at or before `position`.
    mark: Option<Mark>,
}

impl MicReader {
    /// Appends what is available to `out` and returns when its first sample was captured.
    /// Stops before a block that was not captured right after the one before it, so that every
    /// read is one stretch of sound: call again for the rest.
    pub fn read(&mut self, out: &mut Vec<f32>, sample_rate: u32) -> Option<u64> {
        let available = self.samples.slots();
        if available == 0 {
            return None;
        }
        let rate = sample_rate.max(1) as u64;
        let time_at =
            |m: Mark, position: u64| m.capture_us + (position - m.start) * 1_000_000 / rate;
        while let Ok(mark) = self.marks.peek() {
            if mark.start > self.position {
                break;
            }
            self.mark = Some(*mark);
            let _ = self.marks.pop();
        }
        let capture_us = self.mark.map(|m| time_at(m, self.position));
        let mut end = self.position + available as u64;
        while let Ok(&next) = self.marks.peek() {
            if next.start >= end {
                break;
            }
            let expected = self.mark.map(|m| time_at(m, next.start));
            if expected.is_some_and(|e| e.abs_diff(next.capture_us) > DISCONTINUITY_US) {
                end = next.start;
                break;
            }
            self.mark = Some(next);
            let _ = self.marks.pop();
        }
        let chunk = self.samples.read_chunk((end - self.position) as usize).ok()?;
        let (a, b) = chunk.as_slices();
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        chunk.commit_all();
        self.position = end;
        capture_us
    }
}

// ---- cpal --------------------------------------------------------------------------------------

struct Cpal;

fn named_devices() -> Result<Vec<(String, cpal::Device)>> {
    let devices: Vec<_> = cpal::default_host().input_devices()?.collect();
    Ok(unique_labels(devices.iter().map(name_of)).into_iter().zip(devices).collect())
}

impl InputBackend for Cpal {
    fn devices(&self) -> Result<Vec<String>> {
        Ok(named_devices()?.into_iter().map(|d| d.0).collect())
    }

    fn open(&self, name: Option<&str>, writer: MicWriter) -> Result<OpenInput> {
        let devices = named_devices()?;
        let name = name.map(str::to_owned).or_else(|| {
            preferred_microphone(&devices.iter().map(|d| d.0.clone()).collect::<Vec<_>>())
        });
        let device = match name {
            Some(name) => devices
                .into_iter()
                .find(|d| d.0 == name)
                .map(|d| d.1)
                .with_context(|| format!("Microphone '{name}' is not available"))?,
            None => {
                cpal::default_host().default_input_device().context("There is no microphone")?
            }
        };
        let supported = device.default_input_config()?;
        let mut config = supported.config();
        config.buffer_size = buffer_size(supported.buffer_size(), None);
        let failure = Failure::default();
        let stream = match supported.sample_format() {
            SampleFormat::F32 => start::<f32>(&device, config, writer, failure.clone()),
            SampleFormat::I16 => start::<i16>(&device, config, writer, failure.clone()),
            SampleFormat::I32 => start::<i32>(&device, config, writer, failure.clone()),
            SampleFormat::U16 => start::<u16>(&device, config, writer, failure.clone()),
            SampleFormat::U8 => start::<u8>(&device, config, writer, failure.clone()),
            other => anyhow::bail!("Sample format {other} is not supported"),
        }?;
        let info = InputInfo {
            device: name_of(&device),
            sample_rate: supported.sample_rate(),
            channels: supported.channels(),
        };
        Ok(OpenInput::new(info, Box::new(stream), failure))
    }
}

fn start<T: SizedSample>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut writer: MicWriter,
    failure: Failure,
) -> Result<cpal::Stream>
where
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let stream = device.build_input_stream(
        config,
        move |data: &[T], info: &cpal::InputCallbackInfo| {
            let t = info.timestamp();
            let age = t.callback.duration_since(t.capture);
            writer.write(data, channels, now_us().saturating_sub(age.as_micros() as u64));
        },
        move |error| match error.kind() {
            ErrorKind::Xrun => {}
            ErrorKind::RealtimeDenied => {
                log::warn!("Microphone thread has normal priority: {error}")
            }
            _ => *failure.lock().unwrap() = Some(error.to_string()),
        },
        None,
    )?;
    stream.play()?;
    Ok(stream)
}
