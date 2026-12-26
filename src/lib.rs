//! Low-latency audio streaming over a local network.
//!
//! * [`audio`] holds signal processing and the two device traits,
//!   [`CaptureBackend`](audio::capture::CaptureBackend) and
//!   [`OutputBackend`](audio::output::OutputBackend). Supporting another operating system as a
//!   sender means implementing the first; output already works everywhere through cpal.
//! * [`network`] holds the protocol and connection logic.
//! * [`sender`] and [`receiver`] tie them together with threads and sockets.
//! * [`platform`] wraps the remaining operating-system features.

pub mod audio;
pub mod config;
pub mod engine;
pub mod gui;
pub mod microphone;
pub mod network;
pub mod platform;
pub mod receiver;
pub mod sender;
pub mod time;
