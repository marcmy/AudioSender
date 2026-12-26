use serde::{Deserialize, Serialize};

/// Everything on the wire and in the receive buffer is 48 kHz stereo; conversion to what the
/// output device wants happens last.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;

/// Longest packet a decoder accepts, per channel (60 ms, the Opus maximum).
pub const MAX_FRAME_SAMPLES: usize = 2880;

/// Audio per packet.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameDuration {
    #[serde(rename = "2.5")]
    Ms2_5,
    #[serde(rename = "5")]
    Ms5,
    #[serde(rename = "10")]
    Ms10,
}

impl FrameDuration {
    pub const ALL: [Self; 3] = [Self::Ms2_5, Self::Ms5, Self::Ms10];

    /// Samples per channel.
    pub const fn samples(self) -> usize {
        match self {
            Self::Ms2_5 => 120,
            Self::Ms5 => 240,
            Self::Ms10 => 480,
        }
    }
}

impl std::fmt::Display for FrameDuration {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} ms", self.samples() as f32 / 48.0)
    }
}

impl std::str::FromStr for FrameDuration {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim_end_matches("ms").trim() {
            "2.5" => Ok(Self::Ms2_5),
            "5" => Ok(Self::Ms5),
            "10" => Ok(Self::Ms10),
            _ => Err(format!("'{s}' is not one of 2.5, 5 or 10")),
        }
    }
}

/// Converts between microseconds and 48 kHz frames.
pub const FRAMES_PER_US: f64 = SAMPLE_RATE as f64 / 1e6;
