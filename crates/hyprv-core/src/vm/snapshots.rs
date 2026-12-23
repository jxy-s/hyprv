//! Snapshots: take, apply, delete, rename.
//!
//! Take, apply and delete return once Hyper-V accepts the request; a failure
//! after that arrives as [`super::VmEvent::Error`].

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use super::power::{
    DiskChains, SnapshotDisks, UnownedLink, has_snapshot_name, held_files, once_settled, request,
    started_job,
};
use super::storage::confirm;
use super::{OutcomeUnknown, VmManager};
use crate::model::{VmState, VmStateChange};
use crate::wmi::Object;

const FULL_SNAPSHOT: u16 = 2;
const SAVE_TIMEOUT: Duration = Duration::from_secs(120);
const STATE_POLL: Duration = Duration::from_millis(250);
const CREATE: &str = "create the snapshot";
const APPLY: &str = "apply the snapshot";

impl VmManager {
    fn snapshot_service(&self) -> Result<Object> {
        self.scope()?
            .instance_of("Msvm_VirtualSystemSnapshotService")
    }

    fn live_state(&self, guid: &str) -> Result<VmState> {
        let raw: Option<u16> = self.computer_system(guid)?.get("EnabledState")?;
        Ok(raw.map_or(VmState::Unknown, VmState::from))
    }

    /// Follows an accepted snapshot request, or surfaces its rejection.
    fn follow_snapshot(
        self: &Arc<Self>,
        guid: &str,
        label: &str,
        what: &'static str,
        out: Object,
    ) -> Result<()> {
        if !started_job(&out)? {
            self.finish(what, &out)?;
            self.kick_poll();
            return Ok(());
        }
        self.mark_pending(guid, Some(label));
        self.track(guid, true, move |vms| vms.finish(what, &out))
    }

    pub fn take_snapshot(self: &Arc<Self>, guid: &str) -> Result<()> {
        let service = self.snapshot_service()?;
        let params = service.params("CreateSnapshot")?;
        params.set("AffectedSystem", self.computer_system(guid)?.path()?)?;
        params.set("SnapshotSettings", "")?;
        params.set("SnapshotType", FULL_SNAPSHOT)?;
        let out = request(CREATE, &service, "CreateSnapshot", &params)?;
        self.follow_snapshot(guid, "Taking snapshot…", CREATE, out)
    }

    /// Reverts the VM to a snapshot. Hyper-V only accepts this for a VM that is
    /// off or saved, so any other VM is saved first and started afterwards.
    pub fn apply_snapshot(self: &Arc<Self>, vm_guid: &str, snapshot_path: &str) -> Result<()> {
        if matches!(self.live_state(vm_guid)?, VmState::Off | VmState::Saved) {
            let out = self.call_apply(snapshot_path)?;
            return self.follow_snapshot(vm_guid, "Applying snapshot…", APPLY, out);
        }
        self.mark_pending(vm_guid, Some("Reverting snapshot…"));
        let guid = vm_guid.to_owned();
        let path = snapshot_path.to_owned();
        self.track(vm_guid, true, move |vms| {
            let applied = vms.save_then_apply(&guid, &path);
            // After a failed apply the VM still holds its saved state, so
            // starting it puts the user back where they were.
            let resumed = match vms.live_state(&guid) {
                Ok(VmState::Off | VmState::Saved) => vms
                    .call_state_change(&guid, VmStateChange::Enabled)
                    .and_then(|out| vms.finish("start the virtual machine", &out)),
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            };
            applied.and(resumed)
        })
    }

    fn call_apply(&self, snapshot_path: &str) -> Result<Object> {
        let snapshot = self
            .scope()?
            .get(snapshot_path)
            .context("The snapshot could not be found.")?;
        let service = self.snapshot_service()?;
        let params = service.params("ApplySnapshot")?;
        params.set("Snapshot", snapshot.path()?)?;
        request(APPLY, &service, "ApplySnapshot", &params)
    }

    fn save_then_apply(&self, guid: &str, snapshot_path: &str) -> Result<()> {
        let saved = self
            .call_state_change(guid, VmStateChange::Offline)
            .and_then(|out| self.finish("save the virtual machine", &out));
        // The wait below settles whether an unanswered save worked.
        if let Err(error) = saved
            && !error.is::<OutcomeUnknown>()
        {
            return Err(error);
        }
        let deadline = Instant::now() + SAVE_TIMEOUT;
        while self.live_state(guid)? != VmState::Saved {
            if Instant::now() >= deadline {
                bail!("The virtual machine didn't finish saving.");
            }
            std::thread::sleep(STATE_POLL);
        }
        let out = self.call_apply(snapshot_path)?;
        self.finish(APPLY, &out)
    }

    /// Fails when deleting the snapshot could merge a disk into a file that may
    /// not be the VM's own.
    ///
    /// The delete merges every chain that the VM and its other snapshots still
    /// use, whether or not the deleted snapshot has anything to do with it.
    /// Files only the deleted snapshots use are removed without a merge.
    fn check_snapshot_delete(&self, vm_guid: &str, target: &str, subtree: bool) -> Result<()> {
        let snapshots = self.snapshot_disks(&self.computer_system(vm_guid)?)?;
        let attached = held_files(&self.realized_vssd(vm_guid)?)?;
        let mut chains = DiskChains::new(self, vm_guid, &snapshots);
        let deleted = if subtree {
            subtree_of(&snapshots, target)
        } else {
            HashSet::from([target])
        };
        let kept = snapshots
            .iter()
            .filter(|snapshot| !deleted.contains(snapshot.id.as_str()))
            .flat_map(|snapshot| &snapshot.disks);
        let Some(link) = attached
            .iter()
            .chain(kept)
            .find_map(|disk| chains.follow(disk).err())
        else {
            return Ok(());
        };
        let mut uses_link =
            |disk: &String| matches!(chains.follow(disk), Err(other) if other.file == link.file);
        let attached = attached.iter().find(|disk| uses_link(disk));
        let holders: Vec<&str> = snapshots
            .iter()
            .filter(|snapshot| snapshot.disks.iter().any(&mut uses_link))
            .map(|snapshot| snapshot.id.as_str())
            .collect();
        let steps = delete_steps(&link, attached.map(String::as_str), &holders, &snapshots);
        Err(link.refusal("The snapshot wasn't deleted.", &steps))
    }

    /// Deletes one snapshot, or with `subtree` its descendants as well. Refuses
    /// when that would change a disk that may belong to other VMs.
    pub fn delete_snapshot(
        self: &Arc<Self>,
        vm_guid: &str,
        snapshot_path: &str,
        subtree: bool,
    ) -> Result<()> {
        let (method, param, label, what) = if subtree {
            (
                "DestroySnapshotTree",
                "SnapshotSettingData",
                "Deleting snapshot subtree…",
                "delete the snapshot subtree",
            )
        } else {
            (
                "DestroySnapshot",
                "AffectedSnapshot",
                "Deleting snapshot…",
                "delete the snapshot",
            )
        };
        let snapshot = self
            .scope()?
            .get(snapshot_path)
            .context("The snapshot could not be found.")?;
        let id: String = snapshot
            .get("InstanceID")?
            .context("The snapshot could not be found.")?;
        let started = Instant::now();
        let checked = once_settled(|| self.check_snapshot_delete(vm_guid, &id, subtree));
        crate::log!(
            "[vm] delete snapshot guid={vm_guid} subtree={subtree} allowed={} check={:?}",
            checked.is_ok(),
            started.elapsed()
        );
        checked?;
        let service = self.snapshot_service()?;
        let params = service.params(method)?;
        params.set(param, snapshot.path()?)?;
        let out = request(what, &service, method, &params)?;
        self.follow_snapshot(vm_guid, label, what, out)
    }

    pub fn rename_snapshot(&self, snapshot_path: &str, new_name: &str) -> Result<()> {
        const WHAT: &str = "rename the snapshot";
        let scope = self.scope()?;
        let snapshot = scope
            .get(snapshot_path)
            .context("The snapshot could not be found.")?;
        snapshot.set("ElementName", new_name)?;
        self.modify_system(WHAT, &snapshot)?;
        confirm(WHAT, || {
            let name: Option<String> = scope.get(snapshot_path)?.get("ElementName")?;
            Ok(name.as_deref() == Some(new_name))
        })?;
        self.kick_poll();
        Ok(())
    }
}

/// The ids of a snapshot and all its descendants.
fn subtree_of<'a>(snapshots: &'a [SnapshotDisks], root: &'a str) -> HashSet<&'a str> {
    let mut found = HashSet::from([root]);
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        // `Parent` is an object path with the parent's id in it.
        for child in snapshots.iter().filter(|child| child.parent.contains(id)) {
            if found.insert(&child.id) {
                pending.push(&child.id);
            }
        }
    }
    found
}

/// How to delete a snapshot without merging `link`: nothing that stays behind
/// may use that disk. `holders` are the snapshots that do.
fn delete_steps(
    link: &UnownedLink,
    attached: Option<&str>,
    holders: &[&str],
    snapshots: &[SnapshotDisks],
) -> String {
    let covering = snapshots.iter().find(|snapshot| {
        let subtree = subtree_of(snapshots, &snapshot.id);
        holders.contains(&snapshot.id.as_str()) && holders.iter().all(|id| subtree.contains(id))
    });
    let mut steps = match (attached, covering, &link.parent) {
        (Some(attached), _, _) if holders.is_empty() => format!(
            "To delete the snapshot safely, first turn off the virtual machine and detach \
             '{attached}' in its settings."
        ),
        (Some(attached), Some(root), Ok(_)) => format!(
            "Detaching the disk is not enough, because snapshots use it. The only safe way \
             loses everything on that disk: turn off the virtual machine, detach '{attached}' \
             in its settings, then delete the snapshot '{}' with its subtree.",
            root.name
        ),
        (None, Some(root), Ok(_)) => format!(
            "The only safe way loses everything on that disk: delete the snapshot '{}' with \
             its subtree.",
            root.name
        ),
        _ => "There is no known safe way to delete this snapshot.".to_owned(),
    };
    if let Ok(parent) = &link.parent
        && has_snapshot_name(&link.file)
    {
        steps.push_str(&format!(
            "\n\nIf no other virtual machine uses '{parent}', the merge does no harm, and \
             Remove-VMSnapshot in PowerShell can delete the snapshot."
        ));
    }
    steps
}
