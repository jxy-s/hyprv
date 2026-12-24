//! The system's file dialogs, with a title and a filter. Each blocks `window` while it is
//! open and gives `None` when cancelled.

use std::cell::RefCell;

use anyhow::{Context as _, Result};
use gpui_kit::{App, AppContext as _, Task, Window};
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND, LPARAM, LRESULT, WPARAM},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
        },
        System::Threading::GetCurrentThreadId,
        UI::{
            Shell::{
                Common::COMDLG_FILTERSPEC, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog,
                FileSaveDialog, IFileDialog, SIGDN_FILESYSPATH,
            },
            WindowsAndMessaging::{
                CallNextHookEx, HCBT_ACTIVATE, HHOOK, SetWindowsHookExW, UnhookWindowsHookEx,
                WH_CBT,
            },
        },
    },
    core::{HSTRING, PCWSTR},
};

use crate::{menus::IconName, sign, win};

thread_local! {
    /// For the dialogs of this thread.
    static ICON: RefCell<Option<win::Icon>> = const { RefCell::new(None) };
}

/// A label and its pattern, such as `("Disc image (*.iso)", "*.iso")`.
type Filter = (&'static str, &'static str);

enum Kind {
    Open(Filter),
    Save {
        filter: Filter,
        extension: &'static str,
        name: String,
    },
    Folder,
}

/// Picks an existing file. The user can switch the filter to all files.
pub fn pick_file(
    title: &'static str,
    filter: Filter,
    window: &Window,
    cx: &App,
) -> Task<Option<String>> {
    pick(title, Kind::Open(filter), window, cx)
}

/// Picks where to create a file, asking before an existing one is replaced. `extension`
/// has no dot and is added when the user types none.
pub fn pick_new_file(
    title: &'static str,
    filter: Filter,
    extension: &'static str,
    suggested_name: String,
    window: &Window,
    cx: &App,
) -> Task<Option<String>> {
    let kind = Kind::Save {
        filter,
        extension,
        name: suggested_name,
    };
    pick(title, kind, window, cx)
}

pub fn pick_folder(title: &'static str, window: &Window, cx: &App) -> Task<Option<String>> {
    pick(title, Kind::Folder, window, cx)
}

fn pick(title: &'static str, kind: Kind, window: &Window, cx: &App) -> Task<Option<String>> {
    let owner = win::hwnd_of(window);
    let icon = sign::system_icon(IconName::FolderOpen, win::dpi(owner), cx);
    let (tx, rx) = async_channel::bounded(1);
    // The dialogs need a single-threaded apartment and pump messages while they are open.
    let picker = std::thread::Builder::new()
        .name("file-picker".into())
        .spawn(move || {
            _ = tx.try_send(show(title, kind, owner, icon));
        });
    if let Err(e) = picker {
        hyprv_core::log!("[picker] {title:?}: {e}");
    }
    cx.background_spawn(async move {
        rx.recv().await.ok()?.unwrap_or_else(|e| {
            hyprv_core::log!("[picker] {title:?}: {e:#}");
            None
        })
    })
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Gives every window this thread activates an icon in place of the program's, which the
/// system's dialogs would show.
struct TitleIcons(Option<HHOOK>);
impl TitleIcons {
    fn new(icon: Option<win::Icon>) -> Self {
        unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            if code == HCBT_ACTIVATE as i32 {
                ICON.with_borrow(|icon| win::keep_title_icon(wparam.0 as isize, icon.as_ref()));
            }
            unsafe { CallNextHookEx(None, code, wparam, lparam) }
        }
        ICON.set(icon);
        let thread = unsafe { GetCurrentThreadId() };
        Self(unsafe { SetWindowsHookExW(WH_CBT, Some(hook), None, thread) }.ok())
    }
}
impl Drop for TitleIcons {
    fn drop(&mut self) {
        if let Some(hook) = self.0 {
            unsafe { _ = UnhookWindowsHookEx(hook) };
        }
    }
}

fn show(title: &str, kind: Kind, owner: isize, icon: Option<win::Icon>) -> Result<Option<String>> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .context("CoInitializeEx")?;
        let _apartment = Apartment;
        let class = match kind {
            Kind::Save { .. } => &FileSaveDialog,
            Kind::Open(_) | Kind::Folder => &FileOpenDialog,
        };
        let dialog: IFileDialog = CoCreateInstance(class, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetTitle(&HSTRING::from(title))?;
        let mut options = dialog.GetOptions()? | FOS_FORCEFILESYSTEM;
        match kind {
            Kind::Open(filter) => {
                set_filters(&dialog, &[filter, ("All files (*.*)", "*.*")])?;
            }
            Kind::Save {
                filter,
                extension,
                name,
            } => {
                set_filters(&dialog, &[filter])?;
                dialog.SetDefaultExtension(&HSTRING::from(extension))?;
                if !name.is_empty() {
                    dialog.SetFileName(&HSTRING::from(name))?;
                }
            }
            Kind::Folder => options |= FOS_PICKFOLDERS,
        }
        dialog.SetOptions(options)?;
        let _icons = TitleIcons::new(icon);
        match dialog.Show(Some(HWND(owner as *mut _))) {
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
            shown => shown?,
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Some(text?))
    }
}

fn set_filters(dialog: &IFileDialog, filters: &[Filter]) -> windows::core::Result<()> {
    let text: Vec<_> = filters
        .iter()
        .map(|(label, pattern)| (HSTRING::from(*label), HSTRING::from(*pattern)))
        .collect();
    let specs: Vec<_> = text
        .iter()
        .map(|(label, pattern)| COMDLG_FILTERSPEC {
            pszName: PCWSTR(label.as_ptr()),
            pszSpec: PCWSTR(pattern.as_ptr()),
        })
        .collect();
    unsafe { dialog.SetFileTypes(&specs) }
}
