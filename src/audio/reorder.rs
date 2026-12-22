//! Puts packets back in order and decides when a missing one is lost.

use crate::network::protocol::{Codec, MAX_DATAGRAM};

const SLOTS: usize = 32;
/// How long to wait for a missing packet. On a LAN, reordering is rare and brief.
pub const REORDER_HOLD_US: u64 = 3_000;
/// Later packets that prove a missing one is not just overtaken.
const REORDER_DEPTH: usize = 3;
/// Packets this far in the past come from a restarted sender, not from a slow network.
const MAX_LATE: i32 = 64;
/// As do this many late packets in a row.
const MAX_CONSECUTIVE_LATE: u32 = 20;

/// Description carried by version 2 packets only.
#[derive(Clone, Copy, Debug)]
pub struct PacketInfo {
    pub codec: Codec,
    pub frame_samples: u16,
    /// Capture time on the receiver's clock, if known.
    pub capture_us: Option<i64>,
}

pub struct Packet {
    pub sequence: u32,
    pub info: Option<PacketInfo>,
    arrival_us: u64,
    used: bool,
    len: usize,
    data: [u8; MAX_DATAGRAM],
}

impl Packet {
    pub fn payload(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

pub enum Pop<'a> {
    Packet(&'a Packet),
    Lost,
    Empty,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pushed {
    Stored,
    Duplicate,
    /// Already played or concealed.
    Late,
    /// Too far from the previous packet; started over from this one.
    Restarted,
    Invalid,
}

pub struct Reorder {
    slots: Box<[Packet]>,
    next: Option<u32>,
    buffered: usize,
    consecutive_late: u32,
}

impl Default for Reorder {
    fn default() -> Self {
        Self::new()
    }
}

impl Reorder {
    pub fn new() -> Self {
        let empty = || Packet {
            sequence: 0,
            info: None,
            arrival_us: 0,
            used: false,
            len: 0,
            data: [0; MAX_DATAGRAM],
        };
        Self {
            slots: (0..SLOTS).map(|_| empty()).collect(),
            next: None,
            buffered: 0,
            consecutive_late: 0,
        }
    }

    /// Forgets everything; the next packet starts a new stream.
    pub fn reset(&mut self) {
        self.slots.iter_mut().for_each(|s| s.used = false);
        self.next = None;
        self.buffered = 0;
        self.consecutive_late = 0;
    }

    /// True while a gap is waiting to be filled.
    pub fn is_holding(&self) -> bool {
        self.buffered > 0
    }

    pub fn push(
        &mut self,
        sequence: u32,
        payload: &[u8],
        info: Option<PacketInfo>,
        now_us: u64,
    ) -> Pushed {
        if payload.is_empty() || payload.len() > MAX_DATAGRAM {
            return Pushed::Invalid;
        }
        let mut result = Pushed::Stored;
        if let Some(next) = self.next {
            let ahead = sequence.wrapping_sub(next) as i32;
            // Version 2 packets: a restarted sender comes with a new stream id, and the
            // receiver starts over. Within one stream an older packet is only ever late.
            if info.is_some() && ahead < 0 {
                return Pushed::Late;
            }
            let late = (-MAX_LATE..0).contains(&ahead);
            if late && self.consecutive_late < MAX_CONSECUTIVE_LATE {
                self.consecutive_late += 1;
                return Pushed::Late;
            }
            if late || !(0..SLOTS as i32).contains(&ahead) {
                self.reset();
                result = Pushed::Restarted;
            }
        }
        self.consecutive_late = 0;
        self.next.get_or_insert(sequence);

        let slot = &mut self.slots[sequence as usize % SLOTS];
        if slot.used {
            return Pushed::Duplicate;
        }
        slot.sequence = sequence;
        slot.info = info;
        slot.arrival_us = now_us;
        slot.used = true;
        slot.len = payload.len();
        slot.data[..payload.len()].copy_from_slice(payload);
        self.buffered += 1;
        result
    }

    /// The nearest packet that is here, and how many missing ones come before it.
    pub fn next_present(&self) -> Option<(u32, PacketInfo)> {
        let next = self.next?;
        self.slots
            .iter()
            .filter(|s| s.used)
            .map(|s| (s.sequence.wrapping_sub(next), s.info))
            .min_by_key(|(missing, _)| *missing)
            .and_then(|(missing, info)| Some((missing, info?)))
    }

    /// Returns the next packet in order. Call until it returns [`Pop::Empty`].
    pub fn pop(&mut self, now_us: u64) -> Pop<'_> {
        let Some(next) = self.next else { return Pop::Empty };
        if self.buffered == 0 {
            return Pop::Empty;
        }
        let index = next as usize % SLOTS;
        if !self.slots[index].used {
            let waiting_since =
                self.slots.iter().filter(|s| s.used).map(|s| s.arrival_us).min().unwrap_or(now_us);
            let waited = now_us.saturating_sub(waiting_since);
            if self.buffered < REORDER_DEPTH && waited < REORDER_HOLD_US {
                return Pop::Empty;
            }
            self.next = Some(next.wrapping_add(1));
            return Pop::Lost;
        }
        self.next = Some(next.wrapping_add(1));
        self.buffered -= 1;
        self.slots[index].used = false;
        Pop::Packet(&self.slots[index])
    }
}
