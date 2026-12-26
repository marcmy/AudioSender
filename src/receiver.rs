//! Receives a stream and plays it.
//!
//! The *network* thread owns the socket and the decoder and writes into the playout ring. The
//! *output* thread owns the device and replaces it whenever it fails, stalls or is changed in
//! the settings. The audio callback belongs to the operating system (see
//! [`crate::audio::playout`]). The socket and the session id stay the same for the life of a
//! [`Receiver`], which is what lets a sender recognise a reconnecting receiver.

use crate::audio::decoder::{DecoderStats, StreamDecoder};
use crate::audio::output::{OpenOutput, OutputBackend, OutputInfo};
use crate::audio::playout::{PlayoutShared, PlayoutStats, RingWriter};
use crate::network::clock::ClockSync;
use crate::network::discovery::Browser;
use crate::network::link::{Link, LinkInput, LinkState};
use crate::network::protocol::{ClientMessage, Codec, ServerMessage, STREAM_PORT};
use crate::network::socket::{is_transient, stream_socket};
use crate::platform::thread::raise_priority;
use crate::time::now_us;
use anyhow::{Context, Result};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const NETWORK_POLL: Duration = Duration::from_millis(20);
/// Poll interval while a packet is missing.
const NETWORK_POLL_FAST: Duration = Duration::from_millis(1);
const STATUS_INTERVAL_US: u64 = 100_000;
const RESOLVE_RETRY: Duration = Duration::from_secs(2);
const OUTPUT_POLL: Duration = Duration::from_millis(200);
const OUTPUT_RETRY: Duration = Duration::from_secs(1);
/// A device that has not asked for audio for this long is restarted.
const OUTPUT_STALL: Duration = Duration::from_secs(2);
/// The device is released after this long without audio, so that the computer can sleep.
const OUTPUT_IDLE_US: u64 = 60_000_000;

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// Use whichever sender announces itself.
    Discover,
    /// Host name or IP address, optionally with a port.
    Address(String),
}

/// Can be changed while playing.
#[derive(Clone, Debug, PartialEq)]
pub struct ReceiverSettings {
    /// `None` leaves the choice to the sender.
    pub codec: Option<Codec>,
    /// `None` follows the system default.
    pub output_device: Option<String>,
    /// Frames per device callback. `None` chooses a small size.
    pub device_buffer_frames: Option<u32>,
    /// Spare time kept in the buffer at the worst recent moment.
    pub safety_ms: f32,
    pub max_ms: f32,
    pub volume: f32,
}

#[derive(Clone, Debug)]
pub struct ReceiverStatus {
    pub state: LinkState,
    pub sender: Option<SocketAddr>,
    pub sender_name: Option<String>,
    /// The sender runs 0.1.0.
    pub legacy: bool,
    /// Format of the audio being received.
    pub codec: Option<Codec>,
    pub packets: u64,
    pub bytes: u64,
    /// Round trip to the sender. Half of it bounds the error of the latency measurement.
    pub rtt_ms: Option<f32>,
    pub decoder: DecoderStats,
    pub playout: PlayoutStats,
    pub output: Option<OutputInfo>,
    /// Current problems, if any. Both are retried until they go away.
    pub network_error: Option<String>,
    pub output_error: Option<String>,
}

/// Published by the network thread a few times per second.
#[derive(Clone, Debug)]
struct NetworkStatus {
    state: LinkState,
    sender: Option<SocketAddr>,
    sender_name: Option<String>,
    legacy: bool,
    codec: Option<Codec>,
    packets: u64,
    bytes: u64,
    rtt_ms: Option<f32>,
    decoder: DecoderStats,
    error: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct OutputStatus {
    info: Option<OutputInfo>,
    error: Option<String>,
}

struct Shared {
    stop: AtomicBool,
    settings: Mutex<ReceiverSettings>,
    settings_changed: Condvar,
    network: Mutex<NetworkStatus>,
    output: Mutex<OutputStatus>,
    /// When audio last arrived; 0 for never.
    last_audio_us: AtomicU64,
    playout: Arc<PlayoutShared>,
}

pub struct Receiver {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Receiver {
    pub fn start(
        source: Source,
        settings: ReceiverSettings,
        backend: Arc<dyn OutputBackend>,
    ) -> Result<Self> {
        let socket = stream_socket((Ipv4Addr::UNSPECIFIED, 0).into())?;
        let playout = Arc::new(PlayoutShared::new(settings.safety_ms, settings.max_ms));
        playout.set_volume(settings.volume);
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            settings: Mutex::new(settings),
            settings_changed: Condvar::new(),
            network: Mutex::new(NetworkStatus {
                state: LinkState::Connecting,
                sender: None,
                sender_name: None,
                legacy: false,
                codec: None,
                packets: 0,
                bytes: 0,
                rtt_ms: None,
                decoder: DecoderStats::default(),
                error: None,
            }),
            output: Mutex::default(),
            last_audio_us: AtomicU64::new(0),
            playout,
        });
        let (writer_tx, writer_rx) = channel();
        let network = Network::new(shared.clone(), socket, source, writer_rx)?;
        // Built first, so that dropping it stops the threads if a later step fails.
        let mut receiver = Self { shared, threads: vec![] };
        receiver
            .threads
            .push(thread::Builder::new().name("network".into()).spawn(move || network.run())?);
        let shared = receiver.shared.clone();
        receiver.threads.push(
            thread::Builder::new()
                .name("output".into())
                .spawn(move || run_output(&shared, &*backend, &writer_tx))?,
        );
        Ok(receiver)
    }

    pub fn update(&self, settings: ReceiverSettings) {
        self.shared.playout.set_buffer(settings.safety_ms, settings.max_ms);
        self.shared.playout.set_volume(settings.volume);
        *self.shared.settings.lock().unwrap() = settings;
        self.shared.settings_changed.notify_all();
    }

    pub fn status(&self) -> ReceiverStatus {
        let n = self.shared.network.lock().unwrap().clone();
        let output = self.shared.output.lock().unwrap().clone();
        ReceiverStatus {
            state: n.state,
            sender: n.sender,
            sender_name: n.sender_name,
            legacy: n.legacy,
            codec: n.codec,
            packets: n.packets,
            bytes: n.bytes,
            rtt_ms: n.rtt_ms,
            decoder: n.decoder,
            playout: self.shared.playout.stats(),
            output: output.info,
            network_error: n.error,
            output_error: output.error,
        }
    }

    /// Loudest received sample since the last call, before volume.
    pub fn take_peak(&self) -> f32 {
        self.shared.playout.take_peak()
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        self.shared.settings_changed.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

// ---- Network thread --------------------------------------------------------------------------

struct Network {
    shared: Arc<Shared>,
    socket: UdpSocket,
    timeout: Duration,
    source: Source,
    browser: Option<Browser>,
    target: Option<SocketAddr>,
    next_resolve: Instant,
    session: u64,
    link: Link,
    clock: ClockSync,
    decoder: StreamDecoder,
    writers: mpsc::Receiver<Option<RingWriter>>,
    status: NetworkStatus,
    next_status_us: u64,
}

fn resolve(address: &str) -> Result<SocketAddr> {
    let resolve = |a: &str| a.to_socket_addrs().ok().and_then(|mut a| a.find(|a| a.is_ipv4()));
    let address = address.trim();
    resolve(address)
        .or_else(|| resolve(&format!("{address}:{STREAM_PORT}")))
        .with_context(|| format!("Cannot find '{address}' on the network"))
}

impl Network {
    fn new(
        shared: Arc<Shared>,
        socket: UdpSocket,
        source: Source,
        writers: mpsc::Receiver<Option<RingWriter>>,
    ) -> Result<Self> {
        socket.set_read_timeout(Some(NETWORK_POLL))?;
        let browser = match source {
            Source::Discover => Some(Browser::new()?),
            Source::Address(_) => None,
        };
        let status = shared.network.lock().unwrap().clone();
        Ok(Self {
            shared,
            socket,
            timeout: NETWORK_POLL,
            source,
            browser,
            target: None,
            next_resolve: Instant::now(),
            session: RandomState::new().build_hasher().finish(),
            link: Link::new(),
            clock: ClockSync::new(),
            decoder: StreamDecoder::new()?,
            writers,
            status,
            next_status_us: 0,
        })
    }

    fn run(mut self) {
        let _priority = raise_priority();
        let mut buf = [0u8; 4096];
        while !self.shared.stop.load(Relaxed) {
            self.find_sender();
            self.send_due();
            match self.socket.recv_from(&mut buf) {
                Ok((n, from)) if Some(from) == self.target => {
                    if let Some(message) = ServerMessage::decode(&buf[..n]) {
                        self.status.bytes += n as u64;
                        self.on_message(message);
                    }
                }
                Ok(_) => {}
                Err(e) if is_transient(&e) => {}
                Err(e) => {
                    self.status.error = Some(e.to_string());
                    thread::sleep(NETWORK_POLL);
                }
            }
            while let Ok(writer) = self.writers.try_recv() {
                self.decoder.set_writer(writer);
            }
            let now = now_us();
            self.decoder.poll(now);
            self.set_timeout();
            if now >= self.next_status_us {
                self.next_status_us = now + STATUS_INTERVAL_US;
                self.publish();
            }
        }
        self.send(&ClientMessage::Bye { session: self.session });
    }

    /// Determines whom to talk to.
    fn find_sender(&mut self) {
        match &self.source {
            Source::Address(address) => {
                if self.target.is_some() || Instant::now() < self.next_resolve {
                    return;
                }
                self.next_resolve = Instant::now() + RESOLVE_RETRY;
                match resolve(address) {
                    Ok(addr) => self.target = Some(addr),
                    Err(e) => self.status.error = Some(e.to_string()),
                }
            }
            Source::Discover => {
                // Once connected, stay there, but read along so that nothing old piles up.
                let Some(found) = self.browser.as_ref().and_then(Browser::poll) else { return };
                let searching = self.target.is_none() || self.link.state() != LinkState::Connected;
                if searching && self.target != Some(found.addr) {
                    log::info!("Found '{}' at {}", found.name, found.addr);
                    self.target = Some(found.addr);
                    self.status.sender_name = Some(found.name);
                    self.link = Link::new();
                    self.clock = ClockSync::new();
                    self.decoder.restart();
                }
            }
        }
    }

    fn send_due(&mut self) {
        if self.target.is_none() {
            return;
        }
        let due = self.link.poll(now_us());
        if due.hello {
            let codec = self.shared.settings.lock().unwrap().codec;
            let client_us = now_us();
            self.send(&ClientMessage::Hello { session: self.session, codec, client_us });
        }
        if due.legacy {
            self.send(&ClientMessage::LegacyHello);
        }
    }

    fn send(&mut self, message: &ClientMessage) {
        let Some(target) = self.target else { return };
        let mut buf = [0u8; 64];
        let n = message.encode(&mut buf);
        // Fails while the network is down, and on macOS until the user allows local network
        // access. The next attempt is at most a second away.
        self.status.error = match self.socket.send_to(&buf[..n], target) {
            Err(e) if !is_transient(&e) => Some(format!("Cannot reach {target}: {e}")),
            _ => None,
        };
    }

    fn on_message(&mut self, message: ServerMessage) {
        let now = now_us();
        let input = match &message {
            ServerMessage::Welcome(w) if w.session != self.session => return,
            ServerMessage::Welcome(w) => LinkInput::Welcome { stream_id: w.stream_id },
            ServerMessage::Audio { header, .. } => LinkInput::Audio { stream_id: header.stream_id },
            ServerMessage::LegacyAudio { .. } => LinkInput::LegacyAudio,
        };
        if self.link.on_input(input, now) {
            log::info!("The sender was restarted");
            self.clock = ClockSync::new();
            self.decoder.restart();
        }
        match message {
            ServerMessage::Welcome(w) => {
                self.clock.on_reply(w.echo_us, w.server_us, now);
                self.status.legacy = false;
                // Lets the output device open before the first sound.
                let _ = self.shared.last_audio_us.compare_exchange(0, now, Relaxed, Relaxed);
            }
            ServerMessage::Audio { header, payload } => {
                self.on_codec(header.codec);
                self.status.legacy = false;
                self.shared.last_audio_us.store(now, Relaxed);
                let captured = self.clock.to_local(header.capture_us);
                self.decoder.on_audio(&header, payload, now, captured);
            }
            ServerMessage::LegacyAudio { sequence, payload } => {
                self.on_codec(Codec::Opus);
                self.status.legacy = true;
                self.shared.last_audio_us.store(now, Relaxed);
                self.decoder.on_legacy_audio(sequence, payload, now);
            }
        }
    }

    fn on_codec(&mut self, codec: Codec) {
        self.status.packets += 1;
        if self.status.codec.replace(codec).is_some_and(|old| old != codec) {
            // Each format has its own sequence numbers.
            self.decoder.restart();
        }
    }

    fn set_timeout(&mut self) {
        let wanted = if self.decoder.is_holding() { NETWORK_POLL_FAST } else { NETWORK_POLL };
        if wanted != self.timeout && self.socket.set_read_timeout(Some(wanted)).is_ok() {
            self.timeout = wanted;
        }
    }

    fn publish(&mut self) {
        let state = self.link.state();
        if state != self.status.state {
            log::info!("{state:?}");
            self.status.state = state;
        }
        self.status.sender = self.target;
        self.status.rtt_ms = self.clock.rtt_us().map(|us| us as f32 / 1000.0);
        self.status.decoder = self.decoder.stats();
        self.shared.network.lock().unwrap().clone_from(&self.status);
    }
}

// ---- Output thread ---------------------------------------------------------------------------

struct Active {
    output: OpenOutput,
    device: Option<String>,
    buffer_frames: Option<u32>,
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
        let stalled = self.last_progress.elapsed() > OUTPUT_STALL;
        stalled.then(|| ("The device stopped asking for audio".to_owned(), true))
    }
}

fn run_output(
    shared: &Shared,
    backend: &dyn OutputBackend,
    writers: &mpsc::Sender<Option<RingWriter>>,
) {
    let mut active: Option<Active> = None;
    let mut next_attempt = Instant::now();

    while !shared.stop.load(Relaxed) {
        let (device, buffer_frames) = {
            let s = shared.settings.lock().unwrap();
            (s.output_device.clone(), s.device_buffer_frames)
        };
        let last_audio = shared.last_audio_us.load(Relaxed);
        let idle = last_audio == 0 || now_us().saturating_sub(last_audio) > OUTPUT_IDLE_US;

        let close = active.as_mut().and_then(|a| {
            if a.device != device || a.buffer_frames != buffer_frames {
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
            *shared.output.lock().unwrap() = OutputStatus { info: None, error };
            next_attempt = Instant::now();
        }

        if active.is_none() && !idle && Instant::now() >= next_attempt {
            match backend.open(device.as_deref(), buffer_frames, shared.playout.clone()) {
                Ok((writer, output)) => {
                    log::info!("Output opened: {:?}", output.info);
                    let _ = writers.send(Some(writer));
                    let info = Some(output.info.clone());
                    *shared.output.lock().unwrap() = OutputStatus { info, error: None };
                    active = Some(Active {
                        output,
                        device,
                        buffer_frames,
                        callbacks: shared.playout.stats().callbacks,
                        last_progress: Instant::now(),
                    });
                }
                Err(e) => {
                    let error = Some(format!("{e:#}"));
                    let mut status = shared.output.lock().unwrap();
                    if status.error != error {
                        log::warn!("Output: {e:#}");
                    }
                    *status = OutputStatus { info: None, error };
                    next_attempt = Instant::now() + OUTPUT_RETRY;
                }
            }
        }

        let settings = shared.settings.lock().unwrap();
        if !shared.stop.load(Relaxed) {
            let _ = shared.settings_changed.wait_timeout(settings, OUTPUT_POLL);
        }
    }
}
