//! Sender/receiver clock alignment used for measured latency.
use audio_sender::network::clock::ClockSync;

/// One request/reply exchange. `offset` is sender time minus receiver time.
fn exchange(c: &mut ClockSync, t: u64, offset: i64, up: u64, down: u64) {
    let server = (t + up) as i64 + offset;
    c.on_reply(t, server as u64, t + up + down);
}

#[test]
fn unknown_until_the_first_reply() {
    assert_eq!(ClockSync::new().to_local(1000), None);
    assert_eq!(ClockSync::new().to_remote(1000), None);
}

#[test]
fn converts_both_ways() {
    let mut c = ClockSync::new();
    exchange(&mut c, 1_000_000, 5_000_000, 300, 300);
    assert_eq!(c.to_remote(1_000_500), Some(6_000_500));
    assert_eq!(c.to_local(c.to_remote(123_456_789).unwrap()), Some(123_456_789));
}

#[test]
fn symmetric_path_gives_the_exact_offset() {
    let mut c = ClockSync::new();
    exchange(&mut c, 1_000_000, 5_000_000, 300, 300);
    assert_eq!(c.to_local(6_000_500), Some(1_000_500));
    assert_eq!(c.rtt_us(), Some(600));
}

#[test]
fn prefers_the_fastest_exchange_over_congested_ones() {
    let mut c = ClockSync::new();
    for i in 0..10 {
        let down = if i == 4 { 200 } else { 30_000 };
        exchange(&mut c, 1_000_000 * (i + 1), 900_000, 200, down);
    }
    let local = c.to_local(5_900_000).unwrap();
    assert!((local - 5_000_000).abs() <= 1, "{local}");
    assert_eq!(c.uncertainty_us(), Some(200));
}

#[test]
fn old_measurements_age_out_so_clock_drift_is_followed() {
    let mut c = ClockSync::new();
    exchange(&mut c, 0, 0, 100, 100);
    for i in 1..40u64 {
        exchange(&mut c, i * 1_000_000, i as i64 * 50, 150, 150); // 50 ppm
    }
    let error = c.to_local(39_000_000).unwrap() - (39_000_000 - 39 * 50);
    assert!(error.abs() < 1000, "{error}");
}

#[test]
fn reply_from_before_the_request_is_ignored() {
    let mut c = ClockSync::new();
    c.on_reply(2_000, 0, 1_000);
    assert_eq!(c.rtt_us(), None);
}

/// macOS stops this clock while asleep, so the offset is suddenly hours different.
#[test]
fn clock_jump_after_sleep_is_adopted_at_once() {
    let mut c = ClockSync::new();
    for i in 0..10 {
        exchange(&mut c, i * 1_000_000, 0, 100, 100);
    }
    exchange(&mut c, 11_000_000, 3_600_000_000, 400, 400);
    assert_eq!(c.to_local(3_611_000_000), Some(11_000_000));
}
