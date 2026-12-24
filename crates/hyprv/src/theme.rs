//! Appearance: palette, window backdrop, and following the OS.
//!
//! Page backgrounds stay unpainted so the backdrop shows. Its tint is one translucent
//! layer painted by the window root, which is what the intensity sliders change.

use std::sync::LazyLock;

use gpui_kit::{
    App, Global, Hsla, Window, WindowAppearance, WindowBackgroundAppearance,
    component::{ActiveTheme as _, Theme, ThemeMode},
    px, rgb, rgba,
};
use hyprv_core::settings::{Appearance, Backdrop, Theme as Choice};
use windows::{
    Foundation::TypedEventHandler,
    UI::ViewManagement::{UIColorType, UISettings},
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::{
        Foundation::HWND,
        Graphics::Dwm::{
            DWMSBT_MAINWINDOW, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
            DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
        },
        System::SystemInformation::OSVERSIONINFOW,
    },
};

use crate::{app, paint, win};

/// Sets every rem-based component metric; body text is [`BODY`].
const REM: gpui_kit::Pixels = px(14.);
pub const BODY: gpui_kit::Pixels = px(12.);

/// Colors the component theme has no slot for.
#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    /// Covers the backdrop. Paint it once, at the root of a window.
    pub tint: Hsla,
    /// Dialogs, which have no backdrop.
    pub dialog: Hsla,
    pub text_secondary: Hsla,
    pub text_tertiary: Hsla,
    /// Hovered and pressed rows and flat buttons.
    pub hover: Hsla,
    pub pressed: Hsla,
    pub selected: Hsla,
    pub divider: Hsla,
    /// A side panel group: its header, what is under it, and the line around both.
    pub group_header: Hsla,
    pub group: Hsla,
    pub group_border: Hsla,
    pub critical: Hsla,
    pub caution: Hsla,
    pub running: Hsla,
    pub transition: Hsla,
    pub job: Hsla,
    pub off: Hsla,
}

struct State {
    palette: Palette,
    /// Absent on systems without the WinRT settings class.
    system: Option<UISettings>,
}
impl Global for State {}

pub fn palette(cx: &App) -> &Palette {
    &cx.global::<State>().palette
}

pub fn init(cx: &mut App) {
    let system = UISettings::new().ok();
    if let Some(system) = &system {
        let (tx, rx) = async_channel::bounded(1);
        let handler = TypedEventHandler::new(move |_, _| {
            _ = tx.try_send(());
            Ok(())
        });
        if let Err(e) = system.ColorValuesChanged(&handler) {
            hyprv_core::log!("[theme] cannot follow system colors: {e}");
        }
        cx.spawn(async move |cx| {
            while rx.recv().await.is_ok() {
                cx.update(apply);
            }
        })
        .detach();
    }
    cx.set_global(State {
        palette: colors(
            &app::settings(cx).appearance_pref(),
            true,
            accent(None, true),
        )
        .1,
        system,
    });
    apply(cx);
}

/// Saves the user's choice and applies it to every window at once.
pub fn set_appearance(appearance: &Appearance, cx: &mut App) {
    app::settings(cx).set_appearance(appearance);
    apply(cx);
}

/// Recomputes everything from the settings and the OS.
pub fn apply(cx: &mut App) {
    let appearance = app::settings(cx).appearance_pref();
    let dark = match appearance.theme {
        Choice::Light => false,
        Choice::Dark | Choice::Black => true,
        Choice::System => matches!(
            cx.window_appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
    };
    let accent = accent(cx.global::<State>().system.as_ref(), dark);
    let (set_colors, palette) = colors(&appearance, dark, accent);
    cx.global_mut::<State>().palette = palette;
    let mode = if dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    Theme::change(mode, None, cx);
    Theme::update(cx, set_colors);
    // Deferred: the window this was called from is out on loan until then.
    cx.defer(|cx| {
        for handle in cx.windows() {
            _ = handle.update(cx, |_, window, cx| apply_to_window(window, cx));
        }
    });
    hyprv_core::log!(
        "[theme] {:?} {:?} dark={dark}",
        appearance.theme,
        appearance.backdrop
    );
}

/// Windows 11 22H2 added the documented backdrop attribute.
fn supports_backdrop() -> bool {
    static SUPPORTED: LazyLock<bool> = LazyLock::new(|| {
        let mut version = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        unsafe { RtlGetVersion(&mut version) }.is_ok() && version.dwBuildNumber >= 22621
    });
    *SUPPORTED
}

/// Backdrop of a workspace window, title bar of a dialog, and the frame of both.
pub fn apply_to_window(window: &Window, cx: &App) {
    let hwnd = win::hwnd_of(window);
    let is_workspace = cx
        .global::<app::Shell>()
        .windows
        .iter()
        .any(|w| w.hwnd == hwnd);
    let kind = match app::settings(cx).appearance_pref().backdrop {
        _ if !is_workspace || !supports_backdrop() => None,
        Backdrop::Mica => Some(DWMSBT_MAINWINDOW),
        Backdrop::Acrylic => Some(DWMSBT_TRANSIENTWINDOW),
    };
    window.set_background_appearance(match kind {
        Some(_) => WindowBackgroundAppearance::MicaBackdrop,
        None => WindowBackgroundAppearance::Opaque,
    });
    let palette = palette(cx);
    let dark = palette.dark;
    if !is_workspace {
        let background = palette.dialog;
        let color = |c| paint::on(c, background);
        let caption = (color(background), color(cx.theme().foreground));
        win::set_frame_colors(hwnd, Some(caption), color(palette.selected));
    }
    let set = move || {
        let hwnd = HWND(hwnd as *mut _);
        let dark = windows::core::BOOL::from(dark);
        let kind = kind.unwrap_or(DWMSBT_NONE);
        unsafe {
            _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const dark).cast(),
                size_of_val(&dark) as u32,
            );
            _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                (&raw const kind).cast(),
                size_of_val(&kind) as u32,
            );
        }
    };
    set();
    // GPUI follows the OS mode after telling us it changed, so this has the last word.
    win::after_borrow(cx, set);
}

fn accent(system: Option<&UISettings>, dark: bool) -> Hsla {
    let kind = if dark {
        UIColorType::AccentLight2
    } else {
        UIColorType::AccentDark1
    };
    match system.and_then(|s| s.GetColorValue(kind).ok()) {
        Some(c) => rgb(u32::from_be_bytes([0, c.R, c.G, c.B])).into(),
        None => rgb(if dark { 0x60CDFF } else { 0x005FB8 }).into(),
    }
}

fn colors(
    appearance: &Appearance,
    dark: bool,
    accent: Hsla,
) -> (impl FnOnce(&mut Theme) + use<>, Palette) {
    let c = |hex: u32| Hsla::from(rgba(hex));
    let black = appearance.theme == Choice::Black;
    let intensity = match appearance.backdrop {
        Backdrop::Mica => appearance.mica_tint_opacity,
        Backdrop::Acrylic => appearance.acrylic_tint_opacity,
    }
    .clamp(0., 1.) as f32;
    let base = match (black, dark) {
        (true, _) => c(0x080808FF),
        (_, true) => c(0x2C2C2CFF),
        _ => c(0xFCFCFCFF),
    };
    let tint = base.opacity(match (supports_backdrop(), black) {
        (false, _) => 1.,
        // Black must stay black however bright the wallpaper is.
        (true, true) => 0.6 + 0.4 * intensity,
        (true, false) => intensity,
    });
    let palette = if dark {
        Palette {
            dark,
            tint,
            dialog: if black { base } else { c(0x202020FF) },
            text_secondary: c(0xFFFFFFC8),
            text_tertiary: c(0xFFFFFF8B),
            hover: c(0xFFFFFF0F),
            pressed: c(0xFFFFFF0A),
            selected: c(0xFFFFFF1A),
            divider: c(0xFFFFFF15),
            group_header: c(0xFFFFFF0D),
            group: c(0xFFFFFF08),
            // A dark line would vanish on black.
            group_border: c(if black { 0xFFFFFF15 } else { 0x00000033 }),
            critical: c(0xFF99A4FF),
            caution: c(0xFCB932FF),
            running: c(0x4CC266FF),
            transition: c(0xE2B53BFF),
            job: c(0x3B8EE2FF),
            off: c(0x808080FF),
        }
    } else {
        Palette {
            dark,
            tint,
            dialog: c(0xF3F3F3FF),
            text_secondary: c(0x0000009B),
            text_tertiary: c(0x00000072),
            hover: c(0x00000009),
            pressed: c(0x00000006),
            selected: c(0x00000014),
            divider: c(0x00000014),
            group_header: c(0xFFFFFFB3),
            group: c(0xF6F6F680),
            group_border: c(0x00000014),
            critical: c(0xC42B1CFF),
            caution: c(0x9D5D00FF),
            running: c(0x4CC266FF),
            transition: c(0xE2B53BFF),
            job: c(0x3B8EE2FF),
            off: c(0x808080FF),
        }
    };
    let p = palette;
    let set = move |t: &mut Theme| {
        let text = c(if dark { 0xFFFFFFFF } else { 0x1A1A1AFF });
        // The accent can be any color, a dark gray included.
        let on_accent = c(if accent.l > 0.55 {
            0x000000FF
        } else {
            0xFFFFFFFF
        });
        let popup = match (black, dark) {
            (true, _) => base,
            (_, true) => c(0x2C2C2CFF),
            _ => c(0xF9F9F9FF),
        };
        let control = c(if dark { 0xFFFFFF0F } else { 0xFFFFFFB3 });
        let control_hover = c(if dark { 0xFFFFFF15 } else { 0xF9F9F980 });
        // Also marks a selected button, so it has to stand out.
        let control_active = c(if dark { 0xFFFFFF2B } else { 0x0000001F });
        let stroke = c(if dark { 0xFFFFFF18 } else { 0x0000001F });
        let danger = c(0xC42B1CFF);

        t.font_size = REM;
        t.mono_font_size = BODY;
        t.radius = px(4.);
        t.radius_lg = px(8.);
        t.shadow = false;

        t.background = p.dialog;
        t.foreground = text;
        t.muted = control;
        t.muted_foreground = p.text_secondary;
        t.border = p.divider;
        t.input = stroke;
        t.ring = accent;
        t.caret = text;
        t.selection = accent.opacity(0.4);
        t.accent = p.hover;
        t.accent_foreground = text;
        t.popover = popup;
        t.popover_foreground = text;

        t.primary = accent;
        t.primary_hover = accent.opacity(0.9);
        t.primary_active = accent.opacity(0.8);
        t.primary_foreground = on_accent;
        t.button_primary = accent;
        t.button_primary_hover = accent.opacity(0.9);
        t.button_primary_active = accent.opacity(0.8);
        t.button_primary_foreground = on_accent;
        t.button = control;
        t.button_hover = control_hover;
        t.button_active = control_active;
        t.button_foreground = text;
        t.secondary = control;
        t.secondary_hover = control_hover;
        t.secondary_active = control_active;
        t.secondary_foreground = text;
        t.button_secondary = control;
        t.button_secondary_hover = control_hover;
        t.button_secondary_active = control_active;
        t.button_secondary_foreground = text;
        t.danger = danger;
        t.danger_hover = danger.opacity(0.9);
        t.danger_active = danger.opacity(0.8);
        t.danger_foreground = c(0xFFFFFFFF);
        t.button_danger = danger;
        t.button_danger_hover = danger.opacity(0.9);
        t.button_danger_active = danger.opacity(0.8);
        t.button_danger_foreground = c(0xFFFFFFFF);

        let clear = c(0);
        t.colors.list = clear;
        t.list_even = clear;
        t.list_head = clear;
        t.list_hover = p.hover;
        t.list_active = p.selected;
        t.list_active_border = clear;
        t.table = clear;
        t.table_even = clear;
        t.table_head = clear;
        t.table_head_foreground = p.text_secondary;
        t.table_hover = p.hover;
        t.table_active = p.selected;
        t.table_active_border = clear;
        t.table_row_border = p.divider;
        t.group_box = control;
        t.group_box_foreground = text;
        t.scrollbar = clear;
        t.slider_bar = accent;
        t.slider_thumb = accent;
        t.switch = p.off;
        t.switch_thumb = c(0xFFFFFFFF);
        t.progress_bar = accent;
        t.link = accent;
        t.link_hover = accent.opacity(0.9);
        t.link_active = accent.opacity(0.8);
        t.drag_border = accent;
    };
    (set, palette)
}
