//! Sender-side receiver registry: no stale or duplicate streams.
use audio_sender::network::protocol::{ClientMessage, Codec};
use audio_sender::network::session::*;
use std::net::SocketAddr;

const S: u64 = 1_000_000;

fn addr(s: &str) -> SocketAddr {
    s.parse().unwrap()
}
fn port(p: u16) -> SocketAddr {
    SocketAddr::new("10.0.0.2".parse().unwrap(), p)
}
fn hello(session: u64) -> ClientMessage {
    ClientMessage::Hello { session, codec: None, client_us: 0 }
}
fn addrs(s: &Sessions) -> Vec<SocketAddr> {
    s.targets(Codec::Opus).map(|t| t.addr).collect()
}

#[test]
fn repeated_hellos_are_one_stream() {
    let mut s = Sessions::new();
    assert_eq!(s.on_message(&hello(1), port(5000), 0), Change::Added);
    assert_eq!(s.on_message(&hello(1), port(5000), S), Change::None);
    assert_eq!(addrs(&s), [port(5000)]);
}

#[test]
fn receiver_that_changes_address_keeps_one_stream() {
    let mut s = Sessions::new();
    s.on_message(&hello(1), port(5000), 0);
    assert_eq!(s.on_message(&hello(1), addr("10.0.0.9:6000"), S), Change::Updated);
    assert_eq!(addrs(&s), [addr("10.0.0.9:6000")]);
}

#[test]
fn silent_receiver_expires() {
    let mut s = Sessions::new();
    s.on_message(&hello(1), port(5000), 0);
    assert_eq!(s.expire(SESSION_TIMEOUT_US - 1), 0);
    assert_eq!(s.expire(SESSION_TIMEOUT_US + 1), 1);
    assert!(s.is_empty());
}

#[test]
fn bye_removes_only_that_receiver() {
    let mut s = Sessions::new();
    s.on_message(&hello(1), port(5000), 0);
    s.on_message(&hello(2), addr("10.0.0.3:5000"), 0);
    let bye = ClientMessage::Bye { session: 1 };
    assert_eq!(s.on_message(&bye, port(5000), 1), Change::Removed);
    assert_eq!(addrs(&s), [addr("10.0.0.3:5000")]);
}

/// 0.1.0 receivers open a new port on every reconnect and never say goodbye.
#[test]
fn reconnecting_legacy_receiver_never_accumulates_streams() {
    let mut s = Sessions::new();
    for p in 5000..7000u16 {
        s.on_message(&ClientMessage::LegacyHello, port(p), p as u64 * S);
        s.expire(p as u64 * S);
    }
    assert_eq!(addrs(&s), [port(6999)]);
}

#[test]
fn legacy_receiver_does_not_expire_because_it_sends_no_keepalive() {
    let mut s = Sessions::new();
    s.on_message(&ClientMessage::LegacyHello, port(5000), 0);
    s.expire(3600 * S);
    assert_eq!(addrs(&s).len(), 1);
}

/// Windows reports a closed receiver port, but not whose. With one receiver there is no doubt.
#[test]
fn closed_port_report_drops_a_lone_legacy_receiver_only() {
    let mut s = Sessions::new();
    s.on_message(&ClientMessage::LegacyHello, port(5000), 0);
    s.on_message(&hello(1), addr("10.0.0.3:1"), 0);
    assert_eq!(s.on_port_unreachable(), Change::None);
    s.on_message(&ClientMessage::Bye { session: 1 }, addr("10.0.0.3:1"), 0);
    assert_eq!(s.on_port_unreachable(), Change::Removed);
    assert!(s.is_empty());
}

#[test]
fn legacy_receiver_always_gets_opus() {
    let mut s = Sessions::new();
    s.on_message(&ClientMessage::LegacyHello, port(5000), 0);
    let t = s.targets(Codec::Pcm16).next().unwrap();
    assert!(t.legacy);
    assert_eq!(t.codec, Codec::Opus);
}

#[test]
fn fallback_handshake_from_a_current_receiver_is_not_a_second_stream() {
    let mut s = Sessions::new();
    s.on_message(&ClientMessage::LegacyHello, port(5000), 0);
    s.on_message(&hello(1), port(5000), 1);
    s.on_message(&ClientMessage::LegacyHello, port(5000), 2);
    let all: Vec<_> = s.targets(Codec::Opus).collect();
    assert_eq!(all.len(), 1);
    assert!(!all[0].legacy);
}

#[test]
fn receiver_codec_preference_overrides_the_default() {
    let mut s = Sessions::new();
    let pcm = ClientMessage::Hello { session: 1, codec: Some(Codec::Pcm16), client_us: 0 };
    s.on_message(&pcm, port(1), 0);
    s.on_message(&hello(2), port(2), 0);
    let codecs: Vec<_> = s.targets(Codec::Opus).map(|t| t.codec).collect();
    assert_eq!(codecs, [Codec::Pcm16, Codec::Opus]);
}

#[test]
fn receiver_count_is_bounded() {
    let mut s = Sessions::new();
    for i in 0..100 {
        s.on_message(&hello(i), port(1000 + i as u16), 0);
    }
    assert_eq!(addrs(&s).len(), MAX_SESSIONS);
}

#[test]
fn only_known_receivers_are_recognised() {
    let mut s = Sessions::new();
    s.on_message(&hello(1), addr("10.0.0.5:5000"), 0);
    s.on_message(&ClientMessage::LegacyHello, addr("10.0.0.6:5000"), 0);
    assert!(s.has_receiver(addr("10.0.0.5:5000")));
    assert!(s.has_receiver(addr("10.0.0.6:5000")));
    assert!(!s.has_receiver(addr("10.0.0.5:5001")), "same computer, other program");
    assert!(!s.has_receiver(addr("10.0.0.7:5000")));
}

#[test]
fn receiver_moving_onto_an_address_takes_it_over() {
    // Session 2 left without a word; session 1 now has its address.
    let mut s = Sessions::new();
    s.on_message(&hello(1), port(5000), 0);
    s.on_message(&hello(2), port(6000), 0);
    assert_eq!(s.on_message(&hello(1), port(6000), S), Change::Updated);
    assert_eq!(addrs(&s), [port(6000)], "one stream there, not two");
}

#[test]
fn departed_legacy_receivers_make_room_for_new_ones() {
    // 0.1.0 receivers never say goodbye, so the oldest one gives way when the list is full.
    let mut s = Sessions::new();
    for i in 0..MAX_SESSIONS as u8 {
        let legacy = SocketAddr::new(format!("10.0.1.{i}").parse().unwrap(), 5000);
        s.on_message(&ClientMessage::LegacyHello, legacy, i as u64 * S);
    }
    assert_eq!(s.on_message(&hello(1), port(7000), 100 * S), Change::Added);
    assert!(s.has_receiver(port(7000)));
    assert!(!s.has_receiver(addr("10.0.1.0:5000")), "the oldest legacy receiver went");
    assert_eq!(s.len(), MAX_SESSIONS);
}

#[test]
fn current_receivers_are_never_displaced() {
    let mut s = Sessions::new();
    for i in 0..MAX_SESSIONS as u64 {
        s.on_message(&hello(i), port(5000 + i as u16), 0);
    }
    assert_eq!(s.on_message(&hello(99), port(7000), S), Change::None);
    assert!(!s.has_receiver(port(7000)));
}
