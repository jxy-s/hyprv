//! VM settings that live on the VM's system settings, memory and processor.
//!
//! Hyper-V can finish a modify job cleanly and apply nothing, so every setter
//! reads its values back.

use std::collections::HashMap;

use anyhow::{Context as _, Result, bail};

use super::VmManager;
use super::storage::confirm;
use crate::wmi::{Object, quote};

const COMPONENT: &str = "Msvm_VirtualSystemSettingDataComponent";
pub(super) const GENERATION_1: &str = "Microsoft:Hyper-V:SubType:1";
pub(super) const GENERATION_2: &str = "Microsoft:Hyper-V:SubType:2";
const DISK_DRIVE: u16 = 17;
const DVD_DRIVE: u16 = 16;
const NETWORK_BOOT: u32 = 2;
const SERVICE_ENABLED: u16 = 2;
const SERVICE_DISABLED: u16 = 3;

/// In Hyper-V Manager's display order.
const INTEGRATION_SERVICES: [&str; 6] = [
    "Msvm_HeartbeatComponentSettingData",
    "Msvm_KvpExchangeComponentSettingData",
    "Msvm_ShutdownComponentSettingData",
    "Msvm_TimeSyncComponentSettingData",
    "Msvm_VssComponentSettingData",
    "Msvm_GuestServiceInterfaceComponentSettingData",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryConfig {
    pub startup_mb: u64,
    pub dynamic_enabled: bool,
    /// Applies only with dynamic memory, like `max_mb`.
    pub min_mb: u64,
    pub max_mb: u64,
    /// 5 to 2000.
    pub target_buffer_pct: u32,
    /// 0 to 10000.
    pub priority: u32,
    /// 0 leaves the current value alone.
    pub max_memory_per_numa_node_mb: u64,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            startup_mb: 0,
            dynamic_enabled: false,
            min_mb: 0,
            max_mb: 0,
            target_buffer_pct: 20,
            priority: 5000,
            max_memory_per_numa_node_mb: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessorConfig {
    pub count: u16,
    /// Percent times 1000, as Hyper-V stores it.
    pub reservation_pct: u64,
    /// Percent times 1000, as Hyper-V stores it.
    pub limit_pct: u64,
    /// 0 to 10000.
    pub weight: u32,
    /// Hides newer CPU features so the VM can move to a different host.
    pub limit_processor_features: bool,
    /// 0 leaves the current value alone.
    pub max_processors_per_numa_node: u64,
    /// 0 leaves the current value alone.
    pub max_numa_nodes_per_socket: u64,
    /// 0 inherits the host's setting.
    pub hw_threads_per_core: u64,
}

impl Default for ProcessorConfig {
    fn default() -> Self {
        Self {
            count: 1,
            reservation_pct: 0,
            limit_pct: 100_000,
            weight: 100,
            limit_processor_features: false,
            max_processors_per_numa_node: 0,
            max_numa_nodes_per_socket: 0,
            hw_threads_per_core: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BootKind {
    #[default]
    Other,
    HardDrive,
    Dvd,
    Network,
}

/// One device in a generation 2 VM's boot order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootEntry {
    /// Opaque; [`VmManager::set_boot_order`] takes it back verbatim. Stale after
    /// any boot order write.
    pub reference: String,
    pub description: String,
    pub kind: BootKind,
}

/// One device type in a generation 1 VM's boot order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gen1BootEntry {
    /// 0 floppy, 1 CD/DVD, 2 IDE hard drive, 3 legacy network adapter.
    pub code: u16,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntegrationService {
    pub class_name: String,
    pub display_name: String,
    pub enabled: bool,
}

fn same_path(a: &str, b: &str) -> bool {
    let trim = |path: &str| path.trim_end_matches(['\\', '/']).to_lowercase();
    trim(a) == trim(b)
}

/// CIM interval form, `ddddddddHHMMSS.mmmmmm:000`.
fn seconds_to_interval(total: u32) -> String {
    format!(
        "{:08}{:02}{:02}{:02}.000000:000",
        total / 86_400,
        total / 3600 % 24,
        total / 60 % 60,
        total % 60
    )
}

fn gen1_boot_label(code: u16) -> String {
    match code {
        0 => "Floppy Disk".into(),
        1 => "CD/DVD Drive".into(),
        2 => "Hard Drive (IDE)".into(),
        3 => "Legacy Network Adapter".into(),
        _ => format!("Device (code {code})"),
    }
}

impl VmManager {
    fn component(&self, guid: &str, class: &str) -> Result<Object> {
        self.realized_vssd(guid)?
            .associated(Some(COMPONENT), Some(class))?
            .into_iter()
            .next()
            .with_context(|| format!("The virtual machine has no {class}."))
    }

    /// Writes system settings through `edit`, then waits for `applied` to hold
    /// on a fresh copy.
    fn edit_system(
        &self,
        guid: &str,
        what: &str,
        edit: impl FnOnce(&Object) -> Result<()>,
        applied: impl Fn(&Object) -> Result<bool>,
    ) -> Result<()> {
        let vssd = self.realized_vssd(guid)?;
        edit(&vssd)?;
        self.modify_system(what, &vssd)?;
        confirm(what, || applied(&self.realized_vssd(guid)?))?;
        self.kick_poll();
        Ok(())
    }

    pub fn rename_vm(&self, guid: &str, new_name: &str) -> Result<()> {
        self.edit_system(
            guid,
            "rename the virtual machine",
            |vssd| vssd.set("ElementName", new_name),
            |vssd| Ok(vssd.get::<String>("ElementName")?.as_deref() == Some(new_name)),
        )
    }

    /// Empty `notes` clears them.
    pub fn set_notes(&self, guid: &str, notes: &str) -> Result<()> {
        // XML parsing folds line endings, so the comparison does too.
        let expected = notes.replace("\r\n", "\n");
        self.edit_system(
            guid,
            "change the notes",
            // An empty array is ignored; one empty string is what clears the notes.
            |vssd| vssd.set("Notes", &[notes]),
            |vssd| {
                let stored = vssd.get::<Vec<String>>("Notes")?.unwrap_or_default();
                Ok(stored.concat().replace("\r\n", "\n") == expected)
            },
        )
    }

    /// Generation 2 only; the VM must be off. `None` keeps the stored template.
    pub fn set_secure_boot(
        &self,
        guid: &str,
        enabled: bool,
        template_id: Option<&str>,
    ) -> Result<()> {
        // A braced GUID makes Hyper-V drop the whole modify without an error.
        let template = template_id
            .map(|id| id.replace(['{', '}', ' ', '\t'], ""))
            .filter(|id| !id.is_empty());
        self.edit_system(
            guid,
            "change Secure Boot",
            |vssd| {
                vssd.set("SecureBootEnabled", enabled)?;
                match &template {
                    Some(id) => vssd.set("SecureBootTemplateId", id.as_str()),
                    None => Ok(()),
                }
            },
            |vssd| {
                if vssd.get::<bool>("SecureBootEnabled")? != Some(enabled) {
                    return Ok(false);
                }
                let Some(id) = &template else {
                    return Ok(true);
                };
                let stored = vssd
                    .get::<String>("SecureBootTemplateId")?
                    .unwrap_or_default();
                Ok(stored.eq_ignore_ascii_case(id))
            },
        )
    }

    /// `start_action`: 2 nothing, 3 start if it was running, 4 always.
    /// `stop_action`: 2 turn off, 3 save, 4 shut down; it can only change while
    /// the VM is off, and an attempt otherwise drops the other two values too.
    pub fn set_automatic_actions(
        &self,
        guid: &str,
        start_action: u16,
        stop_action: u16,
        start_delay_seconds: u32,
    ) -> Result<()> {
        let delay = seconds_to_interval(start_delay_seconds);
        self.edit_system(
            guid,
            "change the automatic actions",
            |vssd| {
                vssd.set("AutomaticStartupAction", start_action)?;
                vssd.set("AutomaticShutdownAction", stop_action)?;
                vssd.set("AutomaticStartupActionDelay", delay.as_str())
            },
            |vssd| {
                Ok(
                    vssd.get::<u16>("AutomaticStartupAction")? == Some(start_action)
                        && vssd.get::<u16>("AutomaticShutdownAction")? == Some(stop_action)
                        && vssd
                            .get::<String>("AutomaticStartupActionDelay")?
                            .is_some_and(|stored| stored == delay),
                )
            },
        )
    }

    pub fn set_smart_paging_file_location(&self, guid: &str, path: &str) -> Result<()> {
        if path.is_empty() {
            bail!("Choose a folder for the smart paging file.");
        }
        self.edit_system(
            guid,
            "change the smart paging file location",
            |vssd| vssd.set("SwapFileDataRoot", path),
            |vssd| {
                Ok(vssd
                    .get::<String>("SwapFileDataRoot")?
                    .is_some_and(|stored| same_path(&stored, path)))
            },
        )
    }

    /// `snapshot_type`: 2 disabled, 3 production, 4 production only, 5 standard.
    /// The location can only change while the VM has no snapshots; `None` keeps
    /// the current one.
    pub fn set_checkpoint_config(
        &self,
        guid: &str,
        snapshot_type: u16,
        automatic_checkpoints: bool,
        snapshot_data_root: Option<&str>,
    ) -> Result<()> {
        self.edit_system(
            guid,
            "change the checkpoint settings",
            |vssd| {
                vssd.set("UserSnapshotType", snapshot_type)?;
                vssd.set("AutomaticSnapshotsEnabled", automatic_checkpoints)?;
                match snapshot_data_root {
                    Some(root) => vssd.set("SnapshotDataRoot", root),
                    None => Ok(()),
                }
            },
            |vssd| {
                let stored_root = vssd.get::<String>("SnapshotDataRoot")?.unwrap_or_default();
                Ok(vssd.get::<u16>("UserSnapshotType")? == Some(snapshot_type)
                    && vssd.get::<bool>("AutomaticSnapshotsEnabled")?
                        == Some(automatic_checkpoints)
                    && snapshot_data_root.is_none_or(|root| same_path(&stored_root, root)))
            },
        )
    }

    pub fn get_memory_config(&self, guid: &str) -> Result<MemoryConfig> {
        let memory = self.component(guid, "Msvm_MemorySettingData")?;
        let defaults = MemoryConfig::default();
        Ok(MemoryConfig {
            startup_mb: memory.get("VirtualQuantity")?.unwrap_or_default(),
            dynamic_enabled: memory.get("DynamicMemoryEnabled")?.unwrap_or_default(),
            min_mb: memory.get("Reservation")?.unwrap_or_default(),
            max_mb: memory.get("Limit")?.unwrap_or_default(),
            target_buffer_pct: memory
                .get("TargetMemoryBuffer")?
                .unwrap_or(defaults.target_buffer_pct),
            priority: memory.get("Weight")?.unwrap_or(defaults.priority),
            max_memory_per_numa_node_mb: memory
                .get("MaxMemoryBlocksPerNumaNode")?
                .unwrap_or_default(),
        })
    }

    pub fn set_memory_config(&self, guid: &str, config: &MemoryConfig) -> Result<()> {
        const WHAT: &str = "change the memory settings";
        let memory = self.component(guid, "Msvm_MemorySettingData")?;
        memory.set("VirtualQuantity", config.startup_mb)?;
        memory.set("DynamicMemoryEnabled", config.dynamic_enabled)?;
        memory.set("Reservation", config.min_mb)?;
        memory.set("Limit", config.max_mb)?;
        memory.set("TargetMemoryBuffer", config.target_buffer_pct)?;
        memory.set("Weight", config.priority)?;
        if config.max_memory_per_numa_node_mb > 0 {
            memory.set(
                "MaxMemoryBlocksPerNumaNode",
                config.max_memory_per_numa_node_mb,
            )?;
        }
        self.modify_resource(WHAT, &memory)?;
        confirm(WHAT, || {
            let mut stored = self.get_memory_config(guid)?;
            if !config.dynamic_enabled {
                // Hyper-V picks its own bounds when they have no effect.
                stored.min_mb = config.min_mb;
                stored.max_mb = config.max_mb;
            }
            if config.max_memory_per_numa_node_mb == 0 {
                stored.max_memory_per_numa_node_mb = 0;
            }
            Ok(stored == *config)
        })?;
        self.kick_poll();
        Ok(())
    }

    pub fn get_processor_config(&self, guid: &str) -> Result<ProcessorConfig> {
        let processor = self.component(guid, "Msvm_ProcessorSettingData")?;
        let defaults = ProcessorConfig::default();
        let count: Option<u64> = processor.get("VirtualQuantity")?;
        Ok(ProcessorConfig {
            count: count
                .and_then(|count| u16::try_from(count).ok())
                .unwrap_or(defaults.count),
            reservation_pct: processor.get("Reservation")?.unwrap_or_default(),
            limit_pct: processor.get("Limit")?.unwrap_or(defaults.limit_pct),
            weight: processor.get("Weight")?.unwrap_or(defaults.weight),
            limit_processor_features: processor.get("LimitProcessorFeatures")?.unwrap_or_default(),
            max_processors_per_numa_node: processor
                .get("MaxProcessorsPerNumaNode")?
                .unwrap_or_default(),
            max_numa_nodes_per_socket: processor.get("MaxNumaNodesPerSocket")?.unwrap_or_default(),
            hw_threads_per_core: processor.get("HwThreadsPerCore")?.unwrap_or_default(),
        })
    }

    pub fn set_processor_config(&self, guid: &str, config: &ProcessorConfig) -> Result<()> {
        const WHAT: &str = "change the processor settings";
        let processor = self.component(guid, "Msvm_ProcessorSettingData")?;
        processor.set("VirtualQuantity", u64::from(config.count))?;
        processor.set("Reservation", config.reservation_pct)?;
        processor.set("Limit", config.limit_pct)?;
        processor.set("Weight", config.weight)?;
        processor.set("LimitProcessorFeatures", config.limit_processor_features)?;
        if config.max_processors_per_numa_node > 0 {
            processor.set(
                "MaxProcessorsPerNumaNode",
                config.max_processors_per_numa_node,
            )?;
        }
        if config.max_numa_nodes_per_socket > 0 {
            processor.set("MaxNumaNodesPerSocket", config.max_numa_nodes_per_socket)?;
        }
        processor.set("HwThreadsPerCore", config.hw_threads_per_core)?;
        self.modify_resource(WHAT, &processor)?;
        confirm(WHAT, || {
            let mut stored = self.get_processor_config(guid)?;
            if config.max_processors_per_numa_node == 0 {
                stored.max_processors_per_numa_node = 0;
            }
            if config.max_numa_nodes_per_socket == 0 {
                stored.max_numa_nodes_per_socket = 0;
            }
            Ok(stored == *config)
        })?;
        self.kick_poll();
        Ok(())
    }

    /// The generation 2 boot order; empty for generation 1.
    pub fn get_boot_order(&self, guid: &str) -> Result<Vec<BootEntry>> {
        let references = self
            .realized_vssd(guid)?
            .get::<Vec<String>>("BootSourceOrder")?
            .unwrap_or_default();
        if references.is_empty() {
            return Ok(Vec::new());
        }

        let scope = self.scope()?;
        let owned_by_vm = quote(&format!("Microsoft:{guid}%"));
        let mut device_types = HashMap::new();
        let mut drive_ids = HashMap::new();
        for device in scope.query(&format!(
            "SELECT * FROM Msvm_ResourceAllocationSettingData WHERE InstanceID LIKE {owned_by_vm}"
        ))? {
            let Some(id) = device.get::<String>("InstanceID")? else {
                continue;
            };
            let device_type = device.get::<u16>("ResourceType")?.unwrap_or_default();
            if matches!(device_type, DISK_DRIVE | DVD_DRIVE) {
                drive_ids.insert(device.path()?, id.clone());
            }
            device_types.insert(id, device_type);
        }
        let mut files = HashMap::new();
        for media in scope.query(&format!(
            "SELECT Parent, HostResource FROM Msvm_StorageAllocationSettingData \
             WHERE InstanceID LIKE {owned_by_vm}"
        ))? {
            let Some(drive) = media
                .get::<String>("Parent")?
                .and_then(|parent| drive_ids.get(&parent))
            else {
                continue;
            };
            let hosts = media
                .get::<Vec<String>>("HostResource")?
                .unwrap_or_default();
            if let Some(name) = hosts
                .first()
                .and_then(|path| path.rsplit(['\\', '/']).next())
                .filter(|name| !name.is_empty())
            {
                files.insert(drive.as_str(), name.to_owned());
            }
        }

        references
            .into_iter()
            .map(|reference| {
                // One unreadable source must not hide the rest of the list.
                let source = scope.get(&reference).ok();
                let source_id = match &source {
                    Some(source) => source.get::<String>("InstanceID")?.unwrap_or_default(),
                    None => String::new(),
                };
                // A boot source is named after its device, plus this suffix.
                let device = source_id.strip_suffix(r"\B").unwrap_or(&source_id);
                let file = files.get(device);
                let (kind, description) = match device_types.get(device) {
                    Some(&DVD_DRIVE) => (
                        BootKind::Dvd,
                        format!("DVD Drive ({})", file.map_or("no media", String::as_str)),
                    ),
                    Some(&DISK_DRIVE) => (
                        BootKind::HardDrive,
                        file.map_or_else(
                            || "Hard Drive".to_owned(),
                            |file| format!("Hard Drive ({file})"),
                        ),
                    ),
                    _ => {
                        let (source_type, raw) = match &source {
                            Some(source) => (
                                source.get::<u32>("BootSourceType")?,
                                source.get::<String>("BootSourceDescription")?,
                            ),
                            None => (None, None),
                        };
                        if source_type == Some(NETWORK_BOOT) {
                            (BootKind::Network, "Network Adapter".to_owned())
                        } else {
                            (
                                BootKind::Other,
                                raw.filter(|raw| !raw.is_empty())
                                    .unwrap_or_else(|| "(unknown device)".to_owned()),
                            )
                        }
                    }
                };
                Ok(BootEntry {
                    reference,
                    description,
                    kind,
                })
            })
            .collect()
    }

    /// Writes a permutation of the references [`Self::get_boot_order`] returned.
    /// The VM should be off.
    pub fn set_boot_order(&self, guid: &str, ordered_refs: &[String]) -> Result<()> {
        if ordered_refs.is_empty() {
            return Ok(());
        }
        let read = |vssd: &Object| -> Result<Vec<String>> {
            Ok(vssd.get("BootSourceOrder")?.unwrap_or_default())
        };
        let before = read(&self.realized_vssd(guid)?)?;
        self.edit_system(
            guid,
            "change the boot order",
            |vssd| vssd.set("BootSourceOrder", ordered_refs),
            |vssd| {
                // Hyper-V may rename the references as it stores them; an
                // ignored write leaves the old list as it was.
                let stored = read(vssd)?;
                Ok(stored == ordered_refs || stored != before)
            },
        )
    }

    /// The generation 1 boot order; empty for generation 2.
    pub fn get_boot_order_gen1(&self, guid: &str) -> Result<Vec<Gen1BootEntry>> {
        let vssd = self.realized_vssd(guid)?;
        // Generation 2 VMs carry a default list that nothing reads.
        if vssd.get::<String>("VirtualSystemSubType")?.as_deref() != Some(GENERATION_1) {
            return Ok(Vec::new());
        }
        let codes = vssd.get::<Vec<u16>>("BootOrder")?.unwrap_or_default();
        Ok(codes
            .into_iter()
            .map(|code| Gen1BootEntry {
                code,
                description: gen1_boot_label(code),
            })
            .collect())
    }

    /// Writes a permutation of the codes [`Self::get_boot_order_gen1`] returned.
    /// The VM must be off.
    pub fn set_boot_order_gen1(&self, guid: &str, ordered_codes: &[u16]) -> Result<()> {
        if ordered_codes.is_empty() {
            return Ok(());
        }
        self.edit_system(
            guid,
            "change the boot order",
            |vssd| vssd.set("BootOrder", ordered_codes),
            |vssd| {
                let stored = vssd.get::<Vec<u16>>("BootOrder")?.unwrap_or_default();
                Ok(stored == ordered_codes)
            },
        )
    }

    pub fn get_integration_services(&self, guid: &str) -> Result<Vec<IntegrationService>> {
        let vssd = self.realized_vssd(guid)?;
        let mut services = Vec::with_capacity(INTEGRATION_SERVICES.len());
        for class in INTEGRATION_SERVICES {
            let Some(service) = vssd
                .associated(Some(COMPONENT), Some(class))?
                .into_iter()
                .next()
            else {
                continue;
            };
            services.push(IntegrationService {
                class_name: class.to_owned(),
                display_name: service.get("ElementName")?.unwrap_or_default(),
                enabled: service.get::<u16>("EnabledState")? == Some(SERVICE_ENABLED),
            });
        }
        Ok(services)
    }

    pub fn set_integration_service_enabled(
        &self,
        guid: &str,
        class_name: &str,
        enabled: bool,
    ) -> Result<()> {
        const WHAT: &str = "change the integration service";
        let state = if enabled {
            SERVICE_ENABLED
        } else {
            SERVICE_DISABLED
        };
        let service = self.component(guid, class_name)?;
        service.set("EnabledState", state)?;
        self.modify_resource(WHAT, &service)?;
        confirm(WHAT, || {
            let stored: Option<u16> = self.component(guid, class_name)?.get("EnabledState")?;
            Ok(stored == Some(state))
        })?;
        self.kick_poll();
        Ok(())
    }
}
