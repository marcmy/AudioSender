//! Packets in, samples out: reordering, decoding and loss concealment on the network thread.

use super::codec::{decode_pcm16, OpusDecoder};
use super::playout::RingWriter;
use super::reorder::{PacketInfo, Pop, Pushed, Reorder};
use super::types::{CHANNELS, MAX_FRAME_SAMPLES};
use crate::network::protocol::{AudioHeader, Codec};
use anyhow::Result;

/// Samples over which PCM is faded back in after a loss (1 ms).
const PCM_FADE: usize = 48;
/// Per-sample decay of the last value while PCM packets are missing.
const PCM_DECAY: f32 = 0.95;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DecoderStats {
    pub received: u64,
    /// Never arrived, or arrived too late, and were concealed.
    pub lost: u64,
    pub late: u64,
    pub undecodable: u64,
}

/// Avoids clicks around missing PCM packets.
#[derive(Default)]
struct PcmConcealer {
    last: [f32; CHANNELS],
    fading: bool,
}

impl PcmConcealer {
    fn conceal(&mut self, out: &mut [f32]) {
        for frame in out.chunks_exact_mut(CHANNELS) {
            for (last, s) in self.last.iter_mut().zip(frame) {
                *last *= PCM_DECAY;
                *s = *last;
            }
        }
        self.fading = true;
    }

    fn received(&mut self, pcm: &mut [f32]) {
        if std::mem::take(&mut self.fading) {
            for (i, frame) in pcm.chunks_exact_mut(CHANNELS).take(PCM_FADE).enumerate() {
                let up = (i + 1) as f32 / PCM_FADE as f32;
                for (last, s) in self.last.iter_mut().zip(frame) {
                    *last *= PCM_DECAY;
                    *s = *s * up + *last * (1.0 - up);
                }
            }
        }
        if let Some(frame) = pcm.last_chunk::<CHANNELS>() {
            self.last = *frame;
        }
    }
}

pub struct StreamDecoder {
    reorder: Reorder,
    opus: OpusDecoder,
    pcm: PcmConcealer,
    writer: Option<RingWriter>,
    samples: Box<[f32]>,
    last_codec: Codec,
    last_frames: usize,
    stats: DecoderStats,
}

impl StreamDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            reorder: Reorder::new(),
            opus: OpusDecoder::new()?,
            pcm: PcmConcealer::default(),
            writer: None,
            samples: vec![0.0; MAX_FRAME_SAMPLES * CHANNELS].into_boxed_slice(),
            last_codec: Codec::Opus,
            last_frames: 0,
            stats: DecoderStats::default(),
        })
    }

    /// Connects to a new output stream. Without one, audio is discarded.
    pub fn set_writer(&mut self, writer: Option<RingWriter>) {
        self.writer = writer;
    }

    pub fn stats(&self) -> DecoderStats {
        self.stats
    }

    /// True if [`Self::poll`] should be called within a few milliseconds.
    pub fn is_holding(&self) -> bool {
        self.reorder.is_holding()
    }

    /// The sender started a new, unrelated stream.
    pub fn restart(&mut self) {
        self.reorder.reset();
        self.begin_stream();
    }

    fn begin_stream(&mut self) {
        let _ = self.opus.reset();
        self.pcm = PcmConcealer::default();
        if let Some(writer) = &mut self.writer {
            writer.restart();
        }
    }

    pub fn on_audio(
        &mut self,
        header: &AudioHeader,
        payload: &[u8],
        now_us: u64,
        capture_us: Option<i64>,
    ) {
        let info =
            PacketInfo { codec: header.codec, frame_samples: header.frame_samples, capture_us };
        self.on_packet(header.sequence, payload, Some(info), now_us);
    }

    pub fn on_legacy_audio(&mut self, sequence: u32, payload: &[u8], now_us: u64) {
        self.on_packet(sequence, payload, None, now_us);
    }

    fn on_packet(&mut self, sequence: u32, data: &[u8], info: Option<PacketInfo>, now_us: u64) {
        self.stats.received += 1;
        match self.reorder.push(sequence, data, info, now_us) {
            Pushed::Restarted => self.begin_stream(),
            Pushed::Late => self.stats.late += 1,
            Pushed::Invalid => self.stats.undecodable += 1,
            Pushed::Stored | Pushed::Duplicate => {}
        }
        self.poll(now_us);
    }

    /// Passes on everything that is ready, giving up on packets that have been missing too long.
    pub fn poll(&mut self, now_us: u64) {
        loop {
            let (frames, capture_us) = match self.reorder.pop(now_us) {
                Pop::Empty => return,
                Pop::Lost => {
                    self.stats.lost += 1;
                    let out = &mut self.samples[..self.last_frames * CHANNELS];
                    if out.is_empty() {
                        continue;
                    }
                    match self.last_codec {
                        Codec::Pcm16 => self.pcm.conceal(out),
                        Codec::Opus => {
                            if self.opus.conceal(out).is_err() {
                                out.fill(0.0);
                            }
                        }
                    }
                    (self.last_frames, None)
                }
                Pop::Packet(packet) => {
                    if self.writer.is_none() {
                        continue;
                    }
                    let codec = packet.info.map_or(Codec::Opus, |i| i.codec);
                    let decoded = match codec {
                        Codec::Opus => self.opus.decode(packet.payload(), &mut self.samples).ok(),
                        Codec::Pcm16 => {
                            let n = decode_pcm16(packet.payload(), &mut self.samples);
                            self.pcm.received(&mut self.samples[..n * CHANNELS]);
                            Some(n)
                        }
                    };
                    let Some(frames) = decoded.filter(|n| *n > 0) else {
                        self.stats.undecodable += 1;
                        continue;
                    };
                    self.last_codec = codec;
                    self.last_frames = frames;
                    (frames, packet.info.and_then(|i| i.capture_us))
                }
            };
            if let Some(writer) = &mut self.writer {
                writer.write(&self.samples[..frames * CHANNELS], now_us, capture_us);
            }
        }
    }
}
