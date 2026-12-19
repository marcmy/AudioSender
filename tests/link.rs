//! Receiver-side connection state: keepalive, reconnection, sleep/wake, 0.1.0 fallback.
use audio_sender::network::link::*;

const MS: u64 = 1_000;
const S: u64 = 1_000_000;

/// Steps the link in 10 ms ticks; returns how many (hellos, legacy handshakes) it asked for.
fn run(link: &mut Link, from: u64, to: u64, input: Option<LinkInput>) -> (usize, usize) {
    let (mut hellos, mut legacy) = (0, 0);
    for t in (from..to).step_by(10 * MS as usize) {
        let due = link.poll(t);
        hellos += due.hello as usize;
        legacy += due.legacy as usize;
        if let Some(input) = input {
            link.on_input(input, t);
        }
    }
    (hellos, legacy)
}

#[test]
fn connects_on_first_reply_and_settles_to_a_slow_keepalive() {
    let mut l = Link::new();
    assert_eq!(l.state(), LinkState::Connecting);
    assert!(l.poll(0).hello, "first hello goes out immediately");
    l.on_input(LinkInput::Welcome { stream_id: 1 }, 5 * MS);
    assert_eq!(l.state(), LinkState::Connected);
    let (hellos, legacy) = run(&mut l, 10 * MS, 10 * S, Some(LinkInput::Audio { stream_id: 1 }));
    assert!((9..=11).contains(&hellos), "{hellos}");
    assert_eq!(legacy, 0);
}

#[test]
fn lost_link_is_reported_and_retried_quickly() {
    let mut l = Link::new();
    l.poll(0);
    l.on_input(LinkInput::Welcome { stream_id: 1 }, 0);
    let (hellos, _) = run(&mut l, 0, 10 * S, None);
    assert_eq!(l.state(), LinkState::Reconnecting);
    assert!(hellos >= 30, "{hellos}");
}

#[test]
fn recovers_after_sleep_with_the_first_packet() {
    let mut l = Link::new();
    l.poll(0);
    l.on_input(LinkInput::Welcome { stream_id: 1 }, 0);
    let wake = 8 * 3600 * S;
    assert!(l.poll(wake).hello, "says hello straight after waking");
    assert_eq!(l.state(), LinkState::Reconnecting);
    l.on_input(LinkInput::Audio { stream_id: 1 }, wake + MS);
    assert_eq!(l.state(), LinkState::Connected);
}

#[test]
fn restarted_sender_is_detected() {
    let mut l = Link::new();
    assert!(!l.on_input(LinkInput::Welcome { stream_id: 1 }, 0));
    assert!(!l.on_input(LinkInput::Audio { stream_id: 1 }, 1));
    assert!(l.on_input(LinkInput::Audio { stream_id: 2 }, 2), "new id means a new stream");
}

#[test]
fn falls_back_to_the_0_1_0_handshake_only_when_unanswered() {
    let mut l = Link::new();
    let (_, legacy) = run(&mut l, 0, 900 * MS, None);
    assert_eq!(legacy, 0, "gives a current sender time to answer first");
    let (_, legacy) = run(&mut l, 900 * MS, 5 * S, None);
    assert!(legacy >= 3, "{legacy}");
}

#[test]
fn legacy_stream_counts_as_connected_and_stops_handshaking() {
    let mut l = Link::new();
    run(&mut l, 0, 2 * S, None);
    l.on_input(LinkInput::LegacyAudio, 2 * S);
    let (_, legacy) = run(&mut l, 2 * S, 10 * S, Some(LinkInput::LegacyAudio));
    assert_eq!(l.state(), LinkState::Connected);
    assert_eq!(legacy, 0);
}

#[test]
fn restarted_0_1_0_sender_gets_a_new_handshake() {
    let mut l = Link::new();
    run(&mut l, 0, 2 * S, None);
    run(&mut l, 2 * S, 4 * S, Some(LinkInput::LegacyAudio));
    let (_, legacy) = run(&mut l, 4 * S, 10 * S, None);
    assert!(legacy >= 3, "{legacy}");
}

#[test]
fn never_uses_the_fallback_once_a_current_sender_answered() {
    let mut l = Link::new();
    l.on_input(LinkInput::Welcome { stream_id: 1 }, 0);
    let (_, legacy) = run(&mut l, 0, 30 * S, None);
    assert_eq!(legacy, 0);
}
