//! Win32 calls GPUI has no equivalent for. Coordinates are physical screen pixels.

use std::time::Duration;

use gpui_kit::{App, Window};
use hyprv_core::rdp::Rect;
use raw_window_handle::RawWindowHandle;
use windows::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::{
        Dwm::{
            DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
            DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
        },
        Gdi::{
            ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL,
            MONITORINFO, MonitorFromPoint, MonitorFromWindow,
        },
    },
    System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    },
    UI::{
        Controls::{
            SetWindowThemeAttribute, WTA_NONCLIENT, WTA_OPTIONS, WTNCA_NODRAWICON, WTNCA_NOSYSMENU,
        },
        HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi},
        Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, SetActiveWindow},
        Shell::{DefSubclassProc, SetWindowSubclass},
        WindowsAndMessaging::{
            DefWindowProcW, DestroyIcon, GA_ROOT, GW_OWNER, GWLP_HWNDPARENT, GetAncestor,
            GetForegroundWindow, GetWindow, GetWindowRect, GetWindowThreadProcessId, HICON,
            ICON_SMALL, IsIconic, IsWindow, SM_CXSMICON, SW_RESTORE, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
            ShowWindow, WM_NCACTIVATE, WM_SETICON, WS_CAPTION, WS_EX_DLGMODALFRAME, WS_POPUP,
            WS_SYSMENU, WindowFromPoint,
        },
    },
};

fn hwnd(raw: isize) -> HWND {
    HWND(raw as *mut _)
}

pub fn hwnd_of(window: &Window) -> isize {
    match raw_window_handle::HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}

pub fn client_to_screen(window: isize, x: i32, y: i32) -> (i32, i32) {
    let mut p = POINT { x, y };
    unsafe { _ = ClientToScreen(hwnd(window), &mut p) };
    (p.x, p.y)
}

/// The topmost top-level window at a point. A guest's popup counts as itself, not as
/// the window that owns it.
pub fn root_at(x: i32, y: i32) -> isize {
    unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) }.0 as isize
}

pub fn dpi(window: isize) -> u32 {
    match unsafe { GetDpiForWindow(hwnd(window)) } {
        0 => 96,
        dpi => dpi,
    }
}

/// `None` while minimized: the rectangle is then a parking position.
pub fn window_rect(window: isize) -> Option<Rect> {
    let mut r = RECT::default();
    unsafe {
        if IsIconic(hwnd(window)).as_bool() {
            return None;
        }
        GetWindowRect(hwnd(window), &mut r).ok()?;
    }
    Some(Rect {
        x: r.left,
        y: r.top,
        w: r.right - r.left,
        h: r.bottom - r.top,
    })
}

pub fn on_a_monitor(x: i32, y: i32) -> bool {
    !unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL) }.is_invalid()
}

/// The area of the window's monitor that the taskbar leaves free.
pub fn work_area(window: isize) -> Option<Rect> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let monitor = MonitorFromWindow(hwnd(window), MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut info).ok().ok()?;
    }
    let r = info.rcWork;
    Some(Rect {
        x: r.left,
        y: r.top,
        w: r.right - r.left,
        h: r.bottom - r.top,
    })
}

/// What a dialog's title bar and borders add to its content, on `window`'s monitor.
pub fn dialog_frame(window: isize) -> (i32, i32) {
    let mut r = RECT::default();
    unsafe {
        _ = AdjustWindowRectExForDpi(
            &mut r,
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            false,
            WS_EX_DLGMODALFRAME,
            dpi(window),
        );
    }
    (r.right - r.left, r.bottom - r.top)
}

/// Sizes a window, and moves it when `at` is given. NEVER call inside an `App` borrow:
/// the window procedure runs before this returns.
pub fn place_window(window: isize, at: Option<(i32, i32)>, w: i32, h: i32) {
    let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
    if at.is_none() {
        flags |= SWP_NOMOVE;
    }
    let (x, y) = at.unwrap_or_default();
    unsafe { _ = SetWindowPos(hwnd(window), None, x, y, w, h, flags) };
}

/// Also restores a minimized window. NEVER call inside an `App` borrow; see
/// [`place_window`].
pub fn activate(window: isize) {
    unsafe {
        if IsIconic(hwnd(window)).as_bool() {
            _ = ShowWindow(hwnd(window), SW_RESTORE);
        }
        _ = SetForegroundWindow(hwnd(window));
    }
}

/// Makes `window` what `GetActiveWindow` returns. NEVER call inside an `App` borrow.
pub fn set_active(window: isize) {
    unsafe { _ = SetActiveWindow(hwnd(window)) };
}

pub fn enable(window: isize, enabled: bool) {
    unsafe { _ = EnableWindow(hwnd(window), enabled) };
}

pub fn is_enabled(window: isize) -> bool {
    unsafe { IsWindowEnabled(hwnd(window)) }.as_bool()
}

pub fn exists(window: isize) -> bool {
    unsafe { IsWindow(Some(hwnd(window))) }.as_bool()
}

pub fn owner(window: isize) -> isize {
    unsafe { GetWindow(hwnd(window), GW_OWNER) }.map_or(0, |h| h.0 as isize)
}

pub fn set_owner(window: isize, owner: isize) {
    unsafe { SetWindowLongPtrW(hwnd(window), GWLP_HWNDPARENT, owner) };
}

/// Whether the user is working in one of our windows or in a guest one of them owns.
pub fn app_is_foreground() -> bool {
    let ours = |window: HWND| {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        pid != 0 && pid == unsafe { GetCurrentProcessId() }
    };
    let front = unsafe { GetForegroundWindow() };
    if front.is_invalid() {
        return false;
    }
    ours(front) || unsafe { GetWindow(front, GW_OWNER) }.is_ok_and(ours)
}

/// Colors a window's border and, given its background and text color, its title bar.
/// Windows 10 keeps its own colors.
pub fn set_frame_colors(window: isize, caption: Option<(COLORREF, COLORREF)>, border: COLORREF) {
    let set = |attribute, color: COLORREF| unsafe {
        _ = DwmSetWindowAttribute(
            hwnd(window),
            attribute,
            (&raw const color).cast(),
            size_of_val(&color) as u32,
        );
    };
    if let Some((background, text)) = caption {
        set(DWMWA_CAPTION_COLOR, background);
        set(DWMWA_TEXT_COLOR, text);
    }
    set(DWMWA_BORDER_COLOR, border);
}

/// An icon that lives as long as this does. Keep it until its window is gone.
pub struct Icon(isize);

impl Icon {
    pub fn new(icon: HICON) -> Self {
        Self(icon.0 as isize)
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        unsafe { _ = DestroyIcon(HICON(self.0 as *mut _)) };
    }
}

pub fn small_icon_size(dpi: u32) -> i32 {
    unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) }
}

/// Replaces the program's icon in a title bar, without the menu a click on it opens.
/// Shows no icon if there is none to show.
pub fn set_title_icon(window: isize, icon: Option<&Icon>) {
    let hidden = match icon {
        Some(_) => WTNCA_NOSYSMENU,
        None => WTNCA_NOSYSMENU | WTNCA_NODRAWICON,
    };
    let options = WTA_OPTIONS {
        dwFlags: hidden,
        dwMask: hidden,
    };
    unsafe {
        _ = SetWindowThemeAttribute(
            hwnd(window),
            WTA_NONCLIENT,
            (&raw const options).cast(),
            size_of_val(&options) as u32,
        );
        if let Some(icon) = icon {
            SendMessageW(
                hwnd(window),
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(icon.0)),
            );
        }
    }
}

/// Like [`set_title_icon`], for a window that sets an icon of its own later. Call it on
/// that window's thread.
pub fn keep_title_icon(window: isize, icon: Option<&Icon>) {
    unsafe extern "system" fn proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _: usize,
        icon: usize,
    ) -> LRESULT {
        let lparam = if message == WM_SETICON {
            LPARAM(icon as isize)
        } else {
            lparam
        };
        unsafe { DefSubclassProc(window, message, wparam, lparam) }
    }
    if let Some(icon) = icon {
        unsafe { _ = SetWindowSubclass(hwnd(window), Some(proc), 1, icon.0 as usize) };
    }
    set_title_icon(window, icon);
}

/// Rounds a borderless window and gives it a border, like a framed one. Returns false on
/// Windows 10, which has neither.
pub fn round_corners(window: isize) -> bool {
    let corners = DWMWCP_ROUND;
    unsafe {
        DwmSetWindowAttribute(
            hwnd(window),
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corners).cast(),
            size_of_val(&corners) as u32,
        )
    }
    .is_ok()
}

/// Keeps the Mica or Acrylic backdrop while another window, such as a guest, is
/// active. Windows otherwise replaces it with a solid color.
pub fn pin_backdrop_active(window: isize) {
    unsafe extern "system" fn proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        let wparam = if message == WM_NCACTIVATE {
            WPARAM(1)
        } else {
            wparam
        };
        unsafe { DefSubclassProc(window, message, wparam, lparam) }
    }
    unsafe {
        _ = SetWindowSubclass(hwnd(window), Some(proc), 1, 0);
        // For a window that opened in the background and was never active.
        DefWindowProcW(hwnd(window), WM_NCACTIVATE, WPARAM(1), LPARAM(0));
    }
}

pub fn wait_for_exit(pid: u32, timeout: Duration) {
    unsafe {
        if let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(process, timeout.as_millis() as u32);
            _ = windows::Win32::Foundation::CloseHandle(process);
        }
    }
}

/// Runs Win32 calls that re-enter the window procedure once `App` is free again.
pub fn after_borrow(cx: &App, f: impl FnOnce() + 'static) {
    cx.spawn(async move |_| f()).detach();
}
