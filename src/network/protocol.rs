//! Wire format.
//!
//! Version 2 packets start with [`MAGIC`] and a type byte; all integers are little-endian.
//! Version 1 (AudioSender 0.1.0) has no magic: a one-byte handshake from the receiver and a
//! 14-byte audio header. Both are supported so that either end can be upgraded first.

use serde::{Deserialize, Serialize};

pub const DISCOVERY_PORT: u16 = 59100;
pub const STREAM_PORT: u16 = 59200;

/// Largest datagram we send; fits an Ethernet or Wi-Fi frame without IP fragmentation.
pub const MAX_DATAGRAM: usize = 1400;
pub const MAGIC: [u8; 4] = *b"ASv2";
pub const AUDIO_HEADER_LEN: usize = 24;
const LEGACY_HEADER_LEN: usize = 14;

const TYPE_HELLO: u8 = 0x01;
const TYPE_BYE: u8 = 0x02;
const TYPE_AUDIO: u8 = 0x10;
const TYPE_WELCOME: u8 = 0x11;
/// Receiver -> sender: what the receiver's microphone hears. 0.2.0 senders ignore it.
const TYPE_MICROPHONE: u8 = 0x20;

/// Announcement broadcast by senders, as JSON.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DiscoveryMessage {
    pub server_name: String,
    pub version: String,
    /// Absent in 0.1.0, which always uses [`STREAM_PORT`] and ignores this field.
    #[serde(default)]
    pub port: Option<u16>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum Codec {
    Opus = 1,
    #[serde(rename = "pcm")]
    Pcm16 = 2,
}

impl Codec {
    fn from_wire(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Opus),
            2 => Some(Self::Pcm16),
            _ => None,
        }
    }
}

/// Receiver -> sender.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ClientMessage {
    /// Subscribe, keep the subscription alive, and request a clock reading.
    Hello {
        session: u64,
        codec: Option<Codec>,
        client_us: u64,
    },
    Bye {
        session: u64,
    },
    /// The handshake of version 0.1.0.
    LegacyHello,
}

/// Sender's answer to a hello.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Welcome {
    /// Changes whenever the sender restarts.
    pub stream_id: u32,
    pub session: u64,
    /// `client_us` of the hello being answered.
    pub echo_us: u64,
    /// Sender's clock when it answered.
    pub server_us: u64,
    pub codec: Codec,
    pub frame_samples: u16,
    /// The sender plays microphone audio from receivers. Added after 0.2.0, whose shorter
    /// message decodes as `false`.
    pub accepts_microphone: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioHeader {
    pub codec: Codec,
    /// Samples per channel in this packet.
    pub frame_samples: u16,
    pub stream_id: u32,
    pub sequence: u32,
    /// Sender's clock when the operating system handed over the first sample.
    pub capture_us: u64,
}

/// Sender -> receiver.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ServerMessage<'a> {
    Welcome(Welcome),
    Audio { header: AudioHeader, payload: &'a [u8] },
    LegacyAudio { sequence: u32, payload: &'a [u8] },
}

/// Cursor over a fixed buffer. Every message fits the buffers used, so writes cannot fail.
struct Writer<'a>(&'a mut [u8], usize);

impl Writer<'_> {
    fn put<const N: usize>(&mut self, bytes: [u8; N]) -> &mut Self {
        self.0[self.1..self.1 + N].copy_from_slice(&bytes);
        self.1 += N;
        self
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, tail) = self.0.split_first_chunk::<N>()?;
        self.0 = tail;
        Some(*head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take().map(u8::from_le_bytes)
    }
    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }
    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Option<u64> {
        self.take().map(u64::from_le_bytes)
    }
}

impl ClientMessage {
    /// Writes the message and returns its length (at most 22 bytes).
    pub fn encode(&self, buf: &mut [u8]) -> usize {
        let mut w = Writer(buf, 0);
        match *self {
            Self::Hello { session, codec, client_us } => w
                .put(MAGIC)
                .put([TYPE_HELLO, codec.map_or(0, |c| c as u8)])
                .put(session.to_le_bytes())
                .put(client_us.to_le_bytes()),
            Self::Bye { session } => w.put(MAGIC).put([TYPE_BYE]).put(session.to_le_bytes()),
            Self::LegacyHello => w.put([0x01]),
        };
        w.1
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data == [0x01] {
            return Some(Self::LegacyHello);
        }
        let mut r = Reader(data.strip_prefix(&MAGIC)?);
        match r.u8()? {
            TYPE_HELLO => {
                let codec = Codec::from_wire(r.u8()?);
                Some(Self::Hello { codec, session: r.u64()?, client_us: r.u64()? })
            }
            TYPE_BYE => Some(Self::Bye { session: r.u64()? }),
            _ => None,
        }
    }
}

impl Welcome {
    /// Writes the message and returns its length (37 bytes).
    pub fn encode(&self, buf: &mut [u8]) -> usize {
        let mut w = Writer(buf, 0);
        w.put(MAGIC)
            .put([TYPE_WELCOME, self.codec as u8])
            .put(self.frame_samples.to_le_bytes())
            .put(self.stream_id.to_le_bytes())
            .put(self.session.to_le_bytes())
            .put(self.echo_us.to_le_bytes())
            .put(self.server_us.to_le_bytes())
            .put([self.accepts_microphone as u8]);
        w.1
    }
}

impl AudioHeader {
    /// Writes [`AUDIO_HEADER_LEN`] bytes; the payload follows directly.
    pub fn encode(&self, buf: &mut [u8]) {
        self.encode_as(TYPE_AUDIO, buf);
    }

    /// The same for microphone audio, which goes from receiver to sender.
    pub fn encode_microphone(&self, buf: &mut [u8]) {
        self.encode_as(TYPE_MICROPHONE, buf);
    }

    fn encode_as(&self, kind: u8, buf: &mut [u8]) {
        Writer(buf, 0)
            .put(MAGIC)
            .put([kind, self.codec as u8])
            .put(self.frame_samples.to_le_bytes())
            .put(self.stream_id.to_le_bytes())
            .put(self.sequence.to_le_bytes())
            .put(self.capture_us.to_le_bytes());
    }
}

impl<'a> ServerMessage<'a> {
    pub fn decode(data: &'a [u8]) -> Option<Self> {
        let Some(body) = data.strip_prefix(&MAGIC) else {
            return Self::decode_legacy(data);
        };
        let mut r = Reader(body);
        let kind = r.u8()?;
        let codec = Codec::from_wire(r.u8()?)?;
        let frame_samples = r.u16()?;
        let stream_id = r.u32()?;
        match kind {
            TYPE_AUDIO => {
                let header = AudioHeader {
                    codec,
                    frame_samples,
                    stream_id,
                    sequence: r.u32()?,
                    capture_us: r.u64()?,
                };
                Some(Self::Audio { header, payload: r.0 })
            }
            TYPE_WELCOME => Some(Self::Welcome(Welcome {
                stream_id,
                session: r.u64()?,
                echo_us: r.u64()?,
                server_us: r.u64()?,
                codec,
                frame_samples,
                accepts_microphone: r.u8() == Some(1),
            })),
            _ => None,
        }
    }

    fn decode_legacy(data: &'a [u8]) -> Option<Self> {
        let mut r = Reader(data);
        let sequence = r.u32()?;
        let _timestamp = r.u64()?; // a frame counter, not a time
        let len = r.u16()? as usize;
        (len > 0 && r.0.len() == len).then_some(Self::LegacyAudio { sequence, payload: r.0 })
    }
}

/// Reads microphone audio sent by a receiver.
pub fn decode_microphone(data: &[u8]) -> Option<(AudioHeader, &[u8])> {
    let mut r = Reader(data.strip_prefix(&MAGIC)?);
    if r.u8()? != TYPE_MICROPHONE {
        return None;
    }
    let header = AudioHeader {
        codec: Codec::from_wire(r.u8()?)?,
        frame_samples: r.u16()?,
        stream_id: r.u32()?,
        sequence: r.u32()?,
        capture_us: r.u64()?,
    };
    (!r.0.is_empty()).then_some((header, r.0))
}

/// Writes a complete version 0.1.0 audio packet and returns its length.
pub fn encode_legacy_audio(buf: &mut [u8], sequence: u32, timestamp: u64, payload: &[u8]) -> usize {
    Writer(buf, 0)
        .put(sequence.to_le_bytes())
        .put(timestamp.to_le_bytes())
        .put((payload.len() as u16).to_le_bytes());
    let len = LEGACY_HEADER_LEN + payload.len();
    buf[LEGACY_HEADER_LEN..len].copy_from_slice(payload);
    len
}
