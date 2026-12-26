//! What the window and the command line have in common: starting either side from the settings
//! and describing in words what it is doing.

use crate::audio::{capture, output};
use crate::config::{AppMode, Config};
use crate::network::link::LinkState;
use crate::network::protocol::{Codec, STREAM_PORT};
use crate::network::socket::stream_socket;
use crate::platform::instance;
use crate::receiver::{MicrophoneState, MicrophoneStatus, Receiver, ReceiverStatus};
use crate::sender::{MicrophonePlayback, Sender, SenderOptions, SenderStatus};
use anyhow::Result;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

pub enum Engine {
    Sending(Sender),
    Receiving(Receiver),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Health {
    Good,
    Waiting,
    Problem,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub health: Health,
    pub status: String,
    /// One fact per line.
    pub details: Vec<String>,
    /// What the microphone does, without figures that change all the time: worth telling
    /// whenever it changes.
    pub microphone: Option<String>,
    pub packets: u64,
    pub bytes: u64,
}

impl Engine {
    pub fn start(mode: AppMode, config: &Config) -> Result<Self> {
        match mode {
            AppMode::Server => {
                let bind = SocketAddr::from((Ipv4Addr::UNSPECIFIED, STREAM_PORT));
                if stream_socket(bind).is_err() {
                    // Probably an older copy of ourselves, hidden in the tray.
                    instance::stop_others();
                    std::thread::sleep(Duration::from_millis(300));
                }
                let name = config.server_name.clone();
                let options = SenderOptions { name, bind, announce: true };
                let sender = Sender::start(options, config.sender_settings(), capture::system())?;
                Ok(Self::Sending(sender))
            }
            AppMode::Client => {
                let settings = config.receiver_settings();
                let receiver = Receiver::start(config.source(), settings, output::system())?;
                Ok(Self::Receiving(receiver))
            }
        }
    }

    /// Applies changed settings without interrupting the stream more than necessary.
    pub fn update(&self, config: &Config) {
        match self {
            Self::Sending(s) => s.update(config.sender_settings()),
            Self::Receiving(r) => r.update(config.receiver_settings()),
        }
    }

    pub fn summary(&self) -> Summary {
        match self {
            Self::Sending(s) => describe_sender(&s.status()),
            Self::Receiving(r) => describe_receiver(&r.status()),
        }
    }

    /// Loudest sample since the last call.
    pub fn take_peak(&self) -> f32 {
        match self {
            Self::Sending(s) => s.take_peak(),
            Self::Receiving(r) => r.take_peak(),
        }
    }

    /// Loudest sample this computer's microphone recorded since the last call.
    pub fn take_microphone_peak(&self) -> f32 {
        match self {
            Self::Sending(_) => 0.0,
            Self::Receiving(r) => r.take_microphone_peak(),
        }
    }
}

pub fn describe_sender(s: &SenderStatus) -> Summary {
    let (health, status) = match (&s.error, s.receivers) {
        (Some(e), _) => (Health::Problem, e.clone()),
        (None, 0) => (Health::Waiting, "Waiting for a receiver".into()),
        (None, 1) => (Health::Good, "Streaming to 1 receiver".into()),
        (None, n) => (Health::Good, format!("Streaming to {n} receivers")),
    };
    let line = |m: &MicrophonePlayback, latency: bool| {
        let what = match (&m.error, &m.output, m.latency_ms) {
            (Some(error), ..) => error.clone(),
            (None, Some(o), Some(ms)) if latency => format!("{} · {ms:.1} ms measured", o.device),
            (None, Some(o), _) => o.device.clone(),
            (None, None, _) => "starting…".into(),
        };
        format!("Microphone from {}: {what}", m.from.ip())
    };
    let details = s.microphone.iter().map(|m| line(m, true)).collect();
    let microphone = s.microphone.as_ref().map(|m| line(m, false));
    Summary { health, status, details, microphone, packets: s.packets, bytes: s.bytes }
}

pub fn describe_receiver(s: &ReceiverStatus) -> Summary {
    let sender = match (&s.sender_name, s.sender) {
        (Some(name), _) => name.clone(),
        (None, Some(addr)) => addr.ip().to_string(),
        (None, None) => "a sender".into(),
    };
    let problem = s.output_error.as_ref().or(s.network_error.as_ref());
    let (health, status) = match (problem, s.state) {
        (Some(e), _) => (Health::Problem, e.clone()),
        (None, LinkState::Connected) => (Health::Good, format!("Connected to {sender}")),
        (None, LinkState::Reconnecting) => (Health::Waiting, format!("Reconnecting to {sender}…")),
        (None, LinkState::Connecting) if s.sender.is_none() => {
            (Health::Waiting, "Looking for a sender…".into())
        }
        (None, LinkState::Connecting) => (Health::Waiting, format!("Connecting to {sender}…")),
    };
    let mut details = match (&s.output, s.state) {
        (Some(_), LinkState::Connected) => receiver_details(s),
        _ => vec![],
    };
    let show_microphone =
        s.state == LinkState::Connected || s.microphone.state == MicrophoneState::NeedsConsent;
    let microphone = if show_microphone { microphone_line(&s.microphone) } else { None };
    details.extend(microphone.clone());
    Summary { health, status, details, microphone, packets: s.packets, bytes: s.bytes }
}

fn microphone_line(m: &MicrophoneStatus) -> Option<String> {
    if let Some(error) = &m.error {
        return Some(error.clone());
    }
    match (m.state, &m.input) {
        (MicrophoneState::Sending, Some(input)) => Some(format!("Microphone: {}", input.device)),
        (MicrophoneState::Refused, _) => Some(
            "Microphone: the sender cannot play it (older version, or turned off there)".into(),
        ),
        (MicrophoneState::NeedsConsent, _) => {
            Some("Microphone: reconnect detected; toggle off/on (CLI: restart with --mic)".into())
        }
        _ => None,
    }
}

fn receiver_details(s: &ReceiverStatus) -> Vec<String> {
    let p = &s.playout;
    let mut lines = vec![
        match p.software_latency_ms {
            Some(ms) => format!("Latency: {ms:.1} ms measured, capture to output device"),
            None if s.legacy => "Latency: cannot be measured with a 0.1.0 sender".into(),
            None => "Latency: measuring…".into(),
        },
        format!("Output device: {:.1} ms more, as it reports", p.device_latency_ms),
    ];
    let mut stream = format!("Buffer: {:.1} ms now", p.buffered_ms);
    if let Some(rtt) = s.rtt_ms {
        stream += &format!(" · Round trip: {rtt:.1} ms");
    }
    lines.push(stream);
    let codec = match s.codec {
        Some(Codec::Pcm16) => "PCM",
        _ => "Opus",
    };
    if let Some(o) = &s.output {
        let rate = o.sample_rate as f32 / 1000.0;
        lines.push(format!("{codec} to {}, {rate} kHz, {} ch", o.device, o.channels));
    }
    lines.push(format!("Lost: {} · Interruptions: {}", s.decoder.lost, p.underruns + p.outages));
    lines
}
