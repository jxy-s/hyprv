//! The difference between two [`Form`]s, as a list of work. The Save button, the markers
//! in the navigation, saving, and keeping failed edits all read this one list.

use anyhow::Result;
use hyprv_core::{
    model::{NetworkAdapter, NicAdvancedFeatures, NicOffloadFeatures, VlanConfig},
    settings::Settings,
    vm::{
        DvdDrive, HardDisk, IntegrationService, MemoryConfig, ProcessorConfig, SerialPort,
        VmManager,
    },
};

use super::form::{
    AutoActions, BootDevice, BootId, Checkpoints, Debugger, DiskEdit, DvdEdit, Facts, Form, Gates,
    NewDrive, NewDriveKind, NicEdit, Rdp, SECURE_BOOT_TEMPLATES, Section, SecureBoot,
};

const NEEDS_OFF: &str = "Turn the virtual machine off to change this.";

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Name(String),
    Notes(String),
    Memory {
        value: MemoryConfig,
        /// Only the limit per NUMA node, which is shown with the processor's.
        node_only: bool,
    },
    Processor(ProcessorConfig),
    SecureBoot {
        value: SecureBoot,
        new_template: bool,
    },
    BootOrder(Vec<BootDevice>),
    Checkpoints {
        value: Checkpoints,
        moved: bool,
    },
    SmartPaging(String),
    SerialPort(SerialPort),
    Debugger(Debugger),
    AutoActions(AutoActions),
    Tpm(bool),
    EncryptState(bool),
    Shielded(bool),
    Disc {
        drive: DvdDrive,
        iso: String,
    },
    RemoveDvd(DvdDrive),
    DetachDisk(HardDisk),
    DiskLimits(HardDisk),
    AddDrive(NewDrive),
    Integration(IntegrationService),
    Nic {
        guid: String,
        edit: NicChange,
    },
    RemoveNic {
        guid: String,
    },
    AddNic(String),
    Rdp(Rdp),
}

#[derive(Clone, Debug, PartialEq)]
pub enum NicChange {
    Switch(String),
    Mac { dynamic: bool, address: String },
    Vlan(VlanConfig),
    Advanced(NicAdvancedFeatures),
    Bandwidth { max_bps: u64, min_bps: u64 },
    ProtectedNetwork(bool),
    DeviceNaming(bool),
    Offload(NicOffloadFeatures),
}

/// Everything that differs, in the order it is applied.
pub fn changes(original: &Form, edited: &Form) -> Vec<Change> {
    // Naming every field makes the compiler point here when one is added.
    let Form {
        name,
        notes,
        memory,
        processor,
        boot_order,
        secure_boot,
        tpm,
        encrypt_state,
        shielded,
        auto_actions,
        checkpoints,
        smart_paging_location,
        serial_ports,
        integration,
        disks,
        dvds,
        new_drives,
        nics,
        new_nics,
        rdp,
        debugger,
    } = edited;
    let mut list = Vec::new();

    if *name != original.name {
        list.push(Change::Name(name.clone()));
    }
    if *notes != original.notes {
        list.push(Change::Notes(notes.clone()));
    }
    let memory = effective_memory(memory, &original.memory);
    if memory != original.memory {
        list.push(memory_change(memory, &original.memory));
    }
    if *processor != original.processor {
        list.push(Change::Processor(processor.clone()));
    }
    if *secure_boot != original.secure_boot {
        list.push(Change::SecureBoot {
            value: *secure_boot,
            new_template: secure_boot.template != original.secure_boot.template,
        });
    }
    if *boot_order != original.boot_order {
        list.push(Change::BootOrder(boot_order.clone()));
    }
    let checkpoints = Checkpoints {
        location: checkpoints.location.trim().to_owned(),
        ..*checkpoints
    };
    if checkpoints != original.checkpoints {
        list.push(Change::Checkpoints {
            moved: checkpoints.location != original.checkpoints.location,
            value: checkpoints,
        });
    }
    let smart_paging = smart_paging_location.trim();
    if smart_paging != original.smart_paging_location {
        list.push(Change::SmartPaging(smart_paging.to_owned()));
    }
    for (new, old) in serial_ports.iter().zip(&original.serial_ports) {
        let path = new.path.trim();
        if path != old.path {
            list.push(Change::SerialPort(SerialPort {
                path: path.to_owned(),
                ..new.clone()
            }));
        }
    }
    let debugger = Debugger {
        exe: debugger.exe.trim().to_owned(),
        args: debugger.args.trim().to_owned(),
    };
    if debugger != original.debugger {
        list.push(Change::Debugger(debugger));
    }
    if *auto_actions != original.auto_actions {
        list.push(Change::AutoActions(*auto_actions));
    }
    // A shielded VM can't lose its TPM or encryption, so shielding goes off before them
    // and comes on after them.
    let shielding = (*shielded != original.shielded).then_some(Change::Shielded(*shielded));
    if !shielded {
        list.extend(shielding.clone());
    }
    if *tpm != original.tpm {
        list.push(Change::Tpm(*tpm));
    }
    if *encrypt_state != original.encrypt_state {
        list.push(Change::EncryptState(*encrypt_state));
    }
    if *shielded {
        list.extend(shielding);
    }
    for DvdEdit { drive, iso, remove } in dvds {
        let iso = iso.trim();
        if *remove {
            list.push(Change::RemoveDvd(drive.clone()));
        } else if iso != drive.media_path {
            list.push(Change::Disc {
                drive: drive.clone(),
                iso: iso.to_owned(),
            });
        }
    }
    for (DiskEdit { disk, detach }, old) in disks.iter().zip(&original.disks) {
        if *detach {
            list.push(Change::DetachDisk(disk.clone()));
        } else if *disk != old.disk {
            list.push(Change::DiskLimits(disk.clone()));
        }
    }
    list.extend(new_drives.iter().cloned().map(Change::AddDrive));
    for (new, old) in integration.iter().zip(&original.integration) {
        if new != old {
            list.push(Change::Integration(new.clone()));
        }
    }
    for (NicEdit { adapter, remove }, old) in nics.iter().zip(&original.nics) {
        let guid = &adapter.nic_guid;
        if *remove {
            list.push(Change::RemoveNic { guid: guid.clone() });
        } else {
            let edits = nic_changes(&old.adapter, adapter).into_iter().flatten();
            list.extend(edits.map(|edit| Change::Nic {
                guid: guid.clone(),
                edit,
            }));
        }
    }
    list.extend(new_nics.iter().cloned().map(Change::AddNic));
    if rdp.custom != original.rdp.custom || rdp.custom && rdp.options != original.rdp.options {
        list.push(Change::Rdp(rdp.clone()));
    }
    list
}

fn nic_changes(old: &NetworkAdapter, new: &NetworkAdapter) -> [Option<NicChange>; 8] {
    let NetworkAdapter {
        switch_name,
        mac_address,
        dynamic_mac,
        vlan,
        advanced,
        offload,
        cluster_monitored,
        bandwidth_max_bps,
        bandwidth_min_bps,
        device_naming,
        nic_guid: _,
        name: _,
        ipv4: _,
        ipv6: _,
        connected: _,
    } = new;
    let vlan = effective_vlan(vlan);
    let mut offload = *offload;
    if !offload.ipsec_offload {
        offload.ipsec_offload_max_sa = old.offload.ipsec_offload_max_sa;
    }
    let mac_changed =
        *dynamic_mac != old.dynamic_mac || !dynamic_mac && *mac_address != old.mac_address;
    [
        (*switch_name != old.switch_name).then(|| NicChange::Switch(switch_name.clone())),
        mac_changed.then(|| NicChange::Mac {
            dynamic: *dynamic_mac,
            address: mac_address.clone(),
        }),
        (vlan != effective_vlan(&old.vlan)).then_some(NicChange::Vlan(vlan)),
        (*advanced != old.advanced).then_some(NicChange::Advanced(*advanced)),
        ((*bandwidth_max_bps, *bandwidth_min_bps)
            != (old.bandwidth_max_bps, old.bandwidth_min_bps))
            .then_some(NicChange::Bandwidth {
                max_bps: *bandwidth_max_bps,
                min_bps: *bandwidth_min_bps,
            }),
        (*cluster_monitored != old.cluster_monitored)
            .then_some(NicChange::ProtectedNetwork(*cluster_monitored)),
        (*device_naming != old.device_naming).then_some(NicChange::DeviceNaming(*device_naming)),
        (offload != old.offload).then_some(NicChange::Offload(offload)),
    ]
}

fn memory_change(value: MemoryConfig, old: &MemoryConfig) -> Change {
    let node_only = value
        == MemoryConfig {
            max_memory_per_numa_node_mb: value.max_memory_per_numa_node_mb,
            ..old.clone()
        };
    Change::Memory { value, node_only }
}

/// Without dynamic memory the bounds do nothing and Hyper-V picks its own.
fn effective_memory(new: &MemoryConfig, old: &MemoryConfig) -> MemoryConfig {
    let mut memory = new.clone();
    if !memory.dynamic_enabled {
        memory.min_mb = old.min_mb;
        memory.max_mb = old.max_mb;
    }
    memory
}

/// Only what the mode uses, so an ID typed for another mode isn't a change.
fn effective_vlan(vlan: &VlanConfig) -> VlanConfig {
    let mut used = VlanConfig {
        mode: vlan.mode,
        ..Default::default()
    };
    match vlan.mode {
        1 => used.access_vlan_id = vlan.access_vlan_id.max(1),
        2 => {
            used.native_vlan_id = vlan.native_vlan_id;
            used.trunk_vlan_list.clone_from(&vlan.trunk_vlan_list);
        }
        3 => {
            used.primary_vlan_id = vlan.primary_vlan_id;
            used.pvlan_mode = vlan.pvlan_mode.max(1);
            if used.pvlan_mode == 3 {
                used.secondary_vlan_list
                    .clone_from(&vlan.secondary_vlan_list);
            } else {
                used.secondary_vlan_id = vlan.secondary_vlan_id;
            }
        }
        _ => {}
    }
    used
}

/// The part of a change Hyper-V accepts now, and why the rest has to wait.
pub struct Admitted {
    pub now: Option<Change>,
    pub blocked: Option<&'static str>,
}

impl Change {
    pub fn section(&self) -> Section {
        match self {
            Self::Name(_) => Section::Name,
            Self::Notes(_) => Section::Notes,
            Self::Memory {
                node_only: false, ..
            } => Section::Memory,
            Self::Memory { .. } | Self::Processor(_) => Section::Processor,
            Self::BootOrder(_) => Section::Firmware,
            Self::SecureBoot { .. } | Self::Tpm(_) | Self::EncryptState(_) | Self::Shielded(_) => {
                Section::Security
            }
            Self::Checkpoints { .. } => Section::Checkpoints,
            Self::SmartPaging(_) => Section::SmartPaging,
            Self::SerialPort(_) => Section::ComPorts,
            Self::Debugger(_) => Section::Debugger,
            Self::AutoActions(_) => Section::AutoActions,
            Self::Disc { .. }
            | Self::RemoveDvd(_)
            | Self::DetachDisk(_)
            | Self::DiskLimits(_)
            | Self::AddDrive(_) => Section::Storage,
            Self::Integration(_) => Section::Integration,
            Self::Nic { .. } | Self::RemoveNic { .. } | Self::AddNic(_) => Section::Network,
            Self::Rdp(_) => Section::RemoteDesktop,
        }
    }

    /// Names the change in front of an error.
    pub fn label(&self) -> String {
        let label = match self {
            Self::Name(_) => "Name",
            Self::Notes(_) => "Notes",
            Self::Memory {
                node_only: false, ..
            } => "Memory",
            Self::Memory { .. } => "Max memory per node",
            Self::Processor(_) => "Processor",
            Self::SecureBoot { .. } => "Secure Boot",
            Self::BootOrder(_) => "Boot order",
            Self::Checkpoints { .. } => "Checkpoints",
            Self::SmartPaging(_) => "Smart paging location",
            Self::SerialPort(port) => &port.name,
            Self::Debugger(_) => "Debugger",
            Self::AutoActions(_) => "Automatic actions",
            Self::Tpm(_) => "Trusted Platform Module",
            Self::EncryptState(_) => "State encryption",
            Self::Shielded(_) => "Shielding",
            Self::Disc { drive, .. } => &drive.label,
            Self::RemoveDvd(drive) => return format!("Remove {}", drive.label),
            Self::DetachDisk(disk) => return format!("Detach {}", disk.path),
            Self::DiskLimits(disk) => return format!("QoS of {}", disk.path),
            Self::AddDrive(drive) => match &drive.kind {
                NewDriveKind::Dvd => "Add DVD drive",
                NewDriveKind::Vhd { path } => return format!("Attach {path}"),
                NewDriveKind::NewVhd { path, .. } => return format!("Create {path}"),
                NewDriveKind::Physical { label, .. } => return format!("Attach {label}"),
            },
            Self::Integration(service) => &service.display_name,
            Self::Nic { edit, .. } => match edit {
                NicChange::Switch(_) => "Network adapter switch",
                NicChange::Mac { .. } => "Network adapter MAC address",
                NicChange::Vlan(_) => "Network adapter VLAN",
                NicChange::Advanced(_) => "Network adapter advanced features",
                NicChange::Bandwidth { .. } => "Network adapter bandwidth",
                NicChange::ProtectedNetwork(_) => "Network adapter protected network",
                NicChange::DeviceNaming(_) => "Network adapter device naming",
                NicChange::Offload(_) => "Network adapter hardware acceleration",
            },
            Self::RemoveNic { .. } => "Remove network adapter",
            Self::AddNic(_) => "Add network adapter",
            Self::Rdp(_) => "Remote Desktop",
        };
        label.to_owned()
    }

    /// Splits off what the VM's state rules out. The state can change after an edit.
    pub fn admit(self, original: &Form, gates: &Gates, facts: &Facts) -> Admitted {
        // The part that is allowed, for changes that combine several settings.
        let part = |whole: &Change, part: Change, unchanged: bool, blocked| Admitted {
            blocked: (part != *whole).then_some(blocked),
            now: (!unchanged).then_some(part),
        };
        let allowed = match &self {
            Self::Memory { value: new, .. } if !gates.off => {
                let live = if gates.live {
                    MemoryConfig {
                        target_buffer_pct: new.target_buffer_pct,
                        priority: new.priority,
                        ..original.memory.clone()
                    }
                } else {
                    original.memory.clone()
                };
                let unchanged = live == original.memory;
                let live = memory_change(live, &original.memory);
                return part(&self, live, unchanged, NEEDS_OFF);
            }
            Self::Processor(new) if !gates.off => {
                let live = if gates.live {
                    ProcessorConfig {
                        reservation_pct: new.reservation_pct,
                        limit_pct: new.limit_pct,
                        weight: new.weight,
                        ..original.processor.clone()
                    }
                } else {
                    original.processor.clone()
                };
                let unchanged = live == original.processor;
                return part(&self, Self::Processor(live), unchanged, NEEDS_OFF);
            }
            Self::AutoActions(new) if !gates.off => {
                let live = AutoActions {
                    stop: original.auto_actions.stop,
                    ..*new
                };
                let unchanged = live == original.auto_actions;
                return part(&self, Self::AutoActions(live), unchanged, NEEDS_OFF);
            }
            Self::Checkpoints { value, moved: true } if !gates.no_checkpoints => {
                let value = Checkpoints {
                    location: original.checkpoints.location.clone(),
                    ..value.clone()
                };
                let unchanged = value == original.checkpoints;
                let rest = Self::Checkpoints {
                    value,
                    moved: false,
                };
                let blocked = "The file location can only be changed while the VM has no \
                               checkpoints.";
                return part(&self, rest, unchanged, blocked);
            }
            Self::SecureBoot { .. }
            | Self::BootOrder(_)
            | Self::Tpm(_)
            | Self::EncryptState(_)
            | Self::Shielded(_)
            | Self::Nic {
                edit: NicChange::Mac { .. },
                ..
            }
            | Self::AddDrive(NewDrive {
                kind: NewDriveKind::Physical { .. },
                ..
            }) => gates.off,
            Self::AddDrive(drive) => gates.drives_on(facts.controller(&drive.place.controller_ref)),
            Self::RemoveDvd(DvdDrive { controller, .. })
            | Self::DetachDisk(HardDisk { controller, .. }) => {
                gates.drives_on(facts.controller_labelled(controller))
            }
            Self::RemoveNic { .. } | Self::AddNic(_) => gates.hotplug_nics,
            _ => true,
        };
        if allowed {
            Admitted {
                now: Some(self),
                blocked: None,
            }
        } else {
            Admitted {
                now: None,
                blocked: Some(NEEDS_OFF),
            }
        }
    }

    /// Blocks until Hyper-V has confirmed the change.
    pub fn apply(&self, vms: &VmManager, settings: &Settings, vm: &str) -> Result<()> {
        match self {
            Self::Name(name) => vms.rename_vm(vm, name),
            Self::Notes(notes) => vms.set_notes(vm, notes),
            Self::Memory { value, .. } => vms.set_memory_config(vm, value),
            Self::Processor(processor) => vms.set_processor_config(vm, processor),
            Self::SecureBoot {
                value,
                new_template,
            } => {
                let template = new_template.then(|| SECURE_BOOT_TEMPLATES[value.template].1);
                vms.set_secure_boot(vm, value.enabled, template)
            }
            Self::BootOrder(devices) => {
                let mut codes = Vec::new();
                let mut sources = Vec::new();
                for device in devices {
                    match &device.id {
                        BootId::Code(code) => codes.push(*code),
                        BootId::Source(source) => sources.push(source.clone()),
                    }
                }
                // Only one of them is ever filled; the other call does nothing.
                vms.set_boot_order_gen1(vm, &codes)?;
                vms.set_boot_order(vm, &sources)
            }
            Self::Checkpoints { value, moved } => {
                let location = moved.then_some(value.location.as_str());
                vms.set_checkpoint_config(vm, value.kind, value.automatic, location)
            }
            Self::SmartPaging(path) => vms.set_smart_paging_file_location(vm, path),
            Self::SerialPort(port) => {
                vms.set_serial_port_connection(vm, &port.port_ref, Some(&port.path))
            }
            Self::Debugger(debugger) => {
                settings.set_vm_debugger(vm, Some(&debugger.exe), Some(&debugger.args));
                Ok(())
            }
            Self::AutoActions(a) => vms.set_automatic_actions(vm, a.start, a.stop, a.delay_seconds),
            Self::Tpm(on) => vms.set_vm_tpm(vm, *on),
            Self::EncryptState(on) => vms.set_vm_state_encryption(vm, *on),
            Self::Shielded(on) => vms.set_vm_shielded(vm, *on),
            Self::Disc { drive, iso } => {
                vms.set_dvd_media(vm, &drive.drive_ref, Some(&drive.media_ref), Some(iso))
            }
            Self::RemoveDvd(drive) => {
                vms.remove_dvd_drive(vm, &drive.drive_ref, Some(&drive.media_ref))
            }
            Self::DetachDisk(disk) => vms.detach_vhd(vm, Some(&disk.vhd_ref), &disk.drive_ref),
            Self::DiskLimits(disk) => {
                vms.set_disk_qos(vm, &disk.vhd_ref, disk.iops_min, disk.iops_max)
            }
            Self::AddDrive(NewDrive { kind, place }) => {
                let controller = Some(place.controller_ref.as_str());
                let slot = Some(place.slot);
                match kind {
                    NewDriveKind::Dvd => vms.add_dvd_drive(vm, controller, slot),
                    NewDriveKind::Vhd { path } => vms.attach_vhd(vm, path, controller, slot),
                    NewDriveKind::NewVhd {
                        path,
                        size_gb,
                        dynamic,
                    } => vms.create_and_attach_vhd(
                        vm,
                        path,
                        size_gb << 30,
                        *dynamic,
                        controller,
                        slot,
                    ),
                    NewDriveKind::Physical { device_path, .. } => {
                        vms.attach_physical_disk(vm, device_path, controller, slot)
                    }
                }
            }
            Self::Integration(service) => {
                vms.set_integration_service_enabled(vm, &service.class_name, service.enabled)
            }
            Self::Nic { guid, edit } => match edit {
                NicChange::Switch(name) => vms.set_network_adapter_switch(vm, guid, Some(name)),
                NicChange::Mac { dynamic, address } => {
                    vms.set_network_adapter_mac(vm, guid, *dynamic, address)
                }
                NicChange::Vlan(vlan) => vms.set_network_adapter_vlan(vm, guid, vlan),
                NicChange::Advanced(features) => {
                    vms.set_network_adapter_advanced(vm, guid, features)
                }
                NicChange::Bandwidth { max_bps, min_bps } => {
                    vms.set_network_adapter_bandwidth(vm, guid, *max_bps, *min_bps)
                }
                NicChange::ProtectedNetwork(on) => {
                    vms.set_network_adapter_protected_network(vm, guid, *on)
                }
                NicChange::DeviceNaming(on) => vms.set_network_adapter_device_naming(vm, guid, *on),
                NicChange::Offload(features) => vms.set_network_adapter_offload(vm, guid, features),
            },
            Self::RemoveNic { guid } => vms.remove_network_adapter(vm, guid),
            Self::AddNic(switch) => vms.add_network_adapter(vm, Some(switch)),
            Self::Rdp(rdp) => {
                if rdp.custom {
                    settings.set_rdp_options_override(vm, &rdp.options);
                } else {
                    settings.clear_rdp_options_override(vm);
                }
                Ok(())
            }
        }
    }

    /// Puts the edit back into a form that was read again. An edit of a device that is
    /// gone is dropped.
    pub fn restore(&self, form: &mut Form) {
        let dvd = |form: &mut Form, drive: &DvdDrive, edit: &dyn Fn(&mut DvdEdit)| {
            let found = |d: &&mut DvdEdit| d.drive.drive_ref == drive.drive_ref;
            form.dvds.iter_mut().find(found).map(edit);
        };
        let disk = |form: &mut Form, disk: &HardDisk, edit: &dyn Fn(&mut DiskEdit)| {
            let found = |d: &&mut DiskEdit| d.disk.drive_ref == disk.drive_ref;
            form.disks.iter_mut().find(found).map(edit);
        };
        match self {
            Self::Name(name) => form.name.clone_from(name),
            Self::Notes(notes) => form.notes.clone_from(notes),
            Self::Memory { value, .. } => form.memory = value.clone(),
            Self::Processor(processor) => form.processor = processor.clone(),
            Self::SecureBoot { value, .. } => form.secure_boot = *value,
            // Drives may have come or gone in the same save.
            Self::BootOrder(devices) => form.boot_order.sort_by_key(|device| {
                let position = devices.iter().position(|d| d.id == device.id);
                position.unwrap_or(usize::MAX)
            }),
            Self::Checkpoints { value, .. } => form.checkpoints = value.clone(),
            Self::SmartPaging(path) => form.smart_paging_location.clone_from(path),
            Self::SerialPort(port) => {
                let mut ports = form.serial_ports.iter_mut();
                if let Some(found) = ports.find(|p| p.port_ref == port.port_ref) {
                    found.path.clone_from(&port.path);
                }
            }
            Self::Debugger(debugger) => form.debugger = debugger.clone(),
            Self::AutoActions(actions) => form.auto_actions = *actions,
            Self::Tpm(on) => form.tpm = *on,
            Self::EncryptState(on) => form.encrypt_state = *on,
            Self::Shielded(on) => form.shielded = *on,
            Self::Disc { drive, iso } => dvd(form, drive, &|d| d.iso.clone_from(iso)),
            Self::RemoveDvd(drive) => dvd(form, drive, &|d| d.remove = true),
            Self::DetachDisk(gone) => disk(form, gone, &|d| d.detach = true),
            Self::DiskLimits(new) => disk(form, new, &|d| {
                d.disk.iops_min = new.iops_min;
                d.disk.iops_max = new.iops_max;
            }),
            Self::AddDrive(drive) => form.new_drives.push(drive.clone()),
            Self::Integration(service) => {
                let mut services = form.integration.iter_mut();
                if let Some(found) = services.find(|s| s.class_name == service.class_name) {
                    found.enabled = service.enabled;
                }
            }
            Self::Nic { guid, edit } => {
                let mut nics = form.nics.iter_mut().map(|n| &mut n.adapter);
                let Some(nic) = nics.find(|n| n.nic_guid == *guid) else {
                    return;
                };
                match edit {
                    NicChange::Switch(name) => nic.switch_name.clone_from(name),
                    NicChange::Mac { dynamic, address } => {
                        nic.dynamic_mac = *dynamic;
                        nic.mac_address.clone_from(address);
                    }
                    NicChange::Vlan(vlan) => nic.vlan = vlan.clone(),
                    NicChange::Advanced(features) => nic.advanced = *features,
                    NicChange::Bandwidth { max_bps, min_bps } => {
                        nic.bandwidth_max_bps = *max_bps;
                        nic.bandwidth_min_bps = *min_bps;
                    }
                    NicChange::ProtectedNetwork(on) => nic.cluster_monitored = *on,
                    NicChange::DeviceNaming(on) => nic.device_naming = *on,
                    NicChange::Offload(features) => nic.offload = *features,
                }
            }
            Self::RemoveNic { guid } => {
                let mut nics = form.nics.iter_mut();
                if let Some(nic) = nics.find(|n| n.adapter.nic_guid == *guid) {
                    nic.remove = true;
                }
            }
            Self::AddNic(switch) => form.new_nics.push(switch.clone()),
            Self::Rdp(rdp) => form.rdp = rdp.clone(),
        }
    }
}

/// `fresh` with the edits that are still wanted.
pub fn rebase<'a>(fresh: &Form, wanted: impl IntoIterator<Item = &'a Change>) -> Form {
    let mut form = fresh.clone();
    for change in wanted {
        change.restore(&mut form);
    }
    form
}

pub struct Failure {
    pub change: Change,
    pub reason: String,
}

/// Applies every change on its own, so one failure doesn't stop the others. Blocks.
pub fn save(
    original: &Form,
    changes: Vec<Change>,
    gates: &Gates,
    facts: &Facts,
    vms: &VmManager,
    settings: &Settings,
    vm: &str,
) -> Vec<Failure> {
    let mut failures = Vec::new();
    for change in changes {
        let Admitted { now, blocked } = change.clone().admit(original, gates, facts);
        let failed = now.and_then(|now| now.apply(vms, settings, vm).err());
        let reason = match (failed, blocked) {
            (None, None) => continue,
            (Some(e), _) => format!("{e:#}"),
            (None, Some(blocked)) => blocked.to_owned(),
        };
        hyprv_core::log!("[vm-settings] {vm} {}: {reason}", change.label());
        failures.push(Failure { change, reason });
    }
    failures
}

#[cfg(test)]
mod tests {
    use hyprv_core::{model::VmState, settings::AudioMode, vm::StorageController};

    use super::super::form::Place;
    use super::*;

    fn form() -> Form {
        let mut nic = NetworkAdapter {
            nic_guid: "nic".into(),
            mac_address: "00155D010203".into(),
            dynamic_mac: true,
            switch_name: "lan".into(),
            bandwidth_max_bps: 1_234_567,
            ..Default::default()
        };
        nic.offload.ipsec_offload = true;
        Form {
            name: "vm".into(),
            memory: MemoryConfig {
                startup_mb: 1024,
                dynamic_enabled: true,
                min_mb: 512,
                max_mb: 2048,
                ..Default::default()
            },
            boot_order: [1, 2, 0]
                .map(|code| BootDevice {
                    id: BootId::Code(code),
                    label: String::new(),
                })
                .into(),
            auto_actions: AutoActions {
                start: 3,
                stop: 3,
                delay_seconds: 0,
            },
            checkpoints: Checkpoints {
                kind: 3,
                automatic: false,
                location: "C:\\cp".into(),
            },
            smart_paging_location: "C:\\sp".into(),
            serial_ports: ["COM 1", "COM 2"]
                .map(|name| SerialPort {
                    port_ref: name.into(),
                    name: name.into(),
                    path: String::new(),
                })
                .into(),
            integration: ["Heartbeat", "VSS"]
                .map(|name| IntegrationService {
                    class_name: name.into(),
                    display_name: name.into(),
                    enabled: true,
                })
                .into(),
            disks: vec![DiskEdit {
                disk: HardDisk {
                    drive_ref: "disk".into(),
                    controller: "SCSI Controller 0".into(),
                    ..Default::default()
                },
                detach: false,
            }],
            dvds: vec![DvdEdit {
                drive: DvdDrive {
                    drive_ref: "dvd".into(),
                    controller: "IDE Controller 1".into(),
                    ..Default::default()
                },
                ..Default::default()
            }],
            nics: vec![NicEdit {
                adapter: nic,
                remove: false,
            }],
            ..Default::default()
        }
    }

    type Edit = fn(&mut Form);

    fn new_drive(kind: NewDriveKind) -> NewDrive {
        NewDrive {
            kind,
            place: Place::default(),
        }
    }

    /// One edit for each thing the dialog can change.
    const EDITS: &[Edit] = &[
        |f| f.name = "other".into(),
        |f| f.notes = "a\nb".into(),
        |f| f.memory.startup_mb = 2048,
        |f| f.memory.dynamic_enabled = false,
        |f| f.memory.min_mb = 256,
        |f| f.memory.max_mb = 4096,
        |f| f.memory.target_buffer_pct = 30,
        |f| f.memory.priority = 100,
        |f| f.memory.max_memory_per_numa_node_mb = 4096,
        |f| f.processor.count = 4,
        |f| f.processor.reservation_pct = 1500,
        |f| f.processor.limit_pct = 50_000,
        |f| f.processor.weight = 200,
        |f| f.processor.limit_processor_features = true,
        |f| f.processor.max_processors_per_numa_node = 4,
        |f| f.processor.max_numa_nodes_per_socket = 2,
        |f| f.processor.hw_threads_per_core = 1,
        |f| f.boot_order.swap(0, 2),
        |f| f.secure_boot.enabled = true,
        |f| f.secure_boot.template = 1,
        |f| f.tpm = true,
        |f| f.encrypt_state = true,
        |f| f.shielded = true,
        |f| f.auto_actions.start = 2,
        |f| f.auto_actions.stop = 4,
        |f| f.auto_actions.delay_seconds = 30,
        |f| f.checkpoints.kind = 5,
        |f| f.checkpoints.automatic = true,
        |f| f.checkpoints.location = "D:\\cp".into(),
        |f| f.smart_paging_location = "D:\\sp".into(),
        |f| f.serial_ports[0].path = r"\\.\pipe\a".into(),
        |f| f.serial_ports[1].path = r"\\.\pipe\b".into(),
        |f| f.integration[1].enabled = false,
        |f| f.disks[0].detach = true,
        |f| f.disks[0].disk.iops_min = 100,
        |f| f.disks[0].disk.iops_max = 200,
        |f| f.dvds[0].iso = "C:\\a.iso".into(),
        |f| f.dvds[0].remove = true,
        |f| f.new_drives.push(new_drive(NewDriveKind::Dvd)),
        |f| {
            f.new_drives
                .push(new_drive(NewDriveKind::Vhd { path: "a".into() }))
        },
        |f| f.nics[0].adapter.switch_name.clear(),
        |f| f.nics[0].adapter.dynamic_mac = false,
        |f| f.nics[0].adapter.vlan.mode = 2,
        |f| f.nics[0].adapter.advanced.mac_spoofing = true,
        |f| f.nics[0].adapter.advanced.dhcp_guard = true,
        |f| f.nics[0].adapter.advanced.router_guard = true,
        |f| f.nics[0].adapter.advanced.nic_teaming = true,
        |f| f.nics[0].adapter.advanced.port_mirroring = 1,
        |f| f.nics[0].adapter.advanced.ieee_priority_tag = true,
        |f| f.nics[0].adapter.offload.vmq = true,
        |f| f.nics[0].adapter.offload.sriov = true,
        |f| f.nics[0].adapter.offload.ipsec_offload = false,
        |f| f.nics[0].adapter.offload.ipsec_offload_max_sa = 100,
        |f| f.nics[0].adapter.cluster_monitored = false,
        |f| f.nics[0].adapter.bandwidth_max_bps = 0,
        |f| f.nics[0].adapter.bandwidth_min_bps = 5_000_000,
        |f| f.nics[0].adapter.device_naming = true,
        |f| f.nics[0].remove = true,
        |f| f.new_nics.push("lan".into()),
        |f| f.rdp.custom = true,
        |f| f.debugger.exe = "kd".into(),
        |f| f.debugger.args = "-k".into(),
    ];

    #[test]
    fn no_edits_give_no_changes() {
        assert_eq!(changes(&form(), &form()), []);
    }

    #[test]
    fn each_edit_gives_one_change_that_can_be_restored() {
        let original = form();
        for (index, edit) in EDITS.iter().enumerate() {
            let mut edited = original.clone();
            edit(&mut edited);
            let list = changes(&original, &edited);
            assert_eq!(list.len(), 1, "edit {index}: {list:?}");
            assert_eq!(rebase(&original, &list), edited, "edit {index}");
        }
    }

    #[test]
    fn each_vlan_field_gives_one_change_in_its_mode() {
        type EditVlan = fn(&mut VlanConfig);
        let edits: [(u16, u8, EditVlan); 7] = [
            (1, 0, |v| v.access_vlan_id = 5),
            (2, 0, |v| v.native_vlan_id = 5),
            (2, 0, |v| v.trunk_vlan_list = vec![5]),
            (3, 1, |v| v.primary_vlan_id = 5),
            (3, 1, |v| v.secondary_vlan_id = 5),
            (3, 1, |v| v.pvlan_mode = 2),
            (3, 3, |v| v.secondary_vlan_list = vec![5]),
        ];
        for (mode, pvlan_mode, edit) in edits {
            let mut original = form();
            original.nics[0].adapter.vlan.mode = mode;
            original.nics[0].adapter.vlan.pvlan_mode = pvlan_mode;
            let mut edited = original.clone();
            edit(&mut edited.nics[0].adapter.vlan);
            assert_eq!(changes(&original, &edited).len(), 1, "mode {mode}");
            // The same edit means nothing while the adapter is untagged.
            original.nics[0].adapter.vlan.mode = 0;
            edited.nics[0].adapter.vlan.mode = 0;
            assert_eq!(changes(&original, &edited), [], "mode {mode}");
        }
    }

    #[test]
    fn every_rdp_option_counts_only_while_it_overrides_the_defaults() {
        let edits: [Edit; 11] = [
            |f| f.rdp.options.audio_mode = AudioMode::None,
            |f| f.rdp.options.redirect_clipboard ^= true,
            |f| f.rdp.options.redirect_drives ^= true,
            |f| f.rdp.options.redirect_devices ^= true,
            |f| f.rdp.options.redirect_smart_cards ^= true,
            |f| f.rdp.options.redirect_ports ^= true,
            |f| f.rdp.options.audio_capture_redirect ^= true,
            |f| f.rdp.options.initial_desktop_width += 1,
            |f| f.rdp.options.initial_desktop_height += 1,
            |f| f.rdp.options.color_depth = 16,
            |f| f.rdp.options.dpi_scale_override_percent = 150,
        ];
        for custom in [false, true] {
            let mut original = form();
            original.rdp.custom = custom;
            for (index, edit) in edits.iter().enumerate() {
                let mut edited = original.clone();
                edit(&mut edited);
                let count = changes(&original, &edited).len();
                assert_eq!(count, usize::from(custom), "option {index}");
            }
        }
    }

    #[test]
    fn edits_without_effect_are_not_changes() {
        let edits: [Edit; 5] = [
            |f| f.nics[0].adapter.mac_address = "0015".into(),
            |f| f.dvds[0].iso = "  ".into(),
            |f| f.serial_ports[0].path = " ".into(),
            |f| f.smart_paging_location.push(' '),
            |f| f.checkpoints.location.push(' '),
        ];
        for (index, edit) in edits.iter().enumerate() {
            let mut edited = form();
            edit(&mut edited);
            assert_eq!(changes(&form(), &edited), [], "edit {index}");
        }
        let mut original = form();
        original.memory.dynamic_enabled = false;
        let mut edited = original.clone();
        edited.memory.min_mb = 1;
        edited.memory.max_mb = 9;
        assert_eq!(changes(&original, &edited), []);
    }

    #[test]
    fn a_removed_device_ignores_its_other_edits() {
        let mut edited = form();
        edited.nics[0].remove = true;
        edited.nics[0].adapter.advanced.mac_spoofing = true;
        edited.dvds[0].remove = true;
        edited.dvds[0].iso = "a".into();
        edited.disks[0].detach = true;
        edited.disks[0].disk.iops_max = 1;
        assert_eq!(changes(&form(), &edited).len(), 3);
    }

    #[test]
    fn shielding_goes_off_before_what_it_protects_and_on_after() {
        let mut plain = form();
        plain.notes = String::new();
        let mut shielded = plain.clone();
        (shielded.tpm, shielded.encrypt_state, shielded.shielded) = (true, true, true);
        let on = changes(&plain, &shielded);
        assert_eq!(on.last(), Some(&Change::Shielded(true)));
        let off = changes(&shielded, &plain);
        assert_eq!(off.first(), Some(&Change::Shielded(false)));
    }

    #[test]
    fn a_running_vm_takes_only_the_live_part() {
        let vm = |state| hyprv_core::model::VirtualMachine {
            state,
            generation: 1,
            ..Default::default()
        };
        let controller = |label: &str, is_scsi| StorageController {
            label: label.into(),
            is_scsi,
            ..Default::default()
        };
        let facts = Facts {
            controllers: vec![
                controller("IDE Controller 1", false),
                controller("SCSI Controller 0", true),
            ],
            ..Default::default()
        };
        let original = form();
        let mut edited = form();
        edited.memory.startup_mb = 4096;
        edited.memory.priority = 7;
        let memory = changes(&original, &edited).remove(0);

        let admit = |change: &Change, state| {
            let gates = Gates::new(&vm(state));
            let admitted = change.clone().admit(&original, &gates, &facts);
            (admitted.now, admitted.blocked.is_some())
        };
        assert_eq!(admit(&memory, VmState::Off), (Some(memory.clone()), false));
        let weight = Change::Memory {
            value: MemoryConfig {
                priority: 7,
                ..original.memory.clone()
            },
            node_only: false,
        };
        assert_eq!(admit(&memory, VmState::Running), (Some(weight), true));
        assert_eq!(admit(&memory, VmState::Saved), (None, true));

        let disk = Change::DetachDisk(original.disks[0].disk.clone());
        let dvd = Change::RemoveDvd(original.dvds[0].drive.clone());
        assert!(!admit(&disk, VmState::Running).1);
        assert!(admit(&dvd, VmState::Running).1);
        assert!(admit(&disk, VmState::Saved).1);
        assert!(admit(&Change::AddNic(String::new()), VmState::Running).1);
    }

    #[test]
    fn a_kept_boot_order_survives_a_new_device() {
        let mut edited = form();
        edited.boot_order.rotate_left(1);
        let list = changes(&form(), &edited);
        let mut fresh = form();
        let added = BootDevice {
            id: BootId::Code(3),
            label: String::new(),
        };
        fresh.boot_order.insert(0, added.clone());
        let mut expected = edited.boot_order;
        expected.push(added);
        assert_eq!(rebase(&fresh, &list).boot_order, expected);
    }
}
