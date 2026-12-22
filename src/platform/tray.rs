//! Tray icon. Windows only, because the tray library takes over the main loop on macOS.

use tray_item::{IconSource, TrayItem};
use windows::core::HSTRING;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
};

pub struct Tray {
    _item: TrayItem,
}

impl Tray {
    /// `window_title` identifies the window to bring back. Both callbacks run on the tray's own
    /// thread, since the window's event loop sleeps while it is hidden.
    pub fn new(
        window_title: &'static str,
        on_show: impl Fn() + Send + Sync + 'static,
        on_quit: impl Fn() + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let mut item = TrayItem::new(window_title, IconSource::Resource("app-icon"))?;
        item.add_menu_item("Show", move || {
            restore_window(window_title);
            on_show();
        })?;
        item.inner_mut().add_separator()?;
        item.add_menu_item("Quit", on_quit)?;
        Ok(Self { _item: item })
    }
}

fn restore_window(title: &str) {
    unsafe {
        if let Ok(window) = FindWindowW(None, &HSTRING::from(title)) {
            let _ = ShowWindow(window, SW_SHOW);
            let _ = ShowWindow(window, SW_RESTORE);
            let _ = SetForegroundWindow(window);
        }
    }
}
