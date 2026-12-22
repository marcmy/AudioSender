//! Only one sender can use the port, and the newest one wins.

/// Ends other running copies of this program, which may be hidden in the tray.
#[cfg(windows)]
pub fn stop_others() {
    use windows::core::Owned;
    use windows::Win32::System::Diagnostics::ToolHelp::*;

    let Ok(own) = std::env::current_exe() else { return };
    let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(snapshot) => unsafe { Owned::new(snapshot) },
        Err(e) => return log::warn!("Cannot look for other instances: {e}"),
    };
    let mut entry =
        PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut more = unsafe { Process32FirstW(*snapshot, &mut entry) }.is_ok();
    while more {
        let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
        let name = std::path::PathBuf::from(String::from_utf16_lossy(&entry.szExeFile[..len]));
        // Most processes are ruled out by name, without opening them.
        let candidate = own.file_name().is_some_and(|own| is_copy(own.as_ref(), &name));
        if candidate && entry.th32ProcessID != std::process::id() {
            stop_if_copy(entry.th32ProcessID, &own);
        }
        more = unsafe { Process32NextW(*snapshot, &mut entry) }.is_ok();
    }
}

#[cfg(windows)]
fn stop_if_copy(pid: u32, own: &std::path::Path) {
    use std::os::windows::ffi::OsStringExt;
    use windows::core::{Owned, PWSTR};
    use windows::Win32::System::Threading::*;

    let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE;
    // Fails for processes of other users, which cannot be ours.
    let Ok(process) = (unsafe { OpenProcess(access, false, pid) }) else { return };
    let process = unsafe { Owned::new(process) };
    let (mut path, mut len) = ([0u16; 1024], 1024u32);
    let format = PROCESS_NAME_WIN32;
    if unsafe { QueryFullProcessImageNameW(*process, format, PWSTR(path.as_mut_ptr()), &mut len) }
        .is_err()
    {
        return;
    }
    let path = std::path::PathBuf::from(std::ffi::OsString::from_wide(&path[..len as usize]));
    if is_copy(own, &path) {
        log::info!("Ending the copy running from {}", path.display());
        if let Err(e) = unsafe { TerminateProcess(*process, 1) } {
            log::warn!("Cannot end {}: {e}", path.display());
        }
    }
}

/// macOS does not open an app twice in the first place.
#[cfg(not(windows))]
pub fn stop_others() {}

/// Whether a process running `other` is another copy of this program at `own`: the same file,
/// or one under the name every release ships with, wherever it was unpacked.
#[cfg(windows)]
fn is_copy(own: &std::path::Path, other: &std::path::Path) -> bool {
    const RELEASE: &str = concat!(env!("CARGO_PKG_NAME"), ".exe");
    let lower = |p: &std::path::Path| p.to_string_lossy().to_lowercase();
    lower(own) == lower(other)
        || other.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(RELEASE))
}

#[cfg(all(windows, test))]
mod tests {
    use super::is_copy;
    use std::path::Path;

    #[test]
    fn copies_are_this_file_or_a_release() {
        let own = Path::new(r"C:\Tools\player.exe");
        assert!(is_copy(own, Path::new(r"C:\Tools\player.exe")));
        assert!(is_copy(own, Path::new(r"c:\tools\PLAYER.EXE")), "Windows ignores case");
        assert!(is_copy(own, Path::new(r"D:\Downloads\AudioSender-0.1.0\audio_sender.exe")));
    }

    #[test]
    fn other_programs_of_the_same_name_are_left_alone() {
        let own = Path::new(r"C:\Tools\player.exe");
        assert!(!is_copy(own, Path::new(r"C:\Games\player.exe")));
        assert!(!is_copy(own, Path::new(r"C:\Tools\other.exe")));
    }
}
