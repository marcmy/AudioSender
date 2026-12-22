//! Opus and uncompressed PCM, interleaved stereo at 48 kHz.

use super::types::{FrameDuration, CHANNELS, SAMPLE_RATE};
use anyhow::Result;
use opus::{Application, Bitrate, Channels};

pub struct OpusEncoder(opus::Encoder);

impl OpusEncoder {
    pub fn new(bitrate_bps: i32) -> Result<Self> {
        // `LowDelay` is libopus' RESTRICTED_LOWDELAY: it drops the speech layers and with them
        // 4 ms of look-ahead (2.5 ms instead of 6.5 ms).
        let mut encoder = opus::Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::LowDelay)?;
        encoder.set_bitrate(Bitrate::Bits(bitrate_bps))?;
        // Keeps packet sizes near the target, so that loud moments do not cause bursts.
        encoder.set_vbr(true)?;
        encoder.set_vbr_constraint(true)?;
        // The maximum of 10 takes 1.7 times the processor time for 0.2 dB.
        encoder.set_complexity(5)?;
        Ok(Self(encoder))
    }

    /// Delay the codec adds, in samples per channel.
    pub fn lookahead_frames(&mut self) -> Result<usize> {
        Ok(self.0.get_lookahead()? as usize)
    }

    pub fn set_bitrate(&mut self, bps: i32) -> Result<()> {
        Ok(self.0.set_bitrate(Bitrate::Bits(bps))?)
    }

    pub fn bitrate(&mut self) -> Result<i32> {
        Ok(match self.0.get_bitrate()? {
            Bitrate::Bits(b) => b,
            Bitrate::Max | Bitrate::Auto => 0,
        })
    }

    /// Encodes exactly one frame and returns the packet length.
    pub fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize> {
        Ok(self.0.encode_float(pcm, out)?)
    }
}

pub struct OpusDecoder(opus::Decoder);

impl OpusDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self(opus::Decoder::new(SAMPLE_RATE, Channels::Stereo)?))
    }

    /// Returns samples per channel.
    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> Result<usize> {
        Ok(self.0.decode_float(packet, out, false)?)
    }

    /// Synthesises a replacement for a lost packet, filling `out`.
    pub fn conceal(&mut self, out: &mut [f32]) -> Result<usize> {
        Ok(self.0.decode_float(&[], out, false)?)
    }

    pub fn reset(&mut self) -> Result<()> {
        Ok(self.0.reset_state()?)
    }
}

/// Writes 16-bit little-endian samples and returns the number of bytes.
pub fn encode_pcm16(pcm: &[f32], out: &mut [u8]) -> usize {
    for (s, b) in pcm.iter().zip(out.chunks_exact_mut(2)) {
        // `as` saturates, so overdriven input clips instead of wrapping.
        b.copy_from_slice(&((s * 32768.0).round() as i16).to_le_bytes());
    }
    pcm.len() * 2
}

/// Returns samples per channel.
pub fn decode_pcm16(data: &[u8], out: &mut [f32]) -> usize {
    let n = (data.len() / 2).min(out.len()) / CHANNELS * CHANNELS;
    for (b, s) in data.chunks_exact(2).zip(&mut out[..n]) {
        *s = i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0;
    }
    n / CHANNELS
}

/// Samples per PCM packet. 10 ms of PCM exceeds an Ethernet frame, so it is sent as two packets.
pub const fn pcm_packet_samples(frame: FrameDuration) -> usize {
    match frame {
        FrameDuration::Ms10 => FrameDuration::Ms5.samples(),
        shorter => shorter.samples(),
    }
}
