//! The left panel: every VM and saved remote host.

use std::sync::Arc;

use gpui_kit::{
    component::{ActiveTheme as _, scroll::ScrollableElement as _, v_flex},
    prelude::*,
    *,
};
use hyprv_core::{
    model::VirtualMachine,
    settings::RemoteHost,
    vm::{ConnectStatus, VmManager},
};

use crate::{
    app, menus, theme,
    ui::{glyph, icons, row, text_tooltip, vm_description, vm_dot, vm_label},
    workspace,
};

/// A row, by VM GUID or host address.
#[derive(Clone)]
enum Entry {
    Vm(SharedString),
    Host(SharedString),
}

impl Entry {
    fn key(&self) -> &SharedString {
        match self {
            Self::Vm(key) | Self::Host(key) => key,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
            && self.key().eq_ignore_ascii_case(other.key())
    }

    fn open(&self, window: &Window, cx: &mut App) {
        match self {
            Self::Vm(guid) => workspace::open_vm(guid, window, cx),
            Self::Host(address) => workspace::open_remote(address, window, cx),
        }
    }

    fn menu(&self, cx: &App) -> menus::Menu {
        match self {
            Self::Vm(guid) => menus::vm_menu(guid, cx),
            Self::Host(address) => menus::remote_menu(address),
        }
    }
}

pub struct Rail {
    vms: Arc<Vec<VirtualMachine>>,
    /// Takes the place of an empty VM list.
    notice: SharedString,
    hosts: Vec<RemoteHost>,
    /// One selection for both groups.
    selected: Option<Entry>,
    vms_open: bool,
    hosts_open: bool,
    /// The rows as last drawn, each with its position in the scrolled content.
    entries: Vec<(Entry, usize)>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _subscriptions: [Subscription; 2],
}

impl Rail {
    pub fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let vms = app::vms(cx).all();
        Self {
            notice: notice(app::vms(cx), &vms),
            vms,
            hosts: app::settings(cx).remote_hosts(),
            selected: None,
            vms_open: true,
            hosts_open: true,
            entries: Vec::new(),
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle().tab_stop(true),
            _subscriptions: [
                cx.observe(&app::vm_feed(cx), |this, _, cx| this.refresh_vms(cx)),
                cx.observe(&app::settings_feed(cx), |this, _, cx| {
                    let hosts = app::settings(cx).remote_hosts();
                    if this.hosts != hosts {
                        this.hosts = hosts;
                        cx.notify();
                    }
                }),
            ],
        }
    }

    /// Highlights the active tab's VM. A tab without one leaves a selected host alone.
    pub fn set_active(&mut self, vm: Option<String>, cx: &mut Context<Self>) {
        match vm {
            Some(guid) => self.selected = Some(Entry::Vm(guid.into())),
            None if matches!(self.selected, Some(Entry::Vm(_))) => self.selected = None,
            None => return,
        }
        cx.notify();
    }

    fn refresh_vms(&mut self, cx: &mut Context<Self>) {
        let vms = app::vms(cx).all();
        let notice = notice(app::vms(cx), &vms);
        let changed = self.notice != notice
            || self.vms.len() != vms.len()
            || self
                .vms
                .iter()
                .zip(vms.iter())
                .any(|(a, b)| !same_row(a, b));
        self.vms = vms;
        self.notice = notice;
        if changed {
            cx.notify();
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A focused group header handles its own keys.
        if !self.focus.is_focused(window) {
            return;
        }
        let at = self
            .selected
            .as_ref()
            .and_then(|s| self.entries.iter().position(|(entry, _)| entry.matches(s)));
        let Some(key) = ListKey::read(event, at, self.entries.len()) else {
            return;
        };
        cx.stop_propagation();
        let (ListKey::Select(i) | ListKey::Open(i) | ListKey::Menu(i)) = key;
        let (entry, child) = self.entries[i].clone();
        match key {
            ListKey::Select(_) => {
                self.scroll.scroll_to_item(child);
                self.selected = Some(entry);
                cx.notify();
            }
            ListKey::Open(_) => entry.open(window, cx),
            ListKey::Menu(_) => entry
                .menu(cx)
                .show(below_item(&self.scroll, child), window, cx),
        }
    }

    fn render_entry(
        &self,
        entry: Entry,
        icon: AnyElement,
        label: SharedString,
        tooltip: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.selected.as_ref().is_some_and(|s| s.matches(&entry));
        let right_clicked = entry.clone();
        row(entry.key().clone(), selected, cx)
            .role(Role::ListBoxOption)
            .aria_label(label.clone())
            .aria_selected(selected)
            .child(icon)
            .child(div().flex_1().min_w_0().truncate().child(label))
            .tooltip(text_tooltip(tooltip))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.selected = Some(entry.clone());
                cx.notify();
                if event.click_count() == 2 {
                    entry.open(window, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Right,
                move |event: &MouseUpEvent, window: &mut Window, cx: &mut App| {
                    right_clicked.menu(cx).show(event.position, window, cx)
                },
            )
            .into_any_element()
    }
}

/// What to say when there are no VMs to list.
fn notice(manager: &VmManager, vms: &[VirtualMachine]) -> SharedString {
    if !vms.is_empty() {
        return SharedString::default();
    }
    match manager.connect_status() {
        ConnectStatus::Ok if manager.has_polled() => "No virtual machines".into(),
        ConnectStatus::Ok => "Loading...".into(),
        status => status.message().into(),
    }
}

/// Whether two states of the list draw the same row.
fn same_row(a: &VirtualMachine, b: &VirtualMachine) -> bool {
    a.guid == b.guid
        && a.element_name == b.element_name
        && a.state == b.state
        && a.pending_state_change == b.pending_state_change
        && a.pending_job_label == b.pending_job_label
        && a.status_text == b.status_text
}

/// What a key does to a list of rows with one selection.
#[derive(Clone, Copy)]
pub enum ListKey {
    Select(usize),
    Open(usize),
    Menu(usize),
}

impl ListKey {
    /// `at` is the selected row of `len`.
    pub fn read(event: &KeyDownEvent, at: Option<usize>, len: usize) -> Option<Self> {
        let last = len.checked_sub(1)?;
        let key = &event.keystroke;
        if key.modifiers.shift && key.key == "f10" {
            return at.map(Self::Menu);
        }
        if key.modifiers.modified() {
            return None;
        }
        match key.key.as_str() {
            "up" => Some(Self::Select(at.map_or(last, |i| i.saturating_sub(1)))),
            "down" => Some(Self::Select(at.map_or(0, |i| (i + 1).min(last)))),
            "home" => Some(Self::Select(0)),
            "end" => Some(Self::Select(last)),
            "enter" => at.map(Self::Open),
            "menu" => at.map(Self::Menu),
            _ => None,
        }
    }
}

/// The window position under a child of a scrolled element.
pub fn below_item(scroll: &ScrollHandle, child: usize) -> Point<Pixels> {
    scroll
        .bounds_for_item(child)
        .unwrap_or_default()
        .bottom_left()
        + scroll.offset()
}

/// The header of a side panel group, which shows or hides the group on click.
pub fn group_header(title: &'static str, open: bool, cx: &App) -> Stateful<Div> {
    let ring = cx.theme().ring;
    row(title, false, cx)
        .tab_index(0)
        .role(Role::Button)
        .aria_label(title)
        .aria_expanded(open)
        .border_1()
        .border_color(transparent_black())
        .focus_visible(move |d| d.border_color(ring))
        // Lines the title up with the rows below.
        .px(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(div().flex_1().min_w_0().truncate().child(title))
        .child(glyph(if open { '\u{E70E}' } else { '\u{E70D}' }, px(8.)))
}

/// Adds a boxed group to a side panel. The header and every element of `body` become
/// children of the panel, in that order, so that it can scroll to each of them. Returns the
/// child index of the first body element.
pub fn push_group(
    content: &mut Vec<AnyElement>,
    header: Stateful<Div>,
    body: Vec<AnyElement>,
    cx: &App,
) -> usize {
    let p = *theme::palette(cx);
    let radius = px(4.);
    let piece = |fill| {
        div()
            .flex_shrink_0()
            .w_full()
            .bg(fill)
            .border_color(p.group_border)
    };
    content.push(
        piece(p.group_header)
            .mt_1()
            .border_1()
            .rounded_t(radius)
            .when(body.is_empty(), |d| d.rounded_b(radius))
            .child(header)
            .into_any_element(),
    );
    let first = content.len();
    let count = body.len();
    content.extend(body.into_iter().enumerate().map(|(i, element)| {
        piece(p.group)
            .px_1()
            .border_l_1()
            .border_r_1()
            .when(i == 0, |d| d.pt_1())
            .when(i + 1 == count, |d| d.pb_1().border_b_1().rounded_b(radius))
            .child(element)
            .into_any_element()
    }));
    first
}

impl Render for Rail {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let vms = self.vms.clone();
        let mut entries = std::mem::take(&mut self.entries);
        entries.clear();
        let mut content = Vec::with_capacity(vms.len() + self.hosts.len() + 3);

        let header = group_header("Virtual Machines", self.vms_open, cx).on_click(cx.listener(
            |this, _, _, cx| {
                this.vms_open = !this.vms_open;
                cx.notify();
            },
        ));
        let mut rows = Vec::with_capacity(vms.len() + 1);
        let first = content.len() + 1;
        if self.vms_open {
            if !self.notice.is_empty() {
                rows.push(
                    div()
                        .px_2()
                        .py_1()
                        .text_color(theme::palette(cx).text_secondary)
                        .child(self.notice.clone())
                        .into_any_element(),
                );
            }
            for vm in vms.iter() {
                let entry = Entry::Vm(vm.guid.clone().into());
                entries.push((entry.clone(), first + rows.len()));
                rows.push(self.render_entry(
                    entry,
                    vm_dot(vm, cx),
                    vm_label(vm),
                    vm_description(vm),
                    cx,
                ));
            }
        }

        push_group(&mut content, header, rows, cx);

        if !self.hosts.is_empty() {
            let header = group_header("Remote Hosts", self.hosts_open, cx).on_click(cx.listener(
                |this, _, _, cx| {
                    this.hosts_open = !this.hosts_open;
                    cx.notify();
                },
            ));
            let mut rows = Vec::with_capacity(self.hosts.len());
            let first = content.len() + 1;
            if self.hosts_open {
                for host in &self.hosts {
                    let address = SharedString::from(host.address.clone());
                    let name = if host.name.is_empty() {
                        address.clone()
                    } else {
                        host.name.clone().into()
                    };
                    let entry = Entry::Host(address.clone());
                    entries.push((entry.clone(), first + rows.len()));
                    rows.push(self.render_entry(
                        entry,
                        glyph(icons::REMOTE, px(11.)).into_any_element(),
                        name,
                        address,
                        cx,
                    ));
                }
            }
            push_group(&mut content, header, rows, cx);
        }
        self.entries = entries;

        let ring = cx.theme().ring;
        div()
            .relative()
            .size_full()
            .child(
                v_flex()
                    .id("rail")
                    .track_focus(&self.focus)
                    .role(Role::ListBox)
                    .aria_label("Virtual machines and remote hosts")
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
