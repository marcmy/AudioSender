//! What the user is told.

use audio_sender::audio::input::InputInfo;
use audio_sender::audio::output::OutputInfo;
use audio_sender::audio::playout::PlayoutStats;
use audio_sender::engine::{describe_receiver, describe_sender, Health};
use audio_sender::network::link::LinkState;
use audio_sender::network::protocol::Codec;
use audio_sender::receiver::{MicrophoneState, MicrophoneStatus, ReceiverStatus};
use audio_sender::sender::{MicrophonePlayback, SenderStatus};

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
        microphone: MicrophoneStatus {
            state: MicrophoneState::Off,
            input: None,
            packets: 0,
            error: None,
        },
    }
}

fn microphone_line(s: &ReceiverStatus) -> Option<String> {
    describe_receiver(s).details.into_iter().find(|l| l.starts_with("Microphone"))
}

#[test]
fn microphone_is_not_mentioned_while_off() {
    assert_eq!(microphone_line(&playing()), None);
}

#[test]
fn microphone_in_use_is_named() {
    let mut s = playing();
    s.microphone.state = MicrophoneState::Sending;
    s.microphone.input = Some(InputInfo {
        device: "MacBook Pro Microphone".into(),
        sample_rate: 48_000,
        channels: 1,
    });
    let line = microphone_line(&s).unwrap();
    assert!(line.contains("MacBook Pro Microphone"), "{line}");
}

#[test]
fn microphone_the_sender_cannot_play_is_explained() {
    let mut s = playing();
    s.microphone.state = MicrophoneState::Refused;
    let line = microphone_line(&s).unwrap();
    assert!(line.contains("cannot play"), "{line}");
}

#[test]
fn microphone_revocation_is_explained_while_reconnecting() {
    let mut s = playing();
    s.state = LinkState::Reconnecting;
    s.microphone.state = MicrophoneState::NeedsConsent;
    let line = microphone_line(&s).unwrap();
    assert!(line.contains("toggle off/on"), "{line}");
}

#[test]
fn microphone_problem_is_shown() {
    let mut s = playing();
    s.microphone.state = MicrophoneState::Sending;
    s.microphone.error = Some("Microphone: There is no microphone".into());
    assert_eq!(microphone_line(&s).unwrap(), "Microphone: There is no microphone");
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

fn streaming_with_microphone(error: Option<&str>) -> SenderStatus {
    let cable = "CABLE Input (VB-Audio Virtual Cable)";
    SenderStatus {
        receivers: 1,
        microphone: Some(MicrophonePlayback {
            from: "10.0.0.5:61000".parse().unwrap(),
            output: error.is_none().then(|| OutputInfo {
                device: cable.into(),
                sample_rate: 48_000,
                channels: 2,
            }),
            latency_ms: error.is_none().then_some(23.44),
            error: error.map(String::from),
        }),
        ..Default::default()
    }
}

#[test]
fn sender_names_the_microphone_it_plays() {
    let d = describe_sender(&streaming_with_microphone(None));
    assert_eq!(d.health, Health::Good);
    let line = d.details.iter().find(|l| l.starts_with("Microphone")).unwrap();
    assert!(line.contains("10.0.0.5"), "{line}");
    assert!(line.contains("CABLE Input"), "{line}");
    assert!(line.contains("23.4 ms"), "{line}");
}

#[test]
fn sender_explains_why_a_microphone_cannot_be_played() {
    let d = describe_sender(&streaming_with_microphone(Some("VB-CABLE is not installed")));
    let line = d.details.iter().find(|l| l.starts_with("Microphone")).unwrap();
    assert!(line.contains("VB-CABLE is not installed"), "{line}");
}

#[test]
fn sender_without_a_microphone_does_not_mention_one() {
    let d = describe_sender(&SenderStatus { receivers: 1, ..Default::default() });
    assert!(d.details.is_empty());
}

// The command line prints only what changes, and only `microphone` without --stats.

#[test]
fn microphone_refusal_is_reported_without_statistics() {
    let mut s = playing();
    s.microphone.state = MicrophoneState::Refused;
    let notice = describe_receiver(&s).microphone.unwrap();
    assert!(notice.contains("cannot play"), "{notice}");
    s.microphone.state = MicrophoneState::Off;
    assert_eq!(describe_receiver(&s).microphone, None);
}

#[test]
fn sender_microphone_notice_holds_still_while_the_latency_moves() {
    let a = describe_sender(&streaming_with_microphone(None)).microphone.unwrap();
    let mut moved = streaming_with_microphone(None);
    moved.microphone.as_mut().unwrap().latency_ms = Some(31.0);
    assert_eq!(describe_sender(&moved).microphone.unwrap(), a);
    assert!(a.contains("10.0.0.5") && a.contains("CABLE Input"), "{a}");
    let failed = streaming_with_microphone(Some("VB-CABLE is not installed"));
    assert!(describe_sender(&failed).microphone.unwrap().contains("VB-CABLE is not installed"));
}
