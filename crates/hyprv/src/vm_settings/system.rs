//! The sections with a handful of plain settings each.

use gpui_kit::{
    component::{h_flex, v_flex},
    prelude::*,
    *,
};

use super::{
    VmSettings,
    controls::{Number, button, checkbox, fine_print, heading, hint, line, switch},
    form::SECURE_BOOT_TEMPLATES,
};
use crate::{app, pickers, theme, ui};

const LABEL: f32 = 220.;
/// Hyper-V's `UserSnapshotType` with its label.
const CHECKPOINT_TYPES: [(u16, &str); 4] = [
    (3, "Production with standard fallback"),
    (4, "Production only"),
    (5, "Standard"),
    (2, "Disabled"),
];
const START_ACTIONS: [&str; 3] = [
    "Nothing",
    "Start if previously running",
    "Always start automatically",
];
const STOP_ACTIONS: [&str; 3] = [
    "Turn off the VM",
    "Save the VM state",
    "Shut down the guest OS",
];
/// The value of the first start and stop action.
const FIRST_ACTION: u16 = 2;

impl VmSettings {
    pub(super) fn name(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let name = self.text(
            "name",
            "Name",
            "",
            |s| s.edited.name.clone(),
            |s, text| s.edited.name = text,
            window,
            cx,
        );
        v_flex()
            .gap_1()
            .child(hint("The virtual machine's display name.", cx))
            .child(name)
    }

    pub(super) fn notes(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let notes = self.text_area(
            "notes",
            "Notes",
            |s| s.edited.notes.clone(),
            |s, text| s.edited.notes = text,
            window,
            cx,
        );
        v_flex()
            .gap_1()
            .child(hint("Free-form description of this VM.", cx))
            .child(notes.h(px(260.)))
    }

    pub(super) fn firmware(&mut self, cx: &mut Context<Self>) -> Div {
        let content = v_flex().gap_1().child(heading("Boot order"));
        if self.edited.boot_order.is_empty() {
            return content.child(hint("This VM has no configurable boot entries.", cx));
        }
        let editable = self.gates.off;
        let divider = theme::palette(cx).divider;
        let selected = self.selected_boot_device;
        let last = self.edited.boot_order.len() - 1;
        let devices = self
            .edited
            .boot_order
            .iter()
            .enumerate()
            .map(|(at, device)| {
                ui::row(("boot", at), selected == Some(at), cx)
                    .role(Role::ListBoxOption)
                    .aria_label(device.label.clone())
                    .aria_selected(selected == Some(at))
                    .when(!editable, |row| row.opacity(0.5))
                    .when(editable, |row| {
                        row.tab_index(0).on_click(cx.listener(move |s, _, _, cx| {
                            s.selected_boot_device = Some(at);
                            cx.notify();
                        }))
                    })
                    .child(device.label.clone())
            });
        let devices: Vec<_> = devices.collect();
        let mover = |id: &'static str, label: &'static str, enabled: bool, down: bool| {
            let step = move |s: &mut Self, _: &mut Window, _: &mut Context<Self>| {
                let Some(from) = s.selected_boot_device else {
                    return;
                };
                let to = if down { from + 1 } else { from.wrapping_sub(1) };
                if to < s.edited.boot_order.len() {
                    s.edited.boot_order.swap(from, to);
                    s.selected_boot_device = Some(to);
                }
            };
            button(id, label, editable && enabled, step, cx)
        };
        content
            .child(hint(
                "Select an entry and use the buttons to change the boot order.",
                cx,
            ))
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .child(
                        v_flex()
                            .id("boot-order")
                            .role(Role::ListBox)
                            .aria_label("Boot order")
                            .flex_1()
                            .min_w_0()
                            .h(px(150.))
                            .p_1()
                            .overflow_y_scroll()
                            .border_1()
                            .border_color(divider)
                            .rounded(px(4.))
                            .children(devices),
                    )
                    .child(
                        v_flex()
                            .w(px(100.))
                            .gap_1p5()
                            .child(mover(
                                "boot-up",
                                "Move up",
                                selected.is_some_and(|at| at > 0),
                                false,
                            ))
                            .child(mover(
                                "boot-down",
                                "Move down",
                                selected.is_some_and(|at| at < last),
                                true,
                            )),
                    ),
            )
    }

    pub(super) fn security(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let editable = self.gates.off;
        let shielded = self.edited.shielded;
        let secure_boot = self.edited.secure_boot;
        let template = self.choice(
            "secure-boot-template",
            "Template",
            SECURE_BOOT_TEMPLATES.map(|(name, _)| name.into()).into(),
            Some(secure_boot.template),
            |s, index| s.edited.secure_boot.template = index,
            window,
            cx,
        );
        v_flex()
            .gap_1()
            .child(hint(
                "A virtual TPM lets the guest use BitLocker and other TPM-backed features.",
                cx,
            ))
            .child(line(
                "Trusted Platform Module",
                LABEL,
                switch(
                    "tpm",
                    "Trusted Platform Module",
                    self.edited.tpm,
                    editable && !shielded,
                    |s, on| s.edited.tpm = on,
                    cx,
                ),
            ))
            .child(line(
                "Encrypt state and traffic",
                LABEL,
                switch(
                    "encrypt-state",
                    "Encrypt state and traffic",
                    self.edited.encrypt_state,
                    editable && !shielded,
                    |s, on| s.edited.encrypt_state = on,
                    cx,
                ),
            ))
            .child(line(
                "Enable shielding",
                LABEL,
                switch(
                    "shielding",
                    "Enable shielding",
                    shielded,
                    editable,
                    |s, on| {
                        s.edited.shielded = on;
                        // Hyper-V requires both on a shielded VM.
                        s.edited.tpm |= on;
                        s.edited.encrypt_state |= on;
                    },
                    cx,
                ),
            ))
            .child(fine_print(
                "Shielding turns on the virtual TPM and state encryption (required), and \
                 restricts host-console access. Full protection requires a Host Guardian \
                 Service; without one this is a local (untrusted) shield.",
                cx,
            ))
            .child(heading("Secure Boot"))
            .child(hint(
                "Secure Boot allows only trusted, signed boot binaries to run.",
                cx,
            ))
            .child(line(
                "Enable Secure Boot",
                LABEL,
                switch(
                    "secure-boot",
                    "Enable Secure Boot",
                    secure_boot.enabled,
                    editable,
                    |s, on| s.edited.secure_boot.enabled = on,
                    cx,
                ),
            ))
            .child(line(
                "Template",
                LABEL,
                div()
                    .w(px(300.))
                    .child(template.disabled(!editable || !secure_boot.enabled)),
            ))
            .child(line(
                "",
                LABEL,
                fine_print(
                    "Choose \"Microsoft UEFI Certificate Authority\" for Linux guests; \
                     \"Microsoft Windows\" for Windows.",
                    cx,
                ),
            ))
    }

    pub(super) fn auto_actions(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let actions = self.edited.auto_actions;
        let start = self.choice(
            "auto-start",
            "When the host starts",
            START_ACTIONS.map(SharedString::from).into(),
            Some(usize::from(actions.start - FIRST_ACTION)),
            |s, index| s.edited.auto_actions.start = index as u16 + FIRST_ACTION,
            window,
            cx,
        );
        let stop = self.choice(
            "auto-stop",
            "When the host shuts down",
            STOP_ACTIONS.map(SharedString::from).into(),
            Some(usize::from(actions.stop - FIRST_ACTION)),
            |s, index| s.edited.auto_actions.stop = index as u16 + FIRST_ACTION,
            window,
            cx,
        );
        let delay = self.number(
            "auto-start-delay",
            "Startup delay (seconds)",
            Number::new(0, 86_400).optional(),
            |s| s.edited.auto_actions.delay_seconds.into(),
            |s, v| s.edited.auto_actions.delay_seconds = v as u32,
            window,
            cx,
        );
        v_flex()
            .gap_1()
            .child(hint(
                "What Hyper-V does to this VM when the host boots or shuts down.",
                cx,
            ))
            .child(line(
                "When the host starts",
                LABEL,
                div().w(px(280.)).child(start),
            ))
            .child(line(
                "When the host shuts down",
                LABEL,
                div().w(px(280.)).child(stop.disabled(!self.gates.off)),
            ))
            .child(line("Startup delay (seconds)", LABEL, delay))
    }

    pub(super) fn checkpoints(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let movable = self.gates.no_checkpoints;
        let kind = self.edited.checkpoints.kind;
        let kinds = self.choice(
            "checkpoint-type",
            "Checkpoint type",
            CHECKPOINT_TYPES.map(|(_, name)| name.into()).into(),
            CHECKPOINT_TYPES.iter().position(|(k, _)| *k == kind),
            |s, index| s.edited.checkpoints.kind = CHECKPOINT_TYPES[index].0,
            window,
            cx,
        );
        let location = self.text(
            "checkpoint-location",
            "Checkpoint file location",
            "",
            |s| s.edited.checkpoints.location.clone(),
            |s, text| s.edited.checkpoints.location = text,
            window,
            cx,
        );
        v_flex()
            .gap_1()
            .child(hint(
                "Checkpoint type and where checkpoint files are stored.",
                cx,
            ))
            .child(line(
                "Checkpoint type",
                LABEL,
                div().w(px(320.)).child(kinds),
            ))
            .child(line(
                "",
                LABEL,
                checkbox(
                    "automatic-checkpoints",
                    "Use automatic checkpoints",
                    self.edited.checkpoints.automatic,
                    true,
                    |s, on| s.edited.checkpoints.automatic = on,
                    cx,
                ),
            ))
            .child(line(
                "File location",
                LABEL,
                h_flex()
                    .flex_1()
                    .gap_1p5()
                    .child(location.disabled(!movable))
                    .child(button(
                        "checkpoint-browse",
                        "Browse...",
                        movable,
                        |s, window, cx| {
                            s.browse_folder(
                                "Select the checkpoint file location",
                                |s, path| s.edited.checkpoints.location = path,
                                window,
                                cx,
                            );
                        },
                        cx,
                    )),
            ))
            .when(!movable, |content| {
                content.child(line(
                    "",
                    LABEL,
                    fine_print(
                        "The file location can only be changed while the VM has no checkpoints.",
                        cx,
                    ),
                ))
            })
    }

    pub(super) fn smart_paging(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let location = self.text(
            "smart-paging-location",
            "Smart paging file location",
            "",
            |s| s.edited.smart_paging_location.clone(),
            |s, text| s.edited.smart_paging_location = text,
            window,
            cx,
        );
        v_flex()
            .gap_1()
            .child(hint(
                "Where Hyper-V writes the temporary smart paging file, used at boot when a \
                 dynamic-memory VM is under memory pressure.",
                cx,
            ))
            .child(line(
                "File location",
                LABEL,
                h_flex().flex_1().gap_1p5().child(location).child(button(
                    "smart-paging-browse",
                    "Browse...",
                    true,
                    |s, window, cx| {
                        s.browse_folder(
                            "Select the smart paging file location",
                            |s, path| s.edited.smart_paging_location = path,
                            window,
                            cx,
                        );
                    },
                    cx,
                )),
            ))
    }

    fn browse_folder(
        &mut self,
        title: &'static str,
        set: fn(&mut Self, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picked = pickers::pick_folder(title, window, cx);
        self.when_picked(picked, set, window, cx);
    }

    /// Runs `set` with the path, unless the user cancels.
    pub(super) fn when_picked(
        &mut self,
        picked: Task<Option<String>>,
        set: impl FnOnce(&mut Self, String) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            if let Some(path) = picked.await {
                _ = this.update(cx, |this, cx| {
                    set(this, path);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn com_ports(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let mut content = v_flex().gap_1().child(hint(
            "Connect a virtual COM port to a named pipe on the host. Leave blank to \
             disconnect. Changes take effect after the VM is turned off and started again.",
            cx,
        ));
        for at in 0..self.edited.serial_ports.len() {
            let name = SharedString::from(&self.edited.serial_ports[at].name);
            let pipe = self.text(
                format!("com-{at}"),
                name.clone(),
                r"\\.\pipe\...",
                move |s| s.edited.serial_ports[at].path.clone(),
                move |s, text| s.edited.serial_ports[at].path = text,
                window,
                cx,
            );
            content = content.child(line(name, 48., div().w(px(320.)).child(pipe)));
        }
        content
    }

    pub(super) fn integration(&mut self, cx: &mut Context<Self>) -> Div {
        let services = self.edited.integration.iter().enumerate();
        v_flex()
            .gap_1()
            .child(hint(
                "Select the services you would like the guest OS to receive.",
                cx,
            ))
            .children(services.map(|(at, service)| {
                checkbox(
                    service.class_name.clone(),
                    service.display_name.clone(),
                    service.enabled,
                    true,
                    move |s, on| s.edited.integration[at].enabled = on,
                    cx,
                )
            }))
    }

    pub(super) fn debugger(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let default = app::settings(cx).debugger_exe();
        let exe = self.text(
            "debugger-exe",
            "Debugger",
            default,
            |s| s.edited.debugger.exe.clone(),
            |s, text| s.edited.debugger.exe = text,
            window,
            cx,
        );
        let args = self.text(
            "debugger-args",
            "Arguments",
            "-k net:port=...,key=... -T VMNAME",
            |s| s.edited.debugger.args.clone(),
            |s, text| s.edited.debugger.args = text,
            window,
            cx,
        );
        v_flex()
            .gap_1()
            .child(hint(
                "Launch an external debugger for this VM from the title-bar button. Leave \
                 Debugger blank to use the global default. The button is enabled once \
                 arguments are set; you supply the transport in the arguments (e.g. a KDNET \
                 or named-pipe connection string).",
                cx,
            ))
            .child(line("Debugger", 90., exe))
            .child(line("Arguments", 90., args))
    }
}
