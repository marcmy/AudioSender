//! Sample-rate conversion quality.
use audio_sender::audio::resampler::Resampler;
use std::f64::consts::TAU;

/// Resamples a tone and returns the signal-to-error ratio in dB against the ideal result.
fn snr(freq: f64, device_rate: u32, ppm: f64) -> f64 {
    snr_between(freq, 48_000, device_rate, ppm)
}

fn snr_between(freq: f64, from: u32, to: u32, ppm: f64) -> f64 {
    let device_rate = to;
    let mut r = Resampler::between(from, to);
    r.set_adjust(ppm * 1e-6);
    let ratio = from as f64 / to as f64 * (1.0 + ppm * 1e-6);
    let mut n = 0u64;
    let mut out = vec![];
    for _ in 0..100 {
        let need = r.input_needed(480);
        let mut used = 0;
        let source = || {
            used += 1;
            let s = (n as f64 * freq * TAU / from as f64).sin() as f32 * 0.5;
            n += 1;
            [s, -s]
        };
        r.process(480, source, |f| out.push(f[0] as f64));
        assert_eq!(used, need, "input_needed must be exact");
    }
    // Fit amplitude and phase so that only distortion counts as error.
    let w = freq * TAU / from as f64 * ratio;
    let tail = &out[2_000..];
    let (mut ss, mut sc, mut cc, mut vs, mut vc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (i, v) in tail.iter().enumerate() {
        let (s, c) = (w * i as f64).sin_cos();
        ss += s * s;
        sc += s * c;
        cc += c * c;
        vs += v * s;
        vc += v * c;
    }
    let det = ss * cc - sc * sc;
    let (a, b) = ((vs * cc - vc * sc) / det, (vc * ss - vs * sc) / det);
    let gain = (a * a + b * b).sqrt() / 0.5;
    assert!((gain - 1.0).abs() < 0.02, "{freq} Hz gain {gain} at {device_rate}");
    let error: f64 = tail
        .iter()
        .enumerate()
        .map(|(i, v)| (v - a * (w * i as f64).sin() - b * (w * i as f64).cos()).powi(2))
        .sum();
    10.0 * (tail.iter().map(|v| v * v).sum::<f64>() / error).log10()
}

#[test]
fn drift_correction_is_transparent() {
    for freq in [100.0, 1000.0, 10_000.0, 15_000.0] {
        let db = snr(freq, 48_000, 150.0);
        assert!(db > 60.0, "{freq} Hz: {db:.1} dB");
    }
}

#[test]
fn converts_to_44100_and_96000() {
    for rate in [44_100, 96_000] {
        for freq in [1000.0, 10_000.0] {
            let db = snr(freq, rate, 0.0);
            assert!(db > 55.0, "{freq} Hz at {rate}: {db:.1} dB");
        }
    }
}

#[test]
fn converts_microphones_to_48000() {
    for rate in [16_000, 24_000, 44_100, 96_000] {
        let db = snr_between(1000.0, rate, 48_000, 0.0);
        assert!(db > 55.0, "1 kHz from {rate}: {db:.1} dB");
    }
}

#[test]
fn downsampling_for_bluetooth_headset_mode_does_not_alias() {
    let mut r = Resampler::new(16_000);
    let (mut n, mut i, mut peak) = (0u64, 0, 0f32);
    let source = || {
        n += 1;
        let s = (n as f64 * 14_000.0 * TAU / 48_000.0).sin() as f32;
        [s, s]
    };
    r.process(16_000, source, |f| {
        i += 1;
        if i > 200 {
            peak = peak.max(f[0].abs());
        }
    });
    assert!(peak < 0.01, "14 kHz leaked through at {peak}");
}
