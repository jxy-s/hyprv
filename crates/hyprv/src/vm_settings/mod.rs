//! The settings of a VM: a section list, one form per section, and Save.
//!
//! [`form`] holds the values, [`changes`] what differs from Hyper-V's, and
//! [`controls`] binds widgets to values. The other modules draw the sections.

mod changes;
mod compute;
mod controls;
mod form;
mod network;
mod rdp;
mod storage;
mod system;

use std::{collections::HashSet, time::Duration};

use gpui_kit::{
    component::{
        ActiveTheme as _, Disableable as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        spinner::Spinner,
        v_flex,
    },
    prelude::*,
    *,
};

use self::{
    changes::{Change, Failure, changes, rebase},
    controls::{Controls, hint},
    form::{Facts, Form, Gates, Section, load, validate},
    storage::Placement,
};
use crate::{
    app,
    dialogs::{self, Submit, frame},
    theme,
    ui::{self, glyph, icons},
    workspace,
};

/// How long to wait for the VM list to show what was saved.
const POLL_WAIT: Duration = Duration::from_secs(15);
const CHEVRON_RIGHT: char = '\u{E76C}';
const CHEVRON_DOWN: char = '\u{E70D}';
const HARDWARE: [Section; 8] = [
    Section::Memory,
    Section::Processor,
    Section::Firmware,
    Section::Security,
    Section::Storage,
    Section::Network,
    Section::ComPorts,
    Section::RemoteDesktop,
];
const MANAGEMENT: [Section; 7] = [
    Section::Name,
    Section::AutoActions,
    Section::Checkpoints,
    Section::SmartPaging,
    Section::Integration,
    Section::Notes,
    Section::Debugger,
];

pub struct VmSettings {
    guid: String,
    stage: Stage,
    gates: Gates,
    /// As Hyper-V reported them.
    original: Form,
    /// As shown.
    edited: Form,
    facts: Facts,
    section: Section,
    controls: Controls,
    /// Cards whose settings are shown.
    expanded: HashSet<String>,
    selected_boot_device: Option<usize>,
    placement: Placement,
    errors: Vec<String>,
    focus: FocusHandle,
    _vms: Subscription,
}

enum Stage {
    Loading,
    Ready,
    /// Input is off.
    Busy {
        label: &'static str,
        _keys: Subscription,
    },
    /// Nothing can be edited, for this reason.
    Failed(&'static str),
}

impl VmSettings {
    pub const SIZE: Size<Pixels> = Size {
        width: px(940.),
        height: px(660.),
    };

    pub fn new(guid: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut this = Self {
            guid,
            stage: Stage::Loading,
            gates: Gates::default(),
            original: Form::default(),
            edited: Form::default(),
            facts: Facts::default(),
            section: Section::Name,
            controls: Controls::default(),
            expanded: HashSet::new(),
            selected_boot_device: None,
            placement: Placement::default(),
            errors: Vec::new(),
            focus,
            _vms: cx.observe_in(&app::vm_feed(cx), window, Self::vms_changed),
        };
        this.start(window, cx);
        this
    }

    /// Loads once the VM is known.
    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let vms = app::vms(cx).clone();
        let Some(vm) = vms.by_guid(&self.guid) else {
            if vms.has_first_snapshot() {
                self.stage = Stage::Failed("VM not found.");
            }
            return;
        };
        self.gates = Gates::new(&vm);
        let settings = app::settings(cx).clone();
        let task = cx.background_spawn(async move { load(&vms, &settings, &vm) });
        cx.spawn_in(window, async move |this, cx| {
            let (form, facts) = task.await;
            _ = this.update(cx, |this, cx| {
                // The first of two overlapping loads may already have been edited.
                if !matches!(this.stage, Stage::Loading) {
                    return;
                }
                this.original = form.clone();
                this.edited = form;
                this.facts = facts;
                this.stage = Stage::Ready;
                cx.notify();
            });
        })
        .detach();
    }

    fn vms_changed(&mut self, _: Entity<app::Feed>, window: &mut Window, cx: &mut Context<Self>) {
        let vms = app::vms(cx);
        match vms.by_guid(&self.guid) {
            Some(vm) => {
                let gates = Gates::new(&vm);
                if matches!(self.stage, Stage::Loading) && self.gates == Gates::default() {
                    self.start(window, cx);
                } else if gates != self.gates {
                    self.gates = gates;
                    // Its choices may no longer be possible.
                    self.placement.open = None;
                    cx.notify();
                }
            }
            None if vms.has_first_snapshot() => {
                let edited = !changes(&self.original, &self.edited).is_empty();
                self.stage = Stage::Failed(if edited {
                    "This virtual machine no longer exists. Your changes weren't saved."
                } else {
                    "This virtual machine no longer exists."
                });
                dialogs::set_busy(false, window, cx);
                cx.notify();
            }
            None => {}
        }
    }

    /// Blocks input and closing until [`Self::finish`]. False if something is running.
    fn begin(&mut self, label: &'static str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !matches!(self.stage, Stage::Ready) {
            return false;
        }
        let this_window = window.window_handle();
        self.stage = Stage::Busy {
            label,
            // The overlay stops the mouse; this stops the keyboard.
            _keys: cx.intercept_keystrokes(move |_, window, cx| {
                if window.window_handle() == this_window {
                    cx.stop_propagation();
                }
            }),
        };
        self.placement.open = None;
        self.errors.clear();
        self.focus.focus(window, cx);
        dialogs::set_busy(true, window, cx);
        cx.notify();
        true
    }

    fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.stage, Stage::Busy { .. }) {
            self.stage = Stage::Ready;
        }
        // Devices may have come, gone or moved.
        self.controls = Controls::default();
        self.selected_boot_device = None;
        dialogs::set_busy(false, window, cx);
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.stage, Stage::Ready) {
            return;
        }
        let list = changes(&self.original, &self.edited);
        if list.is_empty() {
            return dialogs::close(window, cx);
        }
        if let Some((section, problem)) = validate(&self.original, &self.edited) {
            self.section = section;
            self.errors = vec![problem];
            return cx.notify();
        }
        if !self.begin("Saving...", window, cx) {
            return;
        }
        let (vms, settings) = (app::vms(cx).clone(), app::settings(cx).clone());
        let (guid, original) = (self.guid.clone(), self.original.clone());
        let (gates, facts) = (self.gates, self.facts.clone());
        let reconnect = list.iter().any(|c| matches!(c, Change::Rdp(_)));
        let settings_changed = reconnect || list.iter().any(|c| matches!(c, Change::Debugger(_)));
        let task = cx.background_spawn(async move {
            let failures = changes::save(&original, list, &gates, &facts, &vms, &settings, &guid);
            // Reopening the dialog right away must not show the old values.
            if !vms.kick_poll_and_wait(POLL_WAIT) {
                hyprv_core::log!("[vm-settings] {guid}: the VM list did not refresh in time");
            }
            let reloaded = (!failures.is_empty())
                .then(|| vms.by_guid(&guid))
                .flatten()
                .map(|vm| load(&vms, &settings, &vm));
            (failures, reloaded)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (failures, reloaded) = task.await;
            _ = this.update_in(cx, |this, window, cx| {
                if settings_changed {
                    app::settings_changed(cx);
                }
                if reconnect {
                    workspace::reapply_vm_options(&this.guid, cx);
                }
                this.finish(window, cx);
                if failures.is_empty() {
                    dialogs::close(window, cx);
                } else {
                    this.keep_failed(&failures, reloaded);
                }
            });
        })
        .detach();
    }

    /// Shows what was applied, with the edits that failed on top.
    fn keep_failed(&mut self, failures: &[Failure], reloaded: Option<(Form, Facts)>) {
        let message = |f: &Failure| format!("{}: {}", f.change.label(), f.reason);
        self.errors = failures.iter().map(message).collect();
        if let Some((form, facts)) = reloaded {
            self.edited = rebase(&form, failures.iter().map(|f| &f.change));
            self.original = form;
            self.facts = facts;
        }
        if !failures.iter().any(|f| f.change.section() == self.section) {
            self.section = failures[0].change.section();
        }
    }

    fn title(&self, section: Section) -> &'static str {
        match section {
            Section::Memory => "Memory",
            Section::Processor => "Processor",
            Section::Firmware if self.facts.generation_2 => "Firmware",
            Section::Firmware => "BIOS",
            Section::Security => "Security",
            Section::Storage => "Storage",
            Section::Network => "Network Adapters",
            Section::ComPorts => "COM Ports",
            Section::RemoteDesktop => "Remote Desktop",
            Section::Name => "Name",
            Section::AutoActions => "Automatic Actions",
            Section::Checkpoints => "Checkpoints",
            Section::SmartPaging => "Smart Paging",
            Section::Integration => "Integration Services",
            Section::Notes => "Notes",
            Section::Debugger => "Debugger",
        }
    }

    fn is_shown(&self, section: Section, cx: &App) -> bool {
        match section {
            Section::Security => self.facts.generation_2,
            Section::Debugger => app::settings(cx).debugger_enabled(),
            _ => true,
        }
    }

    /// The section list. A dot marks sections with unsaved edits.
    fn navigation(&self, list: &[Change], cx: &mut Context<Self>) -> impl IntoElement {
        let p = *theme::palette(cx);
        let accent = cx.theme().primary;
        let mut nav = v_flex()
            .id("sections")
            .role(Role::List)
            .aria_label("Sections")
            .w(px(180.))
            .h_full()
            .flex_none()
            .pr_2()
            .border_r_1()
            .border_color(p.divider)
            .overflow_y_scroll();
        for (group, sections) in [("HARDWARE", &HARDWARE[..]), ("MANAGEMENT", &MANAGEMENT)] {
            nav = nav.child(ui::section_title(group, cx));
            for &section in sections.iter().filter(|s| self.is_shown(**s, cx)) {
                let title = self.title(section);
                let selected = section == self.section;
                let edited = list.iter().any(|c| c.section() == section);
                nav = nav.child(
                    ui::row(title, selected, cx)
                        .role(Role::ListItem)
                        .aria_label(title)
                        .aria_selected(selected)
                        .tab_index(0)
                        .on_click(cx.listener(move |s, _, _, cx| {
                            s.section = section;
                            s.controls = Controls::default();
                            s.placement.open = None;
                            cx.notify();
                        }))
                        .child(div().flex_1().child(title))
                        .when(edited, |row| {
                            row.child(div().size(px(6.)).rounded_full().bg(accent))
                        }),
                );
            }
        }
        nav
    }

    fn content(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        if let Some(reason) = self.facts.unavailable(self.section) {
            return hint(
                format!("Hyper-V couldn't report these settings. {reason}"),
                cx,
            );
        }
        match self.section {
            Section::Memory => self.memory(window, cx),
            Section::Processor => self.processor(window, cx),
            Section::Firmware => self.firmware(cx),
            Section::Security => self.security(window, cx),
            Section::Storage => self.storage(window, cx),
            Section::Network => self.network(window, cx),
            Section::ComPorts => self.com_ports(window, cx),
            Section::RemoteDesktop => self.remote_desktop(window, cx),
            Section::Name => self.name(window, cx),
            Section::AutoActions => self.auto_actions(window, cx),
            Section::Checkpoints => self.checkpoints(window, cx),
            Section::SmartPaging => self.smart_paging(window, cx),
            Section::Integration => self.integration(cx),
            Section::Notes => self.notes(window, cx),
            Section::Debugger => self.debugger(window, cx),
        }
    }

    /// Edits that were possible when they were made but aren't in the VM's current state.
    fn waiting(&self, list: &[Change]) -> Option<String> {
        let blocked = |change: &&Change| {
            let admitted = (*change).clone();
            let admitted = admitted.admit(&self.original, &self.gates, &self.facts);
            admitted.blocked.is_some()
        };
        let labels: Vec<_> = list.iter().filter(blocked).map(Change::label).collect();
        (!labels.is_empty()).then(|| {
            format!(
                "The virtual machine's state changed. These edits can't be saved now: {}.",
                labels.join(", ")
            )
        })
    }

    fn error_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if self.errors.is_empty() {
            return None;
        }
        let critical = theme::palette(cx).critical;
        let lines = self.errors.iter().map(|e| div().child(e.clone()));
        Some(
            h_flex()
                .items_start()
                .flex_none()
                .gap_2()
                .p_2()
                .mb_2()
                .rounded(px(4.))
                .border_1()
                .border_color(critical)
                .child(
                    v_flex()
                        .id("errors")
                        .role(Role::Alert)
                        .flex_1()
                        .min_w_0()
                        .max_h(px(130.))
                        .overflow_y_scroll()
                        .gap_1()
                        .text_color(critical)
                        .children(lines),
                )
                .child(
                    Button::new("dismiss-errors")
                        .ghost()
                        .accessibility_label("Dismiss")
                        .child(glyph(icons::CLOSE, px(10.)))
                        .on_click(cx.listener(|s, _, _, cx| {
                            s.errors.clear();
                            cx.notify();
                        })),
                ),
        )
    }

    fn is_expanded(&self, id: &str) -> bool {
        self.expanded.contains(id)
    }

    /// The line that shows or hides a card's lesser used settings.
    fn expander(
        &self,
        id: String,
        summary: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let open = self.is_expanded(&id);
        ui::row(ElementId::Name(id.clone().into()), false, cx)
            .role(Role::Button)
            .aria_label("Settings")
            .aria_expanded(open)
            .tab_index(0)
            .on_click(cx.listener(move |s, _, _, cx| {
                if !s.expanded.remove(&id) {
                    s.expanded.insert(id.clone());
                }
                cx.notify();
            }))
            .child(glyph(
                if open { CHEVRON_DOWN } else { CHEVRON_RIGHT },
                px(9.),
            ))
            .child("Settings")
            .child(hint(summary, cx).text_size(px(11.)))
    }
}

impl Render for VmSettings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let list = changes(&self.original, &self.edited);
        let ready = matches!(self.stage, Stage::Ready);
        let busy = match self.stage {
            Stage::Busy { label, .. } => Some(label),
            _ => None,
        };
        let content = match self.stage {
            Stage::Loading => h_flex()
                .size_full()
                .justify_center()
                .gap_2()
                .child(Spinner::new())
                .child("Loading..."),
            Stage::Failed(reason) => div().child(reason),
            Stage::Ready | Stage::Busy { .. } => {
                let title = self.title(self.section);
                // After a failed save the error bar already names them.
                let waiting = (ready && self.errors.is_empty())
                    .then(|| self.waiting(&list))
                    .flatten();
                let transition = theme::palette(cx).transition;
                h_flex()
                    .size_full()
                    .items_start()
                    .child(self.navigation(&list, cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .pl_4()
                            .children(self.error_bar(cx))
                            .children(waiting.map(|text| {
                                div().flex_none().mb_2().text_color(transition).child(text)
                            }))
                            .child(
                                v_flex()
                                    .id(title)
                                    .flex_1()
                                    .min_h_0()
                                    .pr_2()
                                    .overflow_y_scroll()
                                    .child(
                                        div()
                                            .flex_none()
                                            .pb_2()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(title),
                                    )
                                    .child(self.content(window, cx).flex_none()),
                            ),
                    )
            }
        };
        let overlay = busy.map(|label| {
            v_flex()
                .absolute()
                .inset_0()
                .occlude()
                .items_center()
                .justify_center()
                .gap_2()
                .bg(theme::palette(cx).dialog.opacity(0.7))
                .child(Spinner::new())
                .child(label)
        });
        let save = Button::new("save")
            .primary()
            .label("Save")
            .disabled(!ready || list.is_empty())
            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx)));
        let cancel = Button::new("cancel")
            .label("Cancel")
            .disabled(busy.is_some())
            .on_click(|_, window, cx| dialogs::close(window, cx));
        frame(
            div()
                .relative()
                .size_full()
                .child(content)
                .children(overlay),
            [save.into_any_element(), cancel.into_any_element()],
            cx,
        )
        .track_focus(&self.focus)
        .on_action(cx.listener(|this, _: &Submit, window, cx| {
            // Text boxes save by themselves; anything else with the focus takes the key.
            if this.focus.is_focused(window) {
                this.save(window, cx);
            } else {
                cx.propagate();
            }
        }))
    }
}
