//! This machine's home page: recent sessions, every VM, and saved remote hosts.

use std::sync::LazyLock;

use gpui_kit::{
    component::{
        InteractiveElementExt as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputEvent, InputState},
        scroll::ScrollableElement as _,
        spinner::Spinner,
        v_flex,
    },
    prelude::*,
    *,
};
use hyprv_core::{
    model::{VirtualMachine, VmState},
    settings::{RecentKind, RemoteHost},
    vm::ConnectStatus,
};

use crate::{
    app, menus,
    theme::{self, BODY},
    ui::{ROW, glyph, glyph_label, icons, row, section_title, vm_dot, vm_name},
    workspace,
};

const SEARCH: char = '\u{E721}';
const WARNING: char = '\u{E7BA}';
const SORTED_UP: char = '\u{E70E}';
const SORTED_DOWN: char = '\u{E70D}';

const NAME_MIN: Pixels = px(180.);
const STATUS: Pixels = px(100.);
const CPU: Pixels = px(60.);
const MEMORY: Pixels = px(100.);
const UPTIME: Pixels = px(100.);
const ADDRESS: Pixels = px(320.);
/// Narrower than this, the VM table scrolls sideways.
const TABLE_MIN: Pixels = px(560.);

/// The tab title.
pub fn host_name() -> SharedString {
    static NAME: LazyLock<SharedString> = LazyLock::new(|| {
        std::env::var("COMPUTERNAME")
            .ok()
            .filter(|name| !name.is_empty())
            .map_or("Local host".into(), Into::into)
    });
    NAME.clone()
}

/// The search field in the top right corner of a page.
pub fn search_field(state: &Entity<InputState>, label: &'static str, cx: &App) -> Div {
    h_flex().flex_shrink_0().justify_end().child(
        h_flex()
            .w(px(220.))
            .h(ROW)
            .pl_2p5()
            .rounded_full()
            .border_1()
            .border_color(component::ActiveTheme::theme(cx).input)
            .child(glyph(SEARCH, px(11.)).text_color(theme::palette(cx).text_tertiary))
            .child(
                Input::new(state)
                    .small()
                    .appearance(false)
                    .cleanable(true)
                    .aria_label(label)
                    .text_size(BODY),
            ),
    )
}

/// One row is selected across both tables.
#[derive(PartialEq)]
enum Selection {
    Vm(String),
    Host(String),
}

#[derive(Clone, Copy, PartialEq)]
enum VmColumn {
    Name,
    Status,
    Cpu,
    Memory,
    Uptime,
}

#[derive(Clone, Copy, PartialEq)]
enum HostColumn {
    Name,
    Address,
}

#[derive(Clone, Copy)]
struct Sort<C> {
    by: C,
    descending: bool,
}

impl<C: PartialEq> Sort<C> {
    fn ascending(by: C) -> Self {
        Self {
            by,
            descending: false,
        }
    }

    /// A click on a header: flips the current column, or starts a new one ascending.
    fn click(&mut self, column: C) {
        self.descending = self.by == column && !self.descending;
        self.by = column;
    }
}

pub struct Welcome {
    filter: Entity<InputState>,
    /// The window `filter` works in.
    window: WindowId,
    selected: Option<Selection>,
    vm_sort: Sort<VmColumn>,
    host_sort: Sort<HostColumn>,
    retrying: bool,
    focus: FocusHandle,
    scroll: ScrollHandle,
    table_scroll: ScrollHandle,
    _filter: Subscription,
    _feeds: [Subscription; 2],
}

impl Welcome {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx));
        Self {
            _filter: Self::watch_filter(&filter, cx),
            filter,
            window: window.window_handle().window_id(),
            selected: None,
            vm_sort: Sort::ascending(VmColumn::Name),
            host_sort: Sort::ascending(HostColumn::Name),
            retrying: false,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            table_scroll: ScrollHandle::new(),
            _feeds: [
                cx.observe(&app::vm_feed(cx), |_, _, cx| cx.notify()),
                cx.observe(&app::settings_feed(cx), |_, _, cx| cx.notify()),
            ],
        }
    }

    pub fn selected_guid(&self) -> Option<String> {
        match &self.selected {
            Some(Selection::Vm(guid)) => Some(guid.clone()),
            _ => None,
        }
    }

    /// The tab was brought to the front.
    pub fn on_activated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn watch_filter(filter: &Entity<InputState>, cx: &mut Context<Self>) -> Subscription {
        cx.subscribe(filter, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
    }

    /// An input listens to the window it was made in, so a page that moved needs a new one.
    fn follow_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = window.window_handle().window_id();
        if self.window != id {
            self.window = id;
            let text = self.filter.read(cx).value();
            self.filter = cx.new(|cx| InputState::new(window, cx).default_value(text));
            self._filter = Self::watch_filter(&self.filter, cx);
        }
    }

    fn select_vm(&mut self, guid: String, window: &Window, cx: &mut Context<Self>) {
        workspace::select_vm(Some(guid.clone()), window, cx);
        self.selected = Some(Selection::Vm(guid));
        cx.notify();
    }

    fn open_vm(guid: &str, window: &Window, cx: &mut Context<Self>) {
        workspace::open_vm(guid, window, cx);
        workspace::leave_welcome(cx.entity_id(), window, cx);
    }

    fn open_host(address: &str, window: &Window, cx: &mut Context<Self>) {
        workspace::open_remote(address, window, cx);
        workspace::leave_welcome(cx.entity_id(), window, cx);
    }

    /// The VMs that pass the filter, in table order.
    fn visible<'a>(&self, vms: &'a [VirtualMachine], cx: &App) -> Vec<&'a VirtualMachine> {
        let filter = self.filter.read(cx).value().to_lowercase();
        let mut visible: Vec<_> = vms
            .iter()
            .filter(|vm| filter.is_empty() || vm.element_name.to_lowercase().contains(&filter))
            .collect();
        let by = self.vm_sort.by;
        visible.sort_by_cached_key(|vm| {
            let (number, text) = match by {
                VmColumn::Name => (0, String::new()),
                VmColumn::Status => (0, status(vm).to_lowercase()),
                VmColumn::Cpu => (vm.processor_load_pct.into(), String::new()),
                VmColumn::Memory => (vm.memory_assigned_mb, String::new()),
                VmColumn::Uptime => (vm.uptime_ms, String::new()),
            };
            (number, text, vm.element_name.to_lowercase())
        });
        if self.vm_sort.descending {
            visible.reverse();
        }
        visible
    }

    fn hosts(&self, cx: &App) -> Vec<RemoteHost> {
        let mut hosts = app::settings(cx).remote_hosts();
        let by = self.host_sort.by;
        hosts.sort_by_cached_key(|host| match by {
            HostColumn::Name => host_title(host).to_lowercase(),
            HostColumn::Address => host.address.to_lowercase(),
        });
        if self.host_sort.descending {
            hosts.reverse();
        }
        hosts
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // The search field and the buttons use these keys themselves.
        if !self.focus.is_focused(window) || event.keystroke.modifiers.modified() {
            return;
        }
        let vms = app::vms(cx).all();
        let visible = self.visible(&vms, cx);
        let current = match &self.selected {
            Some(Selection::Vm(guid)) => visible.iter().position(|vm| vm.guid == *guid),
            _ => None,
        };
        let next = match event.keystroke.key.as_str() {
            "down" => current.map_or(0, |at| (at + 1).min(visible.len().saturating_sub(1))),
            "up" => current.map_or(0, |at| at.saturating_sub(1)),
            "enter" => {
                if let Some(at) = current {
                    Self::open_vm(&visible[at].guid, window, cx);
                    cx.stop_propagation();
                }
                return;
            }
            "escape" => {
                self.selected = None;
                self.filter
                    .update(cx, |filter, cx| filter.set_value("", window, cx));
                workspace::select_vm(None, window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            _ => return,
        };
        if let Some(vm) = visible.get(next) {
            self.select_vm(vm.guid.clone(), window, cx);
            cx.stop_propagation();
        }
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        self.retrying = true;
        cx.notify();
        let vms = app::vms(cx).clone();
        let attempt = cx.background_spawn(async move { vms.retry_connect() });
        cx.spawn(async move |this, cx| {
            attempt.await;
            _ = this.update(cx, |this, cx| {
                this.retrying = false;
                // Every page shows this state, not only this one.
                app::vm_feed(cx).update(cx, |_, cx| cx.notify());
            });
        })
        .detach();
    }

    fn render_recents(&self, vms: &[VirtualMachine], cx: &mut Context<Self>) -> Option<Div> {
        let settings = app::settings(cx).clone();
        let mut pills = Vec::new();
        for recent in settings.recents() {
            let key = recent.guid;
            let (mark, name, remote) = match recent.kind {
                RecentKind::Vm => {
                    let Some(vm) = vms.iter().find(|vm| vm.guid.eq_ignore_ascii_case(&key)) else {
                        continue;
                    };
                    (vm_dot(vm, cx), vm_name(vm).to_owned(), false)
                }
                RecentKind::Remote => {
                    let Some(host) = settings.find_remote_host(&key) else {
                        continue;
                    };
                    let mark = glyph(icons::REMOTE, px(11.)).into_any_element();
                    (mark, host_title(&host).to_owned(), true)
                }
            };
            pills.push(self.render_pill(key, mark, name, remote, cx));
        }
        (!pills.is_empty()).then(|| {
            v_flex()
                .flex_shrink_0()
                .child(section_title("RECENT", cx))
                .child(
                    h_flex()
                        .id("recents")
                        .px_2()
                        .gap_1p5()
                        .overflow_x_scroll()
                        .lock_scroll_axis()
                        .children(pills),
                )
        })
    }

    fn render_pill(
        &self,
        key: String,
        mark: AnyElement,
        name: String,
        remote: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = *theme::palette(cx);
        let menu_key = key.clone();
        h_flex()
            .id(SharedString::from(format!("recent-{key}")))
            .flex_shrink_0()
            .h(px(24.))
            .max_w(px(240.))
            .pl_2()
            .pr_2p5()
            .gap_1p5()
            .rounded_full()
            .border_1()
            .border_color(p.divider)
            .bg(p.hover)
            .hover(move |d| d.bg(p.selected))
            .child(mark)
            .child(div().min_w_0().truncate().child(name))
            .on_click(cx.listener(move |_, _, window, cx| {
                if remote {
                    Self::open_host(&key, window, cx);
                } else {
                    Self::open_vm(&key, window, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Right,
                move |event: &MouseUpEvent, window: &mut Window, cx: &mut App| {
                    let menu = if remote {
                        menus::remote_menu(&menu_key, cx)
                    } else {
                        menus::vm_menu(&menu_key, cx)
                    };
                    menu.show(event.position, window, cx);
                },
            )
    }

    fn render_vms(&mut self, vms: &[VirtualMachine], cx: &mut Context<Self>) -> AnyElement {
        let manager = app::vms(cx).clone();
        let status = manager.connect_status();
        if status != ConnectStatus::Ok {
            return self.render_failure(status.message(), cx);
        }
        let p = *theme::palette(cx);
        if !manager.has_polled() {
            return v_flex()
                .items_center()
                .gap_3()
                .pt_6()
                .pb_3()
                .child(Spinner::new().with_size(px(36.)))
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(p.text_secondary)
                        .child("Loading VMs..."),
                )
                .into_any_element();
        }
        let visible = self.visible(vms, cx);
        if let Some(Selection::Vm(guid)) = &self.selected
            && !visible.iter().any(|vm| vm.guid == *guid)
        {
            self.selected = None;
        }
        if visible.is_empty() {
            let filtered = !self.filter.read(cx).value().is_empty();
            return hint(
                if filtered {
                    "No VMs match your filter."
                } else {
                    "No virtual machines on this PC yet. Use New VM to create one."
                },
                cx,
            )
            .into_any_element();
        }
        let sort = self.vm_sort;
        let title = |label, column, right, cx: &mut Context<Self>| {
            header(
                label,
                (sort.by == column).then_some(sort.descending),
                right,
                cx,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.vm_sort.click(column);
                cx.notify();
            }))
        };
        let titles = header_row(cx)
            .child(div().w(px(14.)).flex_shrink_0())
            .child(
                title("Name", VmColumn::Name, false, cx)
                    .flex_1()
                    .min_w(NAME_MIN),
            )
            .child(title("Status", VmColumn::Status, false, cx).w(STATUS))
            .child(title("CPU", VmColumn::Cpu, true, cx).w(CPU))
            .child(title("Memory", VmColumn::Memory, true, cx).w(MEMORY))
            .child(
                title("Uptime", VmColumn::Uptime, false, cx)
                    .pl_2()
                    .w(UPTIME),
            );
        let rows: Vec<_> = visible.iter().map(|vm| self.render_vm(vm, cx)).collect();
        div()
            .relative()
            .child(
                div()
                    .id("vm-table")
                    .w_full()
                    .overflow_x_scroll()
                    .lock_scroll_axis()
                    .track_scroll(&self.table_scroll)
                    .child(
                        v_flex()
                            .w_full()
                            .min_w(TABLE_MIN)
                            .child(titles)
                            .children(rows),
                    ),
            )
            .horizontal_scrollbar(&self.table_scroll)
            .into_any_element()
    }

    fn render_vm(&self, vm: &VirtualMachine, cx: &mut Context<Self>) -> AnyElement {
        let p = *theme::palette(cx);
        let selected = matches!(&self.selected, Some(Selection::Vm(guid)) if *guid == vm.guid);
        let cell = |width: Pixels, text: SharedString| {
            div()
                .w(width)
                .flex_shrink_0()
                .pr_2()
                .truncate()
                .text_color(p.text_secondary)
                .child(text)
        };
        let (clicked, right_clicked) = (vm.guid.clone(), vm.guid.clone());
        row(SharedString::from(vm.guid.clone()), selected, cx)
            .gap_0()
            .child(div().w(px(14.)).flex_shrink_0().child(vm_dot(vm, cx)))
            .child(
                div()
                    .flex_1()
                    .min_w(NAME_MIN)
                    .pr_2()
                    .truncate()
                    .child(vm_name(vm).to_owned()),
            )
            .child(cell(STATUS, status(vm).to_owned().into()))
            .child(cell(CPU, cpu(vm)).text_right())
            .child(cell(MEMORY, memory(vm.memory_assigned_mb)).text_right())
            .child(cell(UPTIME, uptime(vm.uptime_ms)).pl_2())
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.click_count() == 2 {
                    Self::open_vm(&clicked, window, cx);
                } else {
                    this.select_vm(clicked.clone(), window, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Right,
                move |event: &MouseUpEvent, window: &mut Window, cx: &mut App| {
                    menus::vm_menu(&right_clicked, cx).show(event.position, window, cx)
                },
            )
            .into_any_element()
    }

    fn render_failure(&self, message: String, cx: &mut Context<Self>) -> AnyElement {
        let p = *theme::palette(cx);
        v_flex()
            .items_center()
            .gap_3()
            .pt_6()
            .pb_3()
            .child(glyph(WARNING, px(28.)).text_color(p.transition))
            .child(
                div()
                    .max_w(px(440.))
                    .text_size(px(13.))
                    .text_center()
                    .text_color(p.text_secondary)
                    .child(message),
            )
            .child(
                Button::new("retry")
                    .small()
                    .label("Retry")
                    .loading(self.retrying)
                    .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
            )
            .into_any_element()
    }

    fn render_hosts(&self, cx: &mut Context<Self>) -> Div {
        let hosts = self.hosts(cx);
        if hosts.is_empty() {
            return hint(
                "No saved hosts yet. Add a machine to connect to it over RDP.",
                cx,
            );
        }
        let sort = self.host_sort;
        let title = |label, column, right, cx: &mut Context<Self>| {
            header(
                label,
                (sort.by == column).then_some(sort.descending),
                right,
                cx,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.host_sort.click(column);
                cx.notify();
            }))
        };
        let titles = header_row(cx)
            .child(div().w(px(18.)).flex_shrink_0())
            .child(
                title("Name", HostColumn::Name, false, cx)
                    .flex_1()
                    .min_w(NAME_MIN),
            )
            .child(
                title("Address", HostColumn::Address, true, cx)
                    .flex_shrink(1.)
                    .min_w_0()
                    .w(ADDRESS),
            );
        let rows: Vec<_> = hosts
            .iter()
            .map(|host| self.render_host(host, cx))
            .collect();
        v_flex().child(titles).children(rows)
    }

    fn render_host(&self, host: &RemoteHost, cx: &mut Context<Self>) -> AnyElement {
        let p = *theme::palette(cx);
        let selected = matches!(&self.selected, Some(Selection::Host(a)) if *a == host.address);
        let (clicked, right_clicked) = (host.address.clone(), host.address.clone());
        row(
            SharedString::from(format!("host-{}", host.address)),
            selected,
            cx,
        )
        .gap_0()
        .child(
            div()
                .w(px(18.))
                .flex_shrink_0()
                .child(glyph(icons::REMOTE, px(12.))),
        )
        .child(
            div()
                .flex_1()
                .min_w(NAME_MIN)
                .pr_2()
                .truncate()
                .child(host_title(host).to_owned()),
        )
        .child(
            div()
                .w(ADDRESS)
                .min_w_0()
                .pr_2()
                .truncate()
                .text_right()
                .text_color(p.text_secondary)
                .child(host.address.clone()),
        )
        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
            if event.click_count() == 2 {
                Self::open_host(&clicked, window, cx);
            } else {
                this.selected = Some(Selection::Host(clicked.clone()));
                cx.notify();
            }
        }))
        .on_mouse_up(
            MouseButton::Right,
            move |event: &MouseUpEvent, window: &mut Window, cx: &mut App| {
                menus::remote_menu(&right_clicked, cx).show(event.position, window, cx)
            },
        )
        .into_any_element()
    }
}

/// A section's title with its create button at the far end.
fn section_header(title: &'static str, action: Button, cx: &App) -> Div {
    h_flex()
        .justify_between()
        .child(section_title(title, cx))
        .child(action.ghost().small())
}

fn header_row(cx: &App) -> Div {
    h_flex()
        .px_2()
        .pb(px(2.))
        .mb(px(2.))
        .border_b_1()
        .border_color(theme::palette(cx).divider)
}

/// A column title. `sorted` tells whether the table is sorted by it, descending or not.
fn header(label: &'static str, sorted: Option<bool>, right: bool, cx: &App) -> Stateful<Div> {
    let p = *theme::palette(cx);
    h_flex()
        .id(label)
        .flex_shrink_0()
        .py(px(3.))
        .pr_2()
        .gap(px(3.))
        .when(right, |d| d.justify_end())
        .text_size(px(11.))
        .text_color(p.text_secondary)
        .child(label)
        .children(
            sorted
                .map(|descending| glyph(if descending { SORTED_DOWN } else { SORTED_UP }, px(9.))),
        )
}

fn hint(text: &'static str, cx: &App) -> Div {
    div()
        .px_2()
        .pt_1()
        .text_color(theme::palette(cx).text_tertiary)
        .child(text)
}

fn host_title(host: &RemoteHost) -> &str {
    if host.name.is_empty() {
        &host.address
    } else {
        &host.name
    }
}

/// Hyper-V's job text while there is a job, else the state.
fn status(vm: &VirtualMachine) -> &str {
    if !vm.status_text.is_empty() {
        return &vm.status_text;
    }
    match vm.state {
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

fn cpu(vm: &VirtualMachine) -> SharedString {
    if vm.is_running() {
        format!("{}%", vm.processor_load_pct).into()
    } else {
        "-".into()
    }
}

fn memory(mb: u64) -> SharedString {
    match mb {
        0 => "-".into(),
        1024.. => format!("{:.2} GB", mb as f64 / 1024.).into(),
        _ => format!("{mb} MB").into(),
    }
}

fn uptime(ms: u64) -> SharedString {
    if ms == 0 {
        return "-".into();
    }
    let seconds = ms / 1000;
    let (days, hours, minutes) = (seconds / 86400, seconds / 3600 % 24, seconds / 60 % 60);
    if days > 0 {
        format!("{days}d {hours}h").into()
    } else if hours > 0 {
        format!("{hours}h {minutes}m").into()
    } else {
        format!("{minutes}m {}s", seconds % 60).into()
    }
}

impl Render for Welcome {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.follow_window(window, cx);
        let vms = app::vms(cx).all();
        let recents = self.render_recents(&vms, cx);
        let vm_table = self.render_vms(&vms, cx);
        let host_table = self.render_hosts(cx);
        let new_vm = Button::new("new-vm")
            .child(glyph_label(icons::ADD, "New VM"))
            .accessibility_label("New VM")
            .tooltip("Create a new virtual machine")
            .on_click(|_, window, cx| workspace::open_new_vm(window, cx));
        let add_host = Button::new("add-host")
            .child(glyph_label(icons::ADD, "Add remote host"))
            .accessibility_label("Add remote host")
            .on_click(|_, window, cx| workspace::open_remote_dialog(None, window, cx));
        div()
            .relative()
            .size_full()
            .child(
                v_flex()
                    .id("welcome")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::on_key))
                    .size_full()
                    .overflow_y_scroll()
                    .lock_scroll_axis()
                    .track_scroll(&self.scroll)
                    .p_3()
                    .gap_2()
                    .child(search_field(&self.filter, "Filter VMs", cx))
                    .children(recents)
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .child(section_header("ALL VMs", new_vm, cx))
                            .child(vm_table),
                    )
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .child(section_header("REMOTE HOSTS", add_host, cx))
                            .child(host_table),
                    ),
            )
            .vertical_scrollbar(&self.scroll)
    }
}
