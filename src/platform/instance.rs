//! Only one sender can use the port, and the newest one wins.

/// Ends other running copies of this program, which may be hidden in the tray.
#[cfg(windows)]
pub fn stop_others() {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let exe = std::env::current_exe().unwrap_or_default();
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else { return };
    let result = Command::new("taskkill")
        .args(["/F", "/FI", &format!("IMAGENAME eq {name}")])
        .args(["/FI", &format!("PID ne {}", std::process::id())])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    if let Err(e) = result {
        log::warn!("Cannot look for other instances: {e}");
    }
}

/// macOS does not open an app twice in the first place.
#[cfg(not(windows))]
pub fn stop_others() {}
