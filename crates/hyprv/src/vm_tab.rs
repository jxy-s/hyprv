//! A VM's console session and what the tab shows while there is none.

use std::time::{Duration, Instant};

use gpui_kit::{
    component::{Sizable as _, button::Button, h_flex, spinner::Spinner, v_flex},
    prelude::*,
    *,
};
use hyprv_core::{
    model::{VirtualMachine, VmState, VmStateChange},
    rdp::{LOCAL_VM_PORT, RdpEvent, RdpFlags},
};

use crate::{
    app, menus,
    session::{self, Host, SessionOwner, Surface, Target},
    theme,
    ui::{glyph_label, icons},
};

/// Fatal connection failures in a row before a tab that never connected gives up. A VM
/// that just started may refuse the first few.
const MAX_CONNECT_FAILURES: u32 = 4;
/// How long a Start click hides the button while Hyper-V has yet to show a job.
const START_ACK: Duration = Duration::from_secs(5);
/// How long to keep connecting to a VM that was started but isn't running.
const PRECONNECT_LIMIT: Duration = Duration::from_secs(25);
/// How long to use basic sessions after an enhanced one failed before login.
const ENHANCED_COOLDOWN: Duration = Duration::from_secs(20);
/// Fast enough to catch "Press any key to boot from CD" after a guest restart.
const RECONNECT_BASIC: Duration = Duration::from_millis(700);
/// The enhanced endpoint needs longer before it negotiates again.
const RECONNECT_ENHANCED: Duration = Duration::from_millis(2000);
const UPGRADE_DELAY: Duration = Duration::from_millis(250);
const FIT_INTERVAL: Duration = Duration::from_millis(200);
const FIT_ATTEMPTS: u32 = 60;
/// The guest picks the nearest resolution it supports.
const FIT_TOLERANCE: i32 = 8;

#[derive(Clone, Copy, PartialEq)]
enum Offer {
    None,
    Start,
    Retry,
}

/// The lines under the VM's name.
struct Status {
    text: SharedString,
    hint: SharedString,
    offer: Offer,
    spinner: bool,
}

impl Status {
    fn new(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            hint: SharedString::default(),
            offer: Offer::None,
            spinner: false,
        }
    }
}

pub struct VmTab {
    guid: String,
    title: SharedString,
    surface: Surface,
    /// `None` while a session covers the tab.
    status: Option<Status>,

    /// The current attempt asked for an enhanced session.
    enhanced: bool,
    /// The enhanced session finished logging in and accepts resizes.
    enhanced_ready: bool,
    ever_connected: bool,
    /// An enhanced session worked once, so a later drop is a reboot or a kernel
    /// debugger, not a guest that can't do it.
    ever_enhanced: bool,
    no_enhanced_until: Option<Instant>,

    connect_failures: u32,
    /// Shown with a Retry button until the user retries or the VM stops.
    error: Option<SharedString>,

    start_clicked: Option<Instant>,
    /// Connect although the VM isn't running yet, to catch the firmware screen. This
    /// outlives a successful connection: the VM list may still say the VM is off, and
    /// dropping the session then would make a second one fight it for the console.
    preconnect: Option<Instant>,

    dpi_override: u16,
    reconnect: Option<Task<()>>,
    fit: Option<Task<()>>,
    _vms: Subscription,
}

impl VmTab {
    pub fn new(guid: String, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            guid,
            title: SharedString::default(),
            surface: Surface::new(),
            status: None,
            enhanced: false,
            enhanced_ready: false,
            ever_connected: false,
            ever_enhanced: false,
            no_enhanced_until: None,
            connect_failures: 0,
            error: None,
            start_clicked: None,
            preconnect: None,
            dpi_override: 0,
            reconnect: None,
            fit: None,
            _vms: cx.observe(&app::vm_feed(cx), |this, _, cx| this.on_vms_changed(cx)),
        };
        this.refresh(cx);
        this
    }

    pub fn guid(&self) -> &str {
        &self.guid
    }

    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    pub fn place(&mut self, host: Host, active: bool, modal: bool, cx: &mut Context<Self>) {
        let first = self.surface.host().is_none();
        if self.surface.place(host, active, modal, cx) && self.enhanced && self.enhanced_ready {
            self.fit_display(0);
        }
        if first {
            // This runs during layout, where nothing may be redrawn yet.
            let this = cx.weak_entity();
            cx.defer(move |cx| _ = this.update(cx, |this, cx| this.refresh(cx)));
        }
    }

    pub fn rehost(&mut self, hwnd: isize) {
        self.surface.rehost(hwnd);
    }

    pub fn focus(&mut self, cx: &App) {
        self.surface.focus(cx);
    }

    /// Reconnects a live session so changed connection options take effect. Without one
    /// the next connection reads them anyway.
    pub fn reapply_options(&mut self, cx: &mut Context<Self>) {
        if self.surface.is_live() {
            hyprv_core::log!("[tab {}] reconnecting for new options", self.guid);
            self.stop();
            self.refresh(cx);
        }
    }

    fn vm(&self, cx: &App) -> Option<VirtualMachine> {
        app::vms(cx).by_guid(&self.guid)
    }

    fn on_vms_changed(&mut self, cx: &mut Context<Self>) {
        if self.surface.is_connected()
            && !self.enhanced
            && self.reconnect.is_none()
            && self.enhanced_usable(self.vm(cx).as_ref(), cx)
        {
            hyprv_core::log!("[tab {}] enhanced session available, switching", self.guid);
            self.reconnect_in(UPGRADE_DELAY, cx);
        }
        self.refresh(cx);
    }

    fn enhanced_usable(&self, vm: Option<&VirtualMachine>, cx: &App) -> bool {
        vm.is_some_and(|vm| vm.is_running() && vm.enhanced_session_available)
            && self.no_enhanced_until.is_none_or(|t| t <= Instant::now())
            && app::settings(cx).enhanced_session_pref(&self.guid)
    }

    fn stop(&mut self) {
        self.fit = None;
        self.reconnect = None;
        self.surface.stop();
    }

    /// Matches the session and the status lines to the VM's state. Runs on every change
    /// of the VM list, so it must be idempotent.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let vm = self.vm(cx);
        self.title = match &vm {
            Some(vm) if vm.element_name.is_empty() => "(no name)".into(),
            Some(vm) if self.title.as_ref() == vm.element_name => self.title.clone(),
            Some(vm) => vm.element_name.clone().into(),
            None if app::vms(cx).has_first_snapshot() => "(missing VM)".into(),
            None => "Loading...".into(),
        };
        self.status = self.update_session(vm, cx);
        cx.notify();
    }

    fn update_session(
        &mut self,
        vm: Option<VirtualMachine>,
        cx: &mut Context<Self>,
    ) -> Option<Status> {
        let Some(vm) = vm else {
            self.stop();
            return Some(if app::vms(cx).has_first_snapshot() {
                Status::new("This VM is no longer registered with Hyper-V.")
            } else {
                Status {
                    spinner: true,
                    ..Status::new("")
                }
            });
        };

        if vm.is_running()
            || self
                .preconnect
                .is_some_and(|t| t.elapsed() >= PRECONNECT_LIMIT)
        {
            self.preconnect = None;
        }
        let wanted = vm.is_running() || self.preconnect.is_some();

        if let Some(error) = &self.error {
            if wanted {
                return Some(Status {
                    hint: error.clone(),
                    offer: Offer::Retry,
                    ..Status::new("Connection failed")
                });
            }
            self.clear_error();
        }

        if wanted {
            if !self.surface.is_live() {
                self.connect(&vm, cx);
            }
            return (!self.surface.is_connected()).then(|| {
                Status::new(if vm.is_running() {
                    "Connecting..."
                } else {
                    "Starting..."
                })
            });
        }

        self.stop();
        // Hyper-V shows the job before the state leaves Off or Saved.
        let job = !vm.status_text.is_empty();
        if job || self.start_clicked.is_some_and(|t| t.elapsed() >= START_ACK) {
            self.start_clicked = None;
        }
        let startable = vm.is_off() || vm.is_saved() || vm.is_paused();
        if self.start_clicked.is_some() {
            return Some(Status::new("Starting..."));
        }
        let text = if job {
            vm.status_text.clone()
        } else {
            match (vm.stable_status_label(), transition_label(vm.state)) {
                ("", "") => "Not running".into(),
                ("", label) | (label, _) => label.to_owned(),
            }
        };
        let mut status = Status::new(text);
        if startable && !job {
            status.hint = "Start this VM to connect.".into();
            status.offer = Offer::Start;
        }
        Some(status)
    }

    fn clear_error(&mut self) {
        self.error = None;
        self.connect_failures = 0;
    }

    fn fail(&mut self, error: impl Into<SharedString>, cx: &mut Context<Self>) {
        let error = error.into();
        hyprv_core::log!("[tab {}] giving up: {error}", self.guid);
        self.error = Some(if error.is_empty() {
            "The remote session was disconnected.".into()
        } else {
            error
        });
        self.stop();
        self.refresh(cx);
    }

    /// Starts the VM and connects at once, before Hyper-V reports it running.
    fn start_vm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.start_clicked = Some(now);
        self.preconnect = Some(now);
        self.clear_error();
        let guid = self.guid.clone();
        app::act(&self.guid, window, cx, move |vms| {
            vms.request_state_change(&guid, VmStateChange::Enabled)
        });
        for limit in [START_ACK, PRECONNECT_LIMIT] {
            self.refresh_in(limit, cx);
        }
        self.refresh(cx);
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        self.clear_error();
        self.refresh(cx);
    }

    /// Re-evaluates the time limits, which the VM list knows nothing about.
    fn refresh_in(&self, delay: Duration, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            _ = this.update(cx, Self::on_time);
        })
        .detach();
    }

    fn on_time(&mut self, cx: &mut Context<Self>) {
        self.on_vms_changed(cx);
    }

    fn reconnect_in(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.reconnect = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            _ = this.update(cx, |this, cx| {
                hyprv_core::log!("[tab {}] reconnecting", this.guid);
                this.fit = None;
                this.surface.stop();
                this.refresh(cx);
                // Last: this drops the running task.
                this.reconnect = None;
            });
        }));
    }

    fn connect(&mut self, vm: &VirtualMachine, cx: &mut Context<Self>) {
        // The first layout calls refresh again.
        let Some(host) = self.surface.host() else {
            return;
        };
        self.enhanced = self.enhanced_usable(Some(vm), cx);
        self.enhanced_ready = false;
        self.fit = None;

        let user = app::settings(cx).rdp_options_for(&self.guid);
        self.dpi_override = user.dpi_scale_override_percent;
        let mut options = session::options(&user, LOCAL_VM_PORT, host.dpi);
        options.flags.set(RdpFlags::ENHANCED_SESSION, self.enhanced);
        let mut size = session::DEFAULT_SIZE;
        if self.enhanced {
            // The guest honors the size it connects with, but can refuse resizes for
            // seconds after a login.
            options.desktop_width = session::wire(host.area.w);
            options.desktop_height = session::wire(host.area.h);
            size = (host.area.w, host.area.h);
        }
        hyprv_core::log!(
            "[tab {}] connecting enhanced={} running={} {options:?}",
            self.guid,
            self.enhanced,
            vm.is_running()
        );
        let target = Target::Vm(self.guid.clone());
        session::start(self, &vm.element_name, target, options, size, cx);
    }

    /// Asks an enhanced session to fill the content area, `shrink` pixels short.
    fn fit_display(&self, shrink: i32) {
        let (Some(client), Some(host)) = (self.surface.client(), self.surface.host()) else {
            return;
        };
        let dpi = match self.dpi_override {
            0 => host.dpi,
            percent => u32::from(percent) * 96 / 100,
        };
        client.update_display_settings(
            host.area.w.max(1) as u32,
            (host.area.h - shrink).max(1) as u32,
            dpi,
        );
    }

    /// Repeats the resize until the session reports it. The control drops it without a
    /// word until the guest's display channel is up, and acts only on a size that
    /// differs from the last, hence the alternating pixel.
    fn start_fit(&mut self, cx: &mut Context<Self>) {
        self.fit = Some(cx.spawn(async move |this, cx| {
            for attempt in 0..=FIT_ATTEMPTS {
                let sent = this.update(cx, |this, _| {
                    if let Some(client) = this.surface.client() {
                        client.invalidate_display_settings();
                    }
                    this.fit_display((attempt % 2) as i32);
                });
                if sent.is_err() {
                    return;
                }
                cx.background_executor().timer(FIT_INTERVAL).await;
            }
        }));
    }

    fn on_connected(&mut self, enhanced: bool, cx: &mut Context<Self>) {
        self.ever_connected = true;
        self.ever_enhanced |= enhanced;
        self.clear_error();
        self.surface.set_connected(true);
        self.surface.focus(cx);
        self.refresh(cx);
    }

    fn on_resized(&mut self, width: u32, height: u32) {
        self.surface.set_size(width, height);
        let (w, h) = self.surface.size();
        if let Some(host) = self.surface.host()
            && w >= host.area.w - FIT_TOLERANCE
            && h >= host.area.h - FIT_TOLERANCE
            && self.fit.take().is_some()
        {
            self.fit_display(0);
        }
    }

    fn on_disconnected(&mut self, fatal: bool, error: String, cx: &mut Context<Self>) {
        let was_connected = self.surface.is_connected();
        self.surface.set_connected(false);
        self.fit = None;
        if self.enhanced && !self.enhanced_ready && !self.ever_enhanced {
            self.no_enhanced_until = Some(Instant::now() + ENHANCED_COOLDOWN);
            self.refresh_in(ENHANCED_COOLDOWN, cx);
        }
        self.enhanced_ready = false;

        let running = self.vm(cx).is_some_and(|vm| vm.is_running());
        if running {
            // A session that worked before comes back on its own: the guest restarted,
            // or a kernel debugger holds it.
            if was_connected || self.ever_connected {
                self.connect_failures = 0;
            } else if fatal {
                self.connect_failures += 1;
                if self.connect_failures >= MAX_CONNECT_FAILURES {
                    return self.fail(error, cx);
                }
            }
            self.reconnect_in(
                if self.enhanced {
                    RECONNECT_ENHANCED
                } else {
                    RECONNECT_BASIC
                },
                cx,
            );
        } else if self.preconnect.is_some() {
            self.reconnect_in(RECONNECT_BASIC, cx);
        }
        self.refresh(cx);
    }
}

fn transition_label(state: VmState) -> &'static str {
    match state {
        VmState::Starting => "Starting...",
        VmState::Stopping => "Stopping...",
        VmState::Saving | VmState::FastSaving => "Saving...",
        VmState::Pausing => "Pausing...",
        VmState::Resuming => "Resuming...",
        VmState::Reset => "Resetting...",
        _ => "",
    }
}

impl SessionOwner for VmTab {
    fn surface(&mut self) -> &mut Surface {
        &mut self.surface
    }

    fn on_event(&mut self, event: RdpEvent, cx: &mut Context<Self>) {
        match event {
            RdpEvent::Connecting | RdpEvent::MouseActivated => {}
            RdpEvent::Connected { enhanced, .. } => self.on_connected(enhanced, cx),
            RdpEvent::EnhancedReady(ready) => {
                if ready {
                    self.enhanced_ready = true;
                    self.ever_enhanced = true;
                    self.start_fit(cx);
                }
            }
            RdpEvent::DesktopResized { width, height } => self.on_resized(width, height),
            RdpEvent::Disconnected {
                fatal, description, ..
            } => self.on_disconnected(fatal, description, cx),
            RdpEvent::Error(code) => self.fail(
                session::error_text(code, "this VM. Make sure the VM is running and try again"),
                cx,
            ),
            // A host that already reported its disconnection may exit while the tab
            // waits to reconnect.
            RdpEvent::ChildExited { exit_code } => {
                if self.reconnect.is_none() {
                    self.on_disconnected(
                        true,
                        format!("The session host exited unexpectedly (0x{exit_code:x})."),
                        cx,
                    );
                }
            }
        }
    }

    fn on_start_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.fail(error, cx);
    }
}

impl Render for VmTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *theme::palette(cx);
        // Always drawn, in the same place: a live session covers it on screen, but the
        // taskbar thumbnail shows this window and not the guest's.
        let name = div().flex_1().flex().items_end().justify_center().child(
            div()
                .max_w(px(600.))
                .text_size(px(28.))
                .line_height(px(36.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_center()
                .child(self.title.clone()),
        );
        let status = self.status.as_ref().map(|status| {
            let failed = status.offer == Offer::Retry;
            v_flex()
                .items_center()
                .gap_1p5()
                .max_w(px(500.))
                .mt_4()
                .px_6()
                .text_center()
                .when(status.spinner, |d| d.child(Spinner::new().large()))
                .child(
                    div()
                        .text_size(px(14.))
                        .text_color(if failed { p.critical } else { p.text_secondary })
                        .child(status.text.clone()),
                )
                .when(!status.hint.is_empty(), |d| {
                    d.child(
                        div()
                            .mt_3()
                            .text_color(p.text_tertiary)
                            .child(status.hint.clone()),
                    )
                })
                .when(status.offer == Offer::Start, |d| {
                    let (this, guid) = (cx.weak_entity(), self.guid.clone());
                    d.child(
                        Button::new("start")
                            .mt_2()
                            .child(glyph_label(icons::PLAY, "Start"))
                            // Not a listener: without a question the start runs right here.
                            .on_click(move |event, window, cx| {
                                // A double click must not ask twice.
                                if event.click_count() > 1 {
                                    return;
                                }
                                let this = this.clone();
                                menus::confirm_start(&guid, window, cx, move |window, cx| {
                                    _ = this.update(cx, |this, cx| this.start_vm(window, cx));
                                });
                            }),
                    )
                })
                .when(failed, |d| {
                    d.child(
                        Button::new("retry")
                            .mt_2()
                            .child(glyph_label(icons::REFRESH, "Retry"))
                            .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                    )
                })
        });
        v_flex().size_full().child(name).child(
            h_flex()
                .flex_1()
                .items_start()
                .justify_center()
                .children(status),
        )
    }
}
