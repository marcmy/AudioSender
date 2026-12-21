//! Operates the window without a screen. Never touches the user's settings or speakers.

use audio_sender::config::{AppMode, Config};
use audio_sender::gui::app::App;
use audio_sender::network::protocol::Codec;
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Settings as last saved. Tests share it, so each one holds `TURN` while it runs.
static SAVED: Mutex<Option<Config>> = Mutex::new(None);
static TURN: Mutex<()> = Mutex::new(());

fn window(config: Config) -> Harness<'static, App> {
    *SAVED.lock().unwrap() = None;
    let store = |c: &Config| {
        *SAVED.lock().unwrap() = Some(c.clone());
        Ok(())
    };
    let app = App::new(&Default::default(), config, false, store);
    let mut harness = Harness::builder()
        .with_size([400.0, 620.0])
        .build_state(|ctx, app: &mut App| app.draw(ctx), app);
    harness.step();
    harness
}

fn click(h: &mut Harness<App>, label: &str) {
    h.get_by_label(label).click();
    for _ in 0..3 {
        h.step();
    }
}

fn saved() -> Config {
    SAVED.lock().unwrap().clone().expect("settings were saved")
}

fn client() -> Config {
    Config { last_mode: AppMode::Client, ..Config::default() }
}

#[test]
fn receiver_offers_output_devices() {
    let _turn = TURN.lock();
    let h = window(client());
    h.get_by_label("Output Device:");
    h.get_by_label("Server IP:");
    assert!(h.query_by_label("Audio Device:").is_none());
}

#[cfg(windows)]
#[test]
fn switching_the_mode_switches_the_controls() {
    let _turn = TURN.lock();
    let mut h = window(client());
    click(&mut h, "📡 Server");
    h.get_by_label("Audio Device:");
    assert!(h.query_by_label("Output Device:").is_none());
}

#[test]
fn missing_headphones_stay_selected() {
    let _turn = TURN.lock();
    let h = window(Config { output_device: Some("No such device".into()), ..client() });
    h.get_by_label("No such device (not connected)");
}

#[test]
fn start_and_stop() {
    let _turn = TURN.lock();
    // Nobody answers there, so no sound device is opened either.
    let mut h = window(Config { last_server_ip: "127.0.0.1:9".into(), ..client() });
    h.get_by_label("Ready");
    click(&mut h, "▶ START");
    h.get_by_label("⏹ STOP");
    // Shown once the network thread has looked up the address.
    let start = Instant::now();
    while h.query_by_label("Connecting to 127.0.0.1…").is_none() {
        assert!(start.elapsed() < Duration::from_secs(5), "still not connecting");
        std::thread::sleep(Duration::from_millis(10));
        h.step();
    }
    click(&mut h, "⏹ STOP");
    h.get_by_label("Ready");
}

#[test]
fn saved_settings_are_stored_and_cancelled_ones_are_not() {
    let _turn = TURN.lock();
    let mut h = window(client());
    click(&mut h, "⚙ Settings");
    click(&mut h, "Uncompressed");
    click(&mut h, "Cancel");
    assert!(h.query_by_label("Cancel").is_none());
    assert!(SAVED.lock().unwrap().is_none());

    click(&mut h, "⚙ Settings");
    click(&mut h, "Uncompressed");
    click(&mut h, "💾 Save");
    assert_eq!(saved().receive_codec, Some(Codec::Pcm16));
}

#[test]
fn main_window_choices_survive_the_settings_window() {
    let _turn = TURN.lock();
    let config = Config {
        last_server_ip: "10.1.1.1".into(),
        output_device: Some("Headphones".into()),
        last_volume: 0.3,
        send_microphone: true,
        microphone_device: Some("USB Mic".into()),
        ..client()
    };
    let mut h = window(config.clone());
    click(&mut h, "⚙ Settings");
    click(&mut h, "💾 Save");
    assert_eq!(saved(), config);
}

/// Steps until the delayed save has happened.
fn wait_for_save(h: &mut Harness<App>) -> Config {
    let start = Instant::now();
    while SAVED.lock().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_secs(5), "never saved");
        std::thread::sleep(Duration::from_millis(50));
        h.step();
    }
    saved()
}

#[test]
fn microphone_is_offered_but_off() {
    let _turn = TURN.lock();
    let mut h = window(client());
    h.get_by_label("Automatic (built-in if there is one)");
    assert!(h.query_by_label("Mic:").is_none(), "no meter while off");
    click(&mut h, "🎤 Send microphone");
    assert!(wait_for_save(&mut h).send_microphone);
    h.get_by_label("Mic:");
}

#[test]
fn sender_hides_the_receivers_microphone_controls() {
    let _turn = TURN.lock();
    let h = window(Config { last_mode: AppMode::Server, ..Config::default() });
    if cfg!(windows) {
        assert!(h.query_by_label("🎤 Send microphone").is_none());
    }
}

#[cfg(windows)]
#[test]
fn sender_can_stop_playing_microphones() {
    let _turn = TURN.lock();
    let mut h = window(Config { last_mode: AppMode::Server, ..Config::default() });
    click(&mut h, "⚙ Settings");
    h.get_by_label("VB-CABLE (found automatically)");
    click(&mut h, "Play microphones that receivers send");
    click(&mut h, "💾 Save");
    assert!(!saved().play_microphone);
}
