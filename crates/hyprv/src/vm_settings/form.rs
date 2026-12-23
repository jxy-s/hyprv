//! What the dialog edits. The same type holds the values Hyper-V reported and the ones
//! on screen; [`super::changes`] turns the difference into work.

use anyhow::Result;
use hyprv_core::{
    model::{NetworkAdapter, VirtualMachine, VmState},
    settings::{RdpOptions, Settings},
    vm::{
        BootEntry, DvdDrive, Gen1BootEntry, HardDisk, IntegrationService, MemoryConfig,
        ProcessorConfig, SerialPort, StorageController, VmManager,
    },
};

/// Secure Boot templates in display order, as Hyper-V identifies them.
pub const SECURE_BOOT_TEMPLATES: [(&str, &str); 3] = [
    ("Microsoft Windows", "1734c6e8-3154-4dda-ba5f-a874cc483422"),
    (
        "Microsoft UEFI Certificate Authority",
        "272e7447-90a4-4563-a4b9-8e4ab00526ce",
    ),
    (
        "Open Source Shielded VM",
        "4292d494-9bbe-49ae-8d4a-3c0e7d6a2e07",
    ),
];

/// A new field needs an entry in [`super::changes::changes`], which won't compile
/// without it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Form {
    pub name: String,
    pub notes: String,
    pub memory: MemoryConfig,
    pub processor: ProcessorConfig,
    pub boot_order: Vec<BootDevice>,
    pub secure_boot: SecureBoot,
    pub tpm: bool,
    pub encrypt_state: bool,
    pub shielded: bool,
    pub auto_actions: AutoActions,
    pub checkpoints: Checkpoints,
    pub smart_paging_location: String,
    pub serial_ports: Vec<SerialPort>,
    pub integration: Vec<IntegrationService>,
    pub disks: Vec<DiskEdit>,
    pub dvds: Vec<DvdEdit>,
    /// Drives to add, always empty in what Hyper-V reported.
    pub new_drives: Vec<NewDrive>,
    pub nics: Vec<NicEdit>,
    /// Switches of the adapters to add; an empty one means not connected.
    pub new_nics: Vec<String>,
    pub rdp: Rdp,
    pub debugger: Debugger,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootId {
    /// A device type of a generation 1 BIOS.
    Code(u16),
    /// A boot source reference of generation 2 firmware.
    Source(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootDevice {
    pub id: BootId,
    pub label: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SecureBoot {
    pub enabled: bool,
    /// Index into [`SECURE_BOOT_TEMPLATES`].
    pub template: usize,
}

/// The values are Hyper-V's: 2 to 4 for both actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AutoActions {
    pub start: u16,
    pub stop: u16,
    pub delay_seconds: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Checkpoints {
    /// Hyper-V's `UserSnapshotType`.
    pub kind: u16,
    pub automatic: bool,
    pub location: String,
}

/// `disk` holds the edited limits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiskEdit {
    pub disk: HardDisk,
    pub detach: bool,
}

/// `drive` is as reported; `iso` is the wanted disc.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DvdEdit {
    pub drive: DvdDrive,
    pub iso: String,
    pub remove: bool,
}

/// `adapter` holds the edited values. Its switch is empty when it isn't connected.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NicEdit {
    pub adapter: NetworkAdapter,
    pub remove: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rdp {
    /// Off while the VM follows the program's defaults.
    pub custom: bool,
    pub options: RdpOptions,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Debugger {
    pub exe: String,
    pub args: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Place {
    pub controller_ref: String,
    pub slot: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewDriveKind {
    Dvd,
    Vhd {
        path: String,
    },
    NewVhd {
        path: String,
        size_gb: u64,
        dynamic: bool,
    },
    Physical {
        device_path: String,
        label: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewDrive {
    pub kind: NewDriveKind,
    pub place: Place,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Memory,
    Processor,
    Firmware,
    Security,
    Storage,
    Network,
    ComPorts,
    RemoteDesktop,
    Name,
    AutoActions,
    Checkpoints,
    SmartPaging,
    Integration,
    Notes,
    Debugger,
}

/// What Hyper-V accepts right now. Controls and saving both ask this.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gates {
    /// Memory size, processor topology, firmware, security, MAC addresses and
    /// controllers. A saved VM isn't off.
    pub off: bool,
    /// Memory and processor shares, and drives on a SCSI controller.
    pub live: bool,
    /// Adding and removing network adapters.
    pub hotplug_nics: bool,
    pub generation_2: bool,
    pub no_checkpoints: bool,
}

impl Gates {
    pub fn new(vm: &VirtualMachine) -> Self {
        let off = vm.state == VmState::Off;
        let live = matches!(vm.state, VmState::Off | VmState::Running | VmState::Paused);
        let generation_2 = vm.generation == 2;
        Self {
            off,
            live,
            hotplug_nics: off || live && generation_2,
            generation_2,
            no_checkpoints: vm.snapshots.is_empty(),
        }
    }

    /// Whether drives can come and go on this controller. IDE has no hot-plug.
    pub fn drives_on(&self, controller: Option<&StorageController>) -> bool {
        self.off || self.live && controller.is_some_and(|c| c.is_scsi)
    }
}

/// Facts the page needs besides the values it edits.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub generation_2: bool,
    pub controllers: Vec<StorageController>,
    pub switches: Vec<String>,
    /// Sections Hyper-V couldn't report, with the reason.
    pub unavailable: Vec<(Section, String)>,
}

impl Facts {
    pub fn controller(&self, controller_ref: &str) -> Option<&StorageController> {
        self.controllers
            .iter()
            .find(|c| c.controller_ref == controller_ref)
    }

    pub fn controller_labelled(&self, label: &str) -> Option<&StorageController> {
        self.controllers.iter().find(|c| c.label == label)
    }

    pub fn unavailable(&self, section: Section) -> Option<&str> {
        self.unavailable
            .iter()
            .find(|(s, _)| *s == section)
            .map(|(_, reason)| reason.as_str())
    }

    /// The value, or a default that is never written because the section is hidden.
    fn read<T: Default>(&mut self, sections: &[Section], value: Result<T>) -> T {
        value.unwrap_or_else(|e| {
            hyprv_core::log!("[vm-settings] cannot read {sections:?}: {e:#}");
            for &section in sections {
                self.unavailable.push((section, format!("{e:#}")));
            }
            T::default()
        })
    }
}

/// Reads everything. Blocks. Names, adapters and flags come from the last poll.
pub fn load(vms: &VmManager, settings: &Settings, vm: &VirtualMachine) -> (Form, Facts) {
    let started = std::time::Instant::now();
    let guid = vm.guid.as_str();
    let generation_2 = vm.generation == 2;
    let mut facts = Facts {
        generation_2,
        ..Default::default()
    };
    let action = |reported: u16| match reported {
        2..=4 => reported,
        _ => 3,
    };
    // Each read is a round trip to Hyper-V, and together they take over a second.
    let read = std::thread::scope(|scope| {
        let boot_order = scope.spawn(|| load_boot_order(vms, guid, generation_2));
        let security = scope.spawn(|| match generation_2 {
            true => vms.get_vm_security(guid),
            false => Ok(Default::default()),
        });
        let drives = scope.spawn(|| load_drives(vms, guid));
        let switches = scope.spawn(|| vms.get_virtual_switches());
        let memory = scope.spawn(|| vms.get_memory_config(guid));
        let processor = scope.spawn(|| vms.get_processor_config(guid));
        let serial_ports = scope.spawn(|| vms.get_serial_ports(guid));
        let integration = scope.spawn(|| vms.get_integration_services(guid));
        (
            join(boot_order),
            join(security),
            join(drives),
            join(switches),
            join(memory),
            join(processor),
            join(serial_ports),
            join(integration),
        )
    });
    let (boot_order, security, drives, switches, memory, processor, serial_ports, integration) =
        read;
    let security = facts.read(&[Section::Security], security);
    let Drives {
        controllers,
        dvds,
        disks,
    } = facts.read(&[Section::Storage], drives);
    facts.controllers = controllers;
    facts.switches = facts.read(&[Section::Network], switches);

    let form = Form {
        name: vm.element_name.clone(),
        notes: vm.notes.clone(),
        // The per-node limit is shown with the processor's.
        memory: facts.read(&[Section::Memory, Section::Processor], memory),
        processor: facts.read(&[Section::Processor], processor),
        boot_order: facts.read(&[Section::Firmware], boot_order),
        secure_boot: SecureBoot {
            enabled: vm.secure_boot_enabled.unwrap_or(false),
            template: template_index(&vm.secure_boot_template_id),
        },
        tpm: security.tpm_enabled.or(vm.tpm_enabled).unwrap_or(false),
        encrypt_state: security
            .encrypt_state
            .or(vm.encrypt_state_enabled)
            .unwrap_or(false),
        shielded: security.shielded.unwrap_or(false),
        auto_actions: AutoActions {
            start: action(vm.auto_start_action),
            stop: action(vm.auto_stop_action),
            delay_seconds: vm.auto_start_delay_seconds,
        },
        checkpoints: Checkpoints {
            kind: match vm.user_snapshot_type {
                kind @ 2..=5 => kind,
                _ => 3,
            },
            automatic: vm.automatic_checkpoints_enabled,
            location: vm.snapshot_data_root.clone(),
        },
        smart_paging_location: vm.swap_file_data_root.clone(),
        serial_ports: facts.read(&[Section::ComPorts], serial_ports),
        integration: facts.read(&[Section::Integration], integration),
        disks,
        dvds,
        new_drives: Vec::new(),
        nics: vm.network_adapters.iter().map(nic).collect(),
        new_nics: Vec::new(),
        rdp: Rdp {
            custom: settings.has_rdp_options_override(guid),
            options: settings.rdp_options_for(guid),
        },
        debugger: Debugger {
            exe: settings.vm_debugger_exe(guid),
            args: settings.vm_debugger_args(guid),
        },
    };
    hyprv_core::log!(
        "[vm-settings] {guid} read in {} ms",
        started.elapsed().as_millis()
    );
    (form, facts)
}

fn join<T>(thread: std::thread::ScopedJoinHandle<T>) -> T {
    thread
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn load_boot_order(vms: &VmManager, guid: &str, generation_2: bool) -> Result<Vec<BootDevice>> {
    if generation_2 {
        let device = |d: BootEntry| BootDevice {
            id: BootId::Source(d.reference),
            label: d.description,
        };
        return Ok(vms.get_boot_order(guid)?.into_iter().map(device).collect());
    }
    let device = |d: Gen1BootEntry| BootDevice {
        id: BootId::Code(d.code),
        label: d.description,
    };
    let devices = vms.get_boot_order_gen1(guid)?;
    Ok(devices.into_iter().map(device).collect())
}

#[derive(Default)]
pub struct Drives {
    pub controllers: Vec<StorageController>,
    pub dvds: Vec<DvdEdit>,
    pub disks: Vec<DiskEdit>,
}

pub fn load_drives(vms: &VmManager, guid: &str) -> Result<Drives> {
    let dvd = |drive: DvdDrive| DvdEdit {
        iso: drive.media_path.clone(),
        drive,
        remove: false,
    };
    let disk = |disk| DiskEdit {
        disk,
        detach: false,
    };
    std::thread::scope(|scope| {
        let controllers = scope.spawn(|| vms.get_storage_controllers(guid));
        let dvds = scope.spawn(|| vms.get_dvd_drives(guid));
        let disks = scope.spawn(|| vms.get_hard_disks(guid));
        Ok(Drives {
            controllers: join(controllers)?,
            dvds: join(dvds)?.into_iter().map(dvd).collect(),
            disks: join(disks)?.into_iter().map(disk).collect(),
        })
    })
}

fn nic(adapter: &NetworkAdapter) -> NicEdit {
    let mut adapter = adapter.clone();
    if !adapter.connected {
        adapter.switch_name.clear();
    }
    NicEdit {
        adapter,
        remove: false,
    }
}

/// An unknown template shows as the first one, and is kept until the user picks another.
fn template_index(id: &str) -> usize {
    let id = id.trim().trim_matches(['{', '}']);
    SECURE_BOOT_TEMPLATES
        .iter()
        .position(|(_, known)| known.eq_ignore_ascii_case(id))
        .unwrap_or(0)
}

/// Twelve digits as `00:15:5D:01:02:03`; anything else unchanged.
pub fn format_mac(mac: &str) -> String {
    if mac.len() != 12 || !mac.is_ascii() {
        return mac.to_owned();
    }
    let pairs: Vec<_> = (0..12).step_by(2).map(|at| &mac[at..at + 2]).collect();
    pairs.join(":")
}

pub fn parse_mac(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// `10,20,30-35`: runs of three or more become a range, and the order is kept.
pub fn format_vlans(ids: &[u16]) -> String {
    let mut parts = Vec::new();
    for run in ids.chunk_by(|a, b| a.checked_add(1) == Some(*b)) {
        match run {
            [first, _, .., last] => parts.push(format!("{first}-{last}")),
            _ => parts.extend(run.iter().map(u16::to_string)),
        }
    }
    parts.join(",")
}

/// IDs and ranges separated by commas or semicolons. Anything else is skipped.
pub fn parse_vlans(text: &str) -> Vec<u16> {
    let mut ids = Vec::new();
    for token in text.split([',', ';']) {
        let (first, last) = token.split_once('-').unwrap_or((token, token));
        if let (Ok(first), Ok(last)) = (first.trim().parse::<u32>(), last.trim().parse::<u32>()) {
            let range = first.min(last).max(1)..=first.max(last).min(4094);
            ids.extend(range.map(|id| id as u16));
        }
    }
    ids
}

/// Problems Hyper-V reports badly or not at all.
pub fn validate(original: &Form, edited: &Form) -> Option<(Section, String)> {
    let problem = |section, text: &str| Some((section, text.to_owned()));
    if edited.name.is_empty() && !original.name.is_empty() {
        return problem(Section::Name, "Name cannot be empty.");
    }
    let memory = &edited.memory;
    if memory.dynamic_enabled
        && *memory != original.memory
        && !(memory.min_mb..=memory.max_mb).contains(&memory.startup_mb)
    {
        return problem(
            Section::Memory,
            "Startup memory must be between the minimum and the maximum.",
        );
    }
    if edited.checkpoints.location.trim().is_empty() && !original.checkpoints.location.is_empty() {
        return problem(
            Section::Checkpoints,
            "Choose a folder for the checkpoint files.",
        );
    }
    if edited.smart_paging_location.trim().is_empty() && !original.smart_paging_location.is_empty()
    {
        return problem(
            Section::SmartPaging,
            "Choose a folder for the smart paging file.",
        );
    }
    for (old, new) in original.nics.iter().zip(&edited.nics) {
        if new.remove {
            continue;
        }
        let (old, new) = (&old.adapter, &new.adapter);
        let mac_changed =
            (old.dynamic_mac, &old.mac_address) != (new.dynamic_mac, &new.mac_address);
        if mac_changed && !new.dynamic_mac && new.mac_address.len() != 12 {
            return problem(
                Section::Network,
                "MAC address must be 12 hexadecimal digits (e.g. 00:15:5D:01:3D:02).",
            );
        }
        if new.vlan == old.vlan {
            continue;
        }
        if new.vlan.mode == 2 && new.vlan.trunk_vlan_list.is_empty() {
            return problem(
                Section::Network,
                "Trunk mode needs at least one allowed VLAN (e.g. 10,20,30 or 1-50).",
            );
        }
        if new.vlan.mode == 3 && new.vlan.pvlan_mode == 3 && new.vlan.secondary_vlan_list.is_empty()
        {
            return problem(
                Section::Network,
                "A promiscuous private VLAN needs at least one secondary VLAN \
                 (e.g. 10,20,30 or 1-50).",
            );
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vlan_lists_survive_a_round_trip() {
        for ids in [
            vec![],
            vec![7],
            vec![1, 2],
            vec![10, 20, 30],
            vec![5, 6, 7, 9, 4, 5],
        ] {
            assert_eq!(parse_vlans(&format_vlans(&ids)), ids);
        }
        assert_eq!(format_vlans(&[1, 2, 3, 9, 10]), "1-3,9,10");
        assert_eq!(
            parse_vlans(" 12 ; 5-3, x, 4094-9000, 0"),
            [12, 3, 4, 5, 4094]
        );
        assert!(parse_vlans("5000-6000").is_empty());
    }

    #[test]
    fn mac_addresses_accept_any_separator() {
        assert_eq!(parse_mac("00-15:5d 01 02 0a"), "00155D01020A");
        assert_eq!(format_mac("00155D01020A"), "00:15:5D:01:02:0A");
        assert_eq!(format_mac("0015"), "0015");
    }
}
