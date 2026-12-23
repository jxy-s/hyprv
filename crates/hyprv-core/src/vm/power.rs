//! State changes, guest input and VM removal.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetFileSecurityW,
    GetSecurityDescriptorDacl, INHERITED_ACE, PSECURITY_DESCRIPTOR, PSID,
};
use windows::Win32::Storage::FileSystem::FILE_WRITE_DATA;
use windows::core::{BOOL, GUID, HSTRING};

use super::storage::READ_BACK;
use super::{OutcomeUnknown, VmManager};
use crate::model::VmStateChange;
use crate::wmi::{Object, is_transient, quote};

const REFRESH_TIMEOUT: Duration = Duration::from_secs(15);
const STATE_CHANGE: &str = "change the state of the virtual machine";

/// `ReturnValue` of a method that started an asynchronous job.
const JOB_STARTED: u32 = 4096;

/// Whether an accepted method call left a job to wait for.
pub(super) fn started_job(out: &Object) -> Result<bool> {
    Ok(out.get::<u32>("ReturnValue")? == Some(JOB_STARTED))
}

/// Calls a method that changes something. When Hyper-V drops out during the
/// call the error is [`OutcomeUnknown`].
pub(super) fn request(
    what: &str,
    target: &Object,
    method: &str,
    params: &Object,
) -> Result<Object> {
    target.call(method, Some(params)).map_err(|error| {
        if is_transient(&error) {
            crate::log!("[vm] {method}: {error:#}");
            OutcomeUnknown { what: what.into() }.into()
        } else {
            error.context(format!("Couldn't {what}"))
        }
    })
}

impl VmManager {
    /// Returns once Hyper-V accepts the request. A transition that fails later
    /// arrives as [`super::VmEvent::Error`].
    pub fn request_state_change(self: &Arc<Self>, guid: &str, state: VmStateChange) -> Result<()> {
        let out = self.call_state_change(guid, state)?;
        if !started_job(&out)? {
            self.finish(STATE_CHANGE, &out)?;
            self.mark_pending(guid, None);
            return Ok(());
        }
        self.mark_pending(guid, None);
        self.track(guid, false, move |vms| vms.finish(STATE_CHANGE, &out))
    }

    pub(super) fn call_state_change(&self, guid: &str, state: VmStateChange) -> Result<Object> {
        let system = self.computer_system(guid)?;
        let params = system.params("RequestStateChange")?;
        params.set("RequestedState", state as u16)?;
        let out = request(STATE_CHANGE, &system, "RequestStateChange", &params)?;
        crate::log!(
            "[vm] state change guid={guid} state={state:?} ret={:?}",
            out.get::<u32>("ReturnValue")?
        );
        Ok(out)
    }

    /// Runs `work` on its own thread, reports its failure as an event, and
    /// clears the pending marker the caller set. `refresh` brings the cached
    /// list up to date before the marker goes away.
    pub(super) fn track(
        self: &Arc<Self>,
        guid: &str,
        refresh: bool,
        work: impl FnOnce(&Self) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let vms = Arc::clone(self);
        let owned_guid = guid.to_owned();
        std::thread::Builder::new()
            .name("vm-operation".into())
            .spawn(move || {
                if let Err(error) = work(&vms) {
                    vms.report_error(&owned_guid, &error);
                }
                if refresh {
                    vms.kick_poll_and_wait(REFRESH_TIMEOUT);
                }
                vms.clear_pending(&owned_guid);
            })
            .map(drop)
            .map_err(|error| {
                self.clear_pending(guid);
                anyhow!("Couldn't follow the operation: {error}")
            })
    }

    /// Asks the guest to shut down. The VM stays Running until the guest halts,
    /// so turning it off remains possible throughout. `force` closes
    /// applications without prompting.
    pub fn shutdown_vm(&self, guid: &str, force: bool) -> Result<()> {
        const WHAT: &str = "shut down the virtual machine";
        let component = self
            .scope()?
            .query_one(&format!(
                "SELECT * FROM Msvm_ShutdownComponent WHERE SystemName={}",
                quote(guid)
            ))?
            .context(
                "The guest can't be shut down because its integration services aren't running.",
            )?;
        let params = component.params("InitiateShutdown")?;
        params.set("Force", force)?;
        params.set("Reason", "Shut down requested from hyprv")?;
        let out = request(WHAT, &component, "InitiateShutdown", &params)?;
        crate::log!(
            "[vm] shutdown guid={guid} force={force} ret={:?}",
            out.get::<u32>("ReturnValue")?
        );
        if !started_job(&out)? {
            self.finish(WHAT, &out)?;
            self.mark_pending(guid, None);
        } else {
            self.mark_pending(guid, None);
            // On success the marker stays until the poll sees the VM leave Running.
            self.finish(WHAT, &out)
                .inspect_err(|_| self.clear_pending(guid))?;
        }
        self.kick_poll();
        Ok(())
    }

    fn keyboard(&self, guid: &str) -> Result<Object> {
        self.computer_system(guid)?
            .associated(Some("Msvm_SystemDevice"), Some("Msvm_Keyboard"))?
            .into_iter()
            .next()
            .context("The virtual machine has no keyboard to type on. Start it and try again.")
    }

    pub fn type_ctrl_alt_del(&self, guid: &str) -> Result<()> {
        let out = self.keyboard(guid)?.call("TypeCtrlAltDel", None)?;
        self.finish("send Ctrl+Alt+Del", &out)
    }

    /// Types `text` into the guest as key presses.
    pub fn type_text(&self, guid: &str, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let keyboard = self.keyboard(guid)?;
        let params = keyboard.params("TypeText")?;
        params.set("AsciiText", text)?;
        let out = keyboard.call("TypeText", Some(&params))?;
        self.finish("type the text", &out)
    }

    pub(super) fn snapshot_disks(&self, system: &Object) -> Result<Vec<SnapshotDisks>> {
        let snapshots = system.associated(
            Some("Msvm_SnapshotOfVirtualSystem"),
            Some("Msvm_VirtualSystemSettingData"),
        )?;
        let mut held = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            held.push(SnapshotDisks {
                id: snapshot
                    .get("InstanceID")?
                    .context("Hyper-V returned a snapshot without an identity.")?,
                parent: snapshot.get("Parent")?.unwrap_or_default(),
                name: snapshot.get("ElementName")?.unwrap_or_default(),
                disks: held_files(&snapshot)?,
            });
        }
        Ok(held)
    }

    fn parent_disk(&self, path: &str) -> Result<String> {
        const WHAT: &str = "read the virtual hard disk";
        let images = self.scope()?.instance_of("Msvm_ImageManagementService")?;
        let params = images.params("GetVirtualHardDiskSettingData")?;
        params.set("Path", path)?;
        let out = images.call_read_only("GetVirtualHardDiskSettingData", Some(&params))?;
        self.finish(WHAT, &out)?;
        out.get::<String>("SettingData")?
            .and_then(|xml| property(&xml, "ParentPath"))
            .with_context(|| format!("Couldn't {WHAT}. {path} has no parent."))
    }

    /// The files that remain once the VM is gone, or an error when removing the
    /// VM could merge a disk into a file that may not be the VM's own.
    fn remaining_files(&self, guid: &str, system: &Object) -> Result<Vec<String>> {
        let mut chains = DiskChains::new(self, guid, &self.snapshot_disks(system)?);
        held_files(&self.realized_vssd(guid)?)?
            .into_iter()
            .map(|attached| {
                chains.follow(&attached).map_err(|link| {
                    let steps = detach_steps(&attached, &link);
                    link.refusal("The virtual machine wasn't deleted.", &steps)
                })
            })
            .collect()
    }

    /// Removes the VM, which must be off. With `delete_vhds` its virtual hard
    /// disk files are deleted once Hyper-V has removed the VM. Refuses when the
    /// removal would change a disk that may belong to other VMs. Returns when
    /// the request is accepted; later failures arrive as
    /// [`super::VmEvent::Error`].
    pub fn destroy_vm(self: &Arc<Self>, guid: &str, delete_vhds: bool) -> Result<()> {
        const WHAT: &str = "delete the virtual machine";
        let system = self.computer_system(guid)?;
        // The attachments vanish with the VM, so the paths are read first.
        let mut files = once_settled(|| self.remaining_files(guid, &system))?;
        if !delete_vhds {
            files.clear();
        }
        let service = self.service()?;
        let params = service.params("DestroySystem")?;
        params.set("AffectedSystem", system.path()?)?;
        let out = request(WHAT, &service, "DestroySystem", &params)?;
        crate::log!(
            "[vm] destroy guid={guid} files={} ret={:?}",
            files.len(),
            out.get::<u32>("ReturnValue")?
        );
        if !started_job(&out)? {
            self.finish(WHAT, &out)?;
            self.kick_poll();
            return delete_files(&files);
        }
        self.mark_pending(guid, None);
        self.track(guid, true, move |vms| {
            vms.finish(WHAT, &out)?;
            delete_files(&files)
        })
    }
}

/// The virtual hard disk files of a VM's current settings or of a snapshot.
pub(super) fn held_files(settings: &Object) -> Result<Vec<String>> {
    const VHD: &str = "Microsoft:Hyper-V:Virtual Hard Disk";
    let mut files = Vec::new();
    for media in settings.associated(
        Some("Msvm_VirtualSystemSettingDataComponent"),
        Some("Msvm_StorageAllocationSettingData"),
    )? {
        if media.get::<String>("ResourceSubType")?.as_deref() == Some(VHD) {
            let hosts: Option<Vec<String>> = media.get("HostResource")?;
            files.extend(hosts.into_iter().flatten().filter(|file| !file.is_empty()));
        }
    }
    Ok(files)
}

/// The virtual hard disks a snapshot holds.
pub(super) struct SnapshotDisks {
    /// `InstanceID`.
    pub id: String,
    /// Object path; empty for a root.
    pub parent: String,
    pub name: String,
    pub disks: Vec<String>,
}

/// Follows disks down through the VM's own snapshot files.
///
/// Removing a VM or a snapshot makes Hyper-V merge `.avhdx` files into their
/// parents, whether or not a snapshot created them. That corrupts a parent
/// other VMs share, so every link has to be shown to belong to the VM.
pub(super) struct DiskChains<'a> {
    vms: &'a VmManager,
    account: Option<VmSid>,
    /// Lowercase.
    frozen: HashSet<String>,
    parents: HashMap<String, Result<String, String>>,
}

/// A disk Hyper-V could merge into a file that may not be the VM's own.
pub(super) struct UnownedLink {
    pub file: String,
    /// The parent, or why it couldn't be determined.
    pub parent: Result<String, String>,
}

/// The refusal for a disk that couldn't be read.
#[derive(Debug)]
struct UnreadableDisk(String);

impl std::fmt::Display for UnreadableDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnreadableDisk {}

impl UnownedLink {
    pub fn refusal(&self, what_did_not_happen: &str, steps: &str) -> anyhow::Error {
        let file = &self.file;
        match &self.parent {
            Ok(parent) => anyhow!(
                "{what_did_not_happen} Hyper-V would merge the disk '{file}' into '{parent}', \
                 which other virtual machines may use.\n\n{steps}"
            ),
            Err(why) => UnreadableDisk(format!(
                "{what_did_not_happen} Hyper-V would merge the disk '{file}' into another \
                 file, and that file couldn't be determined.\n\n{why}\n\n{steps}"
            ))
            .into(),
        }
    }
}

/// Repeats `check` for a moment while a disk can't be read. After a merge the
/// settings go on naming the deleted file for about half a second.
pub(super) fn once_settled<T>(mut check: impl FnMut() -> Result<T>) -> Result<T> {
    let deadline = Instant::now() + READ_BACK;
    loop {
        match check() {
            Err(error) if error.is::<UnreadableDisk>() && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(200));
            }
            result => return result,
        }
    }
}

impl<'a> DiskChains<'a> {
    pub fn new(vms: &'a VmManager, guid: &str, snapshots: &[SnapshotDisks]) -> Self {
        Self {
            vms,
            account: vm_sid(guid),
            frozen: snapshots
                .iter()
                .flat_map(|snapshot| &snapshot.disks)
                .map(|disk| disk.to_lowercase())
                .collect(),
            parents: HashMap::new(),
        }
    }

    /// Returns the file at the end of the chain, which no merge removes.
    pub fn follow(&mut self, disk: &str) -> Result<String, UnownedLink> {
        let mut file = disk.to_owned();
        let mut unproven = None;
        while is_snapshot_disk(&file) {
            let vms = self.vms;
            let parent = self
                .parents
                .entry(file.to_lowercase())
                .or_insert_with(|| vms.parent_disk(&file).map_err(|error| format!("{error:#}")))
                .clone();
            match parent {
                Ok(parent) if has_snapshot_name(&file) => {
                    // Snapshot files on a disk the VM owns are its own as well.
                    if self.owns(&parent) {
                        unproven = None;
                    } else if unproven.is_none() {
                        unproven = Some(UnownedLink {
                            file,
                            parent: Ok(parent.clone()),
                        });
                    }
                    file = parent;
                }
                parent => return Err(UnownedLink { file, parent }),
            }
        }
        unproven.map_or(Ok(file), Err)
    }

    /// Once the snapshot that held a file is deleted, only the file's
    /// permissions show whose it was.
    fn owns(&self, file: &str) -> bool {
        self.frozen.contains(&file.to_lowercase())
            || self
                .account
                .as_ref()
                .is_some_and(|account| account.was_attached(file))
    }
}

/// `NT VIRTUAL MACHINE\<GUID>`, the account a VM's worker process runs as.
#[repr(C)]
struct VmSid {
    revision: u8,
    sub_authority_count: u8,
    authority: [u8; 6],
    sub_authorities: [u32; 6],
}

fn vm_sid(guid: &str) -> Option<VmSid> {
    let id = GUID::try_from(guid).ok()?;
    let [a, b, c, d, e, f, g, h] = id.data4;
    Some(VmSid {
        revision: 1,
        sub_authority_count: 6,
        authority: [0, 0, 0, 0, 0, 5],
        sub_authorities: [
            83,
            1,
            id.data1,
            u32::from(id.data3) << 16 | u32::from(id.data2),
            u32::from_le_bytes([a, b, c, d]),
            u32::from_le_bytes([e, f, g, h]),
        ],
    })
}

impl VmSid {
    /// Whether the VM had this file attached as a disk of its own. Hyper-V then
    /// lets the VM's account write to the file; the parent of an attached
    /// differencing disk only becomes readable, for all VMs. Inherited entries
    /// say nothing, because the VM's folder passes its own on to any file.
    fn was_attached(&self, path: &str) -> bool {
        const ACCESS_ALLOWED: u8 = 0;
        let path = HSTRING::from(path);
        let mut size = 0;
        let _ = unsafe { GetFileSecurityW(&path, DACL_SECURITY_INFORMATION.0, None, 0, &mut size) };
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let descriptor = PSECURITY_DESCRIPTOR(buffer.as_mut_ptr().cast());
        let read = unsafe {
            GetFileSecurityW(
                &path,
                DACL_SECURITY_INFORMATION.0,
                Some(descriptor),
                size,
                &mut size,
            )
        };
        if buffer.is_empty() || !read.as_bool() {
            return false;
        }
        let (mut present, mut defaulted) = (BOOL::default(), BOOL::default());
        let mut acl: *mut ACL = std::ptr::null_mut();
        if unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) }
            .is_err()
            || acl.is_null()
        {
            return false;
        }
        let account = PSID(std::ptr::from_ref(self).cast_mut().cast());
        let count = u32::from(unsafe { (*acl).AceCount });
        (0..count).any(|index| {
            let mut entry: *mut c_void = std::ptr::null_mut();
            if unsafe { GetAce(acl, index, &mut entry) }.is_err() {
                return false;
            }
            let entry: *const ACCESS_ALLOWED_ACE = entry.cast();
            // Only this type of entry is known to have the SID at `SidStart`.
            let header = unsafe { (*entry).Header };
            header.AceType == ACCESS_ALLOWED
                && u32::from(header.AceFlags) & INHERITED_ACE.0 == 0
                && unsafe { (*entry).Mask } & FILE_WRITE_DATA.0 != 0
                && unsafe {
                    EqualSid(
                        account,
                        PSID((&raw const (*entry).SidStart).cast_mut().cast()),
                    )
                }
                .is_ok()
        })
    }
}

/// How to remove the VM without a merge. Deleting the snapshots is no way out:
/// that merges by file extension as well.
fn detach_steps(attached: &str, link: &UnownedLink) -> String {
    let mut steps = format!(
        "To delete the virtual machine safely, first detach '{attached}' in its settings. \
         Don't delete its snapshots instead, because that merges the disk too."
    );
    if attached != link.file {
        steps.push_str(
            " The detached disk won't be usable afterwards, because Hyper-V deletes the \
             snapshot files it depends on.",
        );
    }
    steps
}

/// Whether Hyper-V named this file for a snapshot: `<disk>_<GUID>.avhdx`.
pub(super) fn has_snapshot_name(path: &str) -> bool {
    Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.rsplit_once('_'))
        .is_some_and(|(_, id)| {
            id.len() == 36
                && id.bytes().enumerate().all(|(i, byte)| match i {
                    8 | 13 | 18 | 23 => byte == b'-',
                    _ => byte.is_ascii_hexdigit(),
                })
        })
}

fn is_snapshot_disk(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("avhdx") || ext.eq_ignore_ascii_case("avhd"))
}

/// A non-empty scalar property of an embedded instance.
fn property(xml: &str, name: &str) -> Option<String> {
    let start = xml.find(&format!("<PROPERTY NAME=\"{name}\""))?;
    let body = &xml[start..];
    let body = &body[..body.find("</PROPERTY>")?];
    // Qualifiers, when present, come first and hold values of their own.
    let value = body.rsplit_once("<VALUE>")?.1.split_once("</VALUE>")?.0;
    // WMI wraps a value holding markup characters in CDATA instead of escaping it.
    let value = value
        .strip_prefix("<![CDATA[")
        .and_then(|raw| raw.strip_suffix("]]>"))
        .unwrap_or(value);
    (!value.is_empty()).then(|| value.to_owned())
}

fn delete_files(files: &[String]) -> Result<()> {
    let mut failures = Vec::new();
    for file in files {
        match std::fs::remove_file(file) {
            Ok(()) => crate::log!("[vm] deleted {file}"),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => failures.push(format!("{file}: {error}")),
        }
    }
    if !failures.is_empty() {
        bail!(
            "The virtual machine was deleted, but these files were not:\n{}",
            failures.join("\n")
        );
    }
    Ok(())
}
