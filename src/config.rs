//! Settings, stored as TOML.

use crate::audio::types::FrameDuration;
use crate::network::protocol::Codec;
use crate::receiver::{ReceiverSettings, Source};
use crate::sender::SenderSettings;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::ops::RangeInclusive;
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AppMode {
    Server,
    Client,
}

/// Field names of 0.1.0 are kept, so existing files stay valid.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    // Sending
    pub server_name: String,
    /// Format for receivers without a preference of their own.
    pub codec: Codec,
    pub bitrate_kbps: u32,
    pub frame_ms: FrameDuration,
    /// Device whose sound is sent; none for the system default.
    pub capture_device: Option<String>,
    pub send_volume: f32,
    /// Play microphones that receivers send.
    pub play_microphone: bool,
    /// Where to play them; none for VB-CABLE.
    pub microphone_output: Option<String>,

    // Receiving
    /// Format to ask for; none leaves it to the sender.
    pub receive_codec: Option<Codec>,
    /// Spare time kept in the buffer on top of what the network and the device need.
    pub buffer_size_ms: u32,
    /// The buffer never grows beyond this.
    pub buffer_max_ms: u32,
    /// None for the system default.
    pub output_device: Option<String>,
    pub device_buffer_frames: Option<u32>,
    /// Empty for automatic discovery.
    pub last_server_ip: String,
    pub last_volume: f32,
    /// Send this computer's microphone to the sender. Consent is never persisted.
    #[serde(skip)]
    pub send_microphone: bool,
    /// None for the built-in microphone where there is one, otherwise the system default.
    pub microphone_device: Option<String>,

    // Application
    pub last_mode: AppMode,
    pub start_with_windows: bool,
    pub start_minimized: bool,
    pub auto_start_server: bool,
    pub auto_start_client: bool,
    pub show_console: bool,

    // For 0.1.0, which cannot read the file without these and then replaces it with defaults.
    /// 0.1.0's position in its device list, replaced by `capture_device`. Written back as found.
    /// Missing in files of earlier 0.2.0 builds.
    #[serde(default)]
    pub last_device_index: Option<usize>,
    pub auto_connect: bool,
    /// [`CONFIG_VERSION`] in files of this version. 0.1.0 drops it when it saves.
    #[serde(default)]
    pub config_version: u32,
}

/// Files without it come from 0.1.0, or from an earlier 0.2.0 build.
pub const CONFIG_VERSION: u32 = 2;

impl Default for Config {
    fn default() -> Self {
        let name = hostname::get().ok().and_then(|s| s.into_string().ok());
        Self {
            server_name: name.unwrap_or_else(|| "AudioSender".into()),
            codec: Codec::Opus,
            bitrate_kbps: 192,
            frame_ms: FrameDuration::Ms5,
            capture_device: None,
            send_volume: 1.0,
            play_microphone: true,
            microphone_output: None,
            receive_codec: None,
            buffer_size_ms: 5,
            buffer_max_ms: 80,
            output_device: None,
            device_buffer_frames: None,
            last_server_ip: String::new(),
            last_volume: 0.8,
            send_microphone: false,
            microphone_device: None,
            last_mode: if crate::audio::capture::SUPPORTED {
                AppMode::Server
            } else {
                AppMode::Client
            },
            start_with_windows: false,
            start_minimized: false,
            auto_start_server: false,
            auto_start_client: false,
            show_console: false,
            last_device_index: Some(0),
            auto_connect: false,
            config_version: CONFIG_VERSION,
        }
    }
}

impl Config {
    pub const BUFFER_MS: RangeInclusive<u32> = 1..=50;
    pub const BUFFER_MAX_MS: RangeInclusive<u32> = 20..=300;
    pub const BITRATE_KBPS: RangeInclusive<u32> = 64..=320;

    fn path() -> Result<PathBuf> {
        let dirs = directories::ProjectDirs::from("com", "AudioSender", "AudioSender")
            .context("No home directory")?;
        Ok(dirs.config_dir().join("config.toml"))
    }

    /// Reads the settings file. Without a usable file the defaults apply.
    pub fn load() -> Self {
        let Ok(text) = Self::path().and_then(|p| Ok(fs::read_to_string(p)?)) else {
            return Self::default();
        };
        Self::parse(&text).unwrap_or_else(|e| {
            log::warn!("Ignoring the settings file: {e}");
            Self::default()
        })
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        fs::create_dir_all(path.parent().context("No settings folder")?)?;
        Ok(fs::write(path, self.to_toml()?)?)
    }

    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str::<Self>(text)?.limited())
    }

    /// Brings values from files and the command line into their valid ranges.
    pub fn limited(mut self) -> Self {
        let c = &mut self;
        let limit = |v: u32, r: RangeInclusive<u32>| v.clamp(*r.start(), *r.end());
        c.buffer_size_ms = limit(c.buffer_size_ms, Self::BUFFER_MS);
        c.buffer_max_ms = limit(c.buffer_max_ms, Self::BUFFER_MAX_MS).max(c.buffer_size_ms + 15);
        c.bitrate_kbps = limit(c.bitrate_kbps, Self::BITRATE_KBPS);
        c.last_volume = c.last_volume.clamp(0.0, 1.0);
        c.send_volume = c.send_volume.clamp(0.0, 1.0);
        self
    }

    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Turns the device number stored by 0.1.0 into a name, the first time this version reads
    /// a file. Returns whether anything changed.
    pub fn migrate_device_index(&mut self, devices: &[String]) -> bool {
        if self.config_version >= CONFIG_VERSION {
            return false;
        }
        self.config_version = CONFIG_VERSION;
        // 0.1.0 always wrote the number and sent that device, the first one included.
        match self.last_device_index {
            Some(index) if self.capture_device.is_none() => {
                self.capture_device = devices.get(index).cloned();
            }
            Some(_) => {}
            None => self.last_device_index = Some(0),
        }
        true
    }

    /// The mode to start in, which is receiving where sending is impossible.
    pub fn mode(&self) -> AppMode {
        match crate::audio::capture::SUPPORTED {
            true => self.last_mode,
            false => AppMode::Client,
        }
    }

    pub fn source(&self) -> Source {
        match self.last_server_ip.trim() {
            "" => Source::Discover,
            address => Source::Address(address.to_owned()),
        }
    }

    pub fn sender_settings(&self) -> SenderSettings {
        SenderSettings {
            device: self.capture_device.clone(),
            codec: self.codec,
            frame: self.frame_ms,
            bitrate_bps: self.bitrate_kbps as i32 * 1000,
            gain: self.send_volume,
            play_microphone: self.play_microphone,
            microphone_output: self.microphone_output.clone(),
        }
    }

    pub fn receiver_settings(&self) -> ReceiverSettings {
        ReceiverSettings {
            codec: self.receive_codec,
            output_device: self.output_device.clone(),
            device_buffer_frames: self.device_buffer_frames,
            safety_ms: self.buffer_size_ms as f32,
            max_ms: self.buffer_max_ms as f32,
            volume: self.last_volume,
            microphone: self.send_microphone,
            microphone_device: self.microphone_device.clone(),
        }
    }
}
