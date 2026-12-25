//! Sends the receiving computer's microphone back to the sender, which plays it into a virtual
//! microphone there.
//!
//! The *microphone* thread owns the input device. The audio callback wakes it with every block;
//! it converts the block to 48 kHz, encodes it and sends it straight away from the receiver's
//! own socket, so the sender needs no further firewall rule. The device is only open while the
//! user wants it and a sender that can play it is connected, so that the system shows the
//! microphone as in use only then.

use crate::audio::input::{microphone_ring, InputBackend, InputInfo, MicReader, OpenInput};
use crate::audio::packetizer::{Packetizer, PacketizerSettings, Wanted};
use crate::audio::resampler::Resampler;
use crate::audio::types::{FrameDuration, CHANNELS, SAMPLE_RATE};
use crate::network::socket::is_transient;
use crate::platform::thread::raise_priority;
use anyhow::Result;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

/// Speech needs far less than music; the two channels are identical, which Opus notices.
const ENCODING: PacketizerSettings =
    PacketizerSettings { frame: FrameDuration::Ms5, bitrate_bps: 64_000, gain: 1.0 };
const IDLE_POLL: Duration = Duration::from_millis(200);
const ACTIVE_POLL: Duration = Duration::from_millis(100);
const RETRY: Duration = Duration::from_secs(1);
/// A microphone that has delivered nothing for this long is opened again.
const STALL: Duration = Duration::from_secs(2);
/// Capture times further than this from what the samples before imply follow a gap in capture.
const GAP_US: u64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicrophoneState {
    /// Turned off in the settings.
    Off,
    /// Turned on, but not connected yet.
    Waiting,
    /// The sender cannot play a microphone: it runs an older version or has it turned off.
    Refused,
    /// Previous consent was revoked by a connection change. Toggle off and on again.
    NeedsConsent,
    Sending,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MicrophoneStatus {
    pub state: MicrophoneState,
    pub input: Option<InputInfo>,
    pub packets: u64,
    /// Current problem, if any. Retried until it goes away.
    pub error: Option<String>,
}

/// What the network thread knows about the sender.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Peer {
    pub addr: Option<SocketAddr>,
    pub accepts_microphone: bool,
    /// Sender clock minus ours, once known.
    pub clock_offset_us: Option<i64>,
}

/// The user's requested setting is not consent to every future peer. Keep the peer,
/// permission and generation together so a packet cannot race a connection change.
struct Control {
    requested: bool,
    permitted: bool,
    has_connected: bool,
    generation: u64,
    device: Option<String>,
    peer: Peer,
}

impl Control {
    fn revoke(&mut self) {
        self.permitted = false;
        self.generation = self.generation.wrapping_add(1);
    }

    fn state(&self) -> MicrophoneState {
        if !self.requested {
            return MicrophoneState::Off;
        }
        if !self.permitted {
            return MicrophoneState::NeedsConsent;
        }
        match (self.peer.addr, self.peer.accepts_microphone, self.peer.clock_offset_us) {
            (None, ..) => MicrophoneState::Waiting,
            (Some(_), false, _) => MicrophoneState::Refused,
            (Some(_), true, None) => MicrophoneState::Waiting,
            (Some(_), true, Some(_)) => MicrophoneState::Sending,
        }
    }

    fn permits(&self, addr: SocketAddr, generation: u64) -> bool {
        self.generation == generation
            && self.peer.addr == Some(addr)
            && self.state() == MicrophoneState::Sending
    }
}

struct Shared {
    stop: AtomicBool,
    control: Mutex<Control>,
    status: Mutex<MicrophoneStatus>,
    peak: AtomicU32,
    thread: Mutex<Option<Thread>>,
}

impl Shared {
    fn wake(&self) {
        if let Some(t) = &*self.thread.lock().unwrap() {
            t.unpark();
        }
    }
}

/// Lets the network thread tell the microphone whom to send to.
#[derive(Clone)]
pub struct PeerHandle(Arc<Shared>);

impl PeerHandle {
    pub fn set(&self, peer: Peer) {
        let mut control = self.0.control.lock().unwrap();
        let previous = control.peer;
        if previous.addr.is_some()
            && (previous.addr != peer.addr
                || (previous.accepts_microphone && !peer.accepts_microphone))
        {
            control.revoke();
        }
        control.has_connected |= peer.addr.is_some();
        control.peer = peer;
        drop(control);
        if previous != peer {
            self.0.wake();
        }
    }

    /// Revoke even if a new server instance has the same socket address.
    pub fn invalidate(&self) {
        let mut control = self.0.control.lock().unwrap();
        control.revoke();
        control.has_connected = true;
        control.peer = Peer::default();
        drop(control);
        self.0.wake();
    }
}

pub struct Microphone {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Microphone {
    /// `socket` is a handle to the receiver's own socket.
    pub fn start(
        socket: UdpSocket,
        backend: Arc<dyn InputBackend>,
        enabled: bool,
        device: Option<String>,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            control: Mutex::new(Control {
                requested: enabled,
                permitted: enabled, // Explicit startup request: only the first connection.
                has_connected: false,
                generation: 0,
                device,
                peer: Peer::default(),
            }),
            status: Mutex::new(MicrophoneStatus {
                state: if enabled { MicrophoneState::Waiting } else { MicrophoneState::Off },
                input: None,
                packets: 0,
                error: None,
            }),
            peak: AtomicU32::new(0),
            thread: Mutex::new(None),
        });
        let stream_id = RandomState::new().build_hasher().finish() as u32;
        let packetizer = Packetizer::microphone(stream_id, ENCODING)?;
        let inner = shared.clone();
        let thread = thread::Builder::new().name("microphone".into()).spawn(move || {
            *inner.thread.lock().unwrap() = Some(thread::current());
            Worker::new(inner, socket, backend, packetizer).run();
        })?;
        Ok(Self { shared, thread: Some(thread) })
    }

    pub fn peer(&self) -> PeerHandle {
        PeerHandle(self.shared.clone())
    }

    pub fn update(&self, enabled: bool, device: Option<String>) {
        let mut control = self.shared.control.lock().unwrap();
        let changed = control.requested != enabled || control.device != device;
        if control.requested != enabled {
            control.revoke();
            control.requested = enabled;
            // A repeated enabled setting (e.g. a volume change) cannot renew consent.
            // After the first connection, the user must enable it while connected.
            control.permitted = enabled && (control.peer.addr.is_some() || !control.has_connected);
        }
        control.device = device;
        drop(control);
        if changed {
            self.shared.wake();
        }
    }

    pub fn status(&self) -> MicrophoneStatus {
        let control = self.shared.control.lock().unwrap();
        let mut status = self.shared.status.lock().unwrap().clone();
        // The UI learns that consent was revoked immediately, even if closing a device takes time.
        let state = control.state();
        if state != MicrophoneState::Sending {
            status.state = state;
            status.error = None;
        }
        status
    }

    /// Loudest recorded sample since the last call.
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.shared.peak.swap(0, Relaxed))
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        self.shared.wake();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---- Microphone thread -----------------------------------------------------------------------

struct Active {
    input: OpenInput,
    reader: MicReader,
    device: Option<String>,
    generation: u64,
    /// `None` if the microphone already runs at 48 kHz.
    resampler: Option<Resampler>,
    /// Recorded samples not yet converted, and when the first of them was captured.
    pending: Vec<f32>,
    pending_us: u64,
    last_audio: Instant,
}

struct Worker {
    shared: Arc<Shared>,
    socket: UdpSocket,
    backend: Arc<dyn InputBackend>,
    packetizer: Packetizer,
    packetizer_generation: u64,
    active: Option<Active>,
    next_attempt: Instant,
    stereo: Vec<f32>,
    status: MicrophoneStatus,
    /// `status.error` says that sending failed, so it goes once sending works again.
    send_failed: bool,
}

impl Worker {
    fn new(
        shared: Arc<Shared>,
        socket: UdpSocket,
        backend: Arc<dyn InputBackend>,
        packetizer: Packetizer,
    ) -> Self {
        let status = shared.status.lock().unwrap().clone();
        Self {
            shared,
            socket,
            backend,
            packetizer,
            packetizer_generation: 0,
            active: None,
            next_attempt: Instant::now(),
            stereo: Vec::with_capacity(16_384),
            status,
            send_failed: false,
        }
    }

    fn run(mut self) {
        let _priority = raise_priority();
        while !self.shared.stop.load(Relaxed) {
            let (state, peer, generation, device) = {
                let control = self.shared.control.lock().unwrap();
                (control.state(), control.peer, control.generation, control.device.clone())
            };
            self.status.state = state;
            let wanted = self.status.state == MicrophoneState::Sending;

            let close = self.active.as_ref().and_then(|a| {
                if !wanted || a.generation != generation {
                    return Some((None, "Turned off or disconnected"));
                }
                if a.device != device {
                    return Some((None, "Another microphone was chosen"));
                }
                if let Some(error) = a.input.failure() {
                    return Some((Some(error), "Failed"));
                }
                let stalled = a.last_audio.elapsed() > STALL;
                stalled.then(|| (Some("The microphone stopped sending sound".into()), "Stalled"))
            });
            if let Some((error, reason)) = close {
                log::info!("Microphone closed: {reason}");
                self.active = None;
                // Sound of this capture must not start the next one, which may go elsewhere.
                self.packetizer.discard_partial();
                self.status.input = None;
                self.status.error = error;
                self.send_failed = false;
                self.next_attempt = Instant::now()
                    + if self.status.error.is_some() { RETRY } else { Duration::ZERO };
            }
            if !wanted {
                self.status.error = None;
                self.send_failed = false;
            }

            if wanted && self.active.is_none() && Instant::now() >= self.next_attempt {
                self.open(device, generation);
            }
            if let (true, Some(addr), Some(offset)) = (wanted, peer.addr, peer.clock_offset_us) {
                while self.pump(addr, offset, generation) {}
            }
            self.shared.status.lock().unwrap().clone_from(&self.status);
            thread::park_timeout(if self.active.is_some() { ACTIVE_POLL } else { IDLE_POLL });
        }
    }

    fn open(&mut self, device: Option<String>, generation: u64) {
        {
            let control = self.shared.control.lock().unwrap();
            if control.generation != generation || control.state() != MicrophoneState::Sending {
                return;
            }
        }
        // Never carry an unfinished frame or encoder history into a newly authorized session.
        if self.packetizer_generation != generation {
            let stream_id = RandomState::new().build_hasher().finish() as u32;
            match Packetizer::microphone(stream_id, ENCODING) {
                Ok(packetizer) => {
                    self.packetizer = packetizer;
                    self.packetizer_generation = generation;
                }
                Err(e) => {
                    self.status.error = Some(format!("Microphone: {e:#}"));
                    self.next_attempt = Instant::now() + RETRY;
                    return;
                }
            }
        }
        let (writer, reader) = microphone_ring(Some(thread::current()));
        match self.backend.open(device.as_deref(), writer) {
            Ok(input) => {
                // Opening a device can take long enough for consent to have changed.
                let control = self.shared.control.lock().unwrap();
                if control.generation != generation || control.state() != MicrophoneState::Sending {
                    return;
                }
                drop(control);
                log::info!("Microphone opened: {:?}", input.info);
                let rate = input.info.sample_rate;
                self.status.input = Some(input.info.clone());
                self.status.error = None;
                self.send_failed = false;
                self.active = Some(Active {
                    input,
                    reader,
                    device,
                    generation,
                    resampler: (rate != SAMPLE_RATE).then(|| Resampler::between(rate, SAMPLE_RATE)),
                    pending: Vec::with_capacity(16_384),
                    pending_us: 0,
                    last_audio: Instant::now(),
                });
            }
            Err(e) => {
                let error = Some(format!("Microphone: {e:#}"));
                if self.status.error != error {
                    log::warn!("Microphone: {e:#}");
                }
                self.status.error = error;
                self.send_failed = false;
                self.next_attempt = Instant::now() + RETRY;
            }
        }
    }

    /// Sends one stretch of what the microphone has recorded. Returns false once there is none.
    fn pump(&mut self, addr: SocketAddr, clock_offset_us: i64, generation: u64) -> bool {
        if self.shared.stop.load(Relaxed)
            || !self.shared.control.lock().unwrap().permits(addr, generation)
        {
            return false;
        }
        let Some(a) = &mut self.active else { return false };
        if a.generation != generation {
            return false;
        }
        let rate = a.input.info.sample_rate;
        let mut new = a.pending.len();
        let Some(captured) = a.reader.read(&mut a.pending, rate) else { return false };
        a.last_audio = Instant::now();
        // Samples left over from before belong to the time just ahead of the new ones.
        let left_us = new as u64 * 1_000_000 / rate as u64;
        if (a.pending_us + left_us).abs_diff(captured) > GAP_US {
            // A gap in capture. Whatever is left of the sound before it, here, in the
            // resampler or in an unfinished packet, would be sent as if it came after it.
            a.pending.drain(..new);
            new = 0;
            if a.resampler.is_some() {
                a.resampler = Some(Resampler::between(rate, SAMPLE_RATE));
            }
            self.packetizer.discard_partial();
            a.pending_us = captured;
        } else if new == 0 {
            a.pending_us = captured;
        }
        let loudest = a.pending[new..].iter().fold(0f32, |m, s| m.max(s.abs()));
        self.shared.peak.fetch_max(loudest.to_bits(), Relaxed);

        // Converted to the stream's format: 48 kHz, two identical channels.
        self.stereo.clear();
        let (used, delay_us) = match &mut a.resampler {
            None => {
                self.stereo.extend(a.pending.iter().flat_map(|&s| [s; CHANNELS]));
                (a.pending.len(), 0)
            }
            Some(r) => {
                let output = r.output_possible(a.pending.len());
                let used = r.input_needed(output);
                let mut input = a.pending.iter();
                let stereo = &mut self.stereo;
                r.process(
                    output,
                    || [*input.next().unwrap_or(&0.0); CHANNELS],
                    |f| stereo.extend_from_slice(&f),
                );
                (used, (r.delay() * 1e6 / rate as f64) as u64)
            }
        };
        let block_us = a.pending_us.saturating_sub(delay_us);
        a.pending.drain(..used);
        a.pending_us += used as u64 * 1_000_000 / rate as u64;
        if self.stereo.is_empty() {
            return true;
        }

        let on_sender_clock = (block_us as i64 + clock_offset_us).max(0) as u64;
        let wanted = Wanted { opus: true, pcm: false, legacy: false };
        let (socket, status, send_failed) = (&self.socket, &mut self.status, &mut self.send_failed);
        let shared = &self.shared;
        let result = self.packetizer.push(&self.stereo, on_sender_clock, wanted, |_, packet| {
            // Serialize each actual send with revocation. A worker snapshot is not permission
            // to send to a peer that has changed while the samples were being encoded.
            let control = shared.control.lock().unwrap();
            if shared.stop.load(Relaxed) || !control.permits(addr, generation) {
                return;
            }
            status.packets += 1;
            match socket.send_to(packet, addr) {
                Ok(_) if *send_failed => {
                    status.error = None;
                    *send_failed = false;
                }
                Ok(_) => {}
                Err(e) if is_transient(&e) => {}
                Err(e) => {
                    status.error = Some(format!("Cannot send the microphone: {e}"));
                    *send_failed = true;
                }
            }
        });
        if let Err(e) = result {
            self.status.error = Some(format!("Microphone: {e:#}"));
            self.send_failed = false;
        }
        true
    }
}
