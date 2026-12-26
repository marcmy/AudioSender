//! Processor time the sender spends on turning captured audio into packets, and both sides spend
//! on a microphone: `cargo run --release --example encode_cost`
use audio_sender::audio::codec::OpusDecoder;
use audio_sender::audio::packetizer::{Packetizer, PacketizerSettings, Wanted};
use audio_sender::audio::types::FrameDuration;
use audio_sender::network::protocol::decode_microphone;
use std::time::Instant;

const SECONDS: usize = 60;

fn main() {
    // Chords plus noise: harder to encode than silence or a single tone.
    let mut random = 1u32;
    let audio: Vec<f32> = (0..48_000 * SECONDS)
        .flat_map(|n| {
            let t = n as f32 / 48_000.0;
            let chord: f32 = [220.0, 277.2, 329.6, 1760.0, 5000.0]
                .iter()
                .map(|f| (t * f * std::f32::consts::TAU).sin())
                .sum();
            let mut noise = || {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                random as f32 / u32::MAX as f32 - 0.5
            };
            [chord * 0.1 + noise() * 0.2, chord * 0.1 + noise() * 0.2]
        })
        .collect();

    println!("| Format | Audio per packet | One processor core | Network |");
    println!("|---|---|---|---|");
    for (name, opus) in [("Opus 192 kbit/s", true), ("PCM", false)] {
        for frame in FrameDuration::ALL {
            if !opus && frame == FrameDuration::Ms10 {
                continue; // sent as two packets of 5 ms
            }
            let settings = PacketizerSettings { frame, bitrate_bps: 192_000, gain: 1.0 };
            let mut packetizer = Packetizer::new(1, settings).unwrap();
            let wanted = Wanted { opus, pcm: !opus, legacy: false };
            let mut bytes = 0;
            let start = Instant::now();
            for block in audio.chunks(960) {
                // 28 bytes of IP and UDP headers
                packetizer.push(block, 0, wanted, |_, p| bytes += p.len() + 28).unwrap();
            }
            let share = start.elapsed().as_secs_f64() / SECONDS as f64 * 100.0;
            let kbps = bytes * 8 / SECONDS / 1000;
            println!("| {name} | {frame} | {share:.2} % | {kbps} kbit/s |");
        }
    }

    // The microphone: one channel, sent as two identical ones.
    let mono: Vec<f32> = audio.chunks(2).flat_map(|f| [f[0]; 2]).collect();
    let settings = PacketizerSettings { frame: FrameDuration::Ms5, bitrate_bps: 64_000, gain: 1.0 };
    let mut packetizer = Packetizer::microphone(1, settings).unwrap();
    let wanted = Wanted { opus: true, pcm: false, legacy: false };
    let mut packets = vec![];
    let start = Instant::now();
    for block in mono.chunks(960) {
        packetizer.push(block, 0, wanted, |_, p| packets.push(p.to_vec())).unwrap();
    }
    let encode = start.elapsed().as_secs_f64() / SECONDS as f64 * 100.0;
    let mut decoder = OpusDecoder::new().unwrap();
    let mut pcm = [0f32; 960];
    let start = Instant::now();
    for packet in &packets {
        decoder.decode(decode_microphone(packet).unwrap().1, &mut pcm).unwrap();
    }
    let decode = start.elapsed().as_secs_f64() / SECONDS as f64 * 100.0;
    let kbps = packets.iter().map(|p| p.len() + 28).sum::<usize>() * 8 / SECONDS / 1000;
    println!();
    println!("Microphone, Opus 64 kbit/s, 5 ms: {kbps} kbit/s on the network,");
    println!("{encode:.2} % of a core to encode (receiver), {decode:.2} % to decode (sender)");
}
