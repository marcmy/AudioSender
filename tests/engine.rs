//! What the user is told.

use audio_sender::audio::output::OutputInfo;
use audio_sender::audio::playout::PlayoutStats;
use audio_sender::engine::{describe_receiver, describe_sender, Health};
use audio_sender::network::link::LinkState;
use audio_sender::network::protocol::Codec;
use audio_sender::receiver::ReceiverStatus;
use audio_sender::sender::SenderStatus;

fn playing() -> ReceiverStatus {
    ReceiverStatus {
        state: LinkState::Connected,
        sender: Some("10.0.0.2:59200".parse().unwrap()),
        sender_name: None,
        legacy: false,
        codec: Some(Codec::Opus),
        packets: 10,
        bytes: 1000,
        rtt_ms: Some(0.8),
        decoder: Default::default(),
        playout: PlayoutStats {
            software_latency_ms: Some(14.25),
            device_latency_ms: 160.0,
            buffered_ms: 9.0,
            ..Default::default()
        },
        output: Some(OutputInfo { device: "AirPods".into(), sample_rate: 44_100, channels: 2 }),
        network_error: None,
        output_error: None,
    }
}

#[test]
fn measured_and_reported_latency_are_never_mixed() {
    let text = describe_receiver(&playing()).details;
    assert!(text.iter().any(|l| l.contains("14.2 ms measured")), "{text:?}");
    assert!(text.iter().any(|l| l.contains("160.0 ms more, as it reports")), "{text:?}");
    assert!(text.iter().any(|l| l.contains("Buffer: 9.0 ms")), "{text:?}");
    assert!(text.iter().any(|l| l.contains("AirPods, 44.1 kHz, 2 ch")), "{text:?}");
}

#[test]
fn latency_is_not_invented_for_old_senders() {
    let mut s = playing();
    s.legacy = true;
    s.playout.software_latency_ms = None;
    assert!(describe_receiver(&s).details[0].contains("cannot be measured"));
}

#[test]
fn device_problem_is_shown_even_while_connected() {
    let mut s = playing();
    s.output_error = Some("Output device 'AirPods' is not available".into());
    let d = describe_receiver(&s);
    assert_eq!(
        (d.health, &*d.status),
        (Health::Problem, "Output device 'AirPods' is not available")
    );
}

#[test]
fn lost_connection_is_not_shown_as_good() {
    let d = describe_receiver(&ReceiverStatus { state: LinkState::Reconnecting, ..playing() });
    assert_eq!((d.health, d.details.len()), (Health::Waiting, 0));
}

#[test]
fn sender_without_receivers_is_waiting() {
    assert_eq!(describe_sender(&SenderStatus::default()).health, Health::Waiting);
    let streaming = SenderStatus { receivers: 2, ..Default::default() };
    assert_eq!(describe_sender(&streaming).status, "Streaming to 2 receivers");
}
