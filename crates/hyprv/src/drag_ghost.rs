//! The tab that follows the cursor during a drag. GPUI draws a dragged element inside
//! its window only, so this is a window of its own, which clicks and drops go through.

use std::{cell::Cell, sync::Once};

use gpui_kit::{App, component::ActiveTheme as _};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE,
            DT_VCENTER, EndPaint, HDC, InvalidateRect, PAINTSTRUCT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetClientRect,
            GetWindowLongPtrW, HWND_TOPMOST, LWA_ALPHA, RegisterClassW, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetLayeredWindowAttributes,
            SetWindowLongPtrW, SetWindowPos, WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
    core::{PCWSTR, w},
};

use crate::{
    paint::{self, Font, scaled},
    theme, win,
};

// Logical pixels.
const HEIGHT: i32 = 32;
const MAX_WIDTH: i32 = 240;
const GLYPH: i32 = 12;
const PADDING: i32 = 12;
const GAP: i32 = 8;
const UNDERLINE: i32 = 2;
/// From the cursor, which stays clear of the place the tab would land.
const OFFSET: i32 = 14;

const CLASS: PCWSTR = w!("HyprvDraggedTab");

struct Look {
    title: Vec<u16>,
    icon: char,
    background: COLORREF,
    text: COLORREF,
    accent: COLORREF,
    dpi: Cell<u32>,
}

/// Exists for as long as the drag does.
pub struct Ghost {
    window: isize,
    look: Box<Look>,
}

impl Ghost {
    /// Hidden until it first [`follow`](Self::follow)s the cursor.
    pub fn new(title: &str, icon: char, cx: &App) -> Option<Self> {
        static REGISTER: Once = Once::new();
        let theme = cx.theme();
        let background = theme.popover;
        let look = Box::new(Look {
            title: title.encode_utf16().collect(),
            icon,
            background: paint::on(background, background),
            text: paint::on(theme.foreground, background),
            accent: paint::on(theme.primary, background),
            dpi: Cell::new(0),
        });
        let window = unsafe {
            let instance = GetModuleHandleW(None).ok()?.into();
            REGISTER.call_once(|| {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(proc),
                    hInstance: instance,
                    lpszClassName: CLASS,
                    ..Default::default()
                });
            });
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE,
                CLASS,
                None,
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
            .ok()?
        };
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, (&raw const *look) as isize);
            _ = SetLayeredWindowAttributes(window, COLORREF(0), 235, LWA_ALPHA);
        }
        let window = window.0 as isize;
        win::round_corners(window);
        let border = paint::on(theme::palette(cx).selected, background);
        win::set_frame_colors(window, None, border);
        Some(Self { window, look })
    }

    /// Moves next to a screen position.
    pub fn follow(&self, x: i32, y: i32) {
        let hwnd = HWND(self.window as *mut _);
        let offset = scaled(OFFSET, self.look.dpi.get().max(96));
        unsafe {
            _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x + offset,
                y + offset,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            // Another monitor can have another scale.
            let dpi = win::dpi(self.window);
            if self.look.dpi.replace(dpi) != dpi {
                let (w, h) = self.look.size();
                let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
                _ = SetWindowPos(hwnd, None, 0, 0, w, h, flags);
                _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }
}

impl Drop for Ghost {
    fn drop(&mut self) {
        let window = HWND(self.window as *mut _);
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            _ = DestroyWindow(window);
        }
    }
}

impl Look {
    fn size(&self) -> (i32, i32) {
        let px = |v| scaled(v, self.dpi.get());
        let text = Font::menu(self.dpi.get()).width(&self.title);
        let width = px(PADDING + GLYPH + GAP) + text + px(PADDING);
        (width.min(px(MAX_WIDTH)), px(HEIGHT))
    }

    fn paint(&self, dc: HDC, area: RECT) {
        let dpi = self.dpi.get();
        let px = |v| scaled(v, dpi);
        paint::fill(dc, area, self.background);
        let line = DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX;
        let icon = RECT {
            left: px(PADDING),
            right: px(PADDING + GLYPH),
            ..area
        };
        let glyph = [self.icon as u16];
        Font::glyphs(GLYPH, dpi).draw(dc, &glyph, icon, self.text, line | DT_CENTER);
        let title = RECT {
            left: px(PADDING + GLYPH + GAP),
            right: area.right - px(PADDING),
            ..area
        };
        let format = line | DT_LEFT | DT_END_ELLIPSIS;
        Font::menu(dpi).draw(dc, &self.title, title, self.text, format);
        let underline = RECT {
            top: area.bottom - px(UNDERLINE),
            ..area
        };
        paint::fill(dc, underline, self.accent);
    }
}

unsafe extern "system" fn proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let look = GetWindowLongPtrW(window, GWLP_USERDATA) as *const Look;
        if message != WM_PAINT || look.is_null() {
            return DefWindowProcW(window, message, wparam, lparam);
        }
        let mut paint = PAINTSTRUCT::default();
        let dc = BeginPaint(window, &mut paint);
        let mut area = RECT::default();
        _ = GetClientRect(window, &mut area);
        (*look).paint(dc, area);
        _ = EndPaint(window, &paint);
        LRESULT(0)
    }
}
