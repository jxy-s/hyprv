//! VM creation. Hyper-V defines a bare machine; controllers, disks, network and
//! install media are added one by one.

use anyhow::{Context as _, Result, bail};

use super::VmManager;
use super::config::{BootKind, GENERATION_1, GENERATION_2, MemoryConfig, ProcessorConfig};
use super::power::request;
use crate::wmi::Object;

const DEFAULT_MIN_MEMORY_MB: u64 = 512;
const DEFAULT_MAX_MEMORY_MB: u64 = 1024 * 1024;
const GEN1_DVD: u16 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NewVmDisk {
    None,
    #[default]
    CreateNew,
    UseExisting,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewVmConfig {
    pub name: String,
    /// 1 or 2.
    pub generation: u8,
    pub startup_memory_mb: u64,
    pub dynamic_memory: bool,
    pub cpu_count: u16,
    pub disk_mode: NewVmDisk,
    /// For a new disk, `None` means `<default directory>\<name>.vhdx`.
    pub vhd_path: Option<String>,
    pub new_vhd_size_bytes: u64,
    pub dynamic_vhd: bool,
    /// `None` creates the VM without a network adapter.
    pub switch_name: Option<String>,
    /// Mounted in a DVD drive that boots first.
    pub iso_path: Option<String>,
    /// Folder for the configuration, snapshots and smart paging file.
    pub vm_storage_path: Option<String>,
}

impl Default for NewVmConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            generation: 2,
            startup_memory_mb: 2048,
            dynamic_memory: true,
            cpu_count: 2,
            disk_mode: NewVmDisk::default(),
            vhd_path: None,
            new_vhd_size_bytes: 0,
            dynamic_vhd: true,
            switch_name: None,
            iso_path: None,
            vm_storage_path: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedVm {
    pub guid: String,
    /// Steps that failed after the VM itself existed, fit to show the user. The
    /// VM is usable and can be completed in its settings.
    pub failures: Vec<String>,
}

fn move_to_front<T>(items: &mut [T], is_first: impl Fn(&T) -> bool) -> bool {
    match items.iter().position(is_first) {
        Some(index) if index > 0 => {
            items[..=index].rotate_right(1);
            true
        }
        _ => false,
    }
}

impl VmManager {
    fn host_settings(&self) -> Result<Object> {
        self.scope()?
            .instance_of("Msvm_VirtualSystemManagementServiceSettingData")
    }

    pub fn get_default_vhd_directory(&self) -> Result<String> {
        self.host_settings()?
            .get("DefaultVirtualHardDiskPath")?
            .context("Hyper-V has no default virtual hard disk folder.")
    }

    pub fn get_default_vm_directory(&self) -> Result<String> {
        self.host_settings()?
            .get("DefaultExternalDataRoot")?
            .context("Hyper-V has no default virtual machine folder.")
    }

    /// Fails only when the VM itself can't be created.
    pub fn create_vm(&self, config: &NewVmConfig) -> Result<CreatedVm> {
        let guid = self.define_system(config)?;
        crate::log!(
            "[vm] created name={} generation={} guid={guid}",
            config.name,
            config.generation
        );

        let mut failures = Vec::new();
        let mut step = |result: Result<()>| -> bool {
            if let Err(error) = &result {
                crate::log!("[vm] create guid={guid}: {error:#}");
                failures.push(format!("{error:#}"));
            }
            result.is_ok()
        };

        step(self.set_memory_config(
            &guid,
            &MemoryConfig {
                startup_mb: config.startup_memory_mb,
                dynamic_enabled: config.dynamic_memory,
                min_mb: config.startup_memory_mb.min(DEFAULT_MIN_MEMORY_MB),
                max_mb: config.startup_memory_mb.max(DEFAULT_MAX_MEMORY_MB),
                ..MemoryConfig::default()
            },
        ));
        step(self.set_processor_config(
            &guid,
            &ProcessorConfig {
                count: config.cpu_count.max(1),
                ..ProcessorConfig::default()
            },
        ));
        // Generation 1 comes with IDE controllers; generation 2 has none.
        if config.generation == 2 {
            step(self.add_scsi_controller(&guid));
        }
        step(self.add_new_vm_disk(&guid, config));
        if let Some(switch) = config.switch_name.as_deref() {
            step(self.add_network_adapter(&guid, Some(switch)));
        }
        if let Some(iso) = config.iso_path.as_deref()
            && step(self.mount_install_media(&guid, iso))
        {
            step(self.promote_dvd_to_boot_front(&guid, config.generation));
        }

        self.kick_poll();
        Ok(CreatedVm { guid, failures })
    }

    fn define_system(&self, config: &NewVmConfig) -> Result<String> {
        const WHAT: &str = "create the virtual machine";
        if config.name.is_empty() {
            bail!("Enter a name for the virtual machine.");
        }
        let scope = self.scope()?;
        let settings = scope
            .get("Msvm_VirtualSystemSettingData")?
            .spawn_instance()?;
        settings.set("ElementName", config.name.as_str())?;
        settings.set(
            "VirtualSystemSubType",
            if config.generation == 1 {
                GENERATION_1
            } else {
                GENERATION_2
            },
        )?;
        if let Some(folder) = config.vm_storage_path.as_deref() {
            for root in [
                "ConfigurationDataRoot",
                "SnapshotDataRoot",
                "SwapFileDataRoot",
            ] {
                settings.set(root, folder)?;
            }
        }
        let service = self.service()?;
        let params = service.params("DefineSystem")?;
        params.set("SystemSettings", settings.cim_xml()?)?;
        params.set::<&[&str]>("ResourceSettings", &[])?;
        let out = request(WHAT, &service, "DefineSystem", &params)?;
        self.finish(WHAT, &out)?;
        let path: String = out
            .get("ResultingSystem")?
            .context("Hyper-V created the virtual machine but didn't identify it.")?;
        scope
            .get(&path)?
            .get("Name")?
            .context("Hyper-V created the virtual machine but didn't identify it.")
    }

    fn add_new_vm_disk(&self, guid: &str, config: &NewVmConfig) -> Result<()> {
        match config.disk_mode {
            NewVmDisk::None => Ok(()),
            NewVmDisk::CreateNew => {
                let path = match config.vhd_path.as_deref() {
                    Some(path) => path.to_owned(),
                    None => format!(
                        r"{}\{}.vhdx",
                        self.get_default_vhd_directory()?.trim_end_matches('\\'),
                        config.name
                    ),
                };
                self.create_and_attach_vhd(
                    guid,
                    &path,
                    config.new_vhd_size_bytes,
                    config.dynamic_vhd,
                    None,
                    None,
                )
            }
            NewVmDisk::UseExisting => {
                let path = config
                    .vhd_path
                    .as_deref()
                    .context("No existing virtual hard disk was chosen.")?;
                self.attach_vhd(guid, path, None, None)
            }
        }
    }

    fn mount_install_media(&self, guid: &str, iso: &str) -> Result<()> {
        self.add_dvd_drive(guid, None, None)?;
        let drive = self
            .get_dvd_drives(guid)?
            .into_iter()
            .next()
            .context("The new DVD drive couldn't be found.")?;
        self.set_dvd_media(guid, &drive.drive_ref, None, Some(iso))
    }

    fn promote_dvd_to_boot_front(&self, guid: &str, generation: u8) -> Result<()> {
        if generation == 1 {
            let mut codes: Vec<u16> = self
                .get_boot_order_gen1(guid)?
                .into_iter()
                .map(|entry| entry.code)
                .collect();
            if move_to_front(&mut codes, |&code| code == GEN1_DVD) {
                self.set_boot_order_gen1(guid, &codes)?;
            }
            return Ok(());
        }
        let mut order = self.get_boot_order(guid)?;
        if move_to_front(&mut order, |entry| entry.kind == BootKind::Dvd) {
            let references: Vec<String> = order.into_iter().map(|entry| entry.reference).collect();
            self.set_boot_order(guid, &references)?;
        }
        Ok(())
    }
}
