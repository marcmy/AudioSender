//! Estimates the offset between the sender's and receiver's clocks, NTP-style, so that the
//! receiver can measure how old the audio it plays is.

use std::collections::VecDeque;

/// Exchanges remembered. At one per second this follows normal clock drift closely enough.
const HISTORY: usize = 16;

#[derive(Clone, Copy, Debug)]
struct Exchange {
    rtt_us: u64,
    /// Sender clock minus receiver clock.
    offset_us: i64,
}

#[derive(Debug, Default)]
pub struct ClockSync {
    history: VecDeque<Exchange>,
}

impl ClockSync {
    pub fn new() -> Self {
        Self::default()
    }

    /// `sent_us` and `now_us` are on the receiver's clock, `server_us` on the sender's.
    pub fn on_reply(&mut self, sent_us: u64, server_us: u64, now_us: u64) {
        let Some(rtt_us) = now_us.checked_sub(sent_us) else { return };
        let new = Exchange { rtt_us, offset_us: server_us as i64 - (sent_us + rtt_us / 2) as i64 };
        // Two correct readings differ by at most half of each round trip. If they differ by
        // more, a clock jumped (macOS stops its clock during sleep) and the history is wrong.
        if let Some(best) = self.best() {
            let allowed = (best.rtt_us + rtt_us) as i64 / 2 + 5_000;
            if (best.offset_us - new.offset_us).abs() > allowed {
                self.history.clear();
            }
        }
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(new);
    }

    /// The exchange with the shortest round trip has the least room for error.
    fn best(&self) -> Option<Exchange> {
        self.history.iter().rev().min_by_key(|e| e.rtt_us).copied()
    }

    /// Converts a sender timestamp to the receiver's clock.
    pub fn to_local(&self, server_us: u64) -> Option<i64> {
        self.best().map(|e| server_us as i64 - e.offset_us)
    }

    /// Converts a receiver timestamp to the sender's clock.
    pub fn to_remote(&self, local_us: u64) -> Option<u64> {
        self.offset_us().map(|offset| (local_us as i64 + offset).max(0) as u64)
    }

    /// Sender clock minus receiver clock.
    pub fn offset_us(&self) -> Option<i64> {
        self.best().map(|e| e.offset_us)
    }

    pub fn rtt_us(&self) -> Option<u64> {
        self.best().map(|e| e.rtt_us)
    }

    /// Largest possible error of [`Self::to_local`], reached if all delay was one-way.
    pub fn uncertainty_us(&self) -> Option<u64> {
        self.rtt_us().map(|r| r / 2)
    }
}
