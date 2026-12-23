//! The dialog that adds or edits a saved remote host.

use gpui_kit::{
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{InputState, NumberInput},
        v_flex,
    },
    prelude::*,
    *,
};
use hyprv_core::settings::{AudioMode, RdpOptions, RemoteHost};

use crate::{
    app,
    app_settings::{COLOR_DEPTHS, DESKTOP_SIZES, Dropdown, SCALES, dropdown, select, text_input},
    dialogs::{self, Submit, frame},
    theme::{self, BODY},
    ui::{ROW, field, glyph, icons},
    win, workspace,
};

const DEFAULT_PORT: u16 = 3389;
/// What the connection options add to the dialog when they are shown.
const OPTIONS_HEIGHT: Pixels = px(206.);
const EXPAND: char = '\u{E70D}';
const COLLAPSE: char = '\u{E70E}';

type Flag = fn(&mut RdpOptions) -> &mut bool;

const REDIRECTIONS: [(&str, Flag); 6] = [
    ("Clipboard", |o| &mut o.redirect_clipboard),
    ("Drives", |o| &mut o.redirect_drives),
    ("USB / PnP devices", |o| &mut o.redirect_devices),
    ("Smart cards", |o| &mut o.redirect_smart_cards),
    ("Ports", |o| &mut o.redirect_ports),
    ("Microphone", |o| &mut o.audio_capture_redirect),
];

pub struct RemoteHostDialog {
    /// The host being edited.
    original: Option<RemoteHost>,
    name: Entity<InputState>,
    address: Entity<InputState>,
    port: Entity<InputState>,
    username: Entity<InputState>,
    domain: Entity<InputState>,
    /// Holds the redirections; the lists below hold the rest.
    options: RdpOptions,
    audio: Dropdown<AudioMode>,
    color_depth: Dropdown<u16>,
    scale: Dropdown<u16>,
    desktop_size: Dropdown<(u16, u16)>,
    /// The dialog's height without the connection options, while those are shown.
    collapsed_height: Option<i32>,
    error: Option<&'static str>,
}

impl RemoteHostDialog {
    pub const SIZE: Size<Pixels> = Size {
        width: px(572.),
        height: px(338.),
    };

    pub fn new(address: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = app::settings(cx).clone();
        let original = address.and_then(|a| settings.find_remote_host(&a));
        let host = original.clone().unwrap_or_else(|| RemoteHost {
            rdp: settings.rdp_defaults(),
            ..Default::default()
        });
        let options = host.rdp;
        let mut input = |value: String, placeholder: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value)
                    .placeholder(placeholder)
            })
        };
        let name = input(host.name, "Optional \u{2014} defaults to the address");
        let address = input(host.address, "Host name or IP address (e.g. 192.168.1.50)");
        let username = input(
            host.username,
            "Optional \u{2014} pre-fills the sign-in prompt",
        );
        let domain = input(host.domain, "Optional");
        let port = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(host.port.to_string())
                .min(1.)
                .max(65535.)
                .step(1.)
        });
        name.update(cx, |name, cx| name.focus(window, cx));
        Self {
            original,
            name,
            address,
            port,
            username,
            domain,
            options,
            audio: dropdown(
                &[
                    ("Play on this computer", AudioMode::Redirect),
                    ("Play on the remote PC", AudioMode::PlayOnServer),
                    ("Mute (no audio)", AudioMode::None),
                ],
                &options.audio_mode,
                0,
                window,
                cx,
            ),
            color_depth: dropdown(&COLOR_DEPTHS, &options.color_depth, 2, window, cx),
            scale: dropdown(&SCALES, &options.dpi_scale_override_percent, 0, window, cx),
            desktop_size: dropdown(
                &DESKTOP_SIZES,
                &(
                    options.initial_desktop_width,
                    options.initial_desktop_height,
                ),
                1,
                window,
                cx,
            ),
            collapsed_height: None,
            error: None,
        }
    }

    fn options(&self, cx: &App) -> RdpOptions {
        let mut options = self.options;
        if let Some(mode) = self.audio.read(cx).selected_value() {
            options.audio_mode = *mode;
        }
        if let Some(depth) = self.color_depth.read(cx).selected_value() {
            options.color_depth = *depth;
        }
        if let Some(percent) = self.scale.read(cx).selected_value() {
            options.dpi_scale_override_percent = *percent;
        }
        if let Some((width, height)) = self.desktop_size.read(cx).selected_value() {
            options.initial_desktop_width = *width;
            options.initial_desktop_height = *height;
        }
        options
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        let host = RemoteHost {
            name: text(&self.name),
            address: text(&self.address),
            username: text(&self.username),
            domain: text(&self.domain),
            port: text(&self.port)
                .parse::<f64>()
                .map_or(DEFAULT_PORT, |port| port.clamp(1., 65535.) as u16),
            rdp: self.options(cx),
        };
        let settings = app::settings(cx).clone();
        let old = self.original.as_ref();
        let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        if host.address.is_empty() {
            return self.reject(
                "Enter the computer name or IP address to connect to.",
                window,
                cx,
            );
        }
        if !old.is_some_and(|old| same(&old.address, &host.address))
            && settings.find_remote_host(&host.address).is_some()
        {
            return self.reject("A saved host with that address already exists.", window, cx);
        }
        settings.add_or_update_remote_host(old.map(|old| old.address.as_str()), &host);
        app::settings_changed(cx);
        match old {
            None => workspace::open_remote(&host.address, window, cx),
            // A new display name alone must not interrupt the session.
            Some(old)
                if !same(&old.address, &host.address)
                    || !same(&old.username, &host.username)
                    || !same(&old.domain, &host.domain)
                    || old.port != host.port
                    || old.rdp != host.rdp =>
            {
                workspace::reapply_remote_options(&old.address, &host.address, cx)
            }
            Some(_) => {}
        }
        dialogs::close(window, cx);
    }

    /// Both reasons not to save are about the address.
    fn reject(&mut self, error: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        self.error = Some(error);
        self.address
            .update(cx, |address, cx| address.focus(window, cx));
        cx.notify();
    }

    /// Enter saves from a text field. Elsewhere it belongs to the focused control.
    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        let fields = [
            &self.name,
            &self.address,
            &self.port,
            &self.username,
            &self.domain,
        ];
        if fields
            .iter()
            .any(|field| field.focus_handle(cx).is_focused(window))
        {
            self.save(window, cx);
        } else {
            cx.propagate();
        }
    }

    fn toggle_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hwnd = win::hwnd_of(window);
        let Some(rect) = win::window_rect(hwnd) else {
            return;
        };
        let height = match self.collapsed_height.take() {
            Some(height) => height,
            None => {
                self.collapsed_height = Some(rect.h);
                rect.h + (f32::from(OPTIONS_HEIGHT) * window.scale_factor()).round() as i32
            }
        };
        let area = win::work_area(hwnd).unwrap_or(rect);
        let height = height.min(area.h);
        let y = rect.y.min(area.y + area.h - height).max(area.y);
        win::after_borrow(cx, move || {
            win::place_window(hwnd, Some((rect.x, y)), rect.w, height)
        });
        cx.notify();
    }

    fn render_error(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let p = *theme::palette(cx);
        let message = self.error?;
        Some(
            h_flex()
                .gap_2()
                .px_2()
                .py_1()
                .rounded(px(4.))
                .border_1()
                .border_color(p.critical)
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.critical)
                        .child("Can't save the host"),
                )
                .child(div().flex_1().min_w_0().child(message))
                .child(
                    Button::new("dismiss-error")
                        .ghost()
                        .xsmall()
                        .accessibility_label("Dismiss")
                        .child(glyph(icons::CLOSE, px(8.)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.error = None;
                            cx.notify();
                        })),
                ),
        )
    }

    fn render_options(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut options = self.options;
        let checks: Vec<_> = REDIRECTIONS
            .into_iter()
            .map(|(label, flag)| {
                div().w(px(160.)).child(
                    Checkbox::new(label)
                        .small()
                        .label(label)
                        .checked(*flag(&mut options))
                        .on_change(cx.listener(move |this, on, _, cx| {
                            *flag(&mut this.options) = *on;
                            cx.notify();
                        })),
                )
            })
            .collect();
        v_flex()
            .gap_1p5()
            .child(field("Audio", select(&self.audio, "Audio"), cx))
            .child(field(
                "Color depth",
                select(&self.color_depth, "Color depth"),
                cx,
            ))
            .child(field(
                "Display scale",
                select(&self.scale, "Display scale"),
                cx,
            ))
            .child(field(
                "Initial size",
                select(&self.desktop_size, "Initial size"),
                cx,
            ))
            .child(
                div()
                    .pt_1()
                    .text_size(px(11.))
                    .text_color(theme::palette(cx).text_secondary)
                    .child("Redirect to the remote PC"),
            )
            .child(h_flex().flex_wrap().gap_y_2().children(checks))
    }
}

impl Render for RemoteHostDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *theme::palette(cx);
        let input = |state: &Entity<InputState>, label: &'static str| {
            field(label, text_input(state, label), cx)
        };
        let port = NumberInput::new(&self.port)
            .small()
            .h(ROW)
            .text_size(BODY)
            .accessibility_label("Port");
        let form = v_flex()
            .gap_1p5()
            .child(input(&self.name, "Display name"))
            .child(input(&self.address, "Computer"))
            .child(field("Port", div().w(px(160.)).child(port), cx))
            .child(input(&self.username, "User name"))
            .child(input(&self.domain, "Domain"))
            .child(
                div()
                    .pt_1()
                    .text_size(px(11.))
                    .text_color(p.text_secondary)
                    .child(
                        "You'll be asked for your password each time you connect \u{2014} hyprv \
                         never stores it. Windows can still remember it via its own sign-in \
                         prompt.",
                    ),
            );
        let show_options = self.collapsed_height.is_some();
        let expander = Button::new("options")
            .ghost()
            .small()
            .accessibility_label("Remote Desktop options")
            .aria_expanded(show_options)
            .child(
                h_flex()
                    .gap_1p5()
                    .child(glyph(if show_options { COLLAPSE } else { EXPAND }, px(9.)))
                    .child("Remote Desktop options"),
            )
            .on_click(cx.listener(|this, _, window, cx| this.toggle_options(window, cx)));
        let error = self.render_error(cx);
        let options = show_options.then(|| self.render_options(cx));
        let save = Button::new("save")
            .primary()
            .label("Save")
            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx)));
        let cancel = Button::new("cancel")
            .label("Cancel")
            .on_click(|_, window, cx| dialogs::close(window, cx));
        frame(
            v_flex()
                .gap_2()
                .children(error)
                .child(form)
                .child(h_flex().child(expander))
                .children(options),
            [save.into_any_element(), cancel.into_any_element()],
            cx,
        )
        .on_action(cx.listener(Self::submit))
    }
}
