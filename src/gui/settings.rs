use crate::audio::capture;
use crate::audio::types::FrameDuration;
use crate::config::{AppMode, Config};
use crate::network::protocol::Codec;
use crate::platform::startup;
use eframe::egui::{self, Slider};

pub enum Outcome {
    Open,
    Save,
    Cancel,
}

/// Edits `c`. Shows the settings that matter in the current mode. `outputs` are the output
/// devices.
pub fn show(ctx: &egui::Context, c: &mut Config, mode: AppMode, outputs: &[String]) -> Outcome {
    let mut outcome = Outcome::Open;
    egui::Window::new("⚙ Settings")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            match mode {
                AppMode::Server => sending(ui, c, outputs),
                AppMode::Client => receiving(ui, c),
            }
            ui.add_space(10.0);
            ui.separator();
            application(ui, c);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("💾 Save").clicked() {
                    outcome = Outcome::Save;
                }
                if ui.button("Cancel").clicked() {
                    outcome = Outcome::Cancel;
                }
            });
        });
    outcome
}

fn sending(ui: &mut egui::Ui, c: &mut Config, outputs: &[String]) {
    ui.label("Server Name:");
    ui.text_edit_singleline(&mut c.server_name);
    ui.small("Used from the next start on.");
    ui.add_space(8.0);

    ui.label("Format:");
    ui.horizontal(|ui| {
        ui.radio_value(&mut c.codec, Codec::Opus, "Opus");
        ui.radio_value(&mut c.codec, Codec::Pcm16, "Uncompressed");
    });
    ui.small(match c.codec {
        Codec::Opus => "Works on any network, including Wi-Fi.",
        Codec::Pcm16 => "Saves 2.5 ms and processor time. Needs 1.7 Mbit/s.",
    });
    ui.add_space(8.0);

    ui.label("Bitrate (kbps):");
    let bitrate = Slider::new(&mut c.bitrate_kbps, Config::BITRATE_KBPS);
    ui.add_enabled(c.codec == Codec::Opus, bitrate);
    ui.add_space(8.0);

    ui.label("Audio per packet:");
    ui.horizontal(|ui| {
        for frame in FrameDuration::ALL {
            ui.radio_value(&mut c.frame_ms, frame, frame.to_string());
        }
    });
    ui.small("Windows delivers sound every 10 ms, so shorter packets gain little.");
    ui.add_space(8.0);

    ui.checkbox(&mut c.play_microphone, "Play microphones that receivers send");
    ui.add_enabled_ui(c.play_microphone, |ui| {
        const CABLE: &str = "VB-CABLE (found automatically)";
        let text = c.microphone_output.as_deref().unwrap_or(CABLE).to_owned();
        let combo = egui::ComboBox::from_id_salt("microphone_output")
            .width(300.0)
            .truncate()
            .selected_text(&text)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut c.microphone_output, None, CABLE);
                for name in outputs {
                    ui.selectable_value(&mut c.microphone_output, Some(name.clone()), name);
                }
            });
        let kind = egui::WidgetType::ComboBox;
        combo.response.widget_info(|| egui::WidgetInfo::labeled(kind, true, &text));
    });
    ui.small(
        "Games and chat programs then record it from \"CABLE Output\". \
         VB-CABLE is free from vb-audio.com.",
    );
}

fn receiving(ui: &mut egui::Ui, c: &mut Config) {
    ui.label("Buffer safety margin (ms):");
    ui.add(Slider::new(&mut c.buffer_size_ms, Config::BUFFER_MS));
    ui.small("Added to what the network and the output device need. Raise it if sound breaks up.");
    ui.add_space(8.0);

    ui.label("Largest buffer (ms):");
    ui.add(Slider::new(&mut c.buffer_max_ms, Config::BUFFER_MAX_MS));
    ui.small("The buffer adapts to the network but never exceeds this.");
    ui.add_space(8.0);

    ui.label("Format:");
    ui.horizontal(|ui| {
        ui.radio_value(&mut c.receive_codec, None, "Server's choice");
        ui.radio_value(&mut c.receive_codec, Some(Codec::Opus), "Opus");
        ui.radio_value(&mut c.receive_codec, Some(Codec::Pcm16), "Uncompressed");
    });

    // Windows always uses the driver's own period.
    if !cfg!(windows) {
        ui.add_space(8.0);
        ui.label("Output device buffer (samples):");
        ui.horizontal(|ui| {
            ui.radio_value(&mut c.device_buffer_frames, None, "Auto");
            for frames in [64, 128, 256, 512] {
                ui.radio_value(&mut c.device_buffer_frames, Some(frames), frames.to_string());
            }
        });
    }
}

fn application(ui: &mut egui::Ui, c: &mut Config) {
    ui.checkbox(&mut c.start_with_windows, startup::LABEL);
    let minimized = if cfg!(windows) { "Start minimized to tray" } else { "Start minimized" };
    ui.checkbox(&mut c.start_minimized, minimized);
    if capture::SUPPORTED {
        ui.checkbox(&mut c.auto_start_server, "Auto-start Server (when in Server mode)");
    }
    ui.checkbox(&mut c.auto_start_client, "Auto-start Client (when in Client mode)");
    if cfg!(windows) {
        ui.checkbox(&mut c.show_console, "Show console window (after restart)");
    }
}
