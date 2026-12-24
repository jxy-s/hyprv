//! The glyph in a dialog's title bar, which says what kind of dialog it is.

use gpui_kit::{App, AssetSource as _, Hsla, WindowAppearance, black, white};

use crate::{
    menus::{Assets, IconName},
    paint::{self, Mask},
    theme, win,
};

#[derive(Clone, Copy)]
pub enum Sign {
    /// What the dialog is about.
    About(IconName),
    /// Something can be lost, or needs the user's attention.
    Warning,
    Error,
}

impl Sign {
    /// For a dialog in the program's colors.
    pub fn icon(self, dpi: u32, cx: &App) -> Option<win::Icon> {
        let p = theme::palette(cx);
        let (name, color) = match self {
            Self::About(name) => (name, p.text_secondary),
            Self::Warning => (IconName::TriangleAlert, p.caution),
            Self::Error => (IconName::CircleX, p.critical),
        };
        draw(name, paint::on(color, p.dialog).0, dpi, cx)
    }
}

/// For one of the system's dialogs, which follow the system's theme.
pub fn system_icon(name: IconName, dpi: u32, cx: &App) -> Option<win::Icon> {
    let dark = matches!(
        cx.window_appearance(),
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    );
    let (color, below): (Hsla, Hsla) = if dark {
        (white().opacity(0.8), black())
    } else {
        (black().opacity(0.65), white())
    };
    draw(name, paint::on(color, below).0, dpi, cx)
}

fn draw(name: IconName, color: u32, dpi: u32, cx: &App) -> Option<win::Icon> {
    let svg = Assets.load(&name.path()).ok().flatten()?;
    let size = win::small_icon_size(dpi);
    let mask = Mask::from_svg(&cx.svg_renderer(), &svg, size, size)?;
    mask.icon(windows::Win32::Foundation::COLORREF(color))
}
