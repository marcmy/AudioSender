pub mod app;
mod settings;

use crate::config::Config;
use anyhow::{anyhow, Result};
use eframe::egui;

const TITLE: &str = "AudioSender";

pub fn run(config: Config, start_minimized: bool) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([400.0, 620.0])
            .with_resizable(false)
            .with_icon(icon()?),
        ..Default::default()
    };
    eframe::run_native(
        TITLE,
        options,
        Box::new(move |cc| {
            let ctx = &cc.egui_ctx;
            #[allow(unused_mut)] // only Windows has a tray
            let mut app = app::App::new(ctx, config, start_minimized, Config::save);
            #[cfg(windows)]
            app.add_tray(ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow!("{e}"))
}

fn icon() -> Result<egui::IconData> {
    let image = image::load_from_memory(include_bytes!("../logo.png"))?.into_rgba8();
    let (width, height) = image.dimensions();
    Ok(egui::IconData { rgba: image.into_raw(), width, height })
}
