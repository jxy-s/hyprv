//! The kinds of tab a window can hold. A new kind is a variant here plus an opener in
//! `workspace.rs`; everything else asks the tab.

use gpui_kit::{AnyView, App, Entity, EntityId, SharedString, Window};
use hyprv_core::settings::OpenTab;

use crate::{
    app_settings::AppSettings, remote_tab::RemoteTab, session::Host, ui::icons, vm_tab::VmTab,
    welcome::Welcome,
};

#[derive(Clone)]
pub enum Tab {
    /// A machine's home page. Only this machine so far.
    Welcome(Entity<Welcome>),
    Settings(Entity<AppSettings>),
    Vm(Entity<VmTab>),
    Remote(Entity<RemoteTab>),
}

impl Tab {
    /// Identifies the open tab, not what it shows.
    pub fn id(&self) -> EntityId {
        match self {
            Self::Welcome(e) => e.entity_id(),
            Self::Settings(e) => e.entity_id(),
            Self::Vm(e) => e.entity_id(),
            Self::Remote(e) => e.entity_id(),
        }
    }

    pub fn view(&self) -> AnyView {
        match self {
            Self::Welcome(e) => e.clone().into(),
            Self::Settings(e) => e.clone().into(),
            Self::Vm(e) => e.clone().into(),
            Self::Remote(e) => e.clone().into(),
        }
    }

    pub fn title(&self, cx: &App) -> SharedString {
        match self {
            Self::Welcome(_) => crate::welcome::host_name(),
            Self::Settings(_) => "Settings".into(),
            Self::Vm(e) => e.read(cx).title(),
            Self::Remote(e) => e.read(cx).title(),
        }
    }

    pub fn icon(&self) -> char {
        match self {
            Self::Welcome(_) => icons::DEVICES,
            Self::Settings(_) => icons::SETTINGS,
            Self::Vm(_) => icons::VM,
            Self::Remote(_) => icons::REMOTE,
        }
    }

    /// How the tab is stored between runs.
    pub fn saved(&self, cx: &App) -> OpenTab {
        let (kind, identifier) = match self {
            Self::Welcome(_) => ("welcome", "local".to_owned()),
            Self::Settings(_) => ("settings", "app".to_owned()),
            Self::Vm(e) => ("vm", e.read(cx).guid().to_owned()),
            Self::Remote(e) => ("rdp", e.read(cx).address().to_owned()),
        };
        OpenTab {
            kind: kind.to_owned(),
            identifier,
        }
    }

    /// Closing the last session returns to the welcome page; closing any other last tab
    /// closes the window.
    pub fn is_session(&self) -> bool {
        matches!(self, Self::Vm(_) | Self::Remote(_))
    }

    /// The VM the tab is about.
    pub fn vm_guid(&self, cx: &App) -> Option<String> {
        match self {
            Self::Vm(e) => Some(e.read(cx).guid().to_owned()),
            _ => None,
        }
    }

    /// The VM the info panel shows while this tab is active.
    pub fn info_vm(&self, cx: &App) -> Option<String> {
        match self {
            Self::Welcome(e) => e.read(cx).selected_guid(),
            _ => self.vm_guid(cx),
        }
    }

    pub fn place(&self, host: Host, active: bool, modal: bool, cx: &mut App) {
        match self {
            Self::Vm(e) => e.update(cx, |tab, cx| tab.place(host, active, modal, cx)),
            Self::Remote(e) => e.update(cx, |tab, cx| tab.place(host, active, modal, cx)),
            Self::Welcome(_) | Self::Settings(_) => {}
        }
    }

    /// Hands the tab's native windows to another window.
    pub fn rehost(&self, hwnd: isize, cx: &mut App) {
        match self {
            Self::Vm(e) => e.update(cx, |tab, _| tab.rehost(hwnd)),
            Self::Remote(e) => e.update(cx, |tab, _| tab.rehost(hwnd)),
            Self::Welcome(_) | Self::Settings(_) => {}
        }
    }

    pub fn on_activated(&self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Welcome(e) => e.update(cx, |page, cx| page.on_activated(window, cx)),
            Self::Vm(_) | Self::Remote(_) => self.focus_guest(cx),
            Self::Settings(_) => {}
        }
    }

    pub fn focus_guest(&self, cx: &mut App) {
        match self {
            Self::Vm(e) => e.update(cx, |tab, cx| tab.focus(cx)),
            Self::Remote(e) => e.update(cx, |tab, cx| tab.focus(cx)),
            Self::Welcome(_) | Self::Settings(_) => {}
        }
    }
}
