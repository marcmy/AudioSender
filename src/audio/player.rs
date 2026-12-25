//! Plays one stream of packets on an output device, and keeps the device playing.
//!
//! A [`Feed`] takes the packets on the network thread: reordering, decoding and writing into the
//! receive buffer. The [`Player`] owns a thread that owns the device, opens it when audio comes,
//! replaces it whenever it fails, stalls or is changed, and releases it when audio stops so that
//! the computer can sleep. The receiver plays the stream this way, and the sender plays the
//! receivers' microphones.

use super::decoder::{DecoderStats, StreamDecoder};
use super::output::{OpenOutput, OutputBackend, OutputInfo};
use super::playout::{PlayoutShared, RingWriter};
use crate::network::protocol::AudioHeader;
use crate::time::now_us;
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(200);
const RETRY: Duration = Duration::from_secs(1);
/// Looking for a device that is not installed costs processor time, so it is done less often.
const SEARCH_RETRY: Duration = Duration::from_secs(5);
/// A device that has not asked for audio for this long is restarted.
const STALL: Duration = Duration::from_secs(2);
/// The device is released after this long without audio, so that the computer can sleep.
const IDLE_US: u64 = 60_000_000;

/// Where to play when the user has not chosen a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    SystemDefault,
    /// VB-CABLE's input, which other programs record as a microphone; nothing if not installed.
    VirtualCable,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceChoice {
    /// `None` uses the [`Fallback`].
    pub device: Option<String>,
    /// Frames per device callback. `None` chooses a small size.
    pub buffer_frames: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutputStatus {
    pub info: Option<OutputInfo>,
    /// Current problem, if any. Retried until it goes away.
    pub error: Option<String>,
}

/// VB-CABLE's playback device, which programs see as "CABLE Output" when they record.
pub fn find_virtual_cable(devices: &[String]) -> Option<String> {
    let lower = |d: &String| d.to_lowercase();
    devices
        .iter()
        .find(|d| d.starts_with("CABLE Input"))
        .or_else(|| devices.iter().find(|d| lower(d).contains("cable input")))
        .cloned()
}

struct Shared {
    stop: AtomicBool,
    choice: Mutex<DeviceChoice>,
    changed: Condvar,
    fallback: Fallback,
    /// When audio last arrived; 0 for never.
    last_audio_us: AtomicU64,
    status: Mutex<OutputStatus>,
    playout: Arc<PlayoutShared>,
}

impl Shared {
    /// Whether audio arrives, so that a device should be open.
    fn has_audio(&self) -> bool {
        let last = self.last_audio_us.load(Relaxed);
        last != 0 && now_us().saturating_sub(last) <= IDLE_US
    }

    /// Wakes the output thread. Taking its lock first means that a thread about to nap either
    /// sees what changed or gets the notification.
    fn wake(&self) {
        drop(self.choice.lock().unwrap());
        self.changed.notify_all();
    }
}

/// Owns the output thread. Dropping it closes the device.
pub struct Player {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Player {
    pub fn start(
        backend: Arc<dyn OutputBackend>,
        choice: DeviceChoice,
        fallback: Fallback,
        playout: Arc<PlayoutShared>,
    ) -> Result<(Self, Feed)> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            choice: Mutex::new(choice),
            changed: Condvar::new(),
            fallback,
            last_audio_us: AtomicU64::new(0),
            status: Mutex::default(),
            playout,
        });
        let (writer_tx, writer_rx) = channel();
        let feed =
            Feed { decoder: StreamDecoder::new()?, writers: writer_rx, shared: shared.clone() };
        let inner = shared.clone();
        let thread = thread::Builder::new()
            .name("output".into())
            .spawn(move || run(&inner, &*backend, &writer_tx))?;
        Ok((Self { shared, thread: Some(thread) }, feed))
    }

    pub fn set_device(&self, choice: DeviceChoice) {
        let mut current = self.shared.choice.lock().unwrap();
        if *current != choice {
            *current = choice;
            self.shared.changed.notify_all();
        }
    }

    pub fn status(&self) -> OutputStatus {
        self.shared.status.lock().unwrap().clone()
    }

    pub fn playout(&self) -> &PlayoutShared {
        &self.shared.playout
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        self.shared.wake();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The network side: packets in, samples into the receive buffer.
pub struct Feed {
    decoder: StreamDecoder,
    writers: mpsc::Receiver<Option<RingWriter>>,
    shared: Arc<Shared>,
}

impl Feed {
    /// Audio is about to come: opens the device early, so that none is lost while it starts.
    pub fn expect_audio(&self, now_us: u64) {
        if self.shared.last_audio_us.compare_exchange(0, now_us, Relaxed, Relaxed).is_ok() {
            self.shared.wake();
        }
    }

    /// Notes that audio arrived. Wakes the output thread if it has no device for it, so that it
    /// opens one at once rather than at its next look.
    fn on_arrival(&self, now_us: u64) {
        let before = self.shared.last_audio_us.swap(now_us, Relaxed);
        if before == 0 || now_us.saturating_sub(before) > IDLE_US {
            self.shared.wake();
        }
    }

    /// `capture_us` is when the audio was captured, on our clock, if known.
    pub fn on_audio(
        &mut self,
        header: &AudioHeader,
        payload: &[u8],
        now_us: u64,
        capture_us: Option<i64>,
    ) {
        self.on_arrival(now_us);
        self.connect();
        self.decoder.on_audio(header, payload, now_us, capture_us);
    }

    pub fn on_legacy_audio(&mut self, sequence: u32, payload: &[u8], now_us: u64) {
        self.on_arrival(now_us);
        self.connect();
        self.decoder.on_legacy_audio(sequence, payload, now_us);
    }

    /// Passes on what is ready. Call within a few milliseconds while [`Self::is_holding`].
    pub fn poll(&mut self, now_us: u64) {
        self.connect();
        self.decoder.poll(now_us);
    }

    pub fn is_holding(&self) -> bool {
        self.decoder.is_holding()
    }

    /// What follows is unrelated to what came before.
    pub fn restart(&mut self) {
        self.decoder.restart();
    }

    pub fn stats(&self) -> DecoderStats {
        self.decoder.stats()
    }

    /// Follows the output thread to a new device.
    fn connect(&mut self) {
        while let Ok(writer) = self.writers.try_recv() {
            self.decoder.set_writer(writer);
        }
    }
}

// ---- Output thread ---------------------------------------------------------------------------

struct Active {
    output: OpenOutput,
    choice: DeviceChoice,
    callbacks: u32,
    last_progress: Instant,
}

impl Active {
    /// Why the device has to be closed, and whether that is an error.
    fn problem(&mut self, shared: &Shared) -> Option<(String, bool)> {
        let callbacks = shared.playout.stats().callbacks;
        if callbacks != self.callbacks {
            self.callbacks = callbacks;
            self.last_progress = Instant::now();
        }
        if let Some(error) = self.output.failure() {
            return Some((error, true));
        }
        let stalled = self.last_progress.elapsed() > STALL;
        stalled.then(|| ("The device stopped asking for audio".to_owned(), true))
    }
}

/// The device to open, by name; `None` for the system default.
fn resolve(
    backend: &dyn OutputBackend,
    choice: &DeviceChoice,
    fallback: Fallback,
) -> Result<Option<String>> {
    match (&choice.device, fallback) {
        (Some(name), _) => Ok(Some(name.clone())),
        (None, Fallback::SystemDefault) => Ok(None),
        (None, Fallback::VirtualCable) => {
            find_virtual_cable(&backend.devices()?).map(Some).context(
                "VB-CABLE is not installed. Get it from vb-audio.com, or choose a device for the \
             microphone in Settings",
            )
        }
    }
}

fn run(shared: &Shared, backend: &dyn OutputBackend, writers: &mpsc::Sender<Option<RingWriter>>) {
    let mut active: Option<Active> = None;
    let mut next_attempt = Instant::now();

    while !shared.stop.load(Relaxed) {
        let choice = shared.choice.lock().unwrap().clone();
        let idle = !shared.has_audio();

        let close = active.as_mut().and_then(|a| {
            if a.choice != choice {
                return Some(("Settings changed".to_owned(), false));
            }
            if idle {
                return Some(("No audio for a while".to_owned(), false));
            }
            a.problem(shared)
        });
        if let Some((reason, is_error)) = close {
            log::info!("Output closed: {reason}");
            active = None;
            let _ = writers.send(None);
            let error = is_error.then_some(reason);
            *shared.status.lock().unwrap() = OutputStatus { info: None, error };
            next_attempt = Instant::now();
        }

        if active.is_none() && !idle && Instant::now() >= next_attempt {
            let opened = resolve(backend, &choice, shared.fallback).and_then(|device| {
                backend.open(device.as_deref(), choice.buffer_frames, shared.playout.clone())
            });
            match opened {
                Ok((writer, output)) => {
                    log::info!("Output opened: {:?}", output.info);
                    let _ = writers.send(Some(writer));
                    let info = Some(output.info.clone());
                    *shared.status.lock().unwrap() = OutputStatus { info, error: None };
                    active = Some(Active {
                        output,
                        choice,
                        callbacks: shared.playout.stats().callbacks,
                        last_progress: Instant::now(),
                    });
                }
                Err(e) => {
                    let error = Some(format!("{e:#}"));
                    let mut status = shared.status.lock().unwrap();
                    if status.error != error {
                        log::warn!("Output: {e:#}");
                    }
                    *status = OutputStatus { info: None, error };
                    let searching =
                        choice.device.is_none() && shared.fallback != Fallback::SystemDefault;
                    next_attempt = Instant::now() + if searching { SEARCH_RETRY } else { RETRY };
                }
            }
        }

        nap(shared, active.is_none() && Instant::now() >= next_attempt);
    }
}

/// Waits up to [`POLL`] for a change. `for_audio`: a device would be opened for audio now.
fn nap(shared: &Shared, for_audio: bool) {
    let choice = shared.choice.lock().unwrap();
    // Looked at under the lock: audio that came since the last look may have notified already.
    if shared.stop.load(Relaxed) || (for_audio && shared.has_audio()) {
        return;
    }
    let _ = shared.changed.wait_timeout(choice, POLL);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> Shared {
        Shared {
            stop: AtomicBool::new(false),
            choice: Mutex::default(),
            changed: Condvar::new(),
            fallback: Fallback::SystemDefault,
            last_audio_us: AtomicU64::new(0),
            status: Mutex::default(),
            playout: Arc::new(PlayoutShared::new(10.0, 100.0)),
        }
    }

    #[test]
    fn audio_that_came_before_the_nap_ends_it_at_once() {
        // The output thread found no audio, then audio arrived and its notification went out
        // before the thread began to wait: the notification is gone, the audio is not.
        let shared = shared();
        shared.last_audio_us.store(now_us().max(1), Relaxed);
        let start = Instant::now();
        nap(&shared, true);
        assert!(start.elapsed() < POLL / 4, "waited {:?}", start.elapsed());
    }

    #[test]
    fn without_audio_the_nap_lasts() {
        let shared = shared();
        let start = Instant::now();
        nap(&shared, true);
        assert!(start.elapsed() >= POLL * 3 / 4, "woke after {:?}", start.elapsed());
        // Playing already: arriving audio is nothing new.
        shared.last_audio_us.store(now_us().max(1), Relaxed);
        let start = Instant::now();
        nap(&shared, false);
        assert!(start.elapsed() >= POLL * 3 / 4, "woke after {:?}", start.elapsed());
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn finds_vb_cable_among_output_devices() {
        let devices =
            names(&["Speakers (Realtek(R) Audio)", "CABLE Input (VB-Audio Virtual Cable)"]);
        assert_eq!(
            find_virtual_cable(&devices).as_deref(),
            Some("CABLE Input (VB-Audio Virtual Cable)")
        );
        let devices =
            names(&["Hi-Fi Cable Input (VB-Audio Hi-Fi Cable)", "CABLE Input (VB-Audio)"]);
        assert_eq!(find_virtual_cable(&devices).as_deref(), Some("CABLE Input (VB-Audio)"));
        let devices = names(&["Speakers", "Hi-Fi Cable Input (VB-Audio Hi-Fi Cable)"]);
        assert!(find_virtual_cable(&devices).is_some());
    }

    #[test]
    fn nothing_is_found_without_vb_cable() {
        let devices = names(&["Speakers (Realtek(R) Audio)", "Headphones (Cable-free Buds)"]);
        assert_eq!(find_virtual_cable(&devices), None);
    }
}
