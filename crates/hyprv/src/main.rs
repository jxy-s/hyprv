#![windows_subsystem = "windows"]

mod app;
mod app_settings;
mod dialogs;
mod drag_ghost;
mod flyout;
mod menus;
mod new_vm;
mod paint;
mod pickers;
mod popup_menu;
mod rail;
mod remote_host_dialog;
mod remote_tab;
mod session;
mod sign;
mod tabs;
mod theme;
mod ui;
mod vm_settings;
mod vm_tab;
mod welcome;
mod win;
mod workspace;

use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use windows::core::{HSTRING, w};

fn main() {
    if let Err(e) = app::Args::parse().and_then(app::run) {
        unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(format!("{e:#}")),
                w!("hyprv"),
                MB_OK | MB_ICONERROR,
            )
        };
        std::process::exit(1);
    }
}
