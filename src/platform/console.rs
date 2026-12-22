/// Removes the console window that Windows attaches to the program, unless the user wants it.
#[cfg(windows)]
pub fn setup(show: bool) {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList, GetConsoleWindow};
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
    if show {
        return;
    }
    unsafe {
        // Started from a terminal, the window belongs to the terminal and must stay.
        let mut processes = [0; 2];
        if GetConsoleProcessList(&mut processes) == 1 {
            let _ = ShowWindow(GetConsoleWindow(), SW_HIDE);
        }
        let _ = FreeConsole();
    }
}

#[cfg(not(windows))]
pub fn setup(_show: bool) {}
