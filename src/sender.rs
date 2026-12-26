//! Captures system audio and streams it to every receiver that asks.
//!
//! Two threads do the work. The *control* thread sleeps in `recv` and handles receivers coming
//! and going. The *capture* thread sleeps until the system has audio, then encodes and sends it
//! right there, with no queues in between. While nobody listens the capture device is closed
//! and the process is idle.
//!
//! Receivers may send their microphone back. The control thread decodes it, and a [`Player`]
//! plays it into VB-CABLE, which games and chat programs then record as a microphone.

use crate::audio::capture::{Capture, CaptureBackend};
use crate::audio::codec::pcm_packet_samples;
use crate::audio::output::{self, OutputBackend, OutputInfo};
use crate::audio::packetizer::{PacketKind, Packetizer, PacketizerSettings, Wanted};
use crate::audio::player::{DeviceChoice, Fallback, Feed, Player};
use crate::audio::playout::PlayoutShared;
use crate::audio::types::FrameDuration;
use crate::network::discovery::Announcer;
use crate::network::protocol::{decode_microphone, AudioHeader, ClientMessage, Codec, Welcome};
use crate::network::session::{Change, Sessions, Target};
use crate::network::socket::stream_socket;
use crate::platform::thread::raise_priority;
use crate::time::now_us;
use anyhow::Result;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const CONTROL_POLL: Duration = Duration::from_millis(250);
const CAPTURE_POLL: Duration = Duration::from_millis(250);
const RETRY: Duration = Duration::from_millis(500);
/// Poll interval while a microphone packet is missing.
const CONTROL_POLL_FAST: Duration = Duration::from_millis(1);
/// Voice chat tolerates more delay than game sound, and the receiver may be on Wi-Fi.
const MICROPHONE_SAFETY_MS: f32 = 10.0;
const MICROPHONE_MAX_MS: f32 = 100.0;
/// A receiver's microphone counts as gone after this long without audio; another one may then
/// take its place.
const MICROPHONE_GONE_US: u64 = 2_000_000;

pub struct SenderOptions {
    pub name: String,
    pub bind: SocketAddr,
    /// Broadcast our presence so that receivers find us.
    pub announce: bool,
}

/// Can be changed while streaming.
#[derive(Clone, Debug, PartialEq)]
pub struct SenderSettings {
    /// `None` follows the system default.
    pub device: Option<String>,
    /// For receivers without a preference.
    pub codec: Codec,
    pub frame: FrameDuration,
    pub bitrate_bps: i32,
    pub gain: f32,
    /// Play microphones that receivers send.
    pub play_microphone: bool,
    /// `None` plays them into VB-CABLE if it is installed, and nowhere otherwise.
    pub microphone_output: Option<String>,
}

impl SenderSettings {
    fn packetizer(&self) -> PacketizerSettings {
        PacketizerSettings { frame: self.frame, bitrate_bps: self.bitrate_bps, gain: self.gain }
    }

    fn microphone_output(&self) -> DeviceChoice {
        DeviceChoice { device: self.microphone_output.clone(), buffer_frames: None }
    }
}

/// A receiver's microphone being played.
#[derive(Clone, Debug, PartialEq)]
pub struct MicrophonePlayback {
    pub from: SocketAddr,
    pub output: Option<OutputInfo>,
    /// Measured: from the receiver's microphone to this computer's output device.
    pub latency_ms: Option<f32>,
    /// Current problem, such as VB-CABLE missing. Retried until it goes away.
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SenderStatus {
    pub receivers: usize,
    pub packets: u64,
    pub bytes: u64,
    /// Current problem, if any. Retried until it goes away.
    pub error: Option<String>,
    /// While a receiver sends its microphone.
    pub microphone: Option<MicrophonePlayback>,
}

/// What the capture thread works from. It looks only when `generation` changes.
struct Plan {
    targets: Vec<Target>,
    settings: SenderSettings,
}

struct Shared {
    stop: AtomicBool,
    plan: Mutex<Plan>,
    generation: AtomicU32,
    changed: Condvar,
    receivers: AtomicU32,
    packets: AtomicU64,
    bytes: AtomicU64,
    peak: AtomicU32,
    error: Mutex<Option<String>>,
    /// Whose microphone is being played.
    microphone_from: Mutex<Option<SocketAddr>>,
}

impl Shared {
    fn new(settings: SenderSettings) -> Self {
        Self {
            stop: AtomicBool::new(false),
            plan: Mutex::new(Plan { targets: vec![], settings }),
            generation: AtomicU32::new(0),
            changed: Condvar::new(),
            receivers: AtomicU32::new(0),
            packets: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            peak: AtomicU32::new(0),
            error: Mutex::new(None),
            microphone_from: Mutex::new(None),
        }
    }

    /// The device to capture from once there is a receiver; None if there is none yet, after
    /// waiting up to [`RETRY`] for one, or once the sender stops.
    fn device_for_receivers(&self) -> Option<Option<String>> {
        // Looked at under the lock, which a stop also takes before notifying.
        let plan = self.plan.lock().unwrap();
        if self.stop.load(Relaxed) {
            return None;
        }
        if plan.targets.is_empty() {
            let _ = self.changed.wait_timeout(plan, RETRY);
            return None;
        }
        Some(plan.settings.device.clone())
    }

    /// Waits as long as `time`, or until the sender stops.
    fn pause(&self, time: Duration) {
        let plan = self.plan.lock().unwrap();
        let _ = self.changed.wait_timeout_while(plan, time, |_| !self.stop.load(Relaxed));
    }

    fn plan_changed(&self) {
        self.generation.fetch_add(1, Relaxed);
        self.changed.notify_all();
    }

    fn set_error(&self, error: Option<String>) {
        if let Some(e) = &error {
            log::warn!("Capture: {e}");
        }
        *self.error.lock().unwrap() = error;
    }
}

pub struct Sender {
    shared: Arc<Shared>,
    addr: SocketAddr,
    _announcer: Option<Announcer>,
    threads: Vec<JoinHandle<()>>,
    microphone: Player,
}

impl Sender {
    pub fn start(
        options: SenderOptions,
        settings: SenderSettings,
        backend: Arc<dyn CaptureBackend>,
    ) -> Result<Self> {
        Self::start_with_microphone_output(options, settings, backend, output::system())
    }

    /// `outputs` are where receivers' microphones can be played.
    pub fn start_with_microphone_output(
        options: SenderOptions,
        settings: SenderSettings,
        backend: Arc<dyn CaptureBackend>,
        outputs: Arc<dyn OutputBackend>,
    ) -> Result<Self> {
        let socket = Arc::new(stream_socket(options.bind)?);
        socket.set_read_timeout(Some(CONTROL_POLL))?;
        let addr = socket.local_addr()?;
        // Random, so that receivers can tell a restarted sender from the old one.
        let stream_id = RandomState::new().build_hasher().finish() as u32;
        let packetizer = Packetizer::new(stream_id, settings.packetizer())?;
        let announcer = match options.announce {
            true => Some(Announcer::start(&options.name, addr.port())?),
            false => None,
        };

        let playout = Arc::new(PlayoutShared::new(MICROPHONE_SAFETY_MS, MICROPHONE_MAX_MS));
        let choice = settings.microphone_output();
        let (microphone, feed) = Player::start(outputs, choice, Fallback::VirtualCable, playout)?;
        let shared = Arc::new(Shared::new(settings));
        // Built first, so that dropping it stops the threads if a later step fails.
        let mut sender = Self { shared, addr, _announcer: announcer, threads: vec![], microphone };
        let (shared, control_socket) = (sender.shared.clone(), socket.clone());
        sender.threads.push(
            thread::Builder::new()
                .name("control".into())
                .spawn(move || control(&shared, &control_socket, stream_id, feed))?,
        );
        let shared = sender.shared.clone();
        sender.threads.push(
            thread::Builder::new()
                .name("capture".into())
                .spawn(move || capture(&shared, &socket, &*backend, packetizer))?,
        );
        log::info!("Sending on UDP port {}", addr.port());
        Ok(sender)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn update(&self, settings: SenderSettings) {
        self.microphone.set_device(settings.microphone_output());
        let mut plan = self.shared.plan.lock().unwrap();
        if plan.settings != settings {
            plan.settings = settings;
            self.shared.plan_changed();
        }
    }

    pub fn status(&self) -> SenderStatus {
        let s = &self.shared;
        SenderStatus {
            receivers: s.receivers.load(Relaxed) as usize,
            packets: s.packets.load(Relaxed),
            bytes: s.bytes.load(Relaxed),
            error: s.error.lock().unwrap().clone(),
            microphone: s.microphone_from.lock().unwrap().map(|from| {
                let output = self.microphone.status();
                MicrophonePlayback {
                    from,
                    output: output.info,
                    latency_ms: self.microphone.playout().stats().software_latency_ms,
                    error: output.error,
                }
            }),
        }
    }

    /// Loudest captured sample since the last call.
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.shared.peak.swap(0, Relaxed))
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        // Taken so that a thread about to wait sees the flag or gets the notification.
        drop(self.shared.plan.lock());
        self.shared.changed.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

// ---- Control thread --------------------------------------------------------------------------

fn control(shared: &Shared, socket: &UdpSocket, stream_id: u32, feed: Feed) {
    let mut sessions = Sessions::new();
    let mut microphone = MicrophoneIn::new(feed);
    let mut generation = u32::MAX;
    let mut buf = [0u8; 2048];
    let mut timeout = CONTROL_POLL;
    while !shared.stop.load(Relaxed) {
        let received = socket.recv_from(&mut buf);
        let now = now_us();
        let mut changed = sessions.expire(now) > 0;
        match received {
            Ok((n, from)) => {
                if let Some((header, payload)) = decode_microphone(&buf[..n]) {
                    let wanted = shared.plan.lock().unwrap().settings.play_microphone;
                    if wanted && sessions.has_receiver(from) {
                        microphone.on_audio(shared, from, &header, payload, now);
                    }
                } else if let Some(message) = ClientMessage::decode(&buf[..n]) {
                    let change = sessions.on_message(&message, from, now);
                    if change != Change::None {
                        log::info!("Receiver {from}: {change:?}");
                        changed = true;
                    }
                    // A receiver without a place in the list waits, rather than seeming connected
                    // or sending its microphone for nothing.
                    let admitted = sessions.has_receiver(from);
                    if let (ClientMessage::Hello { session, codec, client_us }, true) =
                        (message, admitted)
                    {
                        let reply = welcome(shared, stream_id, session, codec, client_us);
                        let n = reply.encode(&mut buf);
                        let _ = socket.send_to(&buf[..n], from);
                    }
                }
            }
            // A receiver that quit without saying goodbye.
            Err(e) if e.kind() == ErrorKind::ConnectionReset => {
                changed |= sessions.on_port_unreachable() != Change::None;
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
        microphone.poll(shared, now);
        let wanted = if microphone.feed.is_holding() { CONTROL_POLL_FAST } else { CONTROL_POLL };
        if wanted != timeout && socket.set_read_timeout(Some(wanted)).is_ok() {
            timeout = wanted;
        }
        // The settings contain the default codec, which affects the targets as well.
        if changed || generation != shared.generation.load(Relaxed) {
            shared.receivers.store(sessions.len() as u32, Relaxed);
            let mut plan = shared.plan.lock().unwrap();
            let targets: Vec<_> = sessions.targets(plan.settings.codec).collect();
            if targets != plan.targets {
                plan.targets = targets;
                shared.plan_changed();
            }
            generation = shared.generation.load(Relaxed);
        }
    }
}

/// The microphone being played, and whose it is.
struct MicrophoneIn {
    feed: Feed,
    from: Option<SocketAddr>,
    stream_id: u32,
    last_us: u64,
}

impl MicrophoneIn {
    fn new(feed: Feed) -> Self {
        Self { feed, from: None, stream_id: 0, last_us: 0 }
    }

    fn on_audio(
        &mut self,
        shared: &Shared,
        from: SocketAddr,
        header: &AudioHeader,
        payload: &[u8],
        now: u64,
    ) {
        // One microphone at a time: another receiver's waits until this one is quiet.
        if self.from.is_some_and(|f| f != from) {
            return;
        }
        if self.from != Some(from) || header.stream_id != self.stream_id {
            self.feed.restart();
            self.from = Some(from);
            self.stream_id = header.stream_id;
            *shared.microphone_from.lock().unwrap() = Some(from);
            log::info!("Playing the microphone of {from}");
        }
        self.last_us = now;
        // Receivers send capture times on our clock, or 0 before the clocks are aligned.
        let captured = (header.capture_us > 0).then_some(header.capture_us as i64);
        self.feed.on_audio(header, payload, now, captured);
    }

    fn poll(&mut self, shared: &Shared, now: u64) {
        self.feed.poll(now);
        if self.from.is_some() && now.saturating_sub(self.last_us) > MICROPHONE_GONE_US {
            log::info!("Microphone of {:?} stopped", self.from);
            self.from = None;
            *shared.microphone_from.lock().unwrap() = None;
        }
    }
}

fn welcome(
    shared: &Shared,
    stream_id: u32,
    session: u64,
    codec: Option<Codec>,
    client_us: u64,
) -> Welcome {
    let (default_codec, frame, accepts_microphone) = {
        let plan = shared.plan.lock().unwrap();
        (plan.settings.codec, plan.settings.frame, plan.settings.play_microphone)
    };
    let codec = codec.unwrap_or(default_codec);
    let samples = match codec {
        Codec::Opus => frame.samples(),
        Codec::Pcm16 => pcm_packet_samples(frame),
    };
    Welcome {
        stream_id,
        session,
        echo_us: client_us,
        server_us: now_us(),
        codec,
        frame_samples: samples as u16,
        accepts_microphone,
    }
}

// ---- Capture thread --------------------------------------------------------------------------

fn wanted(targets: &[Target]) -> Wanted {
    let any = |legacy, codec| targets.iter().any(|t| t.legacy == legacy && t.codec == codec);
    Wanted {
        opus: any(false, Codec::Opus),
        pcm: any(false, Codec::Pcm16),
        legacy: any(true, Codec::Opus),
    }
}

fn receives(target: &Target, kind: PacketKind) -> bool {
    match kind {
        PacketKind::Legacy => target.legacy,
        PacketKind::Current(codec) => !target.legacy && target.codec == codec,
    }
}

fn capture(
    shared: &Shared,
    socket: &UdpSocket,
    backend: &dyn CaptureBackend,
    mut packetizer: Packetizer,
) {
    let _priority = raise_priority();
    let mut targets = vec![];
    while !shared.stop.load(Relaxed) {
        let Some(device) = shared.device_for_receivers() else { continue };
        let mut source = match backend.open(device.as_deref()) {
            Ok(source) => source,
            Err(e) => {
                shared.set_error(Some(format!("{e:#}")));
                shared.pause(RETRY);
                continue;
            }
        };
        shared.set_error(None);
        log::info!("Capturing {}", device.as_deref().unwrap_or("the default device"));

        let mut formats = Wanted::default();
        let mut generation = None;
        while !shared.stop.load(Relaxed) {
            if generation != Some(shared.generation.load(Relaxed)) {
                let plan = shared.plan.lock().unwrap();
                generation = Some(shared.generation.load(Relaxed));
                if plan.settings.device != device || plan.targets.is_empty() {
                    break;
                }
                targets.clone_from(&plan.targets);
                formats = wanted(&targets);
                if let Err(e) = packetizer.apply(plan.settings.packetizer()) {
                    shared.set_error(Some(e.to_string()));
                }
            }
            let result = source.read(CAPTURE_POLL, &mut |block, captured| {
                let peak = block.iter().fold(0f32, |a, b| a.max(b.abs()));
                // Positive floats order like their bit patterns.
                shared.peak.fetch_max(peak.to_bits(), Relaxed);
                let sent = packetizer.push(block, captured, formats, |kind, datagram| {
                    for t in targets.iter().filter(|t| receives(t, kind)) {
                        // A receiver that cannot be reached expires on its own.
                        if socket.send_to(datagram, t.addr).is_ok() {
                            shared.packets.fetch_add(1, Relaxed);
                            shared.bytes.fetch_add(datagram.len() as u64, Relaxed);
                        }
                    }
                });
                if let Err(e) = sent {
                    shared.set_error(Some(e.to_string()));
                }
            });
            match result {
                Ok(Capture::Audio | Capture::Idle) => {}
                Ok(Capture::DeviceChanged) => {
                    log::info!("The default output device changed");
                    break;
                }
                Err(e) => {
                    shared.set_error(Some(format!("{e:#}")));
                    drop(source);
                    shared.pause(RETRY);
                    break;
                }
            }
        }
        // The next capture's sound does not continue it.
        packetizer.discard_partial();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn settings() -> SenderSettings {
        SenderSettings {
            device: None,
            codec: Codec::Opus,
            frame: FrameDuration::Ms5,
            bitrate_bps: 128_000,
            gain: 1.0,
            play_microphone: false,
            microphone_output: None,
        }
    }

    #[test]
    fn a_stop_just_before_waiting_for_receivers_is_not_slept_through() {
        // The stop came after the capture thread looked at the flag, before it took the lock.
        let shared = Shared::new(settings());
        shared.stop.store(true, Relaxed);
        drop(shared.plan.lock());
        shared.changed.notify_all();
        let start = Instant::now();
        assert_eq!(shared.device_for_receivers(), None);
        assert!(start.elapsed() < RETRY / 4, "waited {:?}", start.elapsed());
    }

    #[test]
    fn without_receivers_it_waits_for_one() {
        let shared = Shared::new(settings());
        let start = Instant::now();
        assert_eq!(shared.device_for_receivers(), None);
        assert!(start.elapsed() >= RETRY * 3 / 4, "woke after {:?}", start.elapsed());
    }
}
