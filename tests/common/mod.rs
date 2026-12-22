//! Deterministic network simulator.
//!
//! Drives the real receiver code (reorder -> decode -> ring -> playout) on a virtual clock, with a
//! modelled sender, network and output device. Nothing here touches sockets or sound hardware, so
//! an hour of audio runs in seconds and always gives the same answer.
#![allow(dead_code)]

use audio_sender::audio::codec::encode_pcm16;
use audio_sender::audio::decoder::StreamDecoder;
use audio_sender::audio::playout::{playout, PlayoutShared};
use audio_sender::network::protocol::{AudioHeader, Codec};
use std::sync::Arc;

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn unit(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn exp(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.unit()).ln()
    }
}

/// Network model. Delays in milliseconds.
#[derive(Clone, Copy)]
pub struct Net {
    pub name: &'static str,
    pub base: f64,
    /// Mean of exponentially distributed extra delay.
    pub jitter: f64,
    /// Chance per capture block of an extra delay of up to `spike`.
    pub spike_chance: f64,
    pub spike: f64,
    /// Independent packet loss.
    pub loss: f64,
    /// Chance that a packet is overtaken by the next one.
    pub swap: f64,
    /// Every `stall_every` seconds nothing is delivered for `stall` ms, then everything at once.
    pub stall_every: f64,
    pub stall: f64,
}

pub const IDEAL: Net = Net {
    name: "Ideal",
    base: 0.2,
    jitter: 0.0,
    spike_chance: 0.0,
    spike: 0.0,
    loss: 0.0,
    swap: 0.0,
    stall_every: 0.0,
    stall: 0.0,
};
pub const WIRED: Net = Net { name: "Wired LAN", jitter: 0.05, ..IDEAL };
pub const WIFI_GOOD: Net =
    Net { name: "Good Wi-Fi", base: 1.5, jitter: 0.8, spike_chance: 0.002, spike: 6.0, ..IDEAL };
pub const WIFI_BUSY: Net = Net {
    name: "Busy Wi-Fi",
    base: 3.0,
    jitter: 3.0,
    spike_chance: 0.01,
    spike: 25.0,
    loss: 0.005,
    swap: 0.002,
    ..IDEAL
};
pub const STALLS: Net =
    Net { name: "Good Wi-Fi, 60 ms stall every 5 s", stall_every: 5.0, stall: 60.0, ..WIFI_GOOD };

pub struct Sim {
    pub net: Net,
    pub seconds: f64,
    /// How fast the sender's audio clock runs relative to the receiver's, in parts per million.
    pub drift_ppm: f64,
    /// Audio handed over per capture wake-up.
    pub batch_frames: usize,
    pub packet_frames: usize,
    pub device_rate: u32,
    pub callback_frames: usize,
    pub channels: usize,
    pub safety_ms: f32,
    pub max_ms: f32,
    /// Sender produces nothing in these [from, to) ranges, in seconds.
    pub pauses: Vec<(f64, f64)>,
    /// Network conditions switch to the given ones at the given second.
    pub switch: Option<(f64, Net)>,
    /// Replace the test tone with a click once per second.
    pub clicks: bool,
    pub seed: u64,
}

impl Default for Sim {
    fn default() -> Self {
        Self {
            net: WIRED,
            seconds: 60.0,
            drift_ppm: 0.0,
            batch_frames: 480,
            packet_frames: 240,
            device_rate: 48_000,
            callback_frames: 128,
            channels: 2,
            safety_ms: 3.0,
            max_ms: 80.0,
            pauses: vec![],
            switch: None,
            clicks: false,
            seed: 1,
        }
    }
}

/// One second of the run.
#[derive(Clone, Copy, Debug, Default)]
pub struct Second {
    pub latency_ms: f32,
    pub underruns: u32,
    pub drift_ppm: f32,
}

pub struct Report {
    pub seconds: Vec<Second>,
    pub underruns: u32,
    pub outages: u32,
    pub trims: u32,
    pub max_buffered_ms: f32,
    pub lost: u64,
    /// Left channel, kept only for runs up to 60 s.
    pub output: Vec<f32>,
    /// Virtual capture time of each click, in ms.
    pub clicks_ms: Vec<f64>,
}

impl Report {
    /// Mean latency the app reported over seconds `[from, to)`.
    pub fn latency(&self, from: usize, to: usize) -> f32 {
        let s = &self.seconds[from..to.min(self.seconds.len())];
        s.iter().map(|s| s.latency_ms).sum::<f32>() / s.len() as f32
    }
    pub fn underruns(&self, from: usize, to: usize) -> u32 {
        self.seconds[from..to.min(self.seconds.len())].iter().map(|s| s.underruns).sum()
    }
}

struct Packet {
    arrival: u64,
    sequence: u32,
    capture_us: u64,
    first_frame: u64,
}

impl Sim {
    pub fn run(&self) -> Report {
        let mut rng = Rng::new(self.seed);
        let batch_us = self.batch_frames as f64 / 48_000.0 * 1e6 / (1.0 + self.drift_ppm * 1e-6);
        let callback_us = self.callback_frames as f64 / self.device_rate as f64 * 1e6;
        let total_us = (self.seconds * 1e6) as u64;

        let shared = Arc::new(PlayoutShared::new(self.safety_ms, self.max_ms));
        let (writer, mut out) = playout(shared.clone(), self.device_rate);
        let mut decoder = StreamDecoder::new().unwrap();
        decoder.set_writer(Some(writer));

        let mut in_flight: Vec<Packet> = vec![];
        let (mut sequence, mut batch, mut last_arrival, mut frame) = (0u32, 0u64, 0u64, 0u64);
        let mut buf = vec![0f32; self.callback_frames * self.channels];
        let mut pcm = vec![0f32; self.packet_frames * 2];
        let mut wire = vec![0u8; self.packet_frames * 4];

        let mut report = Report {
            seconds: vec![],
            underruns: 0,
            outages: 0,
            trims: 0,
            max_buffered_ms: 0.0,
            lost: 0,
            output: vec![],
            clicks_ms: vec![],
        };
        let (mut latency_sum, mut latency_n, mut last_underruns) = (0f64, 0u32, 0u32);

        for k in 0u64.. {
            let callback = 1_000.0 + k as f64 * callback_us + rng.unit() * 200.0;
            let now = callback as u64;
            if now >= total_us {
                break;
            }
            // Sender and network, up to this moment.
            while batch as f64 * batch_us <= callback {
                let captured = batch as f64 * batch_us;
                batch += 1;
                let second = captured / 1e6;
                if self.pauses.iter().any(|p| second >= p.0 && second < p.1) {
                    continue;
                }
                let net = match &self.switch {
                    Some((at, net)) if second >= *at => net,
                    _ => &self.net,
                };
                let mut delay = net.base + rng.exp(net.jitter);
                if rng.unit() < net.spike_chance {
                    delay += rng.unit() * net.spike;
                }
                if net.stall_every > 0.0 && second >= net.stall_every {
                    let into = second % net.stall_every * 1e3;
                    if into < net.stall {
                        delay += net.stall - into;
                    }
                }
                // A batch is sent once all of it has been captured.
                let sent = captured + batch_us + rng.unit() * 100.0;
                let base = ((sent + delay * 1e3) as u64).max(last_arrival);
                last_arrival = base;
                for p in 0..self.batch_frames / self.packet_frames {
                    let offset_us = (p * self.packet_frames) as f64 / 0.048;
                    if rng.unit() >= net.loss {
                        let overtaken = if rng.unit() < net.swap { 1_000 } else { 0 };
                        in_flight.push(Packet {
                            arrival: base + p as u64 * 20 + overtaken,
                            sequence,
                            capture_us: (captured + offset_us) as u64,
                            first_frame: frame,
                        });
                    }
                    if frame % 48_000 == 0 {
                        report.clicks_ms.push((captured + offset_us) / 1e3);
                    }
                    sequence = sequence.wrapping_add(1);
                    frame += self.packet_frames as u64;
                }
            }
            // Deliver.
            in_flight.sort_by_key(|p| (p.arrival, p.sequence));
            let due = in_flight.iter().take_while(|p| p.arrival <= now).count();
            for packet in in_flight.drain(..due) {
                for (i, f) in pcm.chunks_exact_mut(2).enumerate() {
                    f.fill(self.sample(packet.first_frame + i as u64));
                }
                let len = encode_pcm16(&pcm, &mut wire);
                let header = AudioHeader {
                    codec: Codec::Pcm16,
                    frame_samples: self.packet_frames as u16,
                    stream_id: 1,
                    sequence: packet.sequence,
                    capture_us: packet.capture_us,
                };
                let captured = Some(packet.capture_us as i64);
                decoder.on_audio(&header, &wire[..len], packet.arrival, captured);
            }
            decoder.poll(now);
            // Output device.
            out.render(&mut buf, self.channels, now, 0);
            if self.seconds <= 60.0 {
                report.output.extend(buf.iter().step_by(self.channels));
            }

            let stats = shared.stats();
            if let Some(latency) = stats.software_latency_ms {
                latency_sum += latency as f64;
                latency_n += 1;
            }
            report.max_buffered_ms = report.max_buffered_ms.max(stats.buffered_ms);
            if (report.seconds.len() + 1) as u64 * 1_000_000 <= now {
                report.seconds.push(Second {
                    latency_ms: (latency_sum / latency_n.max(1) as f64) as f32,
                    underruns: stats.underruns - last_underruns,
                    drift_ppm: stats.drift_ppm,
                });
                (latency_sum, latency_n, last_underruns) = (0.0, 0, stats.underruns);
            }
        }
        let stats = shared.stats();
        report.underruns = stats.underruns;
        report.outages = stats.outages;
        report.trims = stats.trims;
        report.lost = decoder.stats().lost;
        report
    }

    fn sample(&self, n: u64) -> f32 {
        if self.clicks {
            return if n % 48_000 == 0 { 0.9 } else { 0.0 };
        }
        (n as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin() as f32 * 0.5
    }
}
