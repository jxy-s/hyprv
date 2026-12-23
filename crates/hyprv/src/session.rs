//! The RDP surface VM tabs and remote host tabs share: one rdphost popup kept over the
//! tab's content area.

use std::{
    path::PathBuf,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use gpui_kit::{App, AppContext as _, Context, SharedString};
use hyprv_core::{
    rdp::{AudioMode, RdpClient, RdpErrorCode, RdpEvent, RdpFlags, RdpOptions, Rect},
    settings,
};

use crate::{app::Shell, win};

/// Where a window shows its sessions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Host {
    pub hwnd: isize,
    /// The content area, in screen pixels.
    pub area: Rect,
    pub dpi: u32,
}

/// What to assume of a basic session, whose size the guest decides, until it reports one.
pub const DEFAULT_SIZE: (i32, i32) = (1024, 768);

pub enum Target {
    Vm(String),
    Remote {
        address: String,
        domain: String,
        username: String,
    },
}

pub struct Surface {
    client: Option<RdpClient>,
    /// Bumped by every start and teardown, so events of an earlier client are dropped.
    epoch: u64,
    starting: bool,
    connected: bool,
    size: (i32, i32),
    host: Option<Host>,
    active: bool,
    modal: bool,
    /// The popup is on screen. A session that connects under a modal stays hidden
    /// until the modal closes, or it would cover it.
    shown: bool,
    /// The guest gets the focus as soon as it shows.
    wants_focus: bool,
}

/// An entity that owns a [`Surface`].
pub trait SessionOwner: Sized + 'static {
    fn surface(&mut self) -> &mut Surface;
    fn on_event(&mut self, event: RdpEvent, cx: &mut Context<Self>);
    /// rdphost could not be started or reached.
    fn on_start_failed(&mut self, error: String, cx: &mut Context<Self>);
}

impl Surface {
    pub fn new() -> Self {
        Self {
            client: None,
            epoch: 0,
            starting: false,
            connected: false,
            size: DEFAULT_SIZE,
            host: None,
            active: false,
            modal: false,
            shown: false,
            wants_focus: false,
        }
    }

    pub fn host(&self) -> Option<Host> {
        self.host
    }

    /// There is a session host, or one is starting.
    pub fn is_live(&self) -> bool {
        self.starting || self.client.is_some()
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn client(&self) -> Option<&RdpClient> {
        self.client.as_ref()
    }

    pub fn size(&self) -> (i32, i32) {
        self.size
    }

    pub fn set_size(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.size = (width as i32, height as i32);
            self.sync();
        }
    }

    /// Applies the window's layout. Returns whether the content area changed.
    pub fn place(&mut self, host: Host, active: bool, modal: bool, cx: &App) -> bool {
        let changed = self.host != Some(host);
        if !changed && self.active == active && self.modal == modal {
            return false;
        }
        self.host = Some(host);
        self.active = active;
        self.modal = modal;
        self.wants_focus &= active;
        self.sync();
        if self.shown && self.wants_focus {
            self.focus(cx);
        }
        changed
    }

    /// Hands the popup to another window at once: destroying the old owner would destroy
    /// it too. It shows again when the new window lays the tab out.
    pub fn rehost(&mut self, hwnd: isize) {
        if let Some(client) = &self.client {
            client.show(false);
            client.set_owner(hwnd);
        }
        self.shown = false;
        self.host = None;
    }

    pub fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
        self.sync();
    }

    /// The popup is exactly as large as the session, so the control never letterboxes.
    fn rect(&self, host: &Host) -> Rect {
        let (w, h) = (self.size.0.min(host.area.w), self.size.1.min(host.area.h));
        Rect {
            x: host.area.x + (host.area.w - w) / 2,
            y: host.area.y + (host.area.h - h) / 2,
            w,
            h,
        }
    }

    fn sync(&mut self) {
        let (Some(client), Some(host)) = (&self.client, self.host) else {
            return;
        };
        client.set_owner(host.hwnd);
        client.set_enabled(!self.modal);
        let visible = self.active && self.connected && (self.shown || !self.modal);
        if visible {
            client.place(self.rect(&host));
        }
        client.show(visible);
        self.shown = visible;
    }

    /// Moves keyboard focus into the guest once it is on screen, unless the user is
    /// working elsewhere.
    pub fn focus(&mut self, cx: &App) {
        let Some(client) = self.client.as_ref().filter(|_| self.shown && !self.modal) else {
            self.wants_focus = self.active;
            return;
        };
        self.wants_focus = false;
        let popup = client.popup().clone();
        cx.spawn(async move |cx| {
            // A closing dialog enables the popup from another thread, and a disabled
            // window refuses the focus.
            for _ in 0..50 {
                if win::is_enabled(popup.hwnd()) {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(10))
                    .await;
            }
            if win::app_is_foreground() {
                popup.focus();
            }
        })
        .detach();
    }

    /// Stops the session host without waiting for it.
    pub fn stop(&mut self) {
        self.epoch += 1;
        self.starting = false;
        self.connected = false;
        self.shown = false;
        if let Some(client) = self.client.take() {
            hosts().push(client.pid());
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Session hosts told to stop.
static STOPPING: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn hosts() -> std::sync::MutexGuard<'static, Vec<u32>> {
    STOPPING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lets stopped session hosts sign off before the process exits, which kills them.
pub fn wait_for_hosts(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    for pid in hosts().drain(..) {
        win::wait_for_exit(pid, deadline.saturating_duration_since(Instant::now()));
    }
}

/// Starts a session host at `size` and connects it. The surface must have a host area.
pub fn start<T: SessionOwner>(
    owner: &mut T,
    label: &str,
    target: Target,
    options: RdpOptions,
    size: (i32, i32),
    cx: &mut Context<T>,
) {
    let rdphost = cx.global::<Shell>().rdphost.clone();
    let surface = owner.surface();
    let Some(host) = surface.host else { return };
    surface.stop();
    surface.starting = true;
    surface.size = size;
    let epoch = surface.epoch;
    let rect = surface.rect(&host);
    let label = label.to_owned();
    let spawned = cx.background_spawn(async move {
        let client = spawn_host(rdphost, &label)?;
        // The control takes its render size from the popup's size when it connects.
        client.set_owner(host.hwnd);
        client.place(rect);
        match target {
            Target::Vm(guid) => client.connect_local_vm(&guid, &options)?,
            Target::Remote {
                address,
                domain,
                username,
            } => client.connect_host(&address, some(&domain), some(&username), &options)?,
        }
        anyhow::Ok(client)
    });
    cx.spawn(async move |this, cx| {
        let client = match spawned.await {
            Ok(client) => client,
            Err(e) => {
                _ = this.update(cx, |owner, cx| {
                    if owner.surface().epoch == epoch {
                        owner.surface().stop();
                        owner.on_start_failed(format!("{e:#}"), cx);
                    }
                });
                return;
            }
        };
        let events = client.events();
        let pid = client.pid();
        let mut client = Some(client);
        let adopted = this.update(cx, |owner, _| {
            let surface = owner.surface();
            if surface.epoch == epoch {
                surface.client = client.take();
                surface.starting = false;
                surface.sync();
            }
        });
        if adopted.is_err() || client.is_some() {
            hosts().push(pid);
            return;
        }
        while let Ok(event) = events.recv().await {
            let current = this.update(cx, |owner, cx| {
                let current = owner.surface().epoch == epoch;
                if current {
                    hyprv_core::log!("[session pid={pid}] {event:?}");
                    owner.on_event(event, cx);
                }
                current
            });
            if !matches!(current, Ok(true)) {
                return;
            }
        }
    })
    .detach();
}

fn spawn_host(rdphost: PathBuf, label: &str) -> Result<RdpClient> {
    ensure!(
        rdphost.is_file(),
        "{} was not found. Reinstall hyprv.",
        rdphost.display()
    );
    RdpClient::spawn(&rdphost, label).context("The session host couldn't start")
}

fn some(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

/// Turns the user's options into the ones a session host takes.
pub fn options(user: &settings::RdpOptions, port: u16, dpi: u32) -> RdpOptions {
    let mut flags = RdpFlags::default();
    flags.set(RdpFlags::REDIRECT_CLIPBOARD, user.redirect_clipboard);
    flags.set(RdpFlags::REDIRECT_DRIVES, user.redirect_drives);
    flags.set(RdpFlags::REDIRECT_DEVICES, user.redirect_devices);
    flags.set(RdpFlags::REDIRECT_SMART_CARDS, user.redirect_smart_cards);
    flags.set(RdpFlags::REDIRECT_PORTS, user.redirect_ports);
    flags.set(
        RdpFlags::AUDIO_CAPTURE_REDIRECT,
        user.audio_capture_redirect,
    );
    RdpOptions {
        port,
        desktop_width: user.initial_desktop_width,
        desktop_height: user.initial_desktop_height,
        color_depth: user.color_depth,
        flags,
        audio_mode: match user.audio_mode {
            settings::AudioMode::Redirect => AudioMode::Redirect,
            settings::AudioMode::PlayOnServer => AudioMode::PlayOnServer,
            settings::AudioMode::None => AudioMode::None,
        },
        dpi_scale_percent: match user.dpi_scale_override_percent {
            0 => ((dpi * 100 + 48) / 96) as u16,
            pinned => pinned,
        },
    }
}

/// A pixel length as the wire carries it.
pub fn wire(length: i32) -> u16 {
    length.clamp(1, u16::MAX.into()) as u16
}

pub fn error_text(code: RdpErrorCode, what: &str) -> SharedString {
    match code {
        RdpErrorCode::BasicSessionWithShieldedVm => "This shielded VM requires an enhanced \
             session, but enhanced mode isn't available right now."
            .into(),
        RdpErrorCode::HostStartupFailed => {
            format!("The session host couldn't start the remote connection to {what}.").into()
        }
        RdpErrorCode::ProtocolError => {
            "An internal protocol error occurred between hyprv and its session host.".into()
        }
        RdpErrorCode::None => "The remote session reported an error.".into(),
        RdpErrorCode::Other(code) => {
            format!("The remote session reported an error (code {code}).").into()
        }
    }
}
