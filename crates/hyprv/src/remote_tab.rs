//! A plain RDP session to a saved remote host.

use gpui_kit::{
    component::{Sizable as _, button::Button, spinner::Spinner, v_flex},
    prelude::*,
    *,
};
use hyprv_core::rdp::RdpEvent;

use crate::{
    app,
    session::{self, Host, SessionOwner, Surface, Target},
    theme,
    ui::{glyph, glyph_label, icons},
};

enum State {
    /// Restored at startup. Connecting would prompt for every host's credentials.
    Idle,
    Connecting,
    Connected,
    Ended,
    Failed(SharedString),
}

pub struct RemoteTab {
    address: String,
    title: SharedString,
    surface: Surface,
    state: State,
    /// Connect as soon as the content area is known.
    connect_when_placed: bool,
    _settings: Subscription,
}

impl RemoteTab {
    pub fn new(address: String, connect: bool, cx: &mut Context<Self>) -> Self {
        Self {
            title: title(&address, cx),
            address,
            surface: Surface::new(),
            state: State::Idle,
            connect_when_placed: connect,
            _settings: cx.observe(&app::settings_feed(cx), |this, _, cx| {
                this.title = title(&this.address, cx);
                cx.notify();
            }),
        }
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    /// Follows a saved host whose address was edited.
    pub fn set_address(&mut self, address: String, cx: &mut Context<Self>) {
        self.title = title(&address, cx);
        self.address = address;
        cx.notify();
    }

    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    pub fn place(&mut self, host: Host, active: bool, modal: bool, cx: &mut Context<Self>) {
        self.surface.place(host, active, modal, cx);
        if std::mem::take(&mut self.connect_when_placed) {
            // This runs during layout, where nothing may be redrawn yet.
            let this = cx.weak_entity();
            cx.defer(move |cx| _ = this.update(cx, |this, cx| this.connect(cx)));
        }
    }

    pub fn rehost(&mut self, hwnd: isize) {
        self.surface.rehost(hwnd);
    }

    pub fn focus(&mut self, cx: &App) {
        self.surface.focus(cx);
    }

    /// Reconnects a live session so an edited host takes effect. An idle or failed tab
    /// reads it on the next connection.
    pub fn reapply_options(&mut self, cx: &mut Context<Self>) {
        if self.surface.is_live() {
            self.connect(cx);
        }
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        self.surface.stop();
        let Some(area) = self.surface.host() else {
            self.connect_when_placed = true;
            return;
        };
        let Some(host) = app::settings(cx).find_remote_host(&self.address) else {
            self.state = State::Failed("This remote host is no longer in your saved list.".into());
            return;
        };
        let mut options = session::options(&host.rdp, host.port, area.dpi);
        options.desktop_width = session::wire(area.area.w);
        options.desktop_height = session::wire(area.area.h);
        self.state = State::Connecting;
        hyprv_core::log!(
            "[remote] connecting to {}:{} {options:?}",
            host.address,
            host.port
        );
        let target = Target::Remote {
            address: host.address,
            domain: host.domain,
            username: host.username,
        };
        let label = self.title.clone();
        session::start(
            self,
            &label,
            target,
            options,
            (area.area.w, area.area.h),
            cx,
        );
    }

    fn fail(&mut self, error: SharedString, cx: &mut Context<Self>) {
        self.surface.stop();
        self.state = State::Failed(error);
        cx.notify();
    }
}

fn title(address: &str, cx: &App) -> SharedString {
    app::settings(cx)
        .find_remote_host(address)
        .map(|host| host.name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| address.to_owned())
        .into()
}

impl SessionOwner for RemoteTab {
    fn surface(&mut self) -> &mut Surface {
        &mut self.surface
    }

    fn on_event(&mut self, event: RdpEvent, cx: &mut Context<Self>) {
        match event {
            RdpEvent::Connecting | RdpEvent::EnhancedReady(_) | RdpEvent::MouseActivated => {}
            RdpEvent::Connected { width, height, .. } => {
                self.state = State::Connected;
                self.surface.set_size(width, height);
                self.surface.set_connected(true);
                self.surface.focus(cx);
            }
            RdpEvent::DesktopResized { width, height } => self.surface.set_size(width, height),
            RdpEvent::Disconnected { description, .. } => {
                if self.surface.is_connected() {
                    self.surface.stop();
                    self.state = State::Ended;
                } else if description.is_empty() {
                    self.fail("Couldn't connect to the remote host.".into(), cx);
                } else {
                    self.fail(description.into(), cx);
                }
            }
            RdpEvent::Error(code) => self.fail(session::error_text(code, "this host"), cx),
            RdpEvent::ChildExited { exit_code } => self.fail(
                format!("The session host exited unexpectedly (0x{exit_code:x}).").into(),
                cx,
            ),
        }
        cx.notify();
    }

    fn on_start_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.fail(error.into(), cx);
    }
}

impl Render for RemoteTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *theme::palette(cx);
        let (state, hint, action) = match &self.state {
            State::Idle => (
                "Not connected",
                "Click Connect to start the remote session.".into(),
                Some((icons::REMOTE, "Connect")),
            ),
            State::Connecting => ("Connecting\u{2026}", SharedString::default(), None),
            State::Connected => ("", SharedString::default(), None),
            State::Ended => (
                "Disconnected",
                SharedString::default(),
                Some((icons::REFRESH, "Reconnect")),
            ),
            State::Failed(error) => (
                "Connection failed",
                error.clone(),
                Some((icons::REFRESH, "Retry")),
            ),
        };
        let failed = matches!(self.state, State::Failed(_));
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .items_center()
                    .gap_1p5()
                    .max_w(px(500.))
                    .p_6()
                    .text_center()
                    .child(
                        glyph(icons::REMOTE_HOST, px(32.))
                            .mb_1()
                            .text_color(p.text_secondary),
                    )
                    .child(
                        div()
                            .text_size(px(28.))
                            .line_height(px(36.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.title.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(14.))
                            .text_color(if failed { p.critical } else { p.text_secondary })
                            .child(state),
                    )
                    .when(!hint.is_empty(), |d| {
                        d.child(div().mt_3().text_color(p.text_tertiary).child(hint))
                    })
                    .when(matches!(self.state, State::Connecting), |d| {
                        d.child(div().mt_3().child(Spinner::new().large()))
                    })
                    .when_some(action, |d, (icon, label)| {
                        d.child(
                            Button::new("connect")
                                .mt_2()
                                .child(glyph_label(icon, label))
                                .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
                        )
                    }),
            )
    }
}
