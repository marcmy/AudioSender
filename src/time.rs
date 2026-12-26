use std::sync::OnceLock;
use std::time::Instant;

/// Microseconds on a monotonic clock that starts with the process.
pub fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}
