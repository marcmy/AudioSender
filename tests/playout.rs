//! Adaptive buffering, underrun recovery, clock drift and latency measurement.
mod common;

use audio_sender::audio::playout::{playout, Playout, PlayoutShared, RingWriter};
use common::*;
use std::sync::Arc;

fn largest_step(samples: &[f32]) -> f32 {
    samples.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max)
}

// ---- Steady state ---------------------------------------------------------------------------

#[test]
fn wired_lan_stays_low_latency_without_underruns() {
    let r = Sim { seconds: 120.0, ..Default::default() }.run();
    assert_eq!(r.underruns(2, 120), 0);
    let latency = r.latency(30, 120);
    // Includes the 10 ms the sender takes to collect a capture batch.
    assert!(latency < 20.0, "steady latency {latency} ms");
}

#[test]
fn buffer_setting_changes_latency() {
    let at = |safety_ms| Sim { safety_ms, ..Default::default() }.run().latency(30, 60);
    let (low, high) = (at(2.0), at(20.0));
    assert!((high - low - 18.0).abs() < 2.0, "2 ms -> {low}, 20 ms -> {high}");
}

#[test]
fn output_is_a_clean_continuous_tone() {
    let r = Sim { seconds: 20.0, drift_ppm: 80.0, ..Default::default() }.run();
    let settled = &r.output[48_000 * 12..];
    // A 0.5-amplitude 440 Hz sine moves at most 0.0288 per sample.
    let step = largest_step(settled);
    assert!(step < 0.030, "largest sample step {step}");
    let peak = settled.iter().fold(0.0f32, |a, b| a.max(b.abs()));
    assert!((peak - 0.5).abs() < 0.01, "{peak}");
}

// ---- Adapting -------------------------------------------------------------------------------

#[test]
fn buffer_grows_when_the_network_gets_worse() {
    let r = Sim { seconds: 120.0, switch: Some((20.0, WIFI_BUSY)), ..Default::default() }.run();
    let (before, during) = (r.latency(12, 20), r.latency(60, 120));
    assert!(during > before + 5.0, "{before} -> {during}");
}

#[test]
fn buffer_shrinks_again_when_the_network_recovers() {
    let r =
        Sim { net: WIFI_BUSY, seconds: 300.0, switch: Some((30.0, WIRED)), ..Default::default() }
            .run();
    let (during, after) = (r.latency(15, 30), r.latency(260, 300));
    assert!(during > 25.0 && after < 20.0, "{during} -> {after}");
}

#[test]
fn recurring_spikes_mostly_stop_causing_underruns_once_learned() {
    let spiky = Net { spike_chance: 0.002, spike: 15.0, ..WIFI_GOOD };
    let r = Sim { net: spiky, seconds: 600.0, ..Default::default() }.run();
    let underruns = r.underruns(60, 600);
    assert!(underruns <= 10, "{underruns} underruns in 9 minutes");
}

#[test]
fn buffering_never_exceeds_the_configured_maximum() {
    for net in [WIFI_BUSY, STALLS] {
        for max_ms in [40.0, 80.0] {
            let r = Sim { net, seconds: 120.0, max_ms, ..Default::default() }.run();
            // One capture block may land between the check and the reading.
            assert!(r.max_buffered_ms <= max_ms + 10.5, "{}: {}", net.name, r.max_buffered_ms);
        }
    }
}

// ---- Underruns and outages -------------------------------------------------------------------

const ONE_STALL: Net = Net { stall_every: 20.0, stall: 40.0, ..WIRED };

#[test]
fn underrun_triggers_a_real_rebuffer_not_repeated_dropouts() {
    let r = Sim { net: ONE_STALL, seconds: 39.0, ..Default::default() }.run();
    assert_eq!(r.underruns, 1);
    let (before, after) = (r.latency(15, 20), r.latency(21, 23));
    assert!(after > before + 20.0, "buffer was not rebuilt: {before} -> {after}");
}

#[test]
fn underrun_fades_instead_of_clicking() {
    let r = Sim { net: ONE_STALL, seconds: 25.0, ..Default::default() }.run();
    let step = largest_step(&r.output[48_000 * 12..]);
    assert!(step < 0.06, "largest sample step {step}");
}

#[test]
fn sender_pause_is_not_mistaken_for_jitter() {
    let r = Sim { seconds: 60.0, pauses: vec![(20.0, 25.0)], ..Default::default() }.run();
    assert_eq!((r.outages, r.underruns), (1, 0));
    let (before, after) = (r.latency(12, 19), r.latency(40, 60));
    assert!((after - before).abs() < 2.0, "{before} -> {after}");
}

// ---- Clock drift -----------------------------------------------------------------------------

#[test]
fn an_hour_of_clock_drift_neither_accumulates_latency_nor_underruns() {
    for drift_ppm in [-200.0, 200.0] {
        for callback_frames in [128, 480] {
            let r = Sim { seconds: 3600.0, drift_ppm, callback_frames, ..Default::default() }.run();
            let case = format!("{drift_ppm} ppm, {callback_frames} frames");
            assert_eq!(r.underruns(30, 3600), 0, "{case}");
            let (early, late) = (r.latency(60, 120), r.latency(3500, 3600));
            assert!((late - early).abs() < 2.0, "{case}: {early} -> {late} ms");
            let estimate = r.seconds.last().unwrap().drift_ppm as f64;
            assert!((estimate - drift_ppm).abs() < 60.0, "{case}: estimated {estimate}");
        }
    }
}

// ---- Measurement -----------------------------------------------------------------------------

/// The latency the app reports must match when sound really comes out, judged by timing clicks.
#[test]
fn reported_latency_matches_observed_click_timing() {
    for (device_rate, callback_frames) in [(48_000, 128), (44_100, 256), (48_000, 480)] {
        let r =
            Sim { seconds: 20.0, clicks: true, device_rate, callback_frames, ..Default::default() }
                .run();
        let mut errors = vec![];
        for i in device_rate as usize * 12..r.output.len() - 1 {
            let v = &r.output[i - 1..=i + 1];
            if v[1] > 0.3 && v[1] >= v[0] && v[1] > v[2] {
                // The first callback runs at 1 ms.
                let heard = 1.0 + i as f64 / device_rate as f64 * 1e3;
                let captured = r.clicks_ms.iter().rev().find(|c| **c < heard).unwrap();
                let reported = r.seconds[(heard / 1e3) as usize - 1].latency_ms as f64;
                errors.push((heard - captured) - reported);
            }
        }
        assert!(errors.len() >= 6, "{} clicks found", errors.len());
        assert!(
            errors.iter().all(|e| e.abs() < 0.5),
            "{device_rate}/{callback_frames}: {errors:?}"
        );
    }
}

// ---- Output formats --------------------------------------------------------------------------

/// Renders 1 kHz (left 0.5, right 0.25) and returns the settled part.
fn tone_through(device_rate: u32, channels: usize) -> Vec<f32> {
    let (mut writer, mut out) = playout(Arc::new(PlayoutShared::new(5.0, 400.0)), device_rate);
    let source: Vec<f32> = (0..14_400)
        .flat_map(|n| {
            let s = (n as f32 * 1000.0 * std::f32::consts::TAU / 48_000.0).sin();
            [s * 0.5, s * 0.25]
        })
        .collect();
    for block in source.chunks(960) {
        assert!(writer.write(block, 0, None));
    }
    let mut buf = vec![0f32; device_rate as usize / 10 * channels];
    out.render(&mut buf, channels, 0, 0);
    buf.split_off(buf.len() / 2 / channels * channels)
}

fn peak(samples: &[f32], channel: usize, channels: usize) -> f32 {
    samples.iter().skip(channel).step_by(channels).fold(0.0, |a, b| a.max(b.abs()))
}

#[test]
fn surround_devices_get_stereo_in_the_front_pair_only() {
    let out = tone_through(48_000, 6);
    assert!((peak(&out, 0, 6) - 0.5).abs() < 0.02);
    assert!((peak(&out, 1, 6) - 0.25).abs() < 0.02);
    assert!((2..6).all(|c| peak(&out, c, 6) == 0.0));
}

#[test]
fn mono_devices_get_the_average() {
    let out = tone_through(48_000, 1);
    assert!((peak(&out, 0, 1) - 0.375).abs() < 0.02, "{}", peak(&out, 0, 1));
}

/// Renders 100 ms of a constant signal.
fn render_constant<T: cpal::SizedSample + cpal::FromSample<f32>>(
    (writer, out): &mut (RingWriter, Playout),
) -> Vec<T> {
    for _ in 0..12 {
        assert!(writer.write(&[0.5; 960], 0, None));
    }
    let mut buf = vec![T::EQUILIBRIUM; 4800 * 2];
    out.render(&mut buf, 2, 0, 0);
    buf
}

#[test]
fn integer_output_is_scaled_correctly() {
    let mut ends = playout(Arc::new(PlayoutShared::new(5.0, 400.0)), 48_000);
    let buf: Vec<i16> = render_constant(&mut ends);
    assert!((buf[9000] as f32 - 16_384.0).abs() < 60.0, "{}", buf[9000]);
}

#[test]
fn volume_changes_apply_smoothly() {
    let shared = Arc::new(PlayoutShared::new(5.0, 400.0));
    let mut ends = playout(shared.clone(), 48_000);
    let buf: Vec<f32> = render_constant(&mut ends);
    assert!((buf[9000] - 0.5).abs() < 0.01, "{}", buf[9000]);
    shared.set_volume(0.5);
    let buf: Vec<f32> = render_constant(&mut ends);
    let step = buf.windows(3).map(|w| (w[2] - w[0]).abs()).fold(0.0, f32::max);
    assert!(step < 0.01, "jumped by {step}");
    assert!((buf[9000] - 0.25).abs() < 0.01, "{}", buf[9000]);
}

#[test]
fn a_new_stream_in_the_buffer_fades_in_rather_than_clicking() {
    // The sender restarted while sound was still buffered: an unrelated signal follows. In
    // short callbacks the change can fall at the end of one and come out in the next.
    for callback in [480, 100, 7] {
        let (writer, out) = &mut playout(Arc::new(PlayoutShared::new(20.0, 400.0)), 48_000);
        let (mut left, mut buf) = (vec![], vec![0f32; callback * 2]);
        for block in 0..100u64 {
            let now = block * 10_000;
            if block == 50 {
                writer.restart();
            }
            let level = if block < 50 { 0.5 } else { -0.5 };
            assert!(writer.write(&[level; 960], now, None));
            while left.len() < (block as usize + 1) * 480 {
                out.render(&mut buf, 2, now, 0);
                left.extend(buf.iter().step_by(2));
            }
        }
        let first = left.iter().position(|s| *s > 0.45).expect("the first stream plays");
        assert!(left.last().unwrap() < &-0.45, "{callback}: the second one too");
        let step = largest_step(&left[first..]);
        assert!(step < 0.05, "{callback}: jumped by {step}");
    }
}
