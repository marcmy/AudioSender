//! Reordering, duplicate and loss handling.
use audio_sender::audio::reorder::*;

const HOLD: u64 = REORDER_HOLD_US;

fn drain(r: &mut Reorder, now: u64) -> Vec<String> {
    let mut out = vec![];
    loop {
        match r.pop(now) {
            Pop::Packet(p) => out.push(p.sequence.to_string()),
            Pop::Lost => out.push("lost".into()),
            Pop::Empty => return out,
        }
    }
}

fn push(r: &mut Reorder, sequence: u32, now: u64) -> Pushed {
    r.push(sequence, &[sequence as u8], None, now)
}

#[test]
fn in_order_packets_pass_straight_through() {
    let mut r = Reorder::new();
    for s in 10..13 {
        assert_eq!(push(&mut r, s, 0), Pushed::Stored);
        assert_eq!(drain(&mut r, 0), [s.to_string()]);
    }
}

#[test]
fn swapped_packets_are_put_back_in_order_without_loss() {
    let mut r = Reorder::new();
    push(&mut r, 1, 0);
    assert_eq!(drain(&mut r, 0), ["1"]);
    push(&mut r, 3, 10);
    assert!(drain(&mut r, 10).is_empty(), "waits for 2");
    push(&mut r, 2, 20);
    assert_eq!(drain(&mut r, 20), ["2", "3"]);
}

#[test]
fn missing_packet_is_declared_lost_after_the_hold_time() {
    let mut r = Reorder::new();
    push(&mut r, 1, 0);
    drain(&mut r, 0);
    push(&mut r, 3, 100);
    assert!(drain(&mut r, 100 + HOLD - 1).is_empty());
    assert_eq!(drain(&mut r, 100 + HOLD), ["lost", "3"]);
}

#[test]
fn missing_packet_is_declared_lost_once_enough_later_ones_arrive() {
    let mut r = Reorder::new();
    push(&mut r, 1, 0);
    drain(&mut r, 0);
    for s in 3..6 {
        push(&mut r, s, 1);
    }
    assert_eq!(drain(&mut r, 1), ["lost", "3", "4", "5"]);
}

#[test]
fn duplicates_and_late_packets_are_dropped() {
    let mut r = Reorder::new();
    push(&mut r, 1, 0);
    push(&mut r, 2, 0);
    assert_eq!(push(&mut r, 2, 0), Pushed::Duplicate);
    drain(&mut r, 0);
    assert_eq!(push(&mut r, 1, 0), Pushed::Late);
    assert!(drain(&mut r, 0).is_empty());
}

#[test]
fn sequence_wraps_around() {
    let mut r = Reorder::new();
    push(&mut r, u32::MAX, 0);
    push(&mut r, 1, 0);
    push(&mut r, 0, 0);
    assert_eq!(drain(&mut r, 0), [u32::MAX.to_string(), "0".into(), "1".into()]);
}

#[test]
fn a_long_gap_restarts_instead_of_concealing_everything() {
    let mut r = Reorder::new();
    push(&mut r, 1, 0);
    drain(&mut r, 0);
    assert_eq!(push(&mut r, 5000, 0), Pushed::Restarted);
    assert_eq!(drain(&mut r, 0), ["5000"]);
}

#[test]
fn a_sender_that_restarts_at_zero_is_followed() {
    let mut r = Reorder::new();
    push(&mut r, 90_000, 0);
    drain(&mut r, 0);
    assert_eq!(push(&mut r, 0, 0), Pushed::Restarted);
    assert_eq!(drain(&mut r, 0), ["0"]);
}

#[test]
fn oversized_payload_is_refused() {
    let mut r = Reorder::new();
    assert_eq!(r.push(0, &[0u8; 5000], None, 0), Pushed::Invalid);
}

#[test]
fn an_old_packet_of_the_same_stream_never_restarts_it() {
    // Version 2 packets name their stream, so a sender restart shows as a new stream id.
    // Anything older within one stream is only late, however late.
    let info = Some(PacketInfo {
        codec: audio_sender::network::protocol::Codec::Opus,
        frame_samples: 240,
        capture_us: None,
    });
    let mut r = Reorder::new();
    for s in 0..=100 {
        r.push(s, &[1], info, 0);
        drain(&mut r, 0);
    }
    assert_eq!(r.push(36, &[1], info, 0), Pushed::Late, "65 behind");
    for _ in 0..30 {
        assert_eq!(r.push(99, &[1], info, 0), Pushed::Late, "many late ones in a row");
    }
    assert!(drain(&mut r, 0).is_empty(), "none of them is played again");
    assert_eq!(r.push(101, &[1], info, 0), Pushed::Stored);
}
