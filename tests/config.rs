use audio_sender::audio::types::FrameDuration;
use audio_sender::config::{AppMode, Config};
use audio_sender::network::protocol::Codec;
use audio_sender::receiver::Source;

/// Written by version 0.1.0.
const OLD: &str = r#"
server_name = "Gaming PC"
buffer_size_ms = 12
bitrate_kbps = 256
start_with_windows = true
start_minimized = true
last_mode = "client"
last_device_index = 2
last_server_ip = "192.168.1.50"
last_volume = 0.3
auto_connect = false
auto_start_server = false
auto_start_client = true
show_console = true
"#;

#[test]
fn settings_of_0_1_0_are_kept() {
    let c = Config::parse(OLD).unwrap();
    assert_eq!(c.server_name, "Gaming PC");
    assert_eq!(c.mode(), AppMode::Client);
    assert!(c.start_with_windows && c.start_minimized && c.auto_start_client && c.show_console);
    assert_eq!(c.source(), Source::Address("192.168.1.50".into()));
    assert_eq!(c.sender_settings().bitrate_bps, 256_000);
    let r = c.receiver_settings();
    assert_eq!((r.safety_ms, r.volume), (12.0, 0.3));
}

/// 0.1.0 stored the position in the device list, which changes as devices come and go.
#[test]
fn device_index_becomes_a_name_once() {
    let devices = ["Speakers", "Monitor", "Headset"].map(String::from);
    let mut c = Config::parse(OLD).unwrap();
    assert!(c.migrate_device_index(&devices));
    assert_eq!(c.capture_device.as_deref(), Some("Headset"));
    let mut reloaded = Config::parse(&c.to_toml().unwrap()).unwrap();
    assert_eq!(reloaded, c);
    assert!(!reloaded.migrate_device_index(&devices));
}

#[test]
fn first_device_of_0_1_0_means_system_default() {
    let mut c = Config::parse("last_device_index = 0").unwrap();
    c.migrate_device_index(&["Speakers".to_string()]);
    assert_eq!(c.capture_device, None);
}

#[test]
fn every_setting_survives_saving() {
    let c = Config {
        codec: Codec::Pcm16,
        receive_codec: Some(Codec::Opus),
        frame_ms: FrameDuration::Ms2_5,
        output_device: Some("AirPods".into()),
        capture_device: Some("Speakers".into()),
        device_buffer_frames: Some(64),
        buffer_max_ms: 120,
        send_volume: 0.5,
        ..Config::default()
    };
    assert_eq!(Config::parse(&c.to_toml().unwrap()).unwrap(), c);
}

#[test]
fn settings_reach_the_engine() {
    let c = Config {
        codec: Codec::Pcm16,
        receive_codec: Some(Codec::Opus),
        frame_ms: FrameDuration::Ms2_5,
        bitrate_kbps: 96,
        buffer_size_ms: 3,
        buffer_max_ms: 60,
        output_device: Some("AirPods".into()),
        capture_device: Some("Speakers".into()),
        device_buffer_frames: Some(64),
        send_volume: 0.5,
        last_volume: 0.25,
        ..Config::default()
    };
    let s = c.sender_settings();
    assert_eq!((s.codec, s.frame, s.bitrate_bps), (Codec::Pcm16, FrameDuration::Ms2_5, 96_000));
    assert_eq!((s.gain, s.device.as_deref()), (0.5, Some("Speakers")));
    let r = c.receiver_settings();
    assert_eq!((r.codec, r.output_device.as_deref()), (Some(Codec::Opus), Some("AirPods")));
    assert_eq!((r.safety_ms, r.max_ms, r.volume), (3.0, 60.0, 0.25));
    assert_eq!(r.device_buffer_frames, Some(64));
}

#[test]
fn absurd_values_are_limited() {
    let c = Config::parse(
        "buffer_size_ms = 90000\nbuffer_max_ms = 1\nbitrate_kbps = 1\nlast_volume = 7.0",
    )
    .unwrap();
    assert_eq!((c.buffer_size_ms, c.bitrate_kbps, c.last_volume), (50, 64, 1.0));
    assert!(c.buffer_max_ms > c.buffer_size_ms);
}

#[test]
fn empty_address_means_discovery() {
    let c = Config { last_server_ip: "  ".into(), ..Config::default() };
    assert_eq!(c.source(), Source::Discover);
}

#[test]
fn microphone_is_off_until_turned_on_and_vb_cable_is_the_default_destination() {
    let c = Config::parse(OLD).unwrap();
    let r = c.receiver_settings();
    assert!(!r.microphone, "never records unasked, also after an update");
    assert_eq!(r.microphone_device, None, "the built-in microphone where there is one");
    let s = c.sender_settings();
    assert!(s.play_microphone);
    assert_eq!(s.microphone_output, None, "VB-CABLE");
}

#[test]
fn microphone_settings_reach_the_engine_and_survive_saving() {
    let c = Config {
        send_microphone: true,
        microphone_device: Some("USB Mic".into()),
        play_microphone: false,
        microphone_output: Some("Speakers".into()),
        ..Config::default()
    };
    assert_eq!(Config::parse(&c.to_toml().unwrap()).unwrap(), c);
    let r = c.receiver_settings();
    assert!(r.microphone);
    assert_eq!(r.microphone_device.as_deref(), Some("USB Mic"));
    let s = c.sender_settings();
    assert!(!s.play_microphone);
    assert_eq!(s.microphone_output.as_deref(), Some("Speakers"));
}
