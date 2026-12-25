use anyhow::Result;
use audio_sender::audio::types::FrameDuration;
use audio_sender::audio::{capture, input, output};
use audio_sender::config::{AppMode, Config};
use audio_sender::engine::Engine;
use audio_sender::network::protocol::Codec;
use audio_sender::{gui, platform};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::time::{Duration, Instant};

/// Low-latency audio streaming over a local network
#[derive(Parser)]
#[command(name = "AudioSender", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Open the window (the default without a command)
    #[arg(long)]
    gui: bool,

    /// Start minimized
    #[arg(long)]
    minimized: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Send this computer's sound
    Server {
        /// Name of the device whose sound to send
        #[arg(short, long)]
        device: Option<String>,
        /// Format for receivers without a preference
        #[arg(long)]
        codec: Option<CodecArg>,
        /// Opus bitrate in kbit/s (64 to 320)
        #[arg(long)]
        bitrate: Option<u32>,
        /// Milliseconds of audio per packet: 2.5, 5 or 10
        #[arg(long)]
        frame: Option<FrameDuration>,
        /// Where to play receivers' microphones; VB-CABLE if omitted
        #[arg(long, value_name = "OUTPUT")]
        mic_output: Option<String>,
        /// Do not play receivers' microphones
        #[arg(long, conflicts_with = "mic_output")]
        no_mic: bool,
        #[command(flatten)]
        stats: Stats,
    },
    /// Play another computer's sound
    Client {
        /// Address of the server; found automatically if omitted
        #[arg(short, long)]
        connect: Option<String>,
        /// Name of the output device, such as a pair of headphones
        #[arg(short, long)]
        output: Option<String>,
        /// Format to ask for
        #[arg(long)]
        codec: Option<CodecArg>,
        /// Safety margin of the buffer in milliseconds (1 to 50)
        #[arg(long)]
        buffer: Option<u32>,
        /// Largest buffer in milliseconds
        #[arg(long)]
        max_buffer: Option<u32>,
        /// Samples per output device callback
        #[arg(long)]
        device_buffer: Option<u32>,
        /// Volume in percent
        #[arg(long)]
        volume: Option<f32>,
        /// Send this computer's microphone to the first server connection (not after reconnect)
        #[arg(long)]
        mic: bool,
        /// Name of the microphone; the built-in one if omitted
        #[arg(long, value_name = "NAME", requires = "mic")]
        mic_device: Option<String>,
        #[command(flatten)]
        stats: Stats,
    },
    /// List audio devices
    ListDevices,
    /// Open the window
    Gui,
}

#[derive(Args)]
struct Stats {
    /// Print statistics every so many seconds
    #[arg(long, value_name = "SECONDS")]
    stats: Option<u64>,
}

#[derive(Clone, Copy, ValueEnum)]
enum CodecArg {
    Opus,
    Pcm,
}

impl From<CodecArg> for Codec {
    fn from(c: CodecArg) -> Self {
        match c {
            CodecArg::Opus => Self::Opus,
            CodecArg::Pcm => Self::Pcm16,
        }
    }
}

/// Overwrites a setting if an option was given.
fn set<T>(target: &mut T, value: Option<impl Into<T>>) {
    if let Some(v) = value {
        *target = v.into();
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    log::info!("AudioSender v{}", env!("CARGO_PKG_VERSION"));
    let cli = Cli::parse();
    let mut config = Config::load();

    let command = match cli.command {
        Some(command) if !cli.gui => command,
        _ => Command::Gui,
    };
    match command {
        Command::Gui => {
            platform::console::setup(config.show_console);
            let minimized = cli.minimized || config.start_minimized;
            gui::run(config, minimized)
        }
        Command::ListDevices => list_devices(),
        Command::Server { device, codec, bitrate, frame, mic_output, no_mic, stats } => {
            config.migrate_device_index(&capture::system().devices()?);
            set(&mut config.capture_device, device.map(Some));
            set(&mut config.codec, codec);
            set(&mut config.bitrate_kbps, bitrate);
            set(&mut config.frame_ms, frame);
            set(&mut config.microphone_output, mic_output.map(Some));
            config.play_microphone = !no_mic;
            run(AppMode::Server, config, stats)
        }
        Command::Client {
            connect,
            output,
            codec,
            buffer,
            max_buffer,
            device_buffer,
            volume,
            mic,
            mic_device,
            stats,
        } => {
            // Without --connect the server is discovered, as in 0.1.0.
            config.last_server_ip = connect.unwrap_or_default();
            set(&mut config.output_device, output.map(Some));
            set(&mut config.receive_codec, codec.map(|c| Some(c.into())));
            set(&mut config.buffer_size_ms, buffer);
            set(&mut config.buffer_max_ms, max_buffer);
            set(&mut config.device_buffer_frames, device_buffer.map(Some));
            set(&mut config.last_volume, volume.map(|v| v / 100.0));
            // Only when asked for: a microphone left on in the window stays off here.
            config.send_microphone = mic;
            set(&mut config.microphone_device, mic_device.map(Some));
            run(AppMode::Client, config, stats)
        }
    }
}

fn list_devices() -> Result<()> {
    let show = |title: &str, devices: Vec<String>| {
        println!("\n{title}:");
        for (i, name) in devices.iter().enumerate() {
            println!("  {}. {name}", i + 1);
        }
        if devices.is_empty() {
            println!("  none");
        }
    };
    if capture::SUPPORTED {
        show("Devices whose sound can be sent (server --device)", capture::system().devices()?);
    }
    show("Output devices (client --output, server --mic-output)", output::system().devices()?);
    show("Microphones (client --mic-device)", input::system().devices()?);
    Ok(())
}

/// Runs until the process is stopped, printing whatever changes.
fn run(mode: AppMode, config: Config, stats: Stats) -> Result<()> {
    let engine = Engine::start(mode, &config.limited())?;
    let interval = stats.stats.map(|s| Duration::from_secs(s.max(1)));
    let (mut status, mut printed, mut packets) = (String::new(), Instant::now(), 0);
    let mut microphone = None;
    loop {
        let summary = engine.summary();
        if summary.status != status {
            status.clone_from(&summary.status);
            println!("{status}");
        }
        // Also without --stats: someone who asked for the microphone learns why it is silent.
        if summary.microphone != microphone {
            if let Some(line) = &summary.microphone {
                println!("{line}");
            }
            microphone = summary.microphone;
        }
        if interval.is_some_and(|i| printed.elapsed() >= i) {
            let rate = (summary.packets - packets) as f64 / printed.elapsed().as_secs_f64();
            packets = summary.packets;
            printed = Instant::now();
            println!("[{rate:.0} packets/s] {}", summary.details.join(" | "));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn commands_of_0_1_0_still_work() {
        for line in [
            "a",
            "a --gui",
            "a --minimized",
            "a gui",
            "a list-devices",
            "a server",
            "a server --device X",
            "a client",
            "a client --connect 192.168.1.50",
            "a client -c 192.168.1.50",
        ] {
            assert!(Cli::try_parse_from(line.split(' ')).is_ok(), "{line}");
        }
    }

    #[test]
    fn microphone_options_are_understood() {
        for line in [
            "a client --mic",
            "a client --mic --mic-device X",
            "a server --mic-output X",
            "a server --no-mic",
        ] {
            assert!(Cli::try_parse_from(line.split(' ')).is_ok(), "{line}");
        }
        assert!(Cli::try_parse_from("a server --mic".split(' ')).is_err(), "client only");
    }
}
