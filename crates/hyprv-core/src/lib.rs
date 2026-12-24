//! Hyper-V, settings and RDP-host plumbing for hyprv. No UI.

pub mod ipc;
#[macro_use]
pub mod log;
pub mod model;
pub mod pipe;
pub mod rdp;
pub mod settings;
pub mod vm;
pub mod wmi;
