//! The settings tab. Every change applies and is saved at once.

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use gpui_kit::{
    component::{
        IndexPath, Sizable as _,
        button::Button,
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState},
        scroll::ScrollableElement as _,
        select::{Select, SelectEvent, SelectItem, SelectState},
        slider::{Slider, SliderEvent, SliderState},
        switch::Switch,
        v_flex,
    },
    prelude::*,
    *,
};
use hyprv_core::settings::{Appearance, AudioMode, Backdrop, RdpOptions, Settings, Theme};
use windows::{
    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    core::{HSTRING, w},
};

use crate::{
    app, dialogs,
    theme::{self, BODY},
    ui::{ROW, row},
    welcome::search_field,
};

const CONTROL_WIDTH: Pixels = px(320.);
const TEXT_WIDTH: Pixels = px(560.);

pub const COLOR_DEPTHS: [(&str, u16); 3] = [("16 bpp", 16), ("24 bpp", 24), ("32 bpp", 32)];
pub const SCALES: [(&str, u16); 6] = [
    ("Auto", 0),
    ("100%", 100),
    ("125%", 125),
    ("150%", 150),
    ("175%", 175),
    ("200%", 200),
];
pub const DESKTOP_SIZES: [(&str, (u16, u16)); 8] = [
    ("800 x 600", (800, 600)),
    ("1024 x 768", (1024, 768)),
    ("1280 x 720", (1280, 720)),
    ("1280 x 1024", (1280, 1024)),
    ("1366 x 768", (1366, 768)),
    ("1600 x 900", (1600, 900)),
    ("1920 x 1080", (1920, 1080)),
    ("2560 x 1440", (2560, 1440)),
];

/// Settings key and label, in the order of the VM menu. The last three are
/// only in the info panel.
const CONFIRMATIONS: [(&str, &str); 14] = [
    ("startResume", "Start / Resume"),
    ("pause", "Pause"),
    ("save", "Save"),
    ("restart", "Restart"),
    ("shutdown", "Shut down"),
    ("reset", "Reset"),
    ("turnOff", "Turn off"),
    ("deleteVm", "Delete VM"),
    ("toggleEnhancedSession", "Enhanced session"),
    ("takeSnapshot", "Take snapshot"),
    ("revertToLastSnapshot", "Revert to last snapshot"),
    ("applySnapshot", "Apply snapshot"),
    ("deleteSnapshot", "Delete snapshot"),
    ("deleteSnapshotSubtree", "Delete snapshot subtree"),
];

type Flag = fn(&mut RdpOptions) -> &mut bool;

/// Label, search words and field.
const REDIRECTIONS: [(&str, &str, Flag); 6] = [
    (
        "Send microphone audio to the VM",
        "audio microphone mic capture record voice rdp default",
        |o| &mut o.audio_capture_redirect,
    ),
    (
        "Share clipboard with the VM",
        "clipboard copy paste share rdp default",
        |o| &mut o.redirect_clipboard,
    ),
    (
        "Share local drives with the VM",
        "drives storage disks share files redirect rdp default",
        |o| &mut o.redirect_drives,
    ),
    (
        "Share USB and other Plug-and-Play devices",
        "devices usb plug play pnp share redirect rdp default",
        |o| &mut o.redirect_devices,
    ),
    (
        "Share smart cards",
        "smart card smartcard credential auth share rdp default",
        |o| &mut o.redirect_smart_cards,
    ),
    (
        "Share serial / parallel ports",
        "ports serial parallel com lpt share redirect rdp default",
        |o| &mut o.redirect_ports,
    ),
];

/// An entry of a [`Dropdown`].
#[derive(Clone)]
pub struct Choice<T> {
    label: &'static str,
    value: T,
}

impl<T: Clone + PartialEq> SelectItem for Choice<T> {
    type Value = T;

    fn title(&self) -> SharedString {
        self.label.into()
    }

    fn value(&self) -> &T {
        &self.value
    }
}

pub type Dropdown<T> = Entity<SelectState<Vec<Choice<T>>>>;

/// A list with `current` selected, or the entry at `fallback` when it isn't in the list.
pub fn dropdown<T: Clone + PartialEq + 'static>(
    choices: &[(&'static str, T)],
    current: &T,
    fallback: usize,
    window: &mut Window,
    cx: &mut App,
) -> Dropdown<T> {
    let selected = choices
        .iter()
        .position(|(_, value)| value == current)
        .unwrap_or(fallback);
    let choices = choices
        .iter()
        .map(|(label, value)| Choice {
            label,
            value: value.clone(),
        })
        .collect();
    cx.new(|cx| SelectState::new(choices, Some(IndexPath::new(selected)), window, cx))
}

pub fn select<T: Clone + PartialEq + 'static>(
    state: &Dropdown<T>,
    label: &'static str,
) -> Select<Vec<Choice<T>>> {
    Select::new(state)
        .small()
        .h(ROW)
        .text_size(BODY)
        .accessibility_label(label)
}

pub fn text_input(state: &Entity<InputState>, label: &'static str) -> Input {
    let input = Input::new(state).small().text_size(BODY).aria_label(label);
    // `Input::h` is only for multi-line inputs.
    Styled::h(input, ROW)
}

/// The controls with state of their own.
struct Controls {
    search: Entity<InputState>,
    backdrop: Dropdown<Backdrop>,
    theme: Dropdown<Theme>,
    acrylic: Entity<SliderState>,
    mica: Entity<SliderState>,
    audio: Dropdown<AudioMode>,
    color_depth: Dropdown<u16>,
    scale: Dropdown<u16>,
    desktop_size: Dropdown<(u16, u16)>,
    debugger: Entity<InputState>,
    _subscriptions: [Subscription; 10],
}

impl Controls {
    fn new(search: SharedString, window: &mut Window, cx: &mut Context<AppSettings>) -> Self {
        let settings = app::settings(cx).clone();
        let appearance = settings.appearance_pref();
        let rdp = settings.rdp_defaults();
        let search = cx.new(|cx| InputState::new(window, cx).default_value(search));
        let backdrop = dropdown(
            &[("Mica", Backdrop::Mica), ("Acrylic", Backdrop::Acrylic)],
            &appearance.backdrop,
            0,
            window,
            cx,
        );
        let theme = dropdown(
            &[
                ("System", Theme::System),
                ("Light", Theme::Light),
                ("Dark", Theme::Dark),
                ("Black", Theme::Black),
            ],
            &appearance.theme,
            0,
            window,
            cx,
        );
        let mut slider = |opacity: f64| {
            cx.new(|_| SliderState::new().default_value((opacity * 100.).round() as f32))
        };
        let acrylic = slider(appearance.acrylic_tint_opacity);
        let mica = slider(appearance.mica_tint_opacity);
        let audio = dropdown(
            &[
                ("Play on this computer", AudioMode::Redirect),
                ("Play on the VM", AudioMode::PlayOnServer),
                ("Mute (no audio)", AudioMode::None),
            ],
            &rdp.audio_mode,
            0,
            window,
            cx,
        );
        let color_depth = dropdown(&COLOR_DEPTHS, &rdp.color_depth, 2, window, cx);
        let scale = dropdown(&SCALES, &rdp.dpi_scale_override_percent, 0, window, cx);
        let desktop_size = dropdown(
            &DESKTOP_SIZES,
            &(rdp.initial_desktop_width, rdp.initial_desktop_height),
            1,
            window,
            cx,
        );
        let debugger =
            cx.new(|cx| InputState::new(window, cx).default_value(settings.debugger_exe()));
        let subscriptions = [
            cx.subscribe(&search, |_, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            on_pick(&backdrop, cx, |backdrop, cx| {
                edit_appearance(cx, |a| a.backdrop = backdrop)
            }),
            on_pick(&theme, cx, |theme, cx| {
                edit_appearance(cx, |a| a.theme = theme)
            }),
            on_slide(&acrylic, cx, |a, opacity| a.acrylic_tint_opacity = opacity),
            on_slide(&mica, cx, |a, opacity| a.mica_tint_opacity = opacity),
            on_pick(&audio, cx, |mode, cx| edit_rdp(cx, |o| o.audio_mode = mode)),
            on_pick(&color_depth, cx, |depth, cx| {
                edit_rdp(cx, |o| o.color_depth = depth)
            }),
            on_pick(&scale, cx, |percent, cx| {
                edit_rdp(cx, |o| o.dpi_scale_override_percent = percent)
            }),
            on_pick(&desktop_size, cx, |(width, height), cx| {
                edit_rdp(cx, |o| {
                    o.initial_desktop_width = width;
                    o.initial_desktop_height = height;
                })
            }),
            cx.subscribe(&debugger, |_, input, event, cx| {
                if matches!(event, InputEvent::Change) {
                    let exe = input.read(cx).value();
                    edit(cx, |s| s.set_debugger_exe(&exe));
                }
            }),
        ];
        Self {
            search,
            backdrop,
            theme,
            acrylic,
            mica,
            audio,
            color_depth,
            scale,
            desktop_size,
            debugger,
            _subscriptions: subscriptions,
        }
    }
}

fn on_pick<T: Clone + PartialEq + 'static>(
    dropdown: &Dropdown<T>,
    cx: &mut Context<AppSettings>,
    apply: fn(T, &mut App),
) -> Subscription {
    cx.subscribe(dropdown, move |_, _, event, cx| {
        let SelectEvent::Confirm(value) = event;
        if let Some(value) = value {
            apply(value.clone(), cx);
        }
    })
}

fn on_slide(
    slider: &Entity<SliderState>,
    cx: &mut Context<AppSettings>,
    set: fn(&mut Appearance, f64),
) -> Subscription {
    cx.subscribe(slider, move |_, _, event, cx| {
        if let SliderEvent::Change(value) = event {
            let opacity = f64::from(value.end().round()) / 100.;
            edit_appearance(cx, |a| set(a, opacity));
        }
    })
}

fn edit(cx: &mut App, change: impl FnOnce(&Settings)) {
    change(app::settings(cx));
    app::settings_changed(cx);
}

fn edit_rdp(cx: &mut App, change: impl FnOnce(&mut RdpOptions)) {
    edit(cx, |settings| {
        let mut options = settings.rdp_defaults();
        change(&mut options);
        settings.set_rdp_defaults(&options);
    });
}

fn edit_appearance(cx: &mut App, change: impl FnOnce(&mut Appearance)) {
    let mut appearance = app::settings(cx).appearance_pref();
    change(&mut appearance);
    theme::set_appearance(&appearance, cx);
}

struct Section {
    title: &'static str,
    rows: Vec<AnyElement>,
}

pub struct AppSettings {
    controls: Controls,
    /// The window `controls` work in.
    window: WindowId,
    /// Highlighted in the list on the left.
    current: &'static str,
    scroll: ScrollHandle,
    _settings: Subscription,
}

impl AppSettings {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            controls: Controls::new(SharedString::default(), window, cx),
            window: window.window_handle().window_id(),
            current: "General",
            scroll: ScrollHandle::new(),
            _settings: cx.observe(&app::settings_feed(cx), |_, _, cx| cx.notify()),
        }
    }

    /// Inputs and lists listen to the window they were made in, so a page that moved needs
    /// new ones.
    fn follow_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = window.window_handle().window_id();
        if self.window != id {
            self.window = id;
            let search = self.controls.search.read(cx).value();
            self.controls = Controls::new(search, window, cx);
        }
    }

    /// The sections with rows that match the search.
    fn sections(&self, cx: &mut Context<Self>) -> Vec<Section> {
        let filter = self.controls.search.read(cx).value().to_lowercase();
        let shown = |label: &str, words: &str| {
            filter.is_empty() || words.contains(&filter) || label.to_lowercase().contains(&filter)
        };
        [
            Section {
                title: "General",
                rows: self.general(&shown, cx),
            },
            Section {
                title: "Appearance",
                rows: self.appearance(&shown, cx),
            },
            Section {
                title: "Confirmations",
                rows: self.confirmations(&shown, cx),
            },
            Section {
                title: "Remote Desktop",
                rows: self.remote_desktop(&shown, cx),
            },
            Section {
                title: "Logging",
                rows: self.logging(&shown, cx),
            },
            Section {
                title: "Debugger",
                rows: self.debugger(&shown, cx),
            },
        ]
        .into_iter()
        .filter(|section| !section.rows.is_empty())
        .collect()
    }

    fn general(
        &self,
        shown: &dyn Fn(&str, &str) -> bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        let label = "Restore open tabs on launch";
        if shown(label, "restore open tabs launch reopen session resume") {
            rows.push(toggle(
                "restore-tabs",
                label,
                "Reopen the tabs that were active when hyprv was last closed.",
                app::settings(cx).restore_open_tabs(),
                cx,
                |_, on, cx| edit(cx, |s| s.set_restore_open_tabs(on)),
            ));
        }
        let label = "Keep the home tab open when opening a session";
        if shown(
            label,
            "home tab open vm remote host session replace welcome keep new tab",
        ) {
            rows.push(toggle(
                "keep-home",
                label,
                "Opening a VM or remote host from the home screen opens it in a new tab and \
                 leaves the home tab open, instead of replacing it.",
                app::settings(cx).keep_home_tab_open(),
                cx,
                |_, on, cx| edit(cx, |s| s.set_keep_home_tab_open(on)),
            ));
        }
        rows
    }

    fn appearance(
        &self,
        shown: &dyn Fn(&str, &str) -> bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        let label = "Window backdrop";
        if shown(label, "backdrop mica acrylic blur background window chrome") {
            rows.push(control(
                label,
                select(&self.controls.backdrop, label),
                "Mica surfaces are subtly tinted with the user's desktop background color. \
                 Acrylic is a semi-transparent material that replicates the effect of frosted \
                 glass.",
                cx,
            ));
        }
        let (label, words, hint, state) = match app::settings(cx).appearance_pref().backdrop {
            Backdrop::Acrylic => (
                "Acrylic intensity",
                "acrylic intensity tint opacity transparency strength",
                "How opaque the acrylic tint is. Lower = more wallpaper visible, higher = more \
                 solid tint color.",
                &self.controls.acrylic,
            ),
            Backdrop::Mica => (
                "Mica intensity",
                "mica intensity tint opacity wallpaper strength",
                "How strongly the Mica tint is applied. Lower = more wallpaper color visible, \
                 higher = more theme-tinted.",
                &self.controls.mica,
            ),
        };
        if shown(label, words) {
            let value = state.read(cx).value().end();
            rows.push(control(
                label,
                h_flex()
                    .gap_3()
                    .child(Slider::new(state).accessibility_label(label))
                    .child(
                        div()
                            .w(px(36.))
                            .flex_shrink_0()
                            .text_right()
                            .child(format!("{value:.0}%")),
                    ),
                hint,
                cx,
            ));
        }
        let label = "Theme";
        if shown(
            label,
            "theme light dark black system color mode brightness oled",
        ) {
            rows.push(control(
                label,
                select(&self.controls.theme, label),
                "System follows the Windows app-mode setting. Black is a true-dark variant.",
                cx,
            ));
        }
        rows
    }

    fn confirmations(
        &self,
        shown: &dyn Fn(&str, &str) -> bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        let text = "Show a confirmation dialog before each of these actions.";
        if shown(text, "confirmations dialogs prompts default") {
            rows.push(intro(text, cx));
        }
        for (key, label) in CONFIRMATIONS {
            if shown(
                label,
                &format!("{} confirm dialog prompt", key.to_lowercase()),
            ) {
                let on = app::settings(cx).confirmation_enabled(key);
                rows.push(check(key, label, on, cx, move |_, on, cx| {
                    edit(cx, |s| s.set_confirmation_enabled(key, on))
                }));
            }
        }
        rows
    }

    fn remote_desktop(
        &self,
        shown: &dyn Fn(&str, &str) -> bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        let text = "Defaults for new Remote Desktop sessions. Per-session overrides live in each \
                    session's own settings. Changes here apply the next time you connect.";
        if shown(text, "remote desktop rdp defaults per session") {
            rows.push(intro(text, cx));
        }
        let label = "Audio playback";
        if shown(
            label,
            "audio sound speaker rdp playback redirect mute default",
        ) {
            rows.push(control(
                label,
                select(&self.controls.audio, label),
                "Where the VM's audio plays.",
                cx,
            ));
        }
        let mut options = app::settings(cx).rdp_defaults();
        for (label, words, flag) in REDIRECTIONS {
            if shown(label, words) {
                let on = *flag(&mut options);
                rows.push(check(label, label, on, cx, move |_, on, cx| {
                    edit_rdp(cx, |o| *flag(o) = on)
                }));
            }
        }
        let label = "Color depth";
        if shown(label, "color depth bpp 16 24 32 quality rdp default") {
            rows.push(control(
                label,
                select(&self.controls.color_depth, label),
                "Higher uses more bandwidth; modern Windows guests handle 32 bpp fine.",
                cx,
            ));
        }
        let label = "Display scale";
        if shown(
            label,
            "dpi display scale zoom text size scaling resolution rdp default",
        ) {
            rows.push(control(
                label,
                select(&self.controls.scale, label),
                "Text and UI scale inside the guest. Auto matches this PC's display.",
                cx,
            ));
        }
        let label = "Initial size (basic sessions)";
        if shown(
            label,
            "resolution initial size width height basic session rdp default",
        ) {
            rows.push(control(
                label,
                select(&self.controls.desktop_size, label),
                "Starting resolution for basic-session guests. Enhanced sessions fit the window.",
                cx,
            ));
        }
        rows
    }

    fn logging(
        &self,
        shown: &dyn Fn(&str, &str) -> bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        let label = "Write log files";
        if shown(label, "log logging diagnostics hyprv.log file output debug") {
            rows.push(toggle(
                "write-logs",
                label,
                "Captures app activity and rdphost output. Useful when reporting bugs.",
                app::settings(cx).logging_enabled(),
                cx,
                |_, on, cx| edit(cx, |s| s.set_logging_enabled(on)),
            ));
        }
        let label = "Log file";
        if shown(label, "log path open folder explorer file location appdata") {
            let settings_file = app::settings(cx).file_path();
            let log = settings_file.with_file_name("hyprv.log");
            let folder = settings_file.with_file_name("");
            rows.push(
                v_flex()
                    .py_1p5()
                    .gap_1()
                    .child(caption(label))
                    .child(
                        div()
                            .max_w(TEXT_WIDTH)
                            .font_family("Consolas")
                            .text_size(px(11.))
                            .text_color(theme::palette(cx).text_secondary)
                            .child(log.display().to_string()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("open-log")
                                    .small()
                                    .label("Open log file")
                                    .on_click(move |_, window, cx| {
                                        open(log.clone(), "Couldn't open the log file", window, cx)
                                    }),
                            )
                            .child(
                                Button::new("open-folder")
                                    .small()
                                    .label("Open settings folder")
                                    .on_click(move |_, window, cx| {
                                        open(
                                            folder.clone(),
                                            "Couldn't open the settings folder",
                                            window,
                                            cx,
                                        )
                                    }),
                            ),
                    )
                    .into_any_element(),
            );
        }
        rows
    }

    fn debugger(
        &self,
        shown: &dyn Fn(&str, &str) -> bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        let text = "Launch an external debugger for a VM. When enabled, a debugger button \
                    appears in the title bar; it's active for any VM whose debugger arguments \
                    are set in that VM's settings. hyprv just runs the configured command \
                    \u{2014} you supply the transport (e.g. -k net:port=...,key=... or -k \
                    com:pipe,...).";
        if shown(text, "debugger windbg kernel bug launch attach") {
            rows.push(intro(text, cx));
        }
        let label = "Enable VM debugger";
        if shown(
            label,
            "debugger enable windbg launch bug kernel attach toggle",
        ) {
            rows.push(toggle(
                "debugger",
                label,
                "Shows the title-bar debugger button for VMs with debugger arguments configured.",
                app::settings(cx).debugger_enabled(),
                cx,
                |_, on, cx| edit(cx, |s| s.set_debugger_enabled(on)),
            ));
        }
        let label = "Debugger";
        if shown(label, "debugger exe executable windbg windbgx path command") {
            rows.push(control(
                label,
                text_input(&self.controls.debugger, label),
                "The debugger executable to launch (default windbgx). A VM can override this in \
                 its own settings.",
                cx,
            ));
        }
        rows
    }
}

/// Opens a file or folder in the program Windows has for it.
fn open(path: PathBuf, title: &'static str, window: &Window, cx: &App) {
    let window = window.window_handle();
    let task = cx.background_executor().spawn(async move {
        let file = HSTRING::from(path.as_path());
        let result = unsafe { ShellExecuteW(None, w!("open"), &file, None, None, SW_SHOWNORMAL) };
        if result.0 as usize > 32 {
            return Ok(());
        }
        Err(windows::core::Error::from_thread()).with_context(|| path.display().to_string())
    });
    cx.spawn(async move |cx| {
        let result: Result<()> = task.await;
        if let Err(e) = result {
            cx.update(|cx| dialogs::error_over(window, title, format!("{e:#}"), cx));
        }
    })
    .detach();
}

fn caption(label: &'static str) -> Div {
    div().font_weight(FontWeight::SEMIBOLD).child(label)
}

fn hint(text: &'static str, cx: &App) -> Div {
    div()
        .max_w(TEXT_WIDTH)
        .text_size(px(11.))
        .text_color(theme::palette(cx).text_secondary)
        .child(text)
}

/// The paragraph at the start of a section.
fn intro(text: &'static str, cx: &App) -> AnyElement {
    hint(text, cx).text_size(BODY).pb_1().into_any_element()
}

fn control(
    label: &'static str,
    control: impl IntoElement,
    explanation: &'static str,
    cx: &App,
) -> AnyElement {
    v_flex()
        .py_1p5()
        .gap_1()
        .child(caption(label))
        .child(div().w(CONTROL_WIDTH).max_w_full().h(ROW).child(control))
        .child(hint(explanation, cx))
        .into_any_element()
}

fn toggle(
    id: &'static str,
    label: &'static str,
    explanation: &'static str,
    on: bool,
    cx: &mut Context<AppSettings>,
    apply: fn(&mut AppSettings, bool, &mut Context<AppSettings>),
) -> AnyElement {
    v_flex()
        .py_1p5()
        .gap_1()
        .child(
            Switch::new(id)
                .small()
                .label(label)
                .checked(on)
                .on_change(cx.listener(move |this, on, _, cx| apply(this, *on, cx))),
        )
        .child(hint(explanation, cx))
        .into_any_element()
}

fn check(
    id: &'static str,
    label: &'static str,
    on: bool,
    cx: &mut Context<AppSettings>,
    apply: impl Fn(&mut AppSettings, bool, &mut Context<AppSettings>) + 'static,
) -> AnyElement {
    h_flex()
        .h(px(24.))
        .child(
            Checkbox::new(id)
                .small()
                .label(label)
                .checked(on)
                .on_change(cx.listener(move |this, on, _, cx| apply(this, *on, cx))),
        )
        .into_any_element()
}

impl Render for AppSettings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.follow_window(window, cx);
        let p = *theme::palette(cx);
        let sections = self.sections(cx);
        if !sections.iter().any(|s| s.title == self.current)
            && let Some(first) = sections.first()
        {
            self.current = first.title;
        }
        let nav: Vec<_> = sections
            .iter()
            .enumerate()
            .map(|(index, section)| {
                let title = section.title;
                row(title, title == self.current, cx)
                    .focusable()
                    .tab_index(0)
                    .focus_visible(|d| d.border_1().border_color(p.text_secondary))
                    .child(title)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.current = title;
                        this.scroll.scroll_to_top_of_item(index);
                        cx.notify();
                    }))
            })
            .collect();
        let nothing = sections.is_empty();
        let sections = sections.into_iter().enumerate().map(|(index, section)| {
            v_flex()
                .flex_shrink_0()
                .when(index > 0, |d| d.pt_5())
                .child(
                    div()
                        .pb_1()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_secondary)
                        .child(section.title.to_uppercase()),
                )
                .children(section.rows)
        });
        v_flex()
            .size_full()
            .child(
                search_field(&self.controls.search, "Search settings", cx)
                    .px_3()
                    .pt_3()
                    .pb_2(),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(
                        v_flex()
                            .id("settings-nav")
                            .w(px(200.))
                            .h_full()
                            .flex_shrink_0()
                            .overflow_y_scroll()
                            .p_2()
                            .border_r_1()
                            .border_color(p.divider)
                            .children(nav),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(
                                v_flex()
                                    .id("settings-form")
                                    .size_full()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.scroll)
                                    .px_6()
                                    .pt_2()
                                    .pb_6()
                                    .children(sections)
                                    .when(nothing, |d| {
                                        d.child(
                                            div()
                                                .pt_4()
                                                .text_color(p.text_secondary)
                                                .child("No settings match your search."),
                                        )
                                    }),
                            )
                            .vertical_scrollbar(&self.scroll),
                    ),
            )
    }
}
