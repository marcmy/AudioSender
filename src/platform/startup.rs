//! Starting the app when the user logs in.

use anyhow::Result;

/// What to call it in the settings.
pub const LABEL: &str = if cfg!(windows) { "Start with Windows" } else { "Start when I log in" };

#[cfg(windows)]
pub fn set_enabled(enabled: bool) -> Result<()> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    const NAME: &str = "AudioSender";

    let (run, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run")?;
    if enabled {
        let exe = std::env::current_exe()?;
        run.set_value(NAME, &format!("\"{}\" --minimized", exe.display()))?;
    } else if let Err(e) = run.delete_value(NAME) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(e.into());
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn set_enabled(enabled: bool) -> Result<()> {
    use anyhow::Context;
    let dirs = directories::BaseDirs::new().context("No home directory")?;
    let folder = dirs.home_dir().join("Library/LaunchAgents");
    let path = folder.join("io.github.audiosender.plist");
    if enabled {
        std::fs::create_dir_all(&folder)?;
        std::fs::write(path, launch_agent(&std::env::current_exe()?))?;
    } else if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_enabled(_enabled: bool) -> Result<()> {
    anyhow::bail!("Not supported on this system yet")
}

/// Opens the bundle rather than the program inside it, because macOS grants local network
/// access to apps.
#[cfg(any(target_os = "macos", test))]
fn launch_agent(exe: &std::path::Path) -> String {
    let bundle = exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app"));
    let command = match bundle {
        Some(app) => vec!["/usr/bin/open", "-a", app.to_str().unwrap_or_default(), "--args"],
        None => vec![exe.to_str().unwrap_or_default()],
    };
    let arguments: String = command
        .into_iter()
        .chain(["--minimized"])
        .map(|a| a.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"))
        .map(|a| format!("<string>{a}</string>"))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>io.github.audiosender</string>
<key>ProgramArguments</key><array>{arguments}</array>
<key>RunAtLoad</key><true/>
</dict></plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::launch_agent;
    use std::path::Path;

    #[test]
    fn login_item_opens_the_app_bundle() {
        let plist = launch_agent(Path::new("/Applications/A&B.app/Contents/MacOS/audio_sender"));
        let expected = "<string>/usr/bin/open</string><string>-a</string>\
                        <string>/Applications/A&amp;B.app</string><string>--args</string>\
                        <string>--minimized</string>";
        assert!(plist.contains(expected), "{plist}");
    }

    #[test]
    fn login_item_escapes_every_markup_character() {
        let plist = launch_agent(Path::new("/opt/a<b>&c/audio_sender"));
        assert!(plist.contains("<string>/opt/a&lt;b&gt;&amp;c/audio_sender</string>"), "{plist}");
    }

    #[test]
    fn login_item_without_a_bundle_runs_the_program() {
        let plist = launch_agent(Path::new("/opt/audio_sender"));
        assert!(plist.contains("<string>/opt/audio_sender</string><string>--minimized</string>"));
    }
}
