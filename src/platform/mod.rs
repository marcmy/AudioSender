//! Operating-system features outside of audio. Each module offers the same interface on every
//! system.

pub mod console;
pub mod instance;
pub mod startup;
pub mod thread;

#[cfg(windows)]
pub mod tray;
