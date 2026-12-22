//! The receiver's view of its connection: what to send when, and whether we are connected.
//!
//! Pure state machine; the caller supplies the time and does the I/O. Reconnecting needs no
//! special path: the same hello that keeps a stream alive also starts one, so after a network
//! loss, a sender restart or the computer waking up, the next hello brings the audio back.

const HELLO_STEADY_US: u64 = 1_000_000;
const HELLO_SEARCHING_US: u64 = 250_000;
/// Silence after which hellos speed up.
const QUIET_US: u64 = 1_000_000;
/// Silence after which the link counts as lost.
const LOST_US: u64 = 3_000_000;
const LEGACY_RETRY_US: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    Connecting,
    Connected,
    Reconnecting,
}

#[derive(Clone, Copy, Debug)]
pub enum LinkInput {
    Welcome { stream_id: u32 },
    Audio { stream_id: u32 },
    LegacyAudio,
}

/// Messages to send now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Due {
    pub hello: bool,
    pub legacy: bool,
}

#[derive(Debug)]
pub struct Link {
    state: LinkState,
    started_us: Option<u64>,
    last_input_us: Option<u64>,
    last_hello_us: Option<u64>,
    last_legacy_us: Option<u64>,
    stream_id: Option<u32>,
}

impl Default for Link {
    fn default() -> Self {
        Self::new()
    }
}

impl Link {
    pub fn new() -> Self {
        Self {
            state: LinkState::Connecting,
            started_us: None,
            last_input_us: None,
            last_hello_us: None,
            last_legacy_us: None,
            stream_id: None,
        }
    }

    pub fn state(&self) -> LinkState {
        self.state
    }

    pub fn poll(&mut self, now_us: u64) -> Due {
        let since = |t: Option<u64>| t.map_or(u64::MAX, |t| now_us.saturating_sub(t));
        let started = *self.started_us.get_or_insert(now_us);
        let quiet = now_us.saturating_sub(self.last_input_us.unwrap_or(started));

        if self.state == LinkState::Connected && quiet > LOST_US {
            self.state = LinkState::Reconnecting;
        }
        let connected = self.last_input_us.is_some() && quiet <= QUIET_US;
        let interval = if connected { HELLO_STEADY_US } else { HELLO_SEARCHING_US };
        // Only a sender that never spoke version 2 may be a 0.1.0 one.
        let maybe_legacy = self.stream_id.is_none() && quiet >= QUIET_US;

        let due = Due {
            hello: since(self.last_hello_us) >= interval,
            legacy: maybe_legacy && since(self.last_legacy_us) >= LEGACY_RETRY_US,
        };
        if due.hello {
            self.last_hello_us = Some(now_us);
        }
        if due.legacy {
            self.last_legacy_us = Some(now_us);
        }
        due
    }

    /// Records a packet from the sender. Returns true if it belongs to a different stream than
    /// before, in which case decoder state must be discarded.
    pub fn on_input(&mut self, input: LinkInput, now_us: u64) -> bool {
        self.started_us.get_or_insert(now_us);
        self.last_input_us = Some(now_us);
        self.state = LinkState::Connected;
        let id = match input {
            LinkInput::Welcome { stream_id } | LinkInput::Audio { stream_id } => stream_id,
            LinkInput::LegacyAudio => return false,
        };
        self.stream_id.replace(id).is_some_and(|old| old != id)
    }
}
