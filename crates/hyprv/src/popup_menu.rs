//! A Win32 popup menu painted in the program's colors. Windows runs it, so it stacks
//! above the guest and handles the keyboard, but knows only its own light and dark looks.

use gpui_kit::{Hsla, SvgRenderer};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            CreateSolidBrush, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteObject,
            ExcludeClipRect, GetWindowDC, HDC, MapWindowPoints, RDW_FRAME, RDW_INVALIDATE,
            RedrawWindow, ReleaseDC,
        },
        System::Threading::GetCurrentThreadId,
        UI::{
            Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED, ODT_MENU},
            HiDpi::GetSystemMetricsForDpi,
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, DestroyMenu, EnumThreadWindows, GetClassNameW,
                GetClientRect, GetWindowRect, IsWindowVisible, MENUINFO, MF_GRAYED, MF_OWNERDRAW,
                MF_SEPARATOR, MIM_BACKGROUND, MNC_SELECT, SM_CXMENUCHECK, SW_HIDE,
                SetForegroundWindow, SetMenuInfo, ShowWindow, TPM_LEFTALIGN, TPM_RETURNCMD,
                TPM_TOPALIGN, TrackPopupMenuEx, WM_DRAWITEM, WM_ENTERIDLE, WM_MEASUREITEM,
                WM_MENUCHAR, WM_NCPAINT,
            },
        },
    },
    core::{BOOL, PCWSTR},
};

use crate::{
    paint::{self, Font, Mask, scaled},
    win,
};

// Logical pixels.
const ROW: i32 = 26;
const SEPARATOR: i32 = 9;
const ICON: i32 = 16;
const ICON_LEFT: i32 = 12;
const TEXT_LEFT: i32 = 38;
const TEXT_RIGHT: i32 = 24;
const INSET: i32 = 4;
/// Above the first row and below the last.
const EDGE: i32 = 4;

pub struct Row {
    pub label: String,
    /// An SVG drawn in the text color.
    pub icon: Option<Vec<u8>>,
    pub enabled: bool,
}

pub struct Colors {
    pub background: Hsla,
    pub hover: Hsla,
    pub text: Hsla,
    pub disabled: Hsla,
    pub border: Hsla,
}

/// What screen readers look for behind an owner-drawn item (`MSAAMENUINFO`). It must
/// come first in [`Item`].
#[repr(C)]
struct Spoken {
    signature: u32,
    length: u32,
    text: *const u16,
}

#[repr(C)]
struct Item {
    spoken: Spoken,
    /// Null-terminated. Empty in a separator.
    text: Vec<u16>,
    icon: Option<Mask>,
    enabled: bool,
    first: bool,
    last: bool,
}

struct Menu {
    items: Vec<Item>,
    font: Font,
    dpi: u32,
    renderer: SvgRenderer,
    background: COLORREF,
    hover: COLORREF,
    text: COLORREF,
    disabled: COLORREF,
    border: COLORREF,
    selected: Option<usize>,
    framed: bool,
    /// Windows draws the border.
    rounded: bool,
}

/// Shows the menu at a client position of `window` and returns the index of the chosen
/// row. `None` entries are separators. Runs a message loop until the menu closes, so
/// NEVER call it inside an `App` borrow.
pub fn run(
    window: isize,
    (x, y): (i32, i32),
    rows: Vec<Option<Row>>,
    colors: &Colors,
    renderer: SvgRenderer,
) -> Option<usize> {
    let dpi = win::dpi(window);
    let icon_size = scaled(ICON, dpi);
    let count = rows.len();
    let items = rows.into_iter().enumerate().map(|(i, row)| {
        let row = row.unwrap_or(Row {
            label: String::new(),
            icon: None,
            enabled: false,
        });
        let text: Vec<u16> = row.label.encode_utf16().chain([0]).collect();
        let icon = row
            .icon
            .and_then(|svg| Mask::from_svg(&renderer, &svg, icon_size, icon_size));
        Item {
            spoken: Spoken {
                signature: 0xAA0D_F00D,
                length: text.len() as u32 - 1,
                text: text.as_ptr(),
            },
            text,
            icon,
            enabled: row.enabled,
            first: i == 0,
            last: i + 1 == count,
        }
    });
    let below = colors.background;
    let mut menu = Menu {
        items: items.collect(),
        font: Font::menu(dpi),
        dpi,
        background: paint::on(below, below),
        hover: paint::on(colors.hover, below),
        text: paint::on(colors.text, below),
        disabled: paint::on(colors.disabled, below),
        border: paint::on(colors.border, below),
        renderer,
        selected: None,
        framed: false,
        rounded: false,
    };
    let (x, y) = win::client_to_screen(window, x, y);
    let hwnd = HWND(window as *mut _);
    unsafe {
        let handle = CreatePopupMenu().ok()?;
        let brush = CreateSolidBrush(menu.background);
        let info = MENUINFO {
            cbSize: size_of::<MENUINFO>() as u32,
            fMask: MIM_BACKGROUND,
            hbrBack: brush,
            ..Default::default()
        };
        _ = SetMenuInfo(handle, &info);
        for (i, item) in menu.items.iter().enumerate() {
            let mut flags = MF_OWNERDRAW;
            if item.text.len() == 1 {
                flags |= MF_SEPARATOR;
            } else if !item.enabled {
                flags |= MF_GRAYED;
            }
            _ = AppendMenuW(handle, flags, i + 1, PCWSTR((&raw const *item).cast()));
        }
        // Without this a click elsewhere doesn't close the menu.
        _ = SetForegroundWindow(hwnd);
        _ = SetWindowSubclass(hwnd, Some(proc), SUBCLASS, (&raw mut menu) as usize);
        let flags = TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD;
        let chosen = TrackPopupMenuEx(handle, flags.0, x, y, hwnd, None).0;
        _ = RemoveWindowSubclass(hwnd, Some(proc), SUBCLASS);
        _ = DestroyMenu(handle);
        _ = DeleteObject(brush.into());
        (chosen > 0).then(|| chosen as usize - 1)
    }
}

const SUBCLASS: usize = 2;

unsafe extern "system" fn proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    let menu = data as *mut Menu;
    unsafe {
        match message {
            WM_MEASUREITEM => {
                let measure = &mut *(lparam.0 as *mut MEASUREITEMSTRUCT);
                if measure.CtlType == ODT_MENU {
                    let item = &*(measure.itemData as *const Item);
                    let (w, h) = (*menu).measure(item);
                    measure.itemWidth = w as u32;
                    measure.itemHeight = h as u32;
                    return LRESULT(1);
                }
            }
            WM_DRAWITEM => {
                let draw = &*(lparam.0 as *const DRAWITEMSTRUCT);
                if draw.CtlType == ODT_MENU {
                    let item = &*(draw.itemData as *const Item);
                    let selected = draw.itemState.0 & ODS_SELECTED.0 != 0;
                    if selected {
                        (*menu).selected = Some(draw.itemID as usize - 1);
                    }
                    (*menu).draw(item, draw.hDC, draw.rcItem, selected);
                    return LRESULT(1);
                }
            }
            // The menu is on the screen. A rounded one has a shadow of its own.
            WM_ENTERIDLE if (*menu).rounded => {
                if let Some(shadow) = find_window(SHADOW) {
                    _ = ShowWindow(shadow, SW_HIDE);
                }
            }
            WM_MENUCHAR => {
                let typed = char::from_u32(wparam.0 as u32 & 0xFFFF);
                if let Some(i) = typed.and_then(|c| (*menu).starting_with(c)) {
                    return LRESULT((MNC_SELECT << 16 | i as u32) as isize);
                }
            }
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

const MENU: &str = "#32768";
/// The square shadow Windows puts behind a menu.
const SHADOW: &str = "SysShadow";

/// This thread's visible window of a class.
fn find_window(class: &str) -> Option<HWND> {
    struct Search<'a> {
        class: &'a str,
        found: Option<HWND>,
    }
    unsafe extern "system" fn check(window: HWND, search: LPARAM) -> BOOL {
        let search = unsafe { &mut *(search.0 as *mut Search) };
        let mut name = [0; 16];
        let length = unsafe { GetClassNameW(window, &mut name) } as usize;
        if String::from_utf16_lossy(&name[..length]) == search.class
            && unsafe { IsWindowVisible(window) }.as_bool()
        {
            search.found = Some(window);
        }
        BOOL::from(search.found.is_none())
    }
    let mut search = Search { class, found: None };
    unsafe {
        _ = EnumThreadWindows(
            GetCurrentThreadId(),
            Some(check),
            LPARAM((&raw mut search) as isize),
        );
    }
    search.found
}

/// Paints the frame of the menu's window, which Windows draws in its own colors.
unsafe extern "system" fn frame_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    unsafe {
        if message == WM_NCPAINT {
            (*(data as *const Menu)).draw_frame(window);
            return LRESULT(0);
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

impl Menu {
    fn frame(&mut self) {
        // It isn't visible yet while it is drawn for the opening animation.
        let Some(window) = find_window(MENU) else {
            return;
        };
        self.framed = true;
        self.rounded = win::round_corners(window.0 as isize);
        win::set_frame_colors(window.0 as isize, None, self.border);
        unsafe {
            _ = SetWindowSubclass(
                window,
                Some(frame_proc),
                SUBCLASS,
                (&raw mut *self) as usize,
            );
            _ = RedrawWindow(Some(window), None, None, RDW_FRAME | RDW_INVALIDATE);
        }
    }

    fn draw_frame(&self, window: HWND) {
        let (mut outer, mut inner) = (RECT::default(), RECT::default());
        let mut origin = [POINT::default()];
        unsafe {
            _ = GetWindowRect(window, &mut outer);
            _ = GetClientRect(window, &mut inner);
            MapWindowPoints(Some(window), None, &mut origin);
            let (left, top) = (origin[0].x - outer.left, origin[0].y - outer.top);
            let (w, h) = (outer.right - outer.left, outer.bottom - outer.top);
            let dc = GetWindowDC(Some(window));
            ExcludeClipRect(dc, left, top, left + inner.right, top + inner.bottom);
            let edge = i32::from(!self.rounded);
            let area = |inset| RECT {
                left: inset,
                top: inset,
                right: w - inset,
                bottom: h - inset,
            };
            paint::fill(dc, area(0), self.border);
            paint::fill(dc, area(edge), self.background);
            ReleaseDC(Some(window), dc);
        }
    }

    fn measure(&self, item: &Item) -> (i32, i32) {
        let px = |v| scaled(v, self.dpi);
        if item.text.len() == 1 {
            return (0, px(SEPARATOR));
        }
        // Windows adds this to every width.
        let check = unsafe { GetSystemMetricsForDpi(SM_CXMENUCHECK, self.dpi) };
        let label = &item.text[..item.text.len() - 1];
        let width = px(TEXT_LEFT) + self.font.width(label) + px(TEXT_RIGHT) - check;
        let edges = i32::from(item.first) + i32::from(item.last);
        (width, px(ROW) + edges * px(EDGE))
    }

    fn draw(&mut self, item: &Item, dc: HDC, area: RECT, selected: bool) {
        let dpi = self.dpi;
        let px = |v| scaled(v, dpi);
        if !self.framed {
            self.frame();
        }
        paint::fill(dc, area, self.background);
        let area = RECT {
            top: area.top + i32::from(item.first) * px(EDGE),
            bottom: area.bottom - i32::from(item.last) * px(EDGE),
            ..area
        };
        if item.text.len() == 1 {
            let top = (area.top + area.bottom) / 2;
            let line = RECT {
                top,
                bottom: top + px(1),
                ..area
            };
            return paint::fill(dc, line, self.border);
        }
        if selected && item.enabled {
            let (w, h) = (
                area.right - area.left - 2 * px(INSET),
                area.bottom - area.top,
            );
            if let Some(shape) = Mask::round_rect(&self.renderer, w, h, px(INSET)) {
                shape.draw(dc, area.left + px(INSET), area.top, self.hover);
            }
        }
        let color = if item.enabled {
            self.text
        } else {
            self.disabled
        };
        if let Some(icon) = &item.icon {
            let top = (area.top + area.bottom - px(ICON)) / 2;
            icon.draw(dc, area.left + px(ICON_LEFT), top, color);
        }
        let label = RECT {
            left: area.left + px(TEXT_LEFT),
            ..area
        };
        let format = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX;
        self.font
            .draw(dc, &item.text[..item.text.len() - 1], label, color, format);
    }

    /// The next row a typed letter selects.
    fn starting_with(&self, typed: char) -> Option<usize> {
        let count = self.items.len();
        let first = self.selected.map_or(0, |i| i + 1);
        (first..first + count).map(|i| i % count).find(|&i| {
            let item = &self.items[i];
            let letter = char::from_u32(item.text[0].into());
            item.enabled && letter.is_some_and(|c| c.to_lowercase().eq(typed.to_lowercase()))
        })
    }
}
