//! Codecs: low-delay configuration, frame durations, bitrate, PCM.
use audio_sender::audio::codec::*;
use audio_sender::audio::types::*;
use audio_sender::network::protocol::{AUDIO_HEADER_LEN, MAX_DATAGRAM};

fn tone(frames: usize, start: usize) -> Vec<f32> {
    (start..start + frames)
        .flat_map(|n| {
            let s = (n as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5;
            [s, s]
        })
        .collect()
}

#[test]
fn opus_runs_in_restricted_low_delay_mode() {
    let mut e = OpusEncoder::new(192_000).unwrap();
    // 2.5 ms look-ahead. The general "audio" mode 0.1.0 used has 6.5 ms (312 frames).
    assert_eq!(e.lookahead_frames().unwrap(), 120);
}

#[test]
fn opus_round_trips_every_frame_duration() {
    for d in FrameDuration::ALL {
        let mut encoder = OpusEncoder::new(192_000).unwrap();
        let mut decoder = OpusDecoder::new().unwrap();
        let (mut packet, mut out) = ([0u8; 1400], [0f32; MAX_FRAME_SAMPLES * 2]);
        let mut heard = vec![];
        for i in 0..200 {
            let n = encoder.encode(&tone(d.samples(), i * d.samples()), &mut packet).unwrap();
            assert_eq!(decoder.decode(&packet[..n], &mut out).unwrap(), d.samples());
            heard.extend_from_slice(&out[..d.samples() * 2]);
        }
        let settled = &heard[heard.len() / 2..];
        let rms = (settled.iter().map(|s| s * s).sum::<f32>() / settled.len() as f32).sqrt();
        assert!((rms - 0.3535).abs() < 0.02, "{d}: rms {rms}");
    }
}

/// Bits used for one second of noise.
fn bits_per_second(bps: i32) -> f32 {
    let mut encoder = OpusEncoder::new(bps).unwrap();
    let mut packet = [0u8; 1400];
    let mut x = 1u32;
    let mut noise = || {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (x >> 16) as f32 / 65_536.0 - 0.5
    };
    let mut bytes = 0;
    for _ in 0..200 {
        let block: Vec<f32> = (0..480).map(|_| noise()).collect();
        bytes += encoder.encode(&block, &mut packet).unwrap();
    }
    bytes as f32 * 8.0
}

#[test]
fn bitrate_setting_controls_packet_size() {
    for bps in [64_000, 192_000, 320_000] {
        let actual = bits_per_second(bps);
        assert!((actual / bps as f32 - 1.0).abs() < 0.15, "asked {bps}, got {actual}");
    }
}

#[test]
fn bitrate_can_change_while_running() {
    let mut e = OpusEncoder::new(64_000).unwrap();
    e.set_bitrate(320_000).unwrap();
    assert_eq!(e.bitrate().unwrap(), 320_000);
}

#[test]
fn pcm_is_bit_exact_for_16_bit_audio() {
    let src: Vec<f32> =
        [-32768i32, -1, 0, 1, 12345, 32767].iter().map(|s| *s as f32 / 32768.0).collect();
    let (mut wire, mut back) = ([0u8; 12], [0f32; 6]);
    assert_eq!(encode_pcm16(&src, &mut wire), 12);
    assert_eq!(decode_pcm16(&wire, &mut back), 3);
    assert_eq!(&back[..], &src[..]);
}

#[test]
fn pcm_clips_instead_of_wrapping() {
    let (mut wire, mut back) = ([0u8; 4], [0f32; 2]);
    encode_pcm16(&[3.0, -3.0], &mut wire);
    decode_pcm16(&wire, &mut back);
    assert!(back[0] > 0.999 && back[1] == -1.0);
}

#[test]
fn pcm_packets_fit_in_one_datagram_for_every_frame_setting() {
    for d in FrameDuration::ALL {
        let n = pcm_packet_samples(d);
        assert_eq!(d.samples() % n, 0);
        assert!(AUDIO_HEADER_LEN + n * 4 <= MAX_DATAGRAM);
    }
}
