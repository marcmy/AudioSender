//! Microphone side of the receiver: from the audio callback to mono samples with capture times.
use audio_sender::audio::input::{microphone_ring, preferred_microphone};

#[test]
fn callback_audio_is_mixed_to_mono_and_timed() {
    let (mut writer, mut reader) = microphone_ring(None);
    // Two stereo frames, captured at 1 s, then two more right after them.
    writer.write(&[0.2f32, 0.4, 0.6, 0.8], 2, 1_000_000);
    writer.write(&[1.0f32, 0.0, 0.0, 0.0], 2, 1_000_041);
    let mut mono = vec![];
    assert_eq!(reader.read(&mut mono, 48_000), Some(1_000_000));
    let rounded: Vec<f32> = mono.iter().map(|s| (s * 100.0).round() / 100.0).collect();
    assert_eq!(rounded, [0.3, 0.7, 0.5, 0.0]);
}

#[test]
fn integer_samples_are_converted() {
    let (mut writer, mut reader) = microphone_ring(None);
    writer.write(&[i16::MAX, i16::MIN / 2], 1, 0);
    let mut mono = vec![];
    reader.read(&mut mono, 48_000);
    assert!((mono[0] - 1.0).abs() < 1e-3 && (mono[1] + 0.5).abs() < 1e-3, "{mono:?}");
}

#[test]
fn a_full_ring_drops_whole_blocks_without_shifting_times() {
    let (mut writer, mut reader) = microphone_ring(None);
    let block = vec![0.5f32; 4800];
    let mut accepted = 0;
    for i in 0..100u64 {
        accepted += writer.write(&block, 1, i * 100_000) as u64;
    }
    assert!(accepted > 0 && accepted < 100, "{accepted} accepted");
    let mut mono = vec![];
    assert_eq!(reader.read(&mut mono, 48_000), Some(0));
    assert_eq!(mono.len() as u64, accepted * 4800);
    // Space again: the next block keeps its own time.
    assert!(writer.write(&block, 1, 50_000_000));
    mono.clear();
    assert_eq!(reader.read(&mut mono, 48_000), Some(50_000_000));
}

#[test]
fn a_gap_in_capture_ends_the_read_so_both_sides_keep_their_times() {
    // 10 ms blocks at 48 kHz; the third comes 20 ms late, after the sound system lost audio.
    let (mut writer, mut reader) = microphone_ring(None);
    let block = vec![0.5f32; 480];
    for capture_us in [1_000_000, 1_010_000, 1_040_000, 1_050_000] {
        writer.write(&block, 1, capture_us);
    }
    let mut mono = vec![];
    assert_eq!(reader.read(&mut mono, 48_000), Some(1_000_000));
    assert_eq!(mono.len(), 960, "the two blocks that belong together");
    assert_eq!(reader.read(&mut mono, 48_000), Some(1_040_000));
    assert_eq!(mono.len(), 1920);
    assert_eq!(reader.read(&mut mono, 48_000), None);
}

#[test]
fn nothing_to_read_is_no_time() {
    let (_writer, mut reader) = microphone_ring(None);
    let mut mono = vec![];
    assert_eq!(reader.read(&mut mono, 48_000), None);
    assert!(mono.is_empty());
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn built_in_microphone_is_preferred_over_a_bluetooth_default() {
    // A Bluetooth headset's microphone switches it to a low-quality call mode.
    let devices = names(&["AirPods Pro", "MacBook Pro Microphone", "Microsoft Teams Audio"]);
    assert_eq!(preferred_microphone(&devices).as_deref(), Some("MacBook Pro Microphone"));
    let devices = names(&["Jabra", "Built-in Microphone"]);
    assert_eq!(preferred_microphone(&devices).as_deref(), Some("Built-in Microphone"));
    let devices = names(&["iMac Microphone"]);
    assert_eq!(preferred_microphone(&devices).as_deref(), Some("iMac Microphone"));
}

#[test]
fn without_a_built_in_microphone_the_system_default_is_used() {
    let devices = names(&["Microphone (Realtek(R) Audio)", "Headset (WH-1000XM4)"]);
    assert_eq!(preferred_microphone(&devices), None);
    assert_eq!(preferred_microphone(&[]), None);
}
