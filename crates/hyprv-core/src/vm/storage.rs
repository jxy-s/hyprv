//! Controllers, disks, DVD drives and serial ports.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use super::VmManager;
use crate::wmi::{Object, quote};

const RASD: &str = "Msvm_ResourceAllocationSettingData";
const SASD: &str = "Msvm_StorageAllocationSettingData";

const IDE_CONTROLLER: u16 = 5;
const SCSI_CONTROLLER: u16 = 6;
const DVD_DRIVE: u16 = 16;
const DISK_DRIVE: u16 = 17;
const SERIAL_PORT: u16 = 21;

const SCSI_CONTROLLER_SUBTYPE: &str = "Microsoft:Hyper-V:Synthetic SCSI Controller";
const DVD_DRIVE_SUBTYPE: &str = "Microsoft:Hyper-V:Synthetic DVD Drive";
const DVD_MEDIA_SUBTYPE: &str = "Microsoft:Hyper-V:Virtual CD/DVD Disk";
const DISK_DRIVE_SUBTYPE: &str = "Microsoft:Hyper-V:Synthetic Disk Drive";
const PHYSICAL_DRIVE_SUBTYPE: &str = "Microsoft:Hyper-V:Physical Disk Drive";
const VHD_SUBTYPE: &str = "Microsoft:Hyper-V:Virtual Hard Disk";

/// How long a finished change may take to show up in a query.
pub(super) const READ_BACK: Duration = Duration::from_secs(3);
const READ_BACK_STEP: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageController {
    pub controller_ref: String,
    /// Such as "SCSI Controller 0".
    pub label: String,
    pub is_scsi: bool,
    /// IDE carries its own number; SCSI is numbered by position, so removing a
    /// controller renumbers those after it.
    pub number: u32,
    pub max_slots: u32,
    pub used_slots: Vec<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DvdDrive {
    pub drive_ref: String,
    /// Empty when no disc is mounted.
    pub media_ref: String,
    /// Mounted ISO; empty when no disc is mounted.
    pub media_path: String,
    /// Such as "DVD Drive 1".
    pub label: String,
    /// Label of the controller, such as "SCSI Controller 0".
    pub controller: String,
    pub slot: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HardDisk {
    /// Empty for a pass-through disk.
    pub vhd_ref: String,
    pub drive_ref: String,
    /// VHD file, or the label of a pass-through disk.
    pub path: String,
    /// Label of the controller, such as "SCSI Controller 0".
    pub controller: String,
    pub slot: u32,
    pub file_size_bytes: u64,
    /// Normalized 8 KB IOPS; 0 means no reservation. Unused for pass-through.
    pub iops_min: u64,
    /// Normalized 8 KB IOPS; 0 means no limit. Unused for pass-through.
    pub iops_max: u64,
    pub is_passthrough: bool,
}

/// An offline host disk that can be passed through to a VM.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PhysicalDisk {
    pub device_path: String,
    pub label: String,
    pub drive_number: u32,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SerialPort {
    pub port_ref: String,
    /// "COM 1" or "COM 2".
    pub name: String,
    /// Host named pipe; empty when disconnected.
    pub path: String,
}

/// A `Msvm_ResourceAllocationSettingData` row: a controller or a drive.
struct Device {
    path: String,
    parent: String,
    kind: u16,
    slot: Option<u32>,
    object: Object,
}

struct Target {
    controller: String,
    slot: u32,
}

/// Repeats `probe` until it yields a value or `timeout` passes.
pub(super) fn poll<T>(
    timeout: Duration,
    mut probe: impl FnMut() -> Result<Option<T>>,
) -> Result<Option<T>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(found) = probe()? {
            return Ok(Some(found));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(READ_BACK_STEP);
    }
}

/// Hyper-V can report success and apply nothing, so every edit is read back.
pub(super) fn confirm(what: &str, mut applied: impl FnMut() -> Result<bool>) -> Result<()> {
    poll(READ_BACK, || Ok(applied()?.then_some(())))?
        .ok_or_else(|| anyhow!("Couldn't {what}. Hyper-V did not accept the change."))
}

pub(super) fn present(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

pub(super) fn text(object: &Object, name: &str) -> Result<String> {
    Ok(object.get(name)?.unwrap_or_default())
}

pub(super) fn first(object: &Object, name: &str) -> Result<String> {
    let values: Vec<String> = object.get(name)?.unwrap_or_default();
    Ok(values.into_iter().next().unwrap_or_default())
}

fn same_file(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn max_slots(is_scsi: bool) -> u32 {
    if is_scsi { 64 } else { 2 }
}

fn slots_on(devices: &[Device], controller: &str) -> Vec<u32> {
    devices
        .iter()
        .filter(|d| d.parent == controller)
        .filter_map(|d| d.slot)
        .collect()
}

/// IDE first, then SCSI, as Hyper-V Manager lists them.
fn controllers(devices: &[Device]) -> Result<Vec<StorageController>> {
    let mut ide = Vec::new();
    let mut scsi = Vec::new();
    for device in devices {
        match device.kind {
            IDE_CONTROLLER => {
                let number = text(&device.object, "Address")?.trim().parse().unwrap_or(0);
                ide.push((number, device));
            }
            SCSI_CONTROLLER => scsi.push(device),
            _ => {}
        }
    }
    ide.sort_by_key(|(number, _)| *number);
    scsi.sort_by(|a, b| a.path.cmp(&b.path));

    let describe = |device: &Device, number: u32| {
        let is_scsi = device.kind == SCSI_CONTROLLER;
        StorageController {
            controller_ref: device.path.clone(),
            label: format!(
                "{} Controller {number}",
                if is_scsi { "SCSI" } else { "IDE" }
            ),
            is_scsi,
            number,
            max_slots: max_slots(is_scsi),
            used_slots: slots_on(devices, &device.path),
        }
    };
    Ok(ide
        .into_iter()
        .chain((0..).zip(scsi))
        .map(|(number, device)| describe(device, number))
        .collect())
}

fn controller_label(controllers: &[StorageController], path: &str) -> String {
    controllers
        .iter()
        .find(|c| c.controller_ref == path)
        .map(|c| c.label.clone())
        .unwrap_or_default()
}

impl VmManager {
    /// Setting data of `class` that belongs to the VM.
    pub(super) fn settings_of(&self, class: &str, guid: &str) -> Result<Vec<Object>> {
        // An empty GUID would match every VM on the host.
        if guid.is_empty() {
            bail!("No virtual machine was given.");
        }
        self.scope()?.query(&format!(
            "SELECT * FROM {class} WHERE InstanceID LIKE {}",
            quote(&format!("Microsoft:{guid}%"))
        ))
    }

    fn devices(&self, guid: &str) -> Result<Vec<Device>> {
        self.settings_of(RASD, guid)?
            .into_iter()
            .map(|object| {
                Ok(Device {
                    path: object.path()?,
                    parent: text(&object, "Parent")?,
                    kind: object.get("ResourceType")?.unwrap_or(0),
                    slot: text(&object, "AddressOnParent")?.trim().parse().ok(),
                    object,
                })
            })
            .collect()
    }

    /// Hyper-V's pre-filled starting point for a new object of `class`.
    pub(super) fn default_template(&self, class: &str, subtype: Option<&str>) -> Result<Object> {
        let mut wql = format!(
            "SELECT * FROM {class} WHERE InstanceID LIKE {}",
            quote("Microsoft:Definition%Default")
        );
        if let Some(subtype) = subtype {
            wql += &format!(" AND ResourceSubType={}", quote(subtype));
        }
        self.scope()?.query_one(&wql)?.with_context(|| {
            format!(
                "Hyper-V has no default settings for {}.",
                subtype.unwrap_or(class)
            )
        })
    }

    pub(super) fn remove_and_confirm(
        &self,
        what: &str,
        class: &str,
        guid: &str,
        path: &str,
    ) -> Result<()> {
        self.remove_resource(what, path)?;
        confirm(what, || {
            for object in self.settings_of(class, guid)? {
                if object.path()? == path {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    /// Removes the media, then its drive. The drive is attempted even if the
    /// media stays, and the first failure is returned.
    fn remove_drive(
        &self,
        what: &str,
        guid: &str,
        media_ref: Option<&str>,
        drive_ref: &str,
    ) -> Result<()> {
        let media = match present(media_ref) {
            Some(path) => self.remove_and_confirm(what, SASD, guid, path),
            None => Ok(()),
        };
        let drive = self.remove_and_confirm(what, RASD, guid, drive_ref);
        self.kick_poll();
        media.and(drive)
    }

    /// Picks the first SCSI controller, else IDE, and the lowest free slot for
    /// whatever the caller leaves open.
    fn resolve_storage_target(
        &self,
        guid: &str,
        controller_ref: Option<&str>,
        slot: Option<u32>,
    ) -> Result<Target> {
        let devices = self.devices(guid)?;
        let mut candidates = devices
            .iter()
            .filter(|d| matches!(d.kind, IDE_CONTROLLER | SCSI_CONTROLLER));
        let controller = match present(controller_ref) {
            Some(path) => candidates
                .find(|d| d.path == path)
                .context("The selected storage controller no longer exists.")?,
            None => devices
                .iter()
                .find(|d| d.kind == SCSI_CONTROLLER)
                .or_else(|| candidates.next())
                .context("The virtual machine has no storage controller.")?,
        };
        let limit = max_slots(controller.kind == SCSI_CONTROLLER);
        let used = slots_on(&devices, &controller.path);
        let slot = match slot {
            Some(slot) if slot >= limit => bail!("The controller has no slot {slot}."),
            // Adding here could resolve to the drive that is already present.
            Some(slot) if used.contains(&slot) => bail!("Slot {slot} is already in use."),
            Some(slot) => slot,
            None => (0..limit)
                .find(|s| !used.contains(s))
                .context("The storage controller has no free slot.")?,
        };
        Ok(Target {
            controller: controller.path.clone(),
            slot,
        })
    }

    fn drive_at(&self, guid: &str, kind: u16, target: &Target) -> Result<Option<String>> {
        Ok(self
            .devices(guid)?
            .into_iter()
            .find(|d| {
                d.kind == kind && d.parent == target.controller && d.slot == Some(target.slot)
            })
            .map(|d| d.path))
    }

    /// Adds a drive and returns its path. The add's own result is embedded XML,
    /// so the drive is looked up by position.
    fn add_drive(
        &self,
        what: &str,
        guid: &str,
        vssd: &Object,
        (kind, subtype): (u16, &str),
        target: &Target,
        host_resource: Option<&str>,
    ) -> Result<String> {
        let drive = self.default_template(RASD, Some(subtype))?;
        drive.set("Parent", target.controller.as_str())?;
        drive.set("AddressOnParent", target.slot.to_string())?;
        if let Some(path) = host_resource {
            drive.set("HostResource", &[path])?;
        }
        self.add_resource(what, vssd, &drive)?;
        poll(READ_BACK, || self.drive_at(guid, kind, target))?
            .with_context(|| format!("Couldn't {what}. Hyper-V did not add the drive."))
    }

    pub fn get_storage_controllers(&self, guid: &str) -> Result<Vec<StorageController>> {
        controllers(&self.devices(guid)?)
    }

    /// The VM must be off, and holds at most four.
    pub fn add_scsi_controller(&self, guid: &str) -> Result<()> {
        const WHAT: &str = "add the SCSI controller";
        let count = || -> Result<usize> {
            let devices = self.devices(guid)?;
            Ok(devices.iter().filter(|d| d.kind == SCSI_CONTROLLER).count())
        };
        let vssd = self.realized_vssd(guid)?;
        let before = count()?;
        let controller = self.default_template(RASD, Some(SCSI_CONTROLLER_SUBTYPE))?;
        self.add_resource(WHAT, &vssd, &controller)?;
        confirm(WHAT, || Ok(count()? > before))?;
        self.kick_poll();
        Ok(())
    }

    /// The VM must be off and the controller empty.
    pub fn remove_scsi_controller(&self, guid: &str, controller_ref: &str) -> Result<()> {
        self.remove_and_confirm("remove the SCSI controller", RASD, guid, controller_ref)?;
        self.kick_poll();
        Ok(())
    }

    pub fn get_dvd_drives(&self, guid: &str) -> Result<Vec<DvdDrive>> {
        let devices = self.devices(guid)?;
        if !devices.iter().any(|d| d.kind == DVD_DRIVE) {
            return Ok(Vec::new());
        }
        let controllers = controllers(&devices)?;
        // Drive path to (media path, ISO).
        let mut media = Vec::new();
        for object in self.settings_of(SASD, guid)? {
            if text(&object, "ResourceSubType")? == DVD_MEDIA_SUBTYPE {
                media.push((
                    text(&object, "Parent")?,
                    object.path()?,
                    first(&object, "HostResource")?,
                ));
            }
        }
        Ok((1..)
            .zip(devices.into_iter().filter(|d| d.kind == DVD_DRIVE))
            .map(|(index, drive): (u32, Device)| {
                let (media_ref, media_path) = media
                    .iter()
                    .find(|(parent, ..)| *parent == drive.path)
                    .map(|(_, path, iso)| (path.clone(), iso.clone()))
                    .unwrap_or_default();
                DvdDrive {
                    media_ref,
                    media_path,
                    label: format!("DVD Drive {index}"),
                    controller: controller_label(&controllers, &drive.parent),
                    slot: drive.slot.unwrap_or(0),
                    drive_ref: drive.path,
                }
            })
            .collect())
    }

    /// Mounts, changes or ejects the disc, depending on whether `media_ref` (the
    /// current disc) and `iso_path` (the wanted one) are given. Works in any state.
    pub fn set_dvd_media(
        &self,
        guid: &str,
        drive_ref: &str,
        media_ref: Option<&str>,
        iso_path: Option<&str>,
    ) -> Result<()> {
        match (present(media_ref), present(iso_path)) {
            (None, None) => return Ok(()),
            // Clearing HostResource is rejected; the media object itself has to go.
            (Some(media), None) => {
                self.remove_and_confirm("eject the disc", SASD, guid, media)?;
            }
            (Some(media), Some(iso)) => {
                const WHAT: &str = "change the disc";
                let object = self.scope()?.get(media)?;
                object.set("HostResource", &[iso])?;
                self.modify_resource(WHAT, &object)?;
                confirm(WHAT, || self.disc_is(guid, drive_ref, iso))?;
            }
            (None, Some(iso)) => {
                const WHAT: &str = "insert the disc";
                let disc = self.default_template(SASD, Some(DVD_MEDIA_SUBTYPE))?;
                disc.set("Parent", drive_ref)?;
                disc.set("HostResource", &[iso])?;
                self.add_resource(WHAT, &self.realized_vssd(guid)?, &disc)?;
                confirm(WHAT, || self.disc_is(guid, drive_ref, iso))?;
            }
        }
        self.kick_poll();
        Ok(())
    }

    fn disc_is(&self, guid: &str, drive_ref: &str, iso: &str) -> Result<bool> {
        self.media_on(guid, drive_ref)
            .map(|path| path.is_some_and(|path| same_file(&path, iso)))
    }

    /// File behind whatever media sits in the drive.
    fn media_on(&self, guid: &str, drive_ref: &str) -> Result<Option<String>> {
        for object in self.settings_of(SASD, guid)? {
            if text(&object, "Parent")? == drive_ref {
                return Ok(Some(first(&object, "HostResource")?));
            }
        }
        Ok(None)
    }

    /// Adds an empty drive. An open controller or slot is chosen automatically.
    pub fn add_dvd_drive(
        &self,
        guid: &str,
        controller_ref: Option<&str>,
        slot: Option<u32>,
    ) -> Result<()> {
        let vssd = self.realized_vssd(guid)?;
        let target = self.resolve_storage_target(guid, controller_ref, slot)?;
        self.add_drive(
            "add the DVD drive",
            guid,
            &vssd,
            (DVD_DRIVE, DVD_DRIVE_SUBTYPE),
            &target,
            None,
        )?;
        self.kick_poll();
        Ok(())
    }

    /// Ejects the disc, if any, and removes the drive.
    pub fn remove_dvd_drive(
        &self,
        guid: &str,
        drive_ref: &str,
        media_ref: Option<&str>,
    ) -> Result<()> {
        self.remove_drive("remove the DVD drive", guid, media_ref, drive_ref)
    }

    /// Virtual disks, then pass-through disks.
    pub fn get_hard_disks(&self, guid: &str) -> Result<Vec<HardDisk>> {
        let devices = self.devices(guid)?;
        let controllers = controllers(&devices)?;
        let mut disks = Vec::new();
        for object in self.settings_of(SASD, guid)? {
            if text(&object, "ResourceSubType")? != VHD_SUBTYPE {
                continue;
            }
            let drive_ref = text(&object, "Parent")?;
            let drive = devices.iter().find(|d| d.path == drive_ref);
            let path = first(&object, "HostResource")?;
            disks.push(HardDisk {
                vhd_ref: object.path()?,
                controller: drive
                    .map(|d| controller_label(&controllers, &d.parent))
                    .unwrap_or_default(),
                slot: drive.and_then(|d| d.slot).unwrap_or(0),
                drive_ref,
                file_size_bytes: std::fs::metadata(&path).map_or(0, |m| m.len()),
                path,
                iops_min: object.get("IOPSReservation")?.unwrap_or(0),
                iops_max: object.get("IOPSLimit")?.unwrap_or(0),
                is_passthrough: false,
            });
        }
        for drive in devices {
            if drive.kind != DISK_DRIVE
                || text(&drive.object, "ResourceSubType")? != PHYSICAL_DRIVE_SUBTYPE
            {
                continue;
            }
            let mut disk = HardDisk {
                controller: controller_label(&controllers, &drive.parent),
                slot: drive.slot.unwrap_or(0),
                drive_ref: drive.path,
                is_passthrough: true,
                ..Default::default()
            };
            // The host disk may be gone; the drive still has to be listed.
            if let Some(host) = present(Some(&first(&drive.object, "HostResource")?))
                && let Ok(host) = self.scope()?.get(host)
            {
                disk.path = text(&host, "ElementName")?;
                disk.file_size_bytes = host.get("MaxMediaSize")?.unwrap_or(0);
            }
            if disk.path.is_empty() {
                disk.path = "Physical disk".into();
            }
            disks.push(disk);
        }
        Ok(disks)
    }

    /// Attaches an existing VHD or VHDX. An open controller or slot is chosen
    /// automatically.
    pub fn attach_vhd(
        &self,
        guid: &str,
        vhdx_path: &str,
        controller_ref: Option<&str>,
        slot: Option<u32>,
    ) -> Result<()> {
        const WHAT: &str = "attach the virtual hard disk";
        let vssd = self.realized_vssd(guid)?;
        let target = self.resolve_storage_target(guid, controller_ref, slot)?;
        let drive = (DISK_DRIVE, DISK_DRIVE_SUBTYPE);
        let drive_ref = self.add_drive(WHAT, guid, &vssd, drive, &target, None)?;

        let linked = self.link_vhd(WHAT, guid, &vssd, &drive_ref, vhdx_path);
        if linked.is_err()
            && let Err(e) = self.remove_resource("remove the empty drive", &drive_ref)
        {
            crate::log!(
                "[vmm] attach_vhd left an empty drive at slot {}: {e:#}",
                target.slot
            );
        }
        self.kick_poll();
        linked
    }

    fn link_vhd(
        &self,
        what: &str,
        guid: &str,
        vssd: &Object,
        drive_ref: &str,
        vhdx_path: &str,
    ) -> Result<()> {
        let vhd = self.default_template(SASD, Some(VHD_SUBTYPE))?;
        vhd.set("Parent", drive_ref)?;
        vhd.set("HostResource", &[vhdx_path])?;
        self.add_resource(what, vssd, &vhd)?;
        confirm(what, || {
            Ok(self
                .media_on(guid, drive_ref)?
                .is_some_and(|p| !p.is_empty()))
        })
    }

    /// Creates a VHDX and attaches it. A fixed disk is allocated in full, which
    /// can take minutes.
    pub fn create_and_attach_vhd(
        &self,
        guid: &str,
        path: &str,
        size_bytes: u64,
        dynamic: bool,
        controller_ref: Option<&str>,
        slot: Option<u32>,
    ) -> Result<()> {
        const FIXED: u16 = 2;
        const DYNAMIC: u16 = 3;
        const VHDX: u16 = 3;

        let scope = self.scope()?;
        let settings = scope
            .get("Msvm_VirtualHardDiskSettingData")?
            .spawn_instance()?;
        settings.set("Type", if dynamic { DYNAMIC } else { FIXED })?;
        settings.set("Format", VHDX)?;
        settings.set("Path", path)?;
        settings.set("MaxInternalSize", size_bytes)?;

        let images = scope.instance_of("Msvm_ImageManagementService")?;
        let params = images.params("CreateVirtualHardDisk")?;
        params.set("VirtualDiskSettingData", settings.cim_xml()?)?;
        let out = images.call("CreateVirtualHardDisk", Some(&params))?;
        self.finish("create the virtual hard disk", &out)?;

        self.attach_vhd(guid, path, controller_ref, slot)
            .with_context(|| format!("{path} was created but is not attached."))
    }

    /// Detaches a disk and leaves its file alone. `vhd_ref` is absent for a
    /// pass-through disk.
    pub fn detach_vhd(&self, guid: &str, vhd_ref: Option<&str>, drive_ref: &str) -> Result<()> {
        self.remove_drive("detach the hard disk", guid, vhd_ref, drive_ref)
    }

    /// Limits in normalized 8 KB IOPS; 0 means none. Works in any state.
    pub fn set_disk_qos(
        &self,
        _guid: &str,
        vhd_ref: &str,
        min_iops: u64,
        max_iops: u64,
    ) -> Result<()> {
        const WHAT: &str = "set the disk's quality of service";
        let scope = self.scope()?;
        let vhd = scope.get(vhd_ref)?;
        vhd.set("IOPSReservation", min_iops)?;
        vhd.set("IOPSLimit", max_iops)?;
        self.modify_resource(WHAT, &vhd)?;
        confirm(WHAT, || {
            let vhd = scope.get(vhd_ref)?;
            Ok(vhd.get("IOPSReservation")?.unwrap_or(0) == min_iops
                && vhd.get("IOPSLimit")?.unwrap_or(0) == max_iops)
        })?;
        self.kick_poll();
        Ok(())
    }

    /// Offline host disks. Hyper-V shows them only to an elevated process, so an
    /// empty list from a non-elevated one says nothing about the host.
    pub fn get_available_physical_disks(&self) -> Result<Vec<PhysicalDisk>> {
        let mut disks = Vec::new();
        for object in self.scope()?.query("SELECT * FROM Msvm_DiskDrive")? {
            // Only an offline host disk has a number.
            let Some(drive_number) = object.get::<u32>("DriveNumber")? else {
                continue;
            };
            disks.push(PhysicalDisk {
                device_path: object.path()?,
                label: object
                    .get("ElementName")?
                    .unwrap_or_else(|| format!("Disk {drive_number}")),
                drive_number,
                size_bytes: object.get("MaxMediaSize")?.unwrap_or(0),
            });
        }
        disks.sort_by_key(|d| d.drive_number);
        Ok(disks)
    }

    /// Passes an offline host disk through. The VM must be off. Detach it with
    /// [`detach_vhd`](Self::detach_vhd) and no `vhd_ref`.
    pub fn attach_physical_disk(
        &self,
        guid: &str,
        device_path: &str,
        controller_ref: Option<&str>,
        slot: Option<u32>,
    ) -> Result<()> {
        let vssd = self.realized_vssd(guid)?;
        let target = self.resolve_storage_target(guid, controller_ref, slot)?;
        self.add_drive(
            "attach the physical disk",
            guid,
            &vssd,
            (DISK_DRIVE, PHYSICAL_DRIVE_SUBTYPE),
            &target,
            Some(device_path),
        )?;
        self.kick_poll();
        Ok(())
    }

    /// COM 1 and COM 2, in that order.
    pub fn get_serial_ports(&self, guid: &str) -> Result<Vec<SerialPort>> {
        let mut ports = Vec::new();
        for object in self.settings_of("Msvm_SerialPortSettingData", guid)? {
            if object.get::<u16>("ResourceType")? == Some(SERIAL_PORT) {
                ports.push(SerialPort {
                    port_ref: object.path()?,
                    name: text(&object, "ElementName")?,
                    path: first(&object, "Connection")?,
                });
            }
        }
        ports.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(ports)
    }

    /// Connects the port to a host named pipe, or disconnects it. Accepted in any
    /// state; the pipe itself changes at the next power-on.
    pub fn set_serial_port_connection(
        &self,
        _guid: &str,
        port_ref: &str,
        pipe_path: Option<&str>,
    ) -> Result<()> {
        const WHAT: &str = "change the COM port";
        let scope = self.scope()?;
        let port = scope.get(port_ref)?;
        // Disconnecting takes one empty string: Hyper-V ignores an empty array.
        let pipe = pipe_path.unwrap_or_default();
        port.set("Connection", &[pipe])?;
        self.modify_resource(WHAT, &port)?;
        confirm(WHAT, || {
            Ok(first(&scope.get(port_ref)?, "Connection")? == pipe)
        })?;
        self.kick_poll();
        Ok(())
    }
}
