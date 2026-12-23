//! Controllers, disks and DVD drives. Controllers change at once, so that a drive added
//! right after can be placed on one; everything else waits for Save.

use anyhow::Result;
use gpui_kit::{
    component::{Disableable as _, Sizable as _, button::Button, h_flex, popover::Popover, v_flex},
    prelude::*,
    *,
};
use hyprv_core::vm::{PhysicalDisk, StorageController, VmManager};
use windows::Win32::UI::Shell::IsUserAnAdmin;

use super::{
    VmSettings,
    changes::{changes, rebase},
    controls::{Number, button, card, checkbox, fine_print, heading, hint, line},
    form::{self, Form, NewDrive, NewDriveKind, Place},
};
use crate::{app, pickers};

const MAX_SCSI_CONTROLLERS: usize = 4;
const MAX_IOPS: u64 = 1_000_000_000;
const DISC_IMAGES: (&str, &str) = ("Disc image (*.iso)", "*.iso");
const DISKS: (&str, &str) = ("Virtual hard disk (*.vhdx;*.vhd)", "*.vhdx;*.vhd");
const NEW_DISKS: (&str, &str) = ("Virtual hard disk (*.vhdx)", "*.vhdx");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Adding {
    Vhd,
    NewVhd,
    Physical,
    Dvd,
    Nic,
}

/// What the "add" popups hold. One is open at a time.
pub struct Placement {
    pub open: Option<Adding>,
    /// `None` when no controller has a free slot.
    place: Option<Place>,
    new_vhd_gb: u64,
    new_vhd_dynamic: bool,
    /// `None` while they are being read.
    physical: Option<Vec<PhysicalDisk>>,
    physical_index: usize,
    pub switch: usize,
}

impl Default for Placement {
    fn default() -> Self {
        Self {
            open: None,
            place: None,
            new_vhd_gb: 40,
            new_vhd_dynamic: true,
            physical: None,
            physical_index: 0,
            switch: 0,
        }
    }
}

/// `40.0 GB`, or megabytes below one gigabyte; empty when unknown.
fn format_size(bytes: u64) -> String {
    const GB: f64 = (1u64 << 30) as f64;
    const MB: f64 = (1u64 << 20) as f64;
    match bytes as f64 {
        0. => String::new(),
        size if size >= GB => format!("{:.1} GB", size / GB),
        size => format!("{:.0} MB", size / MB),
    }
}

fn physical_label(disk: &PhysicalDisk) -> String {
    let size = format_size(disk.size_bytes);
    if size.is_empty() || disk.label.contains(&size) {
        disk.label.clone()
    } else {
        format!("{}  ({size})", disk.label)
    }
}

fn limits_summary(min: u64, max: u64) -> String {
    match (min, max) {
        (0, 0) => String::new(),
        (min, 0) => format!("QoS min {min} IOPS"),
        (0, max) => format!("QoS max {max} IOPS"),
        (min, max) => format!("QoS {min}-{max} IOPS"),
    }
}

impl VmSettings {
    pub(super) fn storage(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let takes_drives = |c: &StorageController| self.gates.drives_on(Some(c));
        let can_add = self.facts.controllers.iter().any(takes_drives);
        v_flex()
            .gap_1p5()
            .child(heading("Controllers"))
            .children(self.controllers(cx))
            .child(h_flex().child(button(
                "add-scsi",
                "Add SCSI controller",
                self.gates.off
                    && self.facts.controllers.iter().filter(|c| c.is_scsi).count()
                        < MAX_SCSI_CONTROLLERS,
                |s, window, cx| {
                    s.change_controllers(
                        "Add SCSI controller",
                        |vms, vm| vms.add_scsi_controller(vm),
                        window,
                        cx,
                    );
                },
                cx,
            )))
            .child(heading("Hard drives"))
            .children(self.disks(window, cx))
            .when(self.edited.disks.is_empty(), |d| {
                d.child(hint("No virtual hard disks attached.", cx))
            })
            .children(self.queued_drives(false, cx))
            .child(
                h_flex()
                    .gap_2()
                    .child(self.adder(Adding::Vhd, "Attach VHD...", can_add, cx))
                    .child(self.adder(Adding::NewVhd, "Create new VHD...", can_add, cx))
                    .child(self.adder(
                        Adding::Physical,
                        "Attach physical disk...",
                        self.gates.off,
                        cx,
                    )),
            )
            .child(heading("DVD drives"))
            .children(self.dvds(window, cx))
            .when(self.edited.dvds.is_empty(), |d| {
                d.child(hint("This VM has no DVD drives.", cx))
            })
            .children(self.queued_drives(true, cx))
            .child(h_flex().child(self.adder(Adding::Dvd, "Add DVD drive", can_add, cx)))
    }

    fn controllers(&self, cx: &mut Context<Self>) -> Vec<Div> {
        let controller = |c: &StorageController| {
            let used = c.used_slots.len();
            let label = match used {
                0 => c.label.clone(),
                1 => format!("{}  \u{b7}  1 device", c.label),
                _ => format!("{}  \u{b7}  {used} devices", c.label),
            };
            let queued = self.queued_on(&c.controller_ref).next().is_some();
            let path = c.controller_ref.clone();
            let remove = button(
                format!("remove-{path}"),
                "Remove",
                self.gates.off && used == 0 && !queued,
                move |s, window, cx| {
                    let path = path.clone();
                    s.change_controllers(
                        "Remove SCSI controller",
                        move |vms, vm| vms.remove_scsi_controller(vm, &path),
                        window,
                        cx,
                    );
                },
                cx,
            )
            .accessibility_label(format!("Remove {}", c.label));
            // IDE controllers are part of the machine.
            card(cx).child(
                h_flex()
                    .min_h(px(24.))
                    .justify_between()
                    .child(label)
                    .when(c.is_scsi, |row| row.child(remove)),
            )
        };
        self.facts.controllers.iter().map(controller).collect()
    }

    /// Runs `op` now, then reads the drives again: removing a controller renumbers the
    /// ones after it. Edits stay.
    fn change_controllers(
        &mut self,
        what: &'static str,
        op: impl FnOnce(&VmManager, &str) -> Result<()> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.begin("Saving...", window, cx) {
            return;
        }
        let vms = app::vms(cx).clone();
        let guid = self.guid.clone();
        let task = cx.background_spawn(async move {
            op(&vms, &guid)?;
            form::load_drives(&vms, &guid)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            _ = this.update_in(cx, |this, window, cx| {
                this.finish(window, cx);
                match result {
                    Ok(drives) => {
                        let wanted = changes(&this.original, &this.edited);
                        this.facts.controllers = drives.controllers;
                        this.original.dvds = drives.dvds;
                        this.original.disks = drives.disks;
                        let Form { dvds, disks, .. } = rebase(&this.original, &wanted);
                        this.edited.dvds = dvds;
                        this.edited.disks = disks;
                    }
                    Err(e) => this.errors = vec![format!("{what}: {e:#}")],
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn disks(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<Div> {
        let mut cards = Vec::with_capacity(self.edited.disks.len());
        for at in 0..self.edited.disks.len() {
            let edit = self.edited.disks[at].clone();
            let disk = edit.disk;
            let size = format_size(disk.file_size_bytes);
            let mut about = Vec::new();
            if !disk.controller.is_empty() {
                about.push(format!("{} \u{b7} Slot {}", disk.controller, disk.slot));
            }
            if !size.is_empty() {
                about.push(size);
            }
            if disk.is_passthrough {
                about.push("Physical disk (pass-through)".into());
            }
            let removable = self
                .gates
                .drives_on(self.facts.controller_labelled(&disk.controller));
            let mut card = card(cx)
                .child(disk.path.clone())
                .child(fine_print(about.join("   "), cx));
            // The limits belong to a VHD; a pass-through disk has none.
            if !disk.is_passthrough {
                let id = format!("disk-{}", disk.drive_ref);
                let open = self.is_expanded(&id);
                let summary = limits_summary(disk.iops_min, disk.iops_max);
                card = card.child(self.expander(id, summary, cx));
                if open {
                    let limit = Number::new(0, MAX_IOPS).optional();
                    let min = self.number(
                        format!("iops-min-{}", disk.drive_ref),
                        "Minimum IOPS",
                        limit,
                        move |s| s.edited.disks[at].disk.iops_min,
                        move |s, v| s.edited.disks[at].disk.iops_min = v,
                        window,
                        cx,
                    );
                    let max = self.number(
                        format!("iops-max-{}", disk.drive_ref),
                        "Maximum IOPS",
                        limit,
                        move |s| s.edited.disks[at].disk.iops_max,
                        move |s, v| s.edited.disks[at].disk.iops_max = v,
                        window,
                        cx,
                    );
                    card = card.child(
                        h_flex()
                            .pl_4()
                            .gap_2()
                            .child("QoS (IOPS)")
                            .child("Min")
                            .child(min.w(px(110.)).disabled(edit.detach))
                            .child("Max")
                            .child(max.w(px(110.)).disabled(edit.detach)),
                    );
                }
            }
            cards.push(card.child(checkbox(
                format!("detach-{}", disk.drive_ref),
                "Detach",
                edit.detach,
                removable,
                move |s, on| s.edited.disks[at].detach = on,
                cx,
            )));
        }
        cards
    }

    fn dvds(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<Div> {
        let mut cards = Vec::with_capacity(self.edited.dvds.len());
        for at in 0..self.edited.dvds.len() {
            let edit = self.edited.dvds[at].clone();
            let drive = edit.drive;
            let removable = self
                .gates
                .drives_on(self.facts.controller_labelled(&drive.controller));
            let iso = self.text(
                format!("iso-{}", drive.drive_ref),
                format!("Disc in {}", drive.label),
                "(empty) \u{2014} Browse for an ISO",
                move |s| s.edited.dvds[at].iso.clone(),
                move |s, text| s.edited.dvds[at].iso = text,
                window,
                cx,
            );
            let place = format!("{} \u{b7} Slot {}", drive.controller, drive.slot);
            cards.push(
                card(cx)
                    .child(drive.label.clone())
                    .when(!drive.controller.is_empty(), |card| {
                        card.child(fine_print(place, cx))
                    })
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(iso.disabled(edit.remove))
                            .child(button(
                                format!("browse-{at}"),
                                "Browse...",
                                !edit.remove,
                                move |s, window, cx| {
                                    let picked = pickers::pick_file(
                                        "Select a disc image",
                                        DISC_IMAGES,
                                        window,
                                        cx,
                                    );
                                    let set = move |s: &mut Self, path| {
                                        s.edited.dvds[at].iso = path;
                                    };
                                    s.when_picked(picked, set, window, cx);
                                },
                                cx,
                            ))
                            .child(button(
                                format!("eject-{at}"),
                                "Eject",
                                !edit.remove,
                                move |s, _, _| s.edited.dvds[at].iso.clear(),
                                cx,
                            )),
                    )
                    .child(checkbox(
                        format!("remove-{}", drive.drive_ref),
                        "Remove this drive",
                        edit.remove,
                        removable,
                        move |s, on| s.edited.dvds[at].remove = on,
                        cx,
                    )),
            );
        }
        cards
    }

    fn queued_drives(&self, dvd: bool, cx: &mut Context<Self>) -> Vec<Div> {
        let mut cards = Vec::new();
        for (at, NewDrive { kind, place }) in self.edited.new_drives.iter().enumerate() {
            if matches!(kind, NewDriveKind::Dvd) != dvd {
                continue;
            }
            let label = self
                .facts
                .controller(&place.controller_ref)
                .map_or("auto", |c| &c.label);
            let place = format!("{label} \u{b7} Slot {}", place.slot);
            let (title, about) = match kind {
                NewDriveKind::Dvd => (
                    "New DVD Drive".to_owned(),
                    format!("Empty drive \u{b7} {place}"),
                ),
                NewDriveKind::Vhd { path } => (path.clone(), format!("Attach to {place}")),
                NewDriveKind::NewVhd {
                    path,
                    size_gb,
                    dynamic,
                } => {
                    let kind = if *dynamic { "dynamic" } else { "fixed" };
                    (
                        path.clone(),
                        format!("New {size_gb} GB {kind} \u{b7} {place}"),
                    )
                }
                NewDriveKind::Physical { label, .. } => (
                    format!("Physical disk: {label}"),
                    format!("Attach to {place}"),
                ),
            };
            cards.push(self.queued_card(
                format!("unqueue-drive-{at}"),
                title,
                about,
                move |s| {
                    s.edited.new_drives.remove(at);
                },
                cx,
            ));
        }
        cards
    }

    /// Something Save will add. It can be taken back.
    pub(super) fn queued_card(
        &self,
        id: String,
        title: String,
        about: String,
        remove: impl Fn(&mut Self) + 'static,
        cx: &mut Context<Self>,
    ) -> Div {
        let name = format!("Remove {title}");
        card(cx).child(
            h_flex()
                .justify_between()
                .gap_2()
                .child(v_flex().min_w_0().child(title).child(fine_print(about, cx)))
                .child(
                    button(id, "Remove", true, move |s, _, _| remove(s), cx)
                        .accessibility_label(name),
                ),
        )
    }

    /// Slots already promised to drives that Save will add.
    fn queued_on<'a>(&'a self, controller_ref: &'a str) -> impl Iterator<Item = u32> + 'a {
        let on_it = move |d: &&NewDrive| d.place.controller_ref == controller_ref;
        self.edited
            .new_drives
            .iter()
            .filter(on_it)
            .map(|d| d.place.slot)
    }

    fn free_slots(&self, controller: &StorageController) -> Vec<u32> {
        let queued: Vec<_> = self.queued_on(&controller.controller_ref).collect();
        (0..controller.max_slots)
            .filter(|slot| !controller.used_slots.contains(slot) && !queued.contains(slot))
            .collect()
    }

    fn first_free(&self, controller: &StorageController) -> Option<Place> {
        let slot = *self.free_slots(controller).first()?;
        Some(Place {
            controller_ref: controller.controller_ref.clone(),
            slot,
        })
    }

    /// A button with a popup that asks where the new device goes.
    pub(super) fn adder(
        &self,
        adding: Adding,
        label: &'static str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let trigger = Button::new(label).small().label(label).disabled(!enabled);
        if !enabled {
            return trigger.into_any_element();
        }
        let page = cx.entity().downgrade();
        Popover::new(ElementId::Name(format!("popup-{label}").into()))
            .anchor(Anchor::BottomLeft)
            .trigger(trigger)
            .open(self.placement.open == Some(adding))
            .on_open_change(cx.listener(move |s, open: &bool, window, cx| {
                if *open {
                    s.open_placement(adding, window, cx);
                } else if s.placement.open == Some(adding) {
                    s.placement.open = None;
                }
                cx.notify();
            }))
            .content(move |_, window, cx| {
                page.update(cx, |s, cx| match adding {
                    Adding::Nic => s.new_nic_form(window, cx),
                    _ => s.new_drive_form(adding, window, cx),
                })
                .unwrap_or_else(|_| div())
            })
            .into_any_element()
    }

    fn open_placement(&mut self, adding: Adding, window: &mut Window, cx: &mut Context<Self>) {
        let mut controllers = self.facts.controllers.iter();
        self.placement.place = controllers
            .by_ref()
            .filter(|c| self.gates.drives_on(Some(c)))
            .find_map(|c| self.first_free(c));
        self.placement.open = Some(adding);
        if adding == Adding::Nic {
            // Most new adapters are meant to be connected.
            self.placement.switch = usize::from(!self.facts.switches.is_empty());
        }
        if adding != Adding::Physical {
            return;
        }
        self.placement.physical = None;
        self.placement.physical_index = 0;
        let vms = app::vms(cx).clone();
        let task = cx.background_spawn(async move { vms.get_available_physical_disks() });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            _ = this.update(cx, |this, cx| {
                this.placement.physical = Some(result.unwrap_or_else(|e| {
                    this.errors = vec![format!("Physical disks: {e:#}")];
                    Vec::new()
                }));
                cx.notify();
            });
        })
        .detach();
    }

    fn new_drive_form(
        &mut self,
        adding: Adding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        const LABEL: f32 = 110.;
        let place = self.placement.place.clone();
        let form = v_flex().gap_1p5().w(px(380.));
        let form = match adding {
            Adding::Vhd => form.child(heading("Attach existing VHD").pt_0()),
            Adding::Dvd => form.child(heading("Add DVD drive").pt_0()),
            Adding::NewVhd => {
                let size = self.number(
                    "new-vhd-size",
                    "Maximum size (GB)",
                    Number::new(1, 65_536).step(1),
                    |s| s.placement.new_vhd_gb,
                    |s, v| s.placement.new_vhd_gb = v,
                    window,
                    cx,
                );
                form.child(heading("New virtual hard disk").pt_0())
                    .child(line("Maximum size (GB)", LABEL, size))
                    .child(checkbox(
                        "new-vhd-dynamic",
                        "Dynamically expanding",
                        self.placement.new_vhd_dynamic,
                        true,
                        |s, on| s.placement.new_vhd_dynamic = on,
                        cx,
                    ))
            }
            Adding::Physical => {
                let form = form.child(heading("Attach physical disk (pass-through)").pt_0());
                let disks = self.free_physical_disks();
                match (&self.placement.physical, disks.is_empty()) {
                    (None, _) => return form.child(hint("Loading...", cx)),
                    (Some(_), true) if !unsafe { IsUserAnAdmin() }.as_bool() => {
                        return form.child(hint(
                            "Run hyprv as administrator to attach a physical disk.",
                            cx,
                        ));
                    }
                    (Some(_), true) => {
                        return form.child(hint("No offline physical disks are available.", cx));
                    }
                    _ => {}
                }
                let picker = self.choice(
                    "physical-disk",
                    "Physical disk",
                    disks.iter().map(|d| physical_label(d).into()).collect(),
                    Some(self.placement.physical_index),
                    |s, index| s.placement.physical_index = index,
                    window,
                    cx,
                );
                form.child(line("Physical disk", LABEL, picker))
            }
            Adding::Nic => return form,
        };
        let Some(place) = place else {
            return form.child(hint("No controller has a free slot.", cx));
        };

        let controllers: Vec<_> = self
            .facts
            .controllers
            .iter()
            .filter(|c| self.gates.drives_on(Some(c)))
            .filter_map(|c| Some((SharedString::from(&c.label), self.first_free(c)?)))
            .collect();
        let slots = self
            .facts
            .controller(&place.controller_ref)
            .map(|c| self.free_slots(c))
            .unwrap_or_default();
        let controller = self.choice(
            "new-drive-controller",
            "Controller",
            controllers.iter().map(|(label, _)| label.clone()).collect(),
            controllers
                .iter()
                .position(|(_, p)| p.controller_ref == place.controller_ref),
            move |s, index| s.placement.place = Some(controllers[index].1.clone()),
            window,
            cx,
        );
        let slot = self.choice(
            "new-drive-slot",
            "Location",
            slots.iter().map(|s| format!("Slot {s}").into()).collect(),
            slots.iter().position(|slot| *slot == place.slot),
            move |s, index| {
                if let Some(place) = &mut s.placement.place {
                    place.slot = slots[index];
                }
            },
            window,
            cx,
        );
        let action = match adding {
            Adding::Vhd => "Browse & attach...",
            Adding::NewVhd => "Choose location & create...",
            Adding::Physical => "Attach",
            Adding::Dvd | Adding::Nic => "Add",
        };
        form.child(line("Controller", LABEL, controller))
            .child(line("Location", LABEL, slot))
            .child(h_flex().justify_end().child(button(
                "new-drive-add",
                action,
                true,
                move |s, window, cx| s.queue_drive(adding, window, cx),
                cx,
            )))
    }

    fn free_physical_disks(&self) -> Vec<PhysicalDisk> {
        let queued = |disk: &PhysicalDisk| {
            self.edited.new_drives.iter().any(|d| {
                matches!(&d.kind, NewDriveKind::Physical { device_path, .. }
                    if *device_path == disk.device_path)
            })
        };
        let disks = self.placement.physical.iter().flatten();
        disks.filter(|d| !queued(d)).cloned().collect()
    }

    fn queue_drive(&mut self, adding: Adding, window: &mut Window, cx: &mut Context<Self>) {
        let Some(place) = self.placement.place.take() else {
            return;
        };
        self.placement.open = None;
        let queue = move |s: &mut Self, kind| s.edited.new_drives.push(NewDrive { kind, place });
        match adding {
            Adding::Dvd => queue(self, NewDriveKind::Dvd),
            Adding::Physical => {
                let index = self.placement.physical_index;
                if let Some(disk) = self.free_physical_disks().into_iter().nth(index) {
                    let label = physical_label(&disk);
                    let kind = NewDriveKind::Physical {
                        device_path: disk.device_path,
                        label,
                    };
                    queue(self, kind);
                }
            }
            Adding::Vhd => {
                let picked = pickers::pick_file("Select a virtual hard disk", DISKS, window, cx);
                let add = move |s: &mut Self, path| queue(s, NewDriveKind::Vhd { path });
                self.when_picked(picked, add, window, cx);
            }
            Adding::NewVhd => {
                let (size_gb, dynamic) =
                    (self.placement.new_vhd_gb, self.placement.new_vhd_dynamic);
                let picked = pickers::pick_new_file(
                    "Create new virtual hard disk",
                    NEW_DISKS,
                    "vhdx",
                    String::new(),
                    window,
                    cx,
                );
                let add = move |s: &mut Self, path| {
                    queue(
                        s,
                        NewDriveKind::NewVhd {
                            path,
                            size_gb,
                            dynamic,
                        },
                    );
                };
                self.when_picked(picked, add, window, cx);
            }
            Adding::Nic => {}
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::format_size;

    #[test]
    fn sizes_use_the_larger_unit_that_fits() {
        assert_eq!(format_size(0), "");
        assert_eq!(format_size(4 << 20), "4 MB");
        assert_eq!(format_size(3 << 29), "1.5 GB");
    }
}
