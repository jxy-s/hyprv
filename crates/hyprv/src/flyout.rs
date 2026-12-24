//! The right panel: details, charts and snapshots of one VM.

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use gpui_kit::{
    base::TextSelection,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _, button::Button, h_flex, label::Label,
        scroll::ScrollableElement as _, spinner::Spinner, v_flex,
    },
    prelude::*,
    *,
};
use hyprv_core::model::{DiskKind, NetworkAdapter, VirtualDisk, VirtualMachine, VmState};
use windows::Win32::{
    Foundation::{FILETIME, SYSTEMTIME},
    System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx},
};

use crate::{
    app,
    dialogs::{Confirm, confirm_and_act, prompt},
    menus::{self, IconName, Menu},
    rail::{ListKey, below_item, group_header, push_group},
    sign::Sign,
    theme::{self, BODY},
    ui::{ROW, glyph_label, row, text_tooltip, vm_name},
};

const SMALL: Pixels = px(11.);
const LINE: Pixels = px(16.);
const INDENT: Pixels = px(14.);
const MEMORY_BLUE: u32 = 0x4C8BF5;

#[derive(Clone, Copy)]
enum Section {
    Properties,
    Memory,
    Network,
    Storage,
    Notes,
    Performance,
    Snapshots,
}

impl Section {
    fn title(self) -> &'static str {
        match self {
            Self::Properties => "Properties",
            Self::Memory => "Memory",
            Self::Network => "Network",
            Self::Storage => "Storage",
            Self::Notes => "Notes",
            Self::Performance => "Performance",
            Self::Snapshots => "Snapshots",
        }
    }
}

struct SnapshotRow {
    /// `None` marks where the VM's live state is.
    path: Option<SharedString>,
    text: SharedString,
    depth: usize,
}

pub struct Flyout {
    vm: Option<String>,
    vms: Arc<Vec<VirtualMachine>>,
    /// The VM list has been read at least once.
    ready: bool,
    snapshots: Vec<SnapshotRow>,
    /// Path of the selected snapshot.
    selected: Option<SharedString>,
    /// Indexed by [`Section`]. Kept when the panel moves to another VM.
    open: [bool; 7],
    /// Position of the first snapshot row in the scrolled content.
    first_snapshot: usize,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _vms: Subscription,
}

impl Flyout {
    pub fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            vm: None,
            vms: app::vms(cx).all(),
            ready: app::vms(cx).has_first_snapshot(),
            snapshots: Vec::new(),
            selected: None,
            open: [true, false, false, false, true, true, true],
            first_snapshot: 0,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _vms: cx.observe(&app::vm_feed(cx), |this, _, cx| this.refresh(cx)),
        }
    }

    /// Shows a VM, or the empty panel. Only called while the panel is open.
    pub fn set_vm(&mut self, guid: Option<String>, cx: &mut Context<Self>) {
        if self.vm != guid {
            self.vm = guid;
            self.selected = None;
            self.read_snapshots();
            cx.notify();
        }
    }

    fn index(&self, vms: &[VirtualMachine]) -> Option<usize> {
        let guid = self.vm.as_ref()?;
        vms.iter().position(|vm| vm.guid.eq_ignore_ascii_case(guid))
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let vms = app::vms(cx).all();
        let ready = app::vms(cx).has_first_snapshot();
        let old = self.index(&self.vms).map(|i| &self.vms[i]);
        let new = self.index(&vms).map(|i| &vms[i]);
        let changed = old != new || self.ready != ready;
        let snapshots_changed = old.map(|vm| &vm.snapshots) != new.map(|vm| &vm.snapshots);
        self.vms = vms;
        self.ready = ready;
        if snapshots_changed {
            self.read_snapshots();
        }
        if changed {
            cx.notify();
        }
    }

    /// Flattens the snapshot tree. "Now" hangs below the snapshot the VM descends from.
    fn read_snapshots(&mut self) {
        self.snapshots.clear();
        if let Some(i) = self.index(&self.vms) {
            for snapshot in &self.vms[i].snapshots {
                let name = match snapshot.element_name.as_str() {
                    "" => "(unnamed)",
                    name => name,
                };
                let text = match snapshot.creation_time.and_then(local_time) {
                    Some(time) => format!("{name}  \u{b7}  {time}"),
                    None => name.to_owned(),
                };
                self.snapshots.push(SnapshotRow {
                    path: Some(snapshot.path.clone().into()),
                    text: text.into(),
                    depth: snapshot.depth,
                });
                if snapshot.is_current {
                    self.snapshots.push(SnapshotRow {
                        path: None,
                        text: "\u{25cf} Now".into(),
                        depth: snapshot.depth + 1,
                    });
                }
            }
        }
        if self.selected.is_some() && !self.snapshots.iter().any(|row| row.path == self.selected) {
            self.selected = None;
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) || !self.open[Section::Snapshots as usize] {
            return;
        }
        // "Now" is not a snapshot and is skipped.
        let rows: Vec<_> = self
            .snapshots
            .iter()
            .enumerate()
            .filter_map(|(i, row)| Some((self.first_snapshot + i, row.path.clone()?)))
            .collect();
        let at = rows
            .iter()
            .position(|(_, path)| Some(path) == self.selected.as_ref());
        match ListKey::read(event, at, rows.len()) {
            Some(ListKey::Select(i)) => {
                self.scroll.scroll_to_item(rows[i].0);
                self.selected = Some(rows[i].1.clone());
                cx.notify();
            }
            Some(ListKey::Menu(i)) => {
                if let Some(guid) = &self.vm {
                    snapshot_menu(guid, &rows[i].1, cx).show(
                        below_item(&self.scroll, rows[i].0),
                        window,
                        cx,
                    );
                }
            }
            Some(ListKey::Open(_)) | None => return,
        }
        cx.stop_propagation();
    }

    /// Adds a section's header, and its body unless the section is collapsed.
    fn section(
        &self,
        section: Section,
        content: &mut Vec<AnyElement>,
        cx: &mut Context<Self>,
        body: impl FnOnce(&App) -> Div,
    ) {
        let open = self.open[section as usize];
        let header =
            group_header(section.title(), open, cx).on_click(cx.listener(move |this, _, _, cx| {
                this.open[section as usize] ^= true;
                cx.notify();
            }));
        let mut elements = Vec::new();
        if open {
            elements.push(
                body(cx)
                    .id(("section", section as usize))
                    .flex_shrink_0()
                    .w_full()
                    .px_2()
                    .pt_1()
                    .pb_2()
                    .into_any_element(),
            );
        }
        push_group(content, header, elements, cx);
    }

    fn render_snapshot(
        &self,
        guid: &str,
        item: &SnapshotRow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let indent = px(8.) + INDENT * item.depth as f32;
        let text = div().flex_1().min_w_0().truncate().child(item.text.clone());
        let Some(path) = item.path.clone() else {
            return h_flex()
                .h(ROW)
                .flex_shrink_0()
                .w_full()
                .pl(indent)
                .text_size(SMALL)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::palette(cx).running)
                .child(text)
                .into_any_element();
        };
        let selected = self.selected.as_ref() == Some(&path);
        let (guid, right_clicked) = (guid.to_owned(), path.clone());
        row(path.clone(), selected, cx)
            .role(Role::ListBoxOption)
            .aria_label(item.text.clone())
            .aria_selected(selected)
            .pl(indent)
            .child(text)
            .tooltip(text_tooltip(item.text.clone()))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = Some(path.clone());
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Right,
                move |event: &MouseUpEvent, window: &mut Window, cx: &mut App| {
                    snapshot_menu(&guid, &right_clicked, cx).show(event.position, window, cx)
                },
            )
            .into_any_element()
    }

    /// The Take button, with the running snapshot job beside it.
    fn render_take(&self, vm: Option<&VirtualMachine>, cx: &App) -> AnyElement {
        let job = vm.filter(|vm| !vm.pending_job_label.is_empty());
        let guid = vm.map(|vm| vm.guid.clone()).unwrap_or_default();
        h_flex()
            .flex_shrink_0()
            .w_full()
            .px_2()
            .pt_1()
            .pb_2()
            .gap_2()
            .child(
                Button::new("take-snapshot")
                    .small()
                    .child(glyph_label('\u{E722}', "Take"))
                    .tooltip("Take snapshot")
                    .disabled(vm.is_none() || job.is_some())
                    .on_click(move |event, window, cx| {
                        // A double click must not ask twice.
                        if event.click_count() <= 1 {
                            menus::take_snapshot(guid.clone(), window, cx);
                        }
                    }),
            )
            .children(job.map(|vm| {
                let text = match vm.status_text.as_str() {
                    "" => &vm.pending_job_label,
                    text => text,
                };
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .text_color(theme::palette(cx).text_secondary)
                    .child(Spinner::new().small())
                    .child(div().min_w_0().truncate().child(text.to_owned()))
            }))
            .into_any_element()
    }
}

/// Built when it opens, because a running snapshot job disables it.
fn snapshot_menu(guid: &str, path: &str, cx: &App) -> Menu {
    let vm = app::vms(cx).by_guid(guid);
    let idle = vm
        .as_ref()
        .is_some_and(|vm| vm.pending_job_label.is_empty());
    let name = vm
        .and_then(|vm| vm.snapshots.into_iter().find(|s| s.path == path))
        .map(|s| s.element_name)
        .unwrap_or_default();
    let shown = match name.as_str() {
        "" => "this snapshot",
        name => name,
    };
    let ids = || (guid.to_owned(), path.to_owned());

    let delete = |subtree: bool| {
        let (guid, path) = ids();
        let confirm = if subtree {
            Confirm {
                key: "deleteSnapshotSubtree",
                sign: Sign::Warning,
                title: "Delete snapshot subtree".into(),
                body: format!(
                    "Delete \"{shown}\" and ALL its descendants?\n\nThis can't be undone."
                )
                .into(),
                accept: "Delete subtree".into(),
                checkbox: None,
            }
        } else {
            Confirm {
                key: "deleteSnapshot",
                sign: Sign::Warning,
                title: "Delete snapshot".into(),
                body: format!(
                    "Delete \"{shown}\"?\n\nThis can't be undone. Child snapshots stay; their \
                     parent rewires automatically."
                )
                .into(),
                accept: "Delete".into(),
                checkbox: None,
            }
        };
        move |window: &mut Window, cx: &mut App| {
            confirm_and_act(confirm, window, cx, move |_, window, cx| {
                let vm = guid.clone();
                app::act(&guid, window, cx, move |vms| {
                    vms.delete_snapshot(&vm, &path, subtree)
                });
            });
        }
    };

    Menu::new()
        .item("Apply", IconName::Undo, idle, {
            let (guid, path) = ids();
            let confirm = Confirm {
                key: "applySnapshot",
                sign: Sign::Warning,
                title: "Apply snapshot".into(),
                body: format!(
                    "Apply \"{shown}\"?\n\nThe virtual machine's current state will be lost."
                )
                .into(),
                accept: "Apply".into(),
                checkbox: None,
            };
            move |window, cx| {
                confirm_and_act(confirm, window, cx, move |_, window, cx| {
                    let vm = guid.clone();
                    app::act(&guid, window, cx, move |vms| vms.apply_snapshot(&vm, &path));
                });
            }
        })
        .item("Rename\u{2026}", IconName::Pencil, idle, {
            let (guid, path) = ids();
            let name = name.clone();
            move |window, cx| {
                prompt(
                    "Rename snapshot",
                    "New name",
                    name,
                    "Rename",
                    window,
                    cx,
                    move |name, window, cx| {
                        app::act(&guid, window, cx, move |vms| {
                            vms.rename_snapshot(&path, &name)
                        });
                    },
                );
            }
        })
        .separator()
        .item("Delete", IconName::Trash, idle, delete(false))
        .item("Delete subtree", IconName::Trash, idle, delete(true))
}

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Plain,
    /// The user can select the text, or copy it with a right click.
    Copy,
    /// Like `Copy`, in the smaller size used for paths.
    Path,
    /// Like `Copy`, in a fixed-width font.
    Mono,
}

fn value(id: impl Into<ElementId>, text: impl Into<SharedString>, style: Style) -> Stateful<Div> {
    let text = text.into();
    let copyable = style != Style::Plain && text != "-";
    div()
        .id(id)
        .min_w_0()
        .child(
            Label::new(text.clone())
                .line_height(LINE)
                .selectable(copyable)
                .text_size(if matches!(style, Style::Path | Style::Mono) {
                    SMALL
                } else {
                    BODY
                })
                .when(style == Style::Mono, |d| d.font_family("Consolas")),
        )
        .when(copyable, |d| {
            d.on_mouse_up(
                MouseButton::Right,
                move |event: &MouseUpEvent, window: &mut Window, cx: &mut App| {
                    let selected = TextSelection::selected_text(window, cx).trim().to_owned();
                    let copied = if !selected.is_empty() && text.contains(&selected) {
                        selected
                    } else {
                        text.to_string()
                    };
                    Menu::new()
                        .item("Copy", IconName::Copy, true, move |_, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copied))
                        })
                        .show(event.position, window, cx);
                },
            )
        })
}

fn line(
    label: &'static str,
    width: Pixels,
    text: impl Into<SharedString>,
    style: Style,
    cx: &App,
) -> Div {
    h_flex()
        .w_full()
        .items_start()
        .py(px(2.))
        .gap_2()
        .child(
            div()
                .w(width)
                .flex_shrink_0()
                .line_height(LINE)
                .text_color(theme::palette(cx).text_secondary)
                .child(label),
        )
        .child(value(label, text, style).flex_1())
}

/// A subtly filled box for one disk or adapter.
fn card(id: impl Into<ElementId>, cx: &App) -> Stateful<Div> {
    v_flex()
        .id(id)
        .w_full()
        .px_2()
        .py_1p5()
        .rounded(px(4.))
        .bg(theme::palette(cx).hover)
}

fn dash(text: &str) -> SharedString {
    match text {
        "" => "-".into(),
        text => text.to_owned().into(),
    }
}

fn properties(vm: Option<&VirtualMachine>, cx: &App) -> Div {
    let show = |label, style, get: fn(&VirtualMachine) -> SharedString| {
        line(label, px(82.), vm.map_or("-".into(), get), style, cx)
    };
    v_flex()
        .child(show("Generation", Style::Plain, |vm| match vm.generation {
            0 => "-".into(),
            generation => format!("Generation {generation}").into(),
        }))
        .child(show("vCPUs", Style::Plain, |vm| match vm.num_processors {
            0 => "-".into(),
            count => count.to_string().into(),
        }))
        .child(show("Memory", Style::Plain, |vm| {
            let assigned = memory(vm.memory_assigned_mb);
            if vm.memory_assigned_mb == 0 || vm.memory_demand_mb == vm.memory_assigned_mb {
                assigned
            } else {
                format!("{} / {assigned}", memory(vm.memory_demand_mb)).into()
            }
        }))
        .child(show("CPU load", Style::Plain, cpu_load))
        .child(show("Uptime", Style::Plain, |vm| {
            if vm.is_running() {
                uptime(vm.uptime_ms)
            } else {
                "-".into()
            }
        }))
        .child(show("Heartbeat", Style::Plain, |vm| {
            match vm.heartbeat_state {
                0 => "-".into(),
                2 => "OK".into(),
                3 => "Degraded".into(),
                6 => "Error".into(),
                12 => "No contact".into(),
                13 => "Lost communication".into(),
                other => other.to_string().into(),
            }
        }))
        .child(show("Guest OS", Style::Plain, |vm| {
            if vm.kvp_os_name.is_empty() {
                dash(&vm.guest_os)
            } else if vm.kvp_os_build_number.is_empty() {
                vm.kvp_os_name.clone().into()
            } else {
                format!("{} (build {})", vm.kvp_os_name, vm.kvp_os_build_number).into()
            }
        }))
        .child(show("Created", Style::Plain, |vm| {
            vm.creation_time
                .and_then(local_time)
                .map_or("-".into(), Into::into)
        }))
        .child(show("Config ver.", Style::Plain, |vm| {
            dash(&vm.config_version)
        }))
        .child(show("GUID", Style::Mono, |vm| dash(&vm.guid)))
        .child(show("Secure boot", Style::Plain, |vm| {
            match vm.secure_boot_enabled {
                None => "-",
                Some(_) if vm.generation == 1 => "n/a (Gen 1)",
                Some(true) => "On",
                Some(false) => "Off",
            }
            .into()
        }))
        .child(show("BIOS GUID", Style::Mono, |vm| dash(&vm.bios_guid)))
        .child(show("Config path", Style::Path, |vm| {
            dash(&vm.config_data_root)
        }))
        .child(show("Snapshot path", Style::Path, |vm| {
            dash(&vm.snapshot_data_root)
        }))
}

fn memory_details(vm: Option<&VirtualMachine>, cx: &App) -> Div {
    let show = |label, get: fn(&VirtualMachine) -> SharedString| {
        line(
            label,
            px(112.),
            vm.map_or("-".into(), get),
            Style::Plain,
            cx,
        )
    };
    fn dynamic(vm: &VirtualMachine, mb: u64) -> SharedString {
        memory(if vm.dynamic_memory_enabled { mb } else { 0 })
    }
    fn live(vm: &VirtualMachine, mb: u64) -> SharedString {
        memory(if vm.is_running() { mb } else { 0 })
    }
    v_flex()
        .child(show("Startup memory", |vm| memory(vm.mem_startup_mb)))
        .child(show("Dynamic memory", |vm| {
            if vm.dynamic_memory_enabled {
                "Enabled".into()
            } else {
                "Disabled".into()
            }
        }))
        .child(show("Minimum memory", |vm| dynamic(vm, vm.mem_min_mb)))
        .child(show("Maximum memory", |vm| dynamic(vm, vm.mem_max_mb)))
        .child(show("Assigned memory", |vm| {
            live(vm, vm.memory_assigned_mb)
        }))
        .child(show("Memory demand", |vm| live(vm, vm.memory_demand_mb)))
        .child(show("Memory status", |vm| {
            match vm.memory_pressure_pct {
                _ if !vm.is_running() || vm.memory_assigned_mb == 0 => "-",
                0 => "-",
                101.. => "Warning",
                81..=100 => "Low",
                _ => "OK",
            }
            .into()
        }))
}

fn network(vm: &VirtualMachine, cx: &App) -> Div {
    let width = px(82.);
    v_flex()
        .child(line("Hostname", width, dash(&vm.kvp_fqdn), Style::Copy, cx))
        .child(line(
            "IS version",
            width,
            dash(&vm.kvp_integration_services_version),
            Style::Plain,
            cx,
        ))
        .when(!vm.network_adapters.is_empty(), |d| {
            d.child(
                v_flex().mt_1p5().gap_1p5().children(
                    vm.network_adapters
                        .iter()
                        .enumerate()
                        .map(|(i, nic)| adapter(i, nic, cx)),
                ),
            )
        })
}

fn adapter(index: usize, nic: &NetworkAdapter, cx: &App) -> impl IntoElement + use<> {
    let mut title = match nic.name.as_str() {
        "" => "Network Adapter".to_owned(),
        name => name.to_owned(),
    };
    if !nic.mac_address.is_empty() {
        title += "  \u{b7}  ";
        title += &mac(&nic.mac_address);
    }
    if nic.dynamic_mac {
        title += " (dynamic)";
    }
    let status = if nic.connected {
        "Connected"
    } else {
        "Disconnected"
    };
    let width = px(62.);
    card(("adapter", index), cx)
        .child(
            value("name", title, Style::Copy)
                .pb_1()
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(line(
            "Switch",
            width,
            dash(&nic.switch_name),
            Style::Copy,
            cx,
        ))
        .child(line(
            "IPv4",
            width,
            dash(&nic.ipv4.join(", ")),
            Style::Mono,
            cx,
        ))
        .child(line(
            "IPv6",
            width,
            dash(&nic.ipv6.join(", ")),
            Style::Mono,
            cx,
        ))
        .child(line("Status", width, status, Style::Copy, cx))
}

fn disk(index: usize, disk: &VirtualDisk, cx: &App) -> impl IntoElement + use<> {
    let path = SharedString::from(disk.path.clone());
    let leaf = disk.path.rsplit(['\\', '/']).next().unwrap_or_default();
    let kind = match disk.kind {
        DiskKind::Hdd => "Hard disk",
        DiskKind::Dvd => "DVD drive",
        DiskKind::Other => "Storage",
    };
    let details: SharedString = match disk.file_size_bytes {
        0 => kind.into(),
        bytes => format!("{kind}  \u{b7}  {}", file_size(bytes)).into(),
    };
    card(("disk", index), cx)
        .gap(px(2.))
        .child(value("name", leaf.to_owned(), Style::Copy).font_weight(FontWeight::SEMIBOLD))
        .child(value("path", path, Style::Mono))
        .child(
            div()
                .line_height(LINE)
                .text_color(theme::palette(cx).text_secondary)
                .child(details),
        )
}

fn performance(vms: &Arc<Vec<VirtualMachine>>, index: Option<usize>, cx: &App) -> Div {
    let p = *theme::palette(cx);
    let vm = index.map(|i| &vms[i]);
    let title = |name: &'static str, value: SharedString| {
        h_flex()
            .justify_between()
            .child(div().text_color(p.text_secondary).child(name))
            .child(value)
    };
    let peak = vm
        .and_then(|vm| vm.memory_history_mb.iter().max().copied())
        .unwrap_or_default();
    let demand = vm
        .filter(|vm| vm.is_running())
        .map_or("-".into(), |vm| memory(vm.memory_demand_mb));
    v_flex()
        .gap_1()
        .child(title("CPU", vm.map_or("-".into(), cpu_load)))
        .child(chart(vms, index, 100., p.running, cx, |vm, i| {
            vm.cpu_history_pct.get(i).map(|&v| f32::from(v))
        }))
        .child(title("Memory", demand).pt_1())
        .child(chart(
            vms,
            index,
            peak.max(1) as f32,
            rgb(MEMORY_BLUE).into(),
            cx,
            |vm, i| vm.memory_history_mb.get(i).map(|&v| v as f32),
        ))
}

/// A line over a light fill. `sample` returns the values in order, then `None`.
fn chart(
    vms: &Arc<Vec<VirtualMachine>>,
    index: Option<usize>,
    max: f32,
    color: Hsla,
    cx: &App,
    sample: fn(&VirtualMachine, usize) -> Option<f32>,
) -> impl IntoElement + use<> {
    let vms = vms.clone();
    let paint = move |bounds: Bounds<Pixels>, (): (), window: &mut Window, _: &mut App| {
        let Some(vm) = index.map(|i| &vms[i]) else {
            return;
        };
        let samples = || (0..).map_while(|i| sample(vm, i));
        let count = samples().count();
        if count < 2 {
            return;
        }
        // Keeps the line off the edges.
        let (top, height) = (bounds.top() + px(1.), bounds.size.height - px(2.));
        let step = bounds.size.width / (count - 1) as f32;
        let mut fill = PathBuilder::fill();
        let mut stroke = PathBuilder::stroke(px(1.5));
        fill.move_to(bounds.bottom_left());
        for (i, value) in samples().enumerate() {
            let at = point(
                bounds.left() + step * i as f32,
                top + height * (1. - (value / max).min(1.)),
            );
            fill.line_to(at);
            if i == 0 {
                stroke.move_to(at);
            } else {
                stroke.line_to(at);
            }
        }
        fill.line_to(bounds.bottom_right());
        fill.close();
        if let Ok(path) = fill.build() {
            window.paint_path(path, color.opacity(0.2));
        }
        if let Ok(path) = stroke.build() {
            window.paint_path(path, color);
        }
    };
    div()
        .h(px(40.))
        .w_full()
        .rounded(px(2.))
        .bg(theme::palette(cx).hover)
        .child(canvas(|_, _, _| (), paint).size_full())
}

fn state_label(state: VmState) -> &'static str {
    match state {
        VmState::Running => "Running",
        VmState::Off => "Off",
        VmState::Stopping => "Stopping",
        VmState::Saved => "Saved",
        VmState::Paused => "Paused",
        VmState::Starting => "Starting",
        VmState::Reset => "Resetting",
        VmState::Saving => "Saving",
        VmState::Pausing => "Pausing",
        VmState::Resuming => "Resuming",
        VmState::FastSaving => "Saving (fast)",
        VmState::FastSaved => "Saved (fast)",
        VmState::Hibernated => "Hibernated",
        VmState::Unknown | VmState::Other => "Unknown",
    }
}

fn cpu_load(vm: &VirtualMachine) -> SharedString {
    if vm.is_running() {
        format!("{}%", vm.processor_load_pct).into()
    } else {
        "-".into()
    }
}

fn memory(mb: u64) -> SharedString {
    match mb {
        0 => "-".into(),
        1..1024 => format!("{mb} MB").into(),
        // Two decimals tell demand from assigned memory.
        _ => format!("{:.2} GB", mb as f64 / 1024.).into(),
    }
}

fn uptime(ms: u64) -> SharedString {
    if ms == 0 {
        return "-".into();
    }
    let seconds = ms / 1000;
    let (d, h, m, s) = (
        seconds / 86400,
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
    );
    match (d, h) {
        (0, 0) => format!("{m}m {s}s"),
        (0, _) => format!("{h}h {m}m {s}s"),
        _ => format!("{d}d {h}h {m}m"),
    }
    .into()
}

fn file_size(bytes: u64) -> String {
    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;
    match bytes {
        GB.. => format!("{:.2} GB", bytes as f64 / GB as f64),
        MB.. => format!("{:.1} MB", bytes as f64 / MB as f64),
        _ => format!("{} KB", bytes / 1024),
    }
}

fn mac(raw: &str) -> String {
    if raw.len() != 12 || !raw.is_ascii() {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(17);
    for i in (0..12).step_by(2) {
        if i > 0 {
            out.push(':');
        }
        out += &raw[i..i + 2];
    }
    out
}

fn local_time(at: SystemTime) -> Option<String> {
    /// Seconds from 1601, where Windows starts counting.
    const EPOCH: Duration = Duration::from_secs(11_644_473_600);
    let ticks = (at.duration_since(UNIX_EPOCH).ok()? + EPOCH).as_nanos() / 100;
    let ticks = u64::try_from(ticks).ok()?;
    let file_time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        FileTimeToSystemTime(&file_time, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTimeEx(None, &utc, &mut local).ok()?;
    }
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    ))
}

impl Render for Flyout {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let vms = self.vms.clone();
        let index = self.index(&vms);
        let vm = index.map(|i| &vms[i]);
        let (name, state): (SharedString, SharedString) = match vm {
            Some(vm) => (
                vm_name(vm).to_owned().into(),
                match vm.status_text.as_str() {
                    "" => state_label(vm.state).into(),
                    status => status.to_owned().into(),
                },
            ),
            None if self.vm.is_none() => Default::default(),
            None if self.ready => ("(VM not found)".into(), Default::default()),
            None => match app::vms(cx).connect_status().message() {
                reason if reason.is_empty() => ("Loading...".into(), Default::default()),
                reason => ("(VM not found)".into(), reason.into()),
            },
        };

        let mut content = Vec::with_capacity(20 + self.snapshots.len());
        if !name.is_empty() {
            content.push(
                div()
                    .flex_shrink_0()
                    .px_1()
                    .truncate()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name)
                    .into_any_element(),
            );
        }
        if !state.is_empty() {
            content.push(
                div()
                    .flex_shrink_0()
                    .px_1()
                    .text_color(theme::palette(cx).text_secondary)
                    .child(state)
                    .into_any_element(),
            );
        }

        self.section(Section::Properties, &mut content, cx, |cx| {
            properties(vm, cx)
        });
        self.section(Section::Memory, &mut content, cx, |cx| {
            memory_details(vm, cx)
        });
        if let Some(vm) = vm {
            let has_network = !(vm.kvp_fqdn.is_empty()
                && vm.guest_ipv4.is_empty()
                && vm.guest_ipv6.is_empty()
                && vm.kvp_integration_services_version.is_empty());
            if has_network {
                self.section(Section::Network, &mut content, cx, |cx| network(vm, cx));
            }
            if !vm.disks.is_empty() {
                self.section(Section::Storage, &mut content, cx, |cx| {
                    let disks = vm.disks.iter().enumerate();
                    v_flex()
                        .gap_1p5()
                        .children(disks.map(|(i, d)| disk(i, d, cx)))
                });
            }
            if !vm.notes.is_empty() {
                self.section(Section::Notes, &mut content, cx, |_| {
                    v_flex().child(value("notes", vm.notes.replace('\r', ""), Style::Copy))
                });
            }
        }
        self.section(Section::Performance, &mut content, cx, |cx| {
            performance(&vms, index, cx)
        });

        let snapshots_open = self.open[Section::Snapshots as usize];
        let header = group_header(Section::Snapshots.title(), snapshots_open, cx).on_click(
            cx.listener(|this, _, _, cx| {
                this.open[Section::Snapshots as usize] ^= true;
                cx.notify();
            }),
        );
        let mut rows = Vec::with_capacity(self.snapshots.len() + 1);
        if snapshots_open {
            // Not in a body of their own: the arrow keys scroll to children of the panel.
            if let Some(vm) = vm.filter(|_| !self.snapshots.is_empty()) {
                for item in &self.snapshots {
                    rows.push(self.render_snapshot(&vm.guid, item, cx));
                }
            } else {
                rows.push(
                    div()
                        .flex_shrink_0()
                        .px_2()
                        .py_1()
                        .text_color(theme::palette(cx).text_secondary)
                        .child("No snapshots.")
                        .into_any_element(),
                );
            }
            rows.push(self.render_take(vm, cx));
        }
        self.first_snapshot = push_group(&mut content, header, rows, cx);

        // Tab only stops where the arrow keys do something.
        let can_focus = snapshots_open && !self.snapshots.is_empty();
        let focus = self.focus.clone().tab_stop(can_focus);
        let ring = cx.theme().ring;
        div()
            .relative()
            .size_full()
            .child(
                v_flex()
                    .id("flyout")
                    .track_focus(&focus)
                    .on_key_down(cx.listener(Self::on_key))
                    .size_full()
                    .track_scroll(&self.scroll)
                    .overflow_y_scroll()
                    .p_1()
                    .border_1()
                    .border_color(transparent_black())
                    .focus_visible(move |d| d.border_color(ring))
                    .children(content),
            )
            .vertical_scrollbar(&self.scroll)
    }
}
