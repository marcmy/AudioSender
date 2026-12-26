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
fn first_device_of_0_1_0_is_kept() {
    // 0.1.0 sent the first listed device, which need not be the default.
    let mut c = Config::parse("last_device_index = 0").unwrap();
    c.migrate_device_index(&["Speakers".to_string(), "Headset".to_string()]);
    assert_eq!(c.capture_device.as_deref(), Some("Speakers"));
}

#[test]
fn system_default_chosen_in_an_earlier_0_2_0_stays() {
    // Earlier 0.2.0 builds wrote neither the device number nor a version.
    let mut c = Config::parse("last_mode = \"server\"\nlast_volume = 0.5").unwrap();
    c.migrate_device_index(&["Speakers".to_string()]);
    assert_eq!(c.capture_device, None);
    let mut reloaded = Config::parse(&c.to_toml().unwrap()).unwrap();
    assert!(!reloaded.migrate_device_index(&["Speakers".to_string()]));
    assert_eq!(reloaded.capture_device, None);
}

/// What 0.1.0 needs to read the file. It rewrites the file with defaults when it cannot.
#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct ReadBy0_1_0 {
    server_name: String,
    buffer_size_ms: u32,
    bitrate_kbps: u32,
    start_with_windows: bool,
    start_minimized: bool,
    last_mode: String,
    last_device_index: usize,
    last_server_ip: String,
    last_volume: f32,
    last_window_pos: Option<(f32, f32)>,
    last_window_size: Option<(f32, f32)>,
    auto_connect: bool,
    auto_start_server: bool,
    auto_start_client: bool,
    show_console: bool,
}

#[test]
fn saved_file_stays_readable_by_0_1_0() {
    let devices = ["Speakers", "Monitor", "Headset"].map(String::from);
    let mut c = Config::parse(OLD).unwrap();
    c.migrate_device_index(&devices);
    c.capture_device = Some("Monitor".into());
    let old: ReadBy0_1_0 = toml::from_str(&c.to_toml().unwrap()).expect("0.1.0 can read it");
    assert_eq!((old.last_mode.as_str(), old.last_server_ip.as_str()), ("client", "192.168.1.50"));
    assert!(old.auto_start_client);
    assert_eq!(old.last_device_index, 2, "as 0.1.0 left it");
    let fresh: ReadBy0_1_0 = toml::from_str(&Config::default().to_toml().unwrap()).unwrap();
    assert_eq!(fresh.last_device_index, 0);
}

#[test]
fn file_rewritten_by_0_1_0_is_taken_over_again() {
    // 0.1.0 keeps only its own fields when it saves, so the version marker goes as well.
    let devices = ["Speakers", "Monitor", "Headset"].map(String::from);
    let rewritten = OLD.replace("last_device_index = 2", "last_device_index = 1");
    let mut back = Config::parse(&rewritten).unwrap();
    assert!(back.migrate_device_index(&devices));
    assert_eq!(back.capture_device.as_deref(), Some("Monitor"));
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
fn microphone_settings_reach_the_engine_but_consent_never_survives_saving() {
    let c = Config {
        send_microphone: true,
        microphone_device: Some("USB Mic".into()),
        play_microphone: false,
        microphone_output: Some("Speakers".into()),
        ..Config::default()
    };
    let restored = Config::parse(&c.to_toml().unwrap()).unwrap();
    assert_eq!(restored, Config { send_microphone: false, ..c.clone() });
    assert!(!Config::parse("send_microphone = true").unwrap().send_microphone);
    let r = c.receiver_settings();
    assert!(r.microphone);
    assert_eq!(r.microphone_device.as_deref(), Some("USB Mic"));
    let s = c.sender_settings();
    assert!(!s.play_microphone);
    assert_eq!(s.microphone_output.as_deref(), Some("Speakers"));
}
