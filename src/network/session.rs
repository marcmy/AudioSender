//! The sender's list of receivers.
//!
//! Receivers identify themselves with a session id that survives reconnects, sleep and address
//! changes, so each one has exactly one stream. Those that fall silent are dropped.

use super::protocol::{ClientMessage, Codec};
use std::net::SocketAddr;

/// Receivers say hello at least once a second.
pub const SESSION_TIMEOUT_US: u64 = 5_000_000;
pub const MAX_SESSIONS: usize = 8;

#[derive(Debug)]
struct Session {
    /// `None` for 0.1.0 receivers, which send no id and no keepalive.
    id: Option<u64>,
    addr: SocketAddr,
    codec: Option<Codec>,
    last_seen_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Target {
    pub addr: SocketAddr,
    pub codec: Codec,
    pub legacy: bool,
}

/// What a message did to the list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    None,
    Added,
    Updated,
    Removed,
}

#[derive(Debug, Default)]
pub struct Sessions(Vec<Session>);

impl Sessions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The address belongs to a receiver we are streaming to.
    pub fn has_receiver(&self, addr: SocketAddr) -> bool {
        self.0.iter().any(|s| s.addr == addr)
    }

    pub fn on_message(&mut self, msg: &ClientMessage, addr: SocketAddr, now_us: u64) -> Change {
        match *msg {
            ClientMessage::Hello { session, codec, .. } => {
                let mut known = self.0.iter().position(|s| s.id == Some(session));
                // Whoever had the address before has left it: one stream goes there, not two.
                if let Some(other) = self.0.iter().position(|s| s.addr == addr) {
                    match known {
                        Some(i) if i != other => {
                            self.0.remove(other);
                            known = Some(if other < i { i - 1 } else { i });
                        }
                        Some(_) => {}
                        None => known = Some(other),
                    }
                }
                let new = Session { id: Some(session), addr, codec, last_seen_us: now_us };
                self.put(known, new)
            }
            ClientMessage::LegacyHello => {
                // Already streaming there: a retry, or a current receiver probing for 0.1.0.
                if let Some(s) = self.0.iter_mut().find(|s| s.addr == addr) {
                    if s.id.is_none() {
                        s.last_seen_us = now_us;
                    }
                    return Change::None;
                }
                // 0.1.0 opens a new port for every attempt, so a newer one replaces the older.
                let known = self.0.iter().position(|s| s.id.is_none() && s.addr.ip() == addr.ip());
                self.put(known, Session { id: None, addr, codec: None, last_seen_us: now_us })
            }
            ClientMessage::Bye { session } => {
                let before = self.0.len();
                self.0.retain(|s| s.id != Some(session));
                if self.0.len() < before {
                    Change::Removed
                } else {
                    Change::None
                }
            }
        }
    }

    fn put(&mut self, known: Option<usize>, new: Session) -> Change {
        match known {
            Some(i) => {
                let old = std::mem::replace(&mut self.0[i], new);
                let new = &self.0[i];
                let same = (old.id, old.addr, old.codec) == (new.id, new.addr, new.codec);
                if same {
                    Change::None
                } else {
                    Change::Updated
                }
            }
            None if self.0.len() < MAX_SESSIONS => {
                self.0.push(new);
                Change::Added
            }
            None => {
                // 0.1.0 receivers never say goodbye, so departed ones would fill the list for
                // good. The one heard from longest ago gives way; current receivers expire.
                let oldest_legacy = (0..self.0.len())
                    .filter(|&i| self.0[i].id.is_none())
                    .min_by_key(|&i| self.0[i].last_seen_us);
                let Some(i) = oldest_legacy else { return Change::None };
                log::info!("Making room: dropped the 0.1.0 receiver {}", self.0[i].addr);
                self.0.remove(i);
                self.0.push(new);
                Change::Added
            }
        }
    }

    /// Windows reports that some receiver's port is closed without saying whose. That is only
    /// conclusive when a single receiver is left; those with keepalives expire by themselves.
    pub fn on_port_unreachable(&mut self) -> Change {
        if matches!(&self.0[..], [only] if only.id.is_none()) {
            self.0.clear();
            return Change::Removed;
        }
        Change::None
    }

    /// Drops receivers that have gone silent and returns how many.
    pub fn expire(&mut self, now_us: u64) -> usize {
        let before = self.0.len();
        self.0.retain(|s| {
            s.id.is_none() || now_us.saturating_sub(s.last_seen_us) <= SESSION_TIMEOUT_US
        });
        before - self.0.len()
    }

    pub fn targets(&self, default_codec: Codec) -> impl Iterator<Item = Target> + '_ {
        self.0.iter().map(move |s| Target {
            addr: s.addr,
            codec: match s.id {
                None => Codec::Opus, // all 0.1.0 understands
                Some(_) => s.codec.unwrap_or(default_codec),
            },
            legacy: s.id.is_none(),
        })
    }
}
