//! Capturing what the computer is playing.

use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;

#[cfg(windows)]
mod windows;

/// Whether this computer can be a sender.
pub const SUPPORTED: bool = cfg!(windows);

/// Outcome of one [`CaptureSource::read`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Capture {
    Audio,
    /// Nothing is playing; some systems deliver no data in that case.
    Idle,
    /// The system default moved to another device; open again to follow it.
    DeviceChanged,
}

/// An open capture stream. Created and used on the capture thread, so it need not be `Send`.
pub trait CaptureSource {
    /// Waits up to `timeout`, then passes everything available to `sink` as interleaved stereo
    /// at 48 kHz, with the time its first sample was captured, on the clock of
    /// [`now_us`](crate::time::now_us). An error means the stream is dead and must be opened
    /// again.
    fn read(&mut self, timeout: Duration, sink: &mut dyn FnMut(&[f32], u64)) -> Result<Capture>;
}

/// What an operating system must provide to act as a sender.
pub trait CaptureBackend: Send + Sync {
    /// Names of devices whose output can be captured.
    fn devices(&self) -> Result<Vec<String>>;
    /// `None` follows the system default.
    fn open(&self, device: Option<&str>) -> Result<Box<dyn CaptureSource>>;
}

#[cfg(windows)]
pub fn system() -> Arc<dyn CaptureBackend> {
    Arc::new(windows::Wasapi)
}

/// Not implemented yet. Candidates are a Core Audio process tap on macOS 14.2 and later, and a
/// PipeWire monitor stream on Linux.
#[cfg(not(windows))]
pub fn system() -> Arc<dyn CaptureBackend> {
    struct Unsupported;
    impl CaptureBackend for Unsupported {
        fn devices(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }
        fn open(&self, _device: Option<&str>) -> Result<Box<dyn CaptureSource>> {
            anyhow::bail!("Sending audio is only supported on Windows so far")
        }
    }
    Arc::new(Unsupported)
}
