//! Receives a stream and plays it.
//!
//! The *network* thread owns the socket and the [`Feed`], which decodes into the playout ring.
//! The [`Player`] keeps an output device playing from it. The audio callback belongs to the
//! operating system (see [`crate::audio::playout`]). A [`Microphone`] sends the other way when
//! asked to. The socket and the session id stay the same for the life of a [`Receiver`], which
//! is what lets a sender recognise a reconnecting receiver.

use crate::audio::decoder::DecoderStats;
use crate::audio::input::{self, InputBackend};
use crate::audio::output::{OutputBackend, OutputInfo};
use crate::audio::player::{DeviceChoice, Fallback, Feed, Player};
use crate::audio::playout::{PlayoutShared, PlayoutStats};
use crate::microphone::{Microphone, Peer, PeerHandle};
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
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub use crate::microphone::{MicrophoneState, MicrophoneStatus};

const NETWORK_POLL: Duration = Duration::from_millis(20);
/// Poll interval while a packet is missing.
const NETWORK_POLL_FAST: Duration = Duration::from_millis(1);
const STATUS_INTERVAL_US: u64 = 100_000;
const RESOLVE_RETRY: Duration = Duration::from_secs(2);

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
    /// Send this computer's microphone to the sender.
    pub microphone: bool,
    /// `None` prefers the computer's own microphone.
    pub microphone_device: Option<String>,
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
    pub microphone: MicrophoneStatus,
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

struct Shared {
    stop: AtomicBool,
    settings: Mutex<ReceiverSettings>,
    network: Mutex<NetworkStatus>,
}

fn device_choice(settings: &ReceiverSettings) -> DeviceChoice {
    DeviceChoice {
        device: settings.output_device.clone(),
        buffer_frames: settings.device_buffer_frames,
    }
}

pub struct Receiver {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
    player: Player,
    microphone: Microphone,
}

impl Receiver {
    pub fn start(
        source: Source,
        settings: ReceiverSettings,
        backend: Arc<dyn OutputBackend>,
    ) -> Result<Self> {
        Self::start_with_microphone(source, settings, backend, input::system())
    }

    pub fn start_with_microphone(
        source: Source,
        settings: ReceiverSettings,
        backend: Arc<dyn OutputBackend>,
        microphones: Arc<dyn InputBackend>,
    ) -> Result<Self> {
        let socket = stream_socket((Ipv4Addr::UNSPECIFIED, 0).into())?;
        let microphone = Microphone::start(
            socket.try_clone()?,
            microphones,
            settings.microphone,
            settings.microphone_device.clone(),
        )?;
        let playout = Arc::new(PlayoutShared::new(settings.safety_ms, settings.max_ms));
        playout.set_volume(settings.volume);
        let choice = device_choice(&settings);
        let (player, feed) = Player::start(backend, choice, Fallback::SystemDefault, playout)?;
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            settings: Mutex::new(settings),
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
        });
        let network = Network::new(shared.clone(), socket, source, feed, microphone.peer())?;
        // Built first, so that dropping it stops the threads if a later step fails.
        let mut receiver = Self { shared, threads: vec![], player, microphone };
        receiver
            .threads
            .push(thread::Builder::new().name("network".into()).spawn(move || network.run())?);
        Ok(receiver)
    }

    pub fn update(&self, settings: ReceiverSettings) {
        self.player.playout().set_buffer(settings.safety_ms, settings.max_ms);
        self.player.playout().set_volume(settings.volume);
        self.player.set_device(device_choice(&settings));
        self.microphone.update(settings.microphone, settings.microphone_device.clone());
        *self.shared.settings.lock().unwrap() = settings;
    }

    pub fn status(&self) -> ReceiverStatus {
        let n = self.shared.network.lock().unwrap().clone();
        let output = self.player.status();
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
            playout: self.player.playout().stats(),
            output: output.info,
            network_error: n.error,
            output_error: output.error,
            microphone: self.microphone.status(),
        }
    }

    /// Loudest received sample since the last call, before volume.
    pub fn take_peak(&self) -> f32 {
        self.player.playout().take_peak()
    }

    /// Loudest sample the microphone recorded since the last call.
    pub fn take_microphone_peak(&self) -> f32 {
        self.microphone.take_peak()
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.microphone.peer().invalidate();
        self.shared.stop.store(true, Relaxed);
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
    feed: Feed,
    status: NetworkStatus,
    next_status_us: u64,
    peer: PeerHandle,
    /// The current sender said it plays microphones.
    accepts_microphone: bool,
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
        feed: Feed,
        peer: PeerHandle,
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
            feed,
            status,
            next_status_us: 0,
            peer,
            accepts_microphone: false,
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
            let now = now_us();
            self.feed.poll(now);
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
                    if self.target.is_some() {
                        self.peer.invalidate();
                    }
                    log::info!("Found '{}' at {}", found.name, found.addr);
                    self.target = Some(found.addr);
                    self.status.sender_name = Some(found.name);
                    self.link = Link::new();
                    self.clock = ClockSync::new();
                    self.feed.restart();
                    self.accepts_microphone = false;
                }
            }
        }
    }

    fn send_due(&mut self) {
        if self.target.is_none() {
            return;
        }
        let before = self.link.state();
        let due = self.link.poll(now_us());
        if before == LinkState::Connected && self.link.state() == LinkState::Reconnecting {
            self.peer.invalidate();
            self.accepts_microphone = false;
        }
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
        // A legacy sender has no stream ID to compare. A modern packet at that address
        // might belong to its replacement, not the same server.
        let left_legacy = self.status.legacy && !matches!(input, LinkInput::LegacyAudio);
        if self.link.on_input(input, now) || left_legacy {
            log::info!("The sender was restarted");
            self.peer.invalidate();
            self.accepts_microphone = false;
            self.clock = ClockSync::new();
            self.feed.restart();
        }
        match message {
            ServerMessage::Welcome(w) => {
                self.clock.on_reply(w.echo_us, w.server_us, now);
                self.status.legacy = false;
                self.accepts_microphone = w.accepts_microphone;
                self.publish_peer();
                // Lets the output device open before the first sound.
                self.feed.expect_audio(now);
            }
            ServerMessage::Audio { header, payload } => {
                self.on_codec(header.codec);
                self.status.legacy = false;
                let captured = self.clock.to_local(header.capture_us);
                self.feed.on_audio(&header, payload, now, captured);
            }
            ServerMessage::LegacyAudio { sequence, payload } => {
                self.on_codec(Codec::Opus);
                self.status.legacy = true;
                if self.accepts_microphone {
                    self.peer.invalidate();
                    self.accepts_microphone = false;
                    self.publish_peer();
                }
                self.feed.on_legacy_audio(sequence, payload, now);
            }
        }
    }

    fn on_codec(&mut self, codec: Codec) {
        self.status.packets += 1;
        if self.status.codec.replace(codec).is_some_and(|old| old != codec) {
            // Each format has its own sequence numbers.
            self.feed.restart();
        }
    }

    fn set_timeout(&mut self) {
        let wanted = if self.feed.is_holding() { NETWORK_POLL_FAST } else { NETWORK_POLL };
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
        self.status.decoder = self.feed.stats();
        self.shared.network.lock().unwrap().clone_from(&self.status);
        self.publish_peer();
    }

    fn publish_peer(&self) {
        self.peer.set(Peer {
            addr: self.target.filter(|_| self.link.state() == LinkState::Connected),
            accepts_microphone: self.accepts_microphone,
            clock_offset_us: self.clock.offset_us(),
        });
    }
}
