//! Sender pipeline: framing, timestamps, per-receiver codec, idle cost.
use audio_sender::audio::packetizer::*;
use audio_sender::audio::types::*;
use audio_sender::network::protocol::*;

fn settings(frame: FrameDuration) -> PacketizerSettings {
    PacketizerSettings { frame, bitrate_bps: 192_000, gain: 1.0 }
}

const OPUS: Wanted = Wanted { opus: true, pcm: false, legacy: false };
const PCM: Wanted = Wanted { opus: false, pcm: true, legacy: false };
const NOBODY: Wanted = Wanted { opus: false, pcm: false, legacy: false };
const ALL: Wanted = Wanted { opus: true, pcm: true, legacy: true };

#[derive(Debug, PartialEq)]
struct Sent {
    kind: PacketKind,
    sequence: u32,
    capture_us: u64,
    len: usize,
}

fn push(p: &mut Packetizer, frames: usize, at: u64, wanted: Wanted) -> Vec<Sent> {
    let mut sent = vec![];
    p.push(&vec![0.25f32; frames * 2], at, wanted, |kind, bytes| {
        sent.push(match ServerMessage::decode(bytes).unwrap() {
            ServerMessage::Audio { header, payload } => {
                assert_eq!(kind, PacketKind::Current(header.codec));
                Sent {
                    kind,
                    sequence: header.sequence,
                    capture_us: header.capture_us,
                    len: payload.len(),
                }
            }
            ServerMessage::LegacyAudio { sequence, payload } => {
                assert_eq!(kind, PacketKind::Legacy);
                Sent { kind, sequence, capture_us: 0, len: payload.len() }
            }
            other => panic!("{other:?}"),
        })
    })
    .unwrap();
    sent
}

#[test]
fn one_capture_block_becomes_evenly_timed_packets() {
    let mut p = Packetizer::new(1, settings(FrameDuration::Ms2_5)).unwrap();
    let sent = push(&mut p, 480, 1_000_000, OPUS);
    let timing: Vec<_> = sent.iter().map(|s| (s.sequence, s.capture_us)).collect();
    // Opus returns the sound 2.5 ms late, so what a packet contains is that much older.
    assert_eq!(timing, [(0, 997_500), (1, 1_000_000), (2, 1_002_500), (3, 1_005_000)]);
}

#[test]
fn odd_sized_capture_blocks_keep_exact_timestamps() {
    let kind = PacketKind::Current(Codec::Pcm16);
    let mut p = Packetizer::new(1, settings(FrameDuration::Ms5)).unwrap();
    assert!(push(&mut p, 144, 0, PCM).is_empty());
    let sent = push(&mut p, 144, 3_000, PCM);
    assert_eq!(sent, [Sent { kind, sequence: 0, capture_us: 0, len: 960 }]);
    // 48 frames (1 ms) of the second block are still queued.
    let sent = push(&mut p, 192, 6_000, PCM);
    assert_eq!(sent, [Sent { kind, sequence: 1, capture_us: 5_000, len: 960 }]);
}

#[test]
fn nothing_is_produced_when_nobody_listens() {
    let mut p = Packetizer::new(1, settings(FrameDuration::Ms5)).unwrap();
    assert!(push(&mut p, 4800, 0, NOBODY).is_empty());
}

#[test]
fn receivers_with_different_formats_are_served_together() {
    let mut p = Packetizer::new(1, settings(FrameDuration::Ms10)).unwrap();
    let sent = push(&mut p, 480, 0, ALL);
    let count = |kind| sent.iter().filter(|s| s.kind == kind).count();
    assert_eq!(count(PacketKind::Current(Codec::Opus)), 1);
    assert_eq!(count(PacketKind::Current(Codec::Pcm16)), 2);
    assert_eq!(count(PacketKind::Legacy), 1);
}

#[test]
fn gain_is_applied() {
    let quiet = PacketizerSettings { gain: 0.5, ..settings(FrameDuration::Ms5) };
    let mut p = Packetizer::new(1, quiet).unwrap();
    let mut packets = 0;
    p.push(&[0.5; 480], 0, PCM, |_, b| {
        packets += 1;
        let s = i16::from_le_bytes([b[AUDIO_HEADER_LEN], b[AUDIO_HEADER_LEN + 1]]);
        assert_eq!(s, 8192);
    })
    .unwrap();
    assert_eq!(packets, 1);
}

#[test]
fn settings_apply_to_a_running_stream() {
    let mut p = Packetizer::new(1, settings(FrameDuration::Ms10)).unwrap();
    push(&mut p, 480, 0, OPUS);
    p.apply(settings(FrameDuration::Ms5)).unwrap();
    let sequences: Vec<_> = push(&mut p, 480, 10_000, OPUS).iter().map(|s| s.sequence).collect();
    assert_eq!(sequences, [1, 2], "sequence continues");
}

#[test]
fn microphone_packets_are_marked_as_such() {
    let mut p = Packetizer::microphone(7, settings(FrameDuration::Ms5)).unwrap();
    let mut sent = vec![];
    p.push(&[0.25f32; 480 * 2], 1_000_000, OPUS, |kind, bytes| {
        assert_eq!(kind, PacketKind::Current(Codec::Opus));
        assert_eq!(ServerMessage::decode(bytes), None, "a receiver must not play it");
        let (header, payload) = decode_microphone(bytes).expect("microphone audio");
        assert!(!payload.is_empty());
        sent.push((header.stream_id, header.sequence));
    })
    .unwrap();
    assert_eq!(sent, [(7, 0), (7, 1)]);
}

#[test]
fn closing_the_microphone_drops_its_unfinished_packet() {
    let mut p = Packetizer::microphone(7, settings(FrameDuration::Ms5)).unwrap();
    let mut sent = vec![];
    let mut keep = |_: PacketKind, bytes: &[u8]| {
        let (header, _) = decode_microphone(bytes).unwrap();
        sent.push((header.sequence, header.capture_us));
    };
    // 100 of a packet's 240 frames, then the microphone closes.
    p.push(&[0.25f32; 100 * 2], 1_000_000, OPUS, &mut keep).unwrap();
    p.discard_partial();
    // Opened again a second later: its first packet holds only new sound.
    p.push(&[0.25f32; 240 * 2], 2_000_000, OPUS, &mut keep).unwrap();
    assert_eq!(sent.len(), 1);
    let (sequence, capture_us) = sent[0];
    assert_eq!(sequence, 0, "the sequence goes on, so the sender keeps the stream");
    assert!(capture_us > 1_900_000, "timed by the new sound: {capture_us}");
}
