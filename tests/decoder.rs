//! Receiver decode path: loss concealment keeps the timeline intact.
use audio_sender::audio::decoder::{DecoderStats, StreamDecoder};
use audio_sender::audio::packetizer::*;
use audio_sender::audio::playout::{playout, PlayoutShared};
use audio_sender::audio::types::*;
use audio_sender::network::protocol::*;
use std::sync::Arc;

/// Streams two seconds of a tone, drops the packets `drop` selects, returns what is played.
fn play(codec: Codec, legacy: bool, drop: impl Fn(u32) -> bool) -> (Vec<f32>, DecoderStats) {
    let settings =
        PacketizerSettings { frame: FrameDuration::Ms5, bitrate_bps: 256_000, gain: 1.0 };
    let mut packetizer = Packetizer::new(1, settings).unwrap();
    // Plenty of buffer, so that a late block cannot interrupt playback and shift it.
    let (writer, mut out) = playout(Arc::new(PlayoutShared::new(40.0, 400.0)), 48_000);
    let mut decoder = StreamDecoder::new().unwrap();
    decoder.set_writer(Some(writer));
    let wanted = Wanted {
        opus: !legacy && codec == Codec::Opus,
        pcm: !legacy && codec == Codec::Pcm16,
        legacy,
    };
    let (mut heard, mut buf) = (vec![], vec![0f32; 960]);
    for block in 0..200u64 {
        let t = block * 10_000;
        let pcm: Vec<f32> = (block * 480..(block + 1) * 480)
            .flat_map(|n| {
                let s = (n as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin() as f32 * 0.5;
                [s, s]
            })
            .collect();
        packetizer
            .push(&pcm, t, wanted, |_, bytes| match ServerMessage::decode(bytes).unwrap() {
                ServerMessage::Audio { header, payload } if !drop(header.sequence) => {
                    decoder.on_audio(&header, payload, t, None)
                }
                ServerMessage::LegacyAudio { sequence, payload } if !drop(sequence) => {
                    decoder.on_legacy_audio(sequence, payload, t)
                }
                _ => {}
            })
            .unwrap();
        out.render(&mut buf, 2, t + 1_000, 0);
        decoder.poll(t + 4_000); // the network thread wakes up to give up on missing packets
        heard.extend(buf.iter().step_by(2));
    }
    (heard, decoder.stats())
}

#[test]
fn intact_stream_plays_cleanly_in_every_format() {
    for (codec, legacy) in [(Codec::Opus, false), (Codec::Pcm16, false), (Codec::Opus, true)] {
        let (heard, stats) = play(codec, legacy, |_| false);
        let peak = heard[48_000..].iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((peak - 0.5).abs() < 0.03, "{codec:?} legacy={legacy}: {peak}");
        assert_eq!((stats.lost, stats.received), (0, 400));
    }
}

#[test]
fn lost_packets_are_concealed_without_clicks_or_time_shift() {
    for codec in [Codec::Opus, Codec::Pcm16] {
        let (heard, stats) = play(codec, false, |sequence| sequence % 50 == 33);
        assert_eq!(stats.lost, 8);
        let step = heard[24_000..].windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        assert!(step < 0.08, "{codec:?}: step {step}");

        let (clean, _) = play(codec, false, |_| false);
        let close = heard[90_000..]
            .iter()
            .zip(&clean[90_000..])
            .filter(|(a, b)| (*a - *b).abs() < 0.1)
            .count();
        let share = close as f32 / (heard.len() - 90_000) as f32;
        // Opus takes a few packets to converge after each loss. A shifted tone scores below 0.1.
        assert!(share > 0.75, "{codec:?}: timeline shifted, only {share} lines up");
    }
}

#[test]
fn without_an_output_device_packets_are_discarded_not_queued() {
    let mut decoder = StreamDecoder::new().unwrap();
    for sequence in 0..10_000 {
        let header = AudioHeader {
            codec: Codec::Pcm16,
            frame_samples: 2,
            stream_id: 1,
            sequence,
            capture_us: 0,
        };
        decoder.on_audio(&header, &[0; 8], 0, None);
    }
    assert_eq!(decoder.stats().received, 10_000);
}
