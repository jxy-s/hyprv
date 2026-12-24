//! Context menus. Build a menu when it opens: its items reflect the VM at that moment.

use std::{borrow::Cow, os::windows::ffi::OsStrExt as _};

use gpui_kit::{component::ActiveTheme as _, *};
use hyprv_core::model::{VirtualMachine, VmStateChange};
use windows::Win32::{
    Foundation::CloseHandle,
    System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CreateProcessW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
        STARTUPINFOW,
    },
};
use windows::core::PWSTR;

pub use gpui_kit::assets::IconName;

use crate::{
    app,
    dialogs::{Confirm, confirm_and_act},
    popup_menu::{self, Colors, Row},
    sign::Sign,
    theme,
    ui::vm_name,
    win, workspace,
};

mod embedded {
    use gpui_kit::assets as gpui_kit_assets;

    gpui_kit_assets::icon_assets!(
        pub MenuIcons,
        [
            Bug, Camera, Check, CircleX, ClipboardPaste, FolderOpen, Monitor, TriangleAlert, Undo, Keyboard, MonitorUp, Pause, Pencil, Play, Plug,
            Power, RotateCcw, RotateCw, Save, Settings, Trash, ZapOff
        ]
    );
}

/// Every icon the program draws: ours for menus, then the component library's.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match embedded::MenuIcons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut icons = embedded::MenuIcons.list(path)?;
        icons.extend(gpui_kit::assets::Assets.list(path)?);
        Ok(icons)
    }
}

type Handler = Box<dyn FnOnce(&mut Window, &mut App)>;

/// A native menu whose items run closures.
#[derive(Default)]
pub struct Menu {
    /// `None` is a separator.
    rows: Vec<Option<(Row, Handler)>>,
}

impl Menu {
    pub fn new() -> Self {
        Self::default()
    }

    fn row(
        mut self,
        label: impl Into<String>,
        icon: Option<IconName>,
        enabled: bool,
        run: impl FnOnce(&mut Window, &mut App) + 'static,
    ) -> Self {
        let svg = icon.and_then(|icon| Assets.load(&icon.path()).ok().flatten());
        let row = Row {
            label: label.into(),
            icon: svg.map(Cow::into_owned),
            enabled,
        };
        self.rows.push(Some((row, Box::new(run))));
        self
    }

    pub fn item(
        self,
        label: impl Into<String>,
        icon: IconName,
        enabled: bool,
        run: impl FnOnce(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.row(label, Some(icon), enabled, run)
    }

    /// An item with a check mark in place of its icon.
    pub fn toggle(
        self,
        label: impl Into<String>,
        checked: bool,
        enabled: bool,
        run: impl FnOnce(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.row(label, checked.then_some(IconName::Check), enabled, run)
    }

    pub fn separator(mut self) -> Self {
        self.rows.push(None);
        self
    }

    /// Opens the menu at a position in `window`.
    pub fn show(self, position: Point<Pixels>, window: &mut Window, cx: &mut App) {
        let (theme, palette) = (cx.theme(), theme::palette(cx));
        let colors = Colors {
            background: theme.popover,
            hover: palette.selected,
            text: theme.foreground,
            disabled: palette.text_tertiary,
            border: palette.selected,
        };
        let renderer = cx.svg_renderer();
        let physical = |p: Pixels| (f32::from(p) * window.scale_factor()).round() as i32;
        let at = (physical(position.x), physical(position.y));
        let hwnd = win::hwnd_of(window);
        let handle = window.window_handle();
        cx.spawn(async move |cx| {
            let mut handlers = Vec::with_capacity(self.rows.len());
            let mut rows = Vec::with_capacity(self.rows.len());
            for row in self.rows {
                let (row, handler) = row.unzip();
                rows.push(row);
                handlers.push(handler);
            }
            let chosen = popup_menu::run(hwnd, at, rows, &colors, renderer);
            if let Some(handler) = chosen.and_then(|i| handlers.swap_remove(i)) {
                _ = handle.update(cx, |_, window, cx| handler(window, cx));
            }
        })
        .detach();
    }
}

/// The menu of a VM, wherever it appears.
pub fn vm_menu(guid: &str, cx: &App) -> Menu {
    let settings = app::settings(cx);
    let vm = app::vms(cx).by_guid(guid);
    let vm = vm.as_ref();
    let exists = vm.is_some();
    let running = vm.is_some_and(|vm| vm.is_running());
    let paused = vm.is_some_and(|vm| vm.is_paused());
    let off = vm.is_some_and(|vm| vm.is_off());
    let startable = off || paused || vm.is_some_and(|vm| vm.is_saved());
    let settled = vm.is_some_and(|vm| !vm.is_transitioning());
    let name = vm.map(|vm| vm.element_name.clone()).unwrap_or_default();

    // Hyper-V reports enhanced sessions only for a running VM.
    let supports_enhanced = match vm {
        Some(vm) if running => vm.enhanced_session_available,
        Some(_) => settings.enhanced_session_ever_supported(guid),
        None => true,
    };
    let enhanced = supports_enhanced && settings.enhanced_session_pref(guid);
    // An enhanced session swallows keys sent through the VM's keyboard.
    let can_type = running && !enhanced;

    let id = || guid.to_owned();
    let change = |state: VmStateChange| {
        let guid = id();
        move |window: &mut Window, cx: &mut App| {
            let vm = guid.clone();
            app::act(&guid, window, cx, move |vms| {
                vms.request_state_change(&vm, state)
            });
        }
    };
    let ask_then_change = |key: &'static str,
                           sign: Sign,
                           title: &'static str,
                           accept: &'static str,
                           body: String,
                           state| {
        let act = change(state);
        move |window: &mut Window, cx: &mut App| {
            let confirm = Confirm {
                key,
                sign,
                title: title.into(),
                body: body.into(),
                accept: accept.into(),
                checkbox: None,
            };
            confirm_and_act(confirm, window, cx, move |_, window, cx| act(window, cx));
        }
    };

    let mut menu = Menu::new()
        .item("Start / Resume", IconName::Play, startable && settled, {
            let start = change(VmStateChange::Enabled);
            let guid = id();
            move |window, cx| confirm_start(&guid, window, cx, start)
        })
        .item(
            "Pause",
            IconName::Pause,
            running,
            ask_then_change(
                "pause",
                Sign::About(IconName::Pause),
                "Pause virtual machine",
                "Pause",
                format!(
                    "Pause \"{name}\"?\n\nThe guest stops running but stays in memory. Use Start \
                     / Resume to continue."
                ),
                VmStateChange::Quiesce,
            ),
        )
        .item(
            "Save",
            IconName::Save,
            running,
            ask_then_change(
                "save",
                Sign::About(IconName::Save),
                "Save virtual machine",
                "Save",
                format!(
                    "Save the running state of \"{name}\" to disk and stop it?\n\nDifferent from \
                     a snapshot: Save suspends the VM, writes its memory to disk, and powers it \
                     down. Resume restores the same session. To capture a point-in-time copy you \
                     can roll back to, use Take snapshot instead."
                ),
                VmStateChange::Offline,
            ),
        )
        .item(
            "Restart",
            IconName::RotateCw,
            running,
            ask_then_change(
                "restart",
                Sign::About(IconName::RotateCw),
                "Restart virtual machine",
                "Restart",
                format!(
                    "Restart \"{name}\"?\n\nSends a graceful reboot request through integration \
                     services. Unsaved work in guest applications may be lost if those apps don't \
                     prompt to save before exit."
                ),
                VmStateChange::Reboot,
            ),
        )
        .item(
            "Shut down",
            IconName::Power,
            running && vm.is_some_and(|vm| vm.shutdown_service_available),
            {
                let (guid, name) = (id(), name.clone());
                move |window, cx| {
                    let confirm = Confirm {
                        key: "shutdown",
                        sign: Sign::About(IconName::Power),
                        title: "Shut down virtual machine".into(),
                        body: format!(
                            "Shut down \"{name}\"?\n\nSends a graceful shutdown request through \
                             integration services. Unsaved work in guest applications may be lost \
                             if those apps don't prompt to save before exit."
                        )
                        .into(),
                        accept: "Shut down".into(),
                        checkbox: None,
                    };
                    confirm_and_act(confirm, window, cx, move |_, window, cx| {
                        let vm = guid.clone();
                        app::act(&guid, window, cx, move |vms| vms.shutdown_vm(&vm, false));
                    });
                }
            },
        )
        .separator()
        .item(
            "Reset",
            IconName::RotateCcw,
            running || paused,
            ask_then_change(
                "reset",
                Sign::Warning,
                "Reset virtual machine",
                "Reset",
                format!(
                    "Hard-reset \"{name}\"?\n\nEquivalent to pressing the physical reset button: \
                     the guest gets no chance to flush disk caches or shut down cleanly. Unsaved \
                     work in guest applications will be lost. Use Restart for a graceful reboot \
                     via integration services."
                ),
                VmStateChange::Reset,
            ),
        )
        .item(
            "Turn off",
            IconName::ZapOff,
            running || paused,
            ask_then_change(
                "turnOff",
                Sign::Warning,
                "Turn off virtual machine",
                "Turn off",
                format!(
                    "Turn off \"{name}\"?\n\nEquivalent to pulling the power cable: the guest \
                     gets no chance to flush disk caches or shut down cleanly. Unsaved work in \
                     guest applications will be lost. Use Shut down for a graceful power-off via \
                     integration services."
                ),
                VmStateChange::Disabled,
            ),
        )
        .item("Delete VM...", IconName::Trash, off, {
            let (guid, name) = (id(), name.clone());
            move |window, cx| {
                let confirm = Confirm {
                    key: "deleteVm",
                    sign: Sign::Warning,
                    title: "Delete VM".into(),
                    body: format!(
                        "Permanently delete \"{name}\"?\n\nThis removes the VM's configuration \
                         and snapshots. By default its virtual hard disks are left on disk. Tick \
                         the box below to delete those files too (this cannot be undone)."
                    )
                    .into(),
                    accept: "Delete".into(),
                    checkbox: Some(("Also delete the virtual hard disks".into(), false)),
                };
                confirm_and_act(confirm, window, cx, move |delete_vhds, window, cx| {
                    let vm = guid.clone();
                    app::act(&guid, window, cx, move |vms| {
                        vms.destroy_vm(&vm, delete_vhds)
                    });
                });
            }
        })
        .separator()
        .toggle("Enhanced session", enhanced, supports_enhanced, {
            let guid = id();
            let verb = if enhanced { "Disable" } else { "Enable" };
            let confirm = Confirm {
                key: "toggleEnhancedSession",
                sign: Sign::About(IconName::MonitorUp),
                title: "Enhanced session".into(),
                body: format!(
                    "{verb} enhanced sessions for \"{name}\"?\n\nAn open session reconnects."
                )
                .into(),
                accept: verb.into(),
                checkbox: None,
            };
            move |window, cx| {
                confirm_and_act(confirm, window, cx, move |_, _, cx| {
                    hyprv_core::log!("[menu] enhanced session {guid} -> {}", !enhanced);
                    app::settings(cx).set_enhanced_session_pref(&guid, !enhanced);
                    app::settings_changed(cx);
                    workspace::reapply_vm_options(&guid, cx);
                });
            }
        });
    if settings.debugger_enabled() {
        let guid = id();
        menu = menu.item(
            "Launch debugger",
            IconName::Bug,
            !settings.vm_debugger_args(&guid).is_empty(),
            move |window, cx| launch_debugger(&guid, window, cx),
        );
    }
    menu.item("Send Ctrl+Alt+Del", IconName::Keyboard, can_type, {
        let guid = id();
        move |window, cx| {
            let vm = guid.clone();
            app::act(&guid, window, cx, move |vms| vms.type_ctrl_alt_del(&vm));
        }
    })
    .item("Type clipboard", IconName::ClipboardPaste, can_type, {
        let guid = id();
        move |window, cx| {
            let text = cx.read_from_clipboard().and_then(|item| item.text());
            if let Some(text) = text.filter(|text| !text.is_empty()) {
                let vm = guid.clone();
                app::act(&guid, window, cx, move |vms| vms.type_text(&vm, &text));
            }
        }
    })
    .separator()
    .item("Take snapshot", IconName::Camera, settled, {
        let guid = id();
        move |window, cx| take_snapshot(guid, window, cx)
    })
    .item(
        "Revert to last snapshot",
        IconName::Undo,
        settled && vm.is_some_and(|vm| !vm.snapshots.is_empty()),
        {
            let guid = id();
            move |window, cx| revert(guid, window, cx)
        },
    )
    .separator()
    .item("Settings...", IconName::Settings, exists, {
        let guid = id();
        move |window, cx| workspace::open_vm_settings(&guid, window, cx)
    })
}

fn name_of(vm: Option<&VirtualMachine>) -> &str {
    vm.map_or("this VM", vm_name)
}

/// Runs `start` once the user agrees to start or resume the VM.
pub fn confirm_start(
    guid: &str,
    window: &mut Window,
    cx: &mut App,
    start: impl FnOnce(&mut Window, &mut App) + 'static,
) {
    let vm = app::vms(cx).by_guid(guid);
    let vm = vm.as_ref();
    let verb = if vm.is_some_and(|vm| vm.is_saved() || vm.is_paused()) {
        "Resume"
    } else {
        "Start"
    };
    let confirm = Confirm {
        key: "startResume",
        sign: Sign::About(IconName::Play),
        title: format!("{verb} virtual machine").into(),
        body: format!("{verb} \"{}\"?", name_of(vm)).into(),
        accept: verb.into(),
        checkbox: None,
    };
    confirm_and_act(confirm, window, cx, |_, window, cx| start(window, cx));
}

pub fn take_snapshot(guid: String, window: &mut Window, cx: &mut App) {
    let vm = app::vms(cx).by_guid(&guid);
    let confirm = Confirm {
        key: "takeSnapshot",
        sign: Sign::About(IconName::Camera),
        title: "Take snapshot".into(),
        body: format!("Take a snapshot of \"{}\"?", name_of(vm.as_ref())).into(),
        accept: "Take snapshot".into(),
        checkbox: None,
    };
    confirm_and_act(confirm, window, cx, move |_, window, cx| {
        let vm = guid.clone();
        app::act(&guid, window, cx, move |vms| vms.take_snapshot(&vm));
    });
}

fn revert(guid: String, window: &mut Window, cx: &mut App) {
    let Some(last) = app::vms(cx).by_guid(&guid).and_then(|vm| {
        vm.snapshots
            .into_iter()
            .max_by_key(|snapshot| snapshot.creation_time)
    }) else {
        return;
    };
    let name = if last.element_name.is_empty() {
        "the most recent snapshot"
    } else {
        &last.element_name
    };
    let confirm = Confirm {
        key: "revertToLastSnapshot",
        sign: Sign::Warning,
        title: "Revert to snapshot".into(),
        body: format!("Revert to \"{name}\"?\n\nThe virtual machine's current state will be lost.")
            .into(),
        accept: "Revert".into(),
        checkbox: None,
    };
    confirm_and_act(confirm, window, cx, move |_, window, cx| {
        let vm = guid.clone();
        app::act(&guid, window, cx, move |vms| {
            vms.apply_snapshot(&vm, &last.path)
        });
    });
}

/// The menu of a saved remote host, wherever it appears.
pub fn remote_menu(address: &str) -> Menu {
    let id = || address.to_owned();
    let (connect, edit, forget) = (id(), id(), id());
    Menu::new()
        .item("Connect", IconName::Plug, true, move |window, cx| {
            workspace::open_remote(&connect, window, cx)
        })
        .item("Edit\u{2026}", IconName::Pencil, true, move |window, cx| {
            workspace::open_remote_dialog(Some(edit), window, cx)
        })
        .separator()
        .item("Forget", IconName::Trash, true, move |_, cx| {
            workspace::forget_remote(&forget, cx)
        })
}

/// Starts the VM's debugger, detached from hyprv.
pub fn launch_debugger(guid: &str, window: &Window, cx: &mut App) {
    let settings = app::settings(cx);
    let exe = settings.effective_debugger_exe(guid);
    let args = settings.vm_debugger_args(guid);
    if exe.is_empty() || args.is_empty() {
        return;
    }
    hyprv_core::log!("[debugger] \"{exe}\" {args}");
    if let Err(e) = spawn_detached(&exe, &args) {
        crate::dialogs::error(
            "Couldn't launch the debugger",
            format!(
                "Failed to start \"{exe}\": {}\n\nCheck the debugger in App Settings \u{2192} \
                 Debugger and the arguments in this VM's Debugger settings.",
                e.message()
            ),
            window,
            cx,
        );
    }
}

fn spawn_detached(exe: &str, args: &str) -> windows::core::Result<()> {
    let command: Vec<u16> = std::ffi::OsStr::new(&format!("\"{exe}\" {args}"))
        .encode_wide()
        .chain([0])
        .collect();
    let spawn = |flags| {
        // CreateProcessW may write to the command line.
        let mut command = command.clone();
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(
                None,
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                None,
                None,
                &startup,
                &mut process,
            )?;
            _ = CloseHandle(process.hProcess);
            _ = CloseHandle(process.hThread);
        }
        Ok(())
    };
    // A job around hyprv must not take the debugger down with it, but may forbid leaving.
    spawn(CREATE_BREAKAWAY_FROM_JOB).or_else(|_| spawn(PROCESS_CREATION_FLAGS(0)))
}
