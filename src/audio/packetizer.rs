//! Turns captured audio into packets, in every format currently wanted and no other.

use super::codec::{encode_pcm16, pcm_packet_samples, OpusEncoder};
use super::types::{FrameDuration, CHANNELS, FRAMES_PER_US, SAMPLE_RATE};
use crate::network::protocol::{
    encode_legacy_audio, AudioHeader, Codec, AUDIO_HEADER_LEN, MAX_DATAGRAM,
};
use anyhow::Result;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PacketizerSettings {
    pub frame: FrameDuration,
    pub bitrate_bps: i32,
    pub gain: f32,
}

/// Formats at least one receiver is listening to.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Wanted {
    pub opus: bool,
    pub pcm: bool,
    /// Opus in version 0.1.0 packets.
    pub legacy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PacketKind {
    Current(Codec),
    Legacy,
}

/// Cuts a stream of arbitrarily sized blocks into packets of one size.
struct Framer {
    samples: usize,
    pending: Vec<f32>,
    /// Capture time of the first pending sample.
    pending_us: u64,
    sequence: u32,
}

impl Framer {
    fn new(samples: usize) -> Self {
        let pending = Vec::with_capacity(samples * CHANNELS);
        Self { samples, pending, pending_us: 0, sequence: 0 }
    }

    fn resize(&mut self, samples: usize) {
        *self = Self { sequence: self.sequence, ..Self::new(samples) };
    }

    fn discard_partial(&mut self) {
        self.pending.clear();
    }

    /// Calls `f(samples, sequence, capture_us)` for every complete packet.
    fn push(
        &mut self,
        block: &[f32],
        block_us: u64,
        mut f: impl FnMut(&[f32], u32, u64) -> Result<()>,
    ) -> Result<()> {
        let size = self.samples * CHANNELS;
        let mut rest = block;
        while !rest.is_empty() {
            let offset = (block.len() - rest.len()) / CHANNELS;
            let rest_us = block_us + offset as u64 * 1_000_000 / SAMPLE_RATE as u64;
            if self.pending.is_empty() && rest.len() >= size {
                // Whole packet in the block: no copy.
                let (frame, tail) = rest.split_at(size);
                f(frame, self.sequence, rest_us)?;
                self.sequence = self.sequence.wrapping_add(1);
                rest = tail;
                continue;
            }
            if self.pending.is_empty() {
                self.pending_us = rest_us;
            }
            let (part, tail) = rest.split_at(rest.len().min(size - self.pending.len()));
            self.pending.extend_from_slice(part);
            rest = tail;
            if self.pending.len() == size {
                f(&self.pending, self.sequence, self.pending_us)?;
                self.sequence = self.sequence.wrapping_add(1);
                self.pending.clear();
            }
        }
        Ok(())
    }
}

pub struct Packetizer {
    stream_id: u32,
    /// Writes the header of audio going this way.
    encode_header: fn(&AudioHeader, &mut [u8]),
    settings: PacketizerSettings,
    encoder: OpusEncoder,
    /// How much older the sound in an Opus packet is than the samples that went in.
    opus_delay_us: u64,
    opus: Framer,
    pcm: Framer,
    scaled: Vec<f32>,
    packet: [u8; MAX_DATAGRAM],
    legacy_packet: [u8; MAX_DATAGRAM],
}

impl Packetizer {
    /// Packets of the stream, from sender to receivers.
    pub fn new(stream_id: u32, settings: PacketizerSettings) -> Result<Self> {
        Self::with_header(stream_id, settings, AudioHeader::encode)
    }

    /// Packets of a receiver's microphone, going to the sender.
    pub fn microphone(stream_id: u32, settings: PacketizerSettings) -> Result<Self> {
        Self::with_header(stream_id, settings, AudioHeader::encode_microphone)
    }

    fn with_header(
        stream_id: u32,
        settings: PacketizerSettings,
        encode_header: fn(&AudioHeader, &mut [u8]),
    ) -> Result<Self> {
        let mut encoder = OpusEncoder::new(settings.bitrate_bps)?;
        Ok(Self {
            stream_id,
            encode_header,
            settings,
            opus_delay_us: (encoder.lookahead_frames()? as f64 / FRAMES_PER_US) as u64,
            encoder,
            opus: Framer::new(settings.frame.samples()),
            pcm: Framer::new(pcm_packet_samples(settings.frame)),
            scaled: Vec::with_capacity(4096),
            packet: [0; MAX_DATAGRAM],
            legacy_packet: [0; MAX_DATAGRAM],
        })
    }

    /// Changes settings without interrupting the stream.
    pub fn apply(&mut self, settings: PacketizerSettings) -> Result<()> {
        if settings.frame != self.settings.frame {
            self.opus.resize(settings.frame.samples());
            self.pcm.resize(pcm_packet_samples(settings.frame));
        }
        if settings.bitrate_bps != self.settings.bitrate_bps {
            self.encoder.set_bitrate(settings.bitrate_bps)?;
        }
        self.settings = settings;
        Ok(())
    }

    /// Forgets sound that has not filled a packet yet, from a capture that ended. Keeps the
    /// stream and its sequence, so that the next capture continues the same stream.
    pub fn discard_partial(&mut self) {
        self.opus.discard_partial();
        self.pcm.discard_partial();
    }

    /// Feeds interleaved stereo whose first sample was captured at `capture_us`, and calls
    /// `send` with every finished datagram.
    pub fn push(
        &mut self,
        block: &[f32],
        capture_us: u64,
        wanted: Wanted,
        mut send: impl FnMut(PacketKind, &[u8]),
    ) -> Result<()> {
        let gain = self.settings.gain;
        let block = if gain == 1.0 || wanted == Wanted::default() {
            block
        } else {
            self.scaled.clear();
            self.scaled.extend(block.iter().map(|s| s * gain));
            &self.scaled
        };
        let header = |codec, samples: usize, sequence, capture_us| AudioHeader {
            codec,
            frame_samples: (samples / CHANNELS) as u16,
            stream_id: self.stream_id,
            sequence,
            capture_us,
        };

        let encode_header = self.encode_header;
        if wanted.opus || wanted.legacy {
            self.opus.push(block, capture_us, |frame, sequence, us| {
                let len = self.encoder.encode(frame, &mut self.packet[AUDIO_HEADER_LEN..])?;
                let end = AUDIO_HEADER_LEN + len;
                if wanted.legacy {
                    let payload = &self.packet[AUDIO_HEADER_LEN..end];
                    let n = encode_legacy_audio(
                        &mut self.legacy_packet,
                        sequence,
                        sequence as u64,
                        payload,
                    );
                    send(PacketKind::Legacy, &self.legacy_packet[..n]);
                }
                if wanted.opus {
                    let us = us.saturating_sub(self.opus_delay_us);
                    encode_header(
                        &header(Codec::Opus, frame.len(), sequence, us),
                        &mut self.packet,
                    );
                    send(PacketKind::Current(Codec::Opus), &self.packet[..end]);
                }
                Ok(())
            })?;
        } else {
            self.opus.pending.clear();
        }

        if wanted.pcm {
            self.pcm.push(block, capture_us, |frame, sequence, us| {
                encode_header(&header(Codec::Pcm16, frame.len(), sequence, us), &mut self.packet);
                let len = encode_pcm16(frame, &mut self.packet[AUDIO_HEADER_LEN..]);
                let end = AUDIO_HEADER_LEN + len;
                send(PacketKind::Current(Codec::Pcm16), &self.packet[..end]);
                Ok(())
            })?;
        } else {
            self.pcm.pending.clear();
        }
        Ok(())
    }
}
