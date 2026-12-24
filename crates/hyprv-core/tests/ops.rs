//! Runs real operations on throwaway VMs named `hyprv-port-ops-*`:
//! `cargo test -p hyprv-core --test ops -- --ignored`

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use hyprv_core::model::{Snapshot, VirtualMachine, VmState, VmStateChange};
use hyprv_core::vm::{
    BootKind, ConnectStatus, IntegrationService, MemoryConfig, NewVmConfig, NewVmDisk,
    ProcessorConfig, SecurityInfo, VmEvent, VmManager,
};

const GIB: u64 = 1 << 30;
const UEFI_CA_TEMPLATE: &str = "{272e7447-90a4-4563-a4b9-8e4ab00526ce}";

static MANAGER: LazyLock<Arc<VmManager>> = LazyLock::new(|| {
    hyprv_core::wmi::init().unwrap();
    let vms = VmManager::start();
    assert_eq!(vms.connect_status(), ConnectStatus::Ok);
    vms
});

/// Removes the VM and its folder through PowerShell, so cleanup does not depend
/// on the code under test.
struct Scratch {
    vms: Arc<VmManager>,
    events: async_channel::Receiver<VmEvent>,
    name: String,
    dir: PathBuf,
    guid: String,
}

impl Scratch {
    fn new(case: &str) -> Self {
        let name = format!("hyprv-port-ops-{case}");
        let dir = std::env::temp_dir().join(&name);
        let vms = Arc::clone(&MANAGER);
        let scratch = Self {
            events: vms.events(),
            vms,
            name,
            dir,
            guid: String::new(),
        };
        scratch.clean();
        std::fs::create_dir_all(&scratch.dir).unwrap();
        scratch
    }

    fn clean(&self) {
        // Hyper-V refuses these while an operation still holds the VM, and WMI can
        // be unavailable for a while when many clients poll it.
        let script = format!(
            "foreach ($attempt in 1..60) {{ \
               Get-VM '{name}*' -ErrorAction SilentlyContinue | ForEach-Object {{ \
                 if ($_.State -ne 'Off') {{ Stop-VM -VM $_ -TurnOff -Force }}; \
                 Remove-VM -VM $_ -Force }}; \
               if (Test-Path '{dir}') {{ Remove-Item '{dir}' -Recurse -Force }}; \
               if (-not (Get-VM '{name}*') -and -not (Test-Path '{dir}')) {{ exit 0 }}; \
               Start-Sleep 1 }}; \
             exit 1",
            name = self.name,
            dir = self.dir.display(),
        );
        let result = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output();
        match result {
            Ok(output) if output.status.success() => {}
            other => eprintln!("cleanup of {} failed: {other:?}", self.name),
        }
    }

    fn file(&self, name: &str) -> String {
        self.dir.join(name).to_string_lossy().into_owned()
    }

    fn config(&self, generation: u8) -> NewVmConfig {
        NewVmConfig {
            name: self.name.clone(),
            generation,
            startup_memory_mb: 256,
            dynamic_memory: false,
            cpu_count: 1,
            vhd_path: Some(self.file("disk.vhdx")),
            new_vhd_size_bytes: GIB,
            vm_storage_path: Some(self.dir.to_string_lossy().into_owned()),
            ..NewVmConfig::default()
        }
    }

    fn create(&mut self, config: &NewVmConfig) {
        let created = self.vms.create_vm(config).unwrap();
        self.guid = created.guid;
        assert_eq!(created.failures, Vec::<String>::new());
    }

    fn fresh(&self) -> Option<VirtualMachine> {
        assert!(self.vms.kick_poll_and_wait(Duration::from_secs(15)));
        self.vms.by_guid(&self.guid)
    }

    fn vm(&self) -> VirtualMachine {
        self.fresh().expect("the VM is in the list")
    }

    /// Waits until no operation is pending and `done` holds.
    fn wait(&self, what: &str, done: impl Fn(&VirtualMachine) -> bool) -> VirtualMachine {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let vm = self.vm();
            if !vm.pending_state_change && done(&vm) {
                return vm;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: state {:?}, pending {}, snapshots {:?}",
                vm.state,
                vm.pending_state_change,
                vm.snapshots
            );
        }
    }

    fn change_state(&self, change: VmStateChange, expected: VmState) {
        self.vms.request_state_change(&self.guid, change).unwrap();
        self.wait(&format!("{change:?}"), |vm| vm.state == expected);
    }

    fn errors(&self) -> Vec<String> {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .filter_map(|event| match event {
                VmEvent::Error {
                    vm_name, message, ..
                } if vm_name == self.name => Some(message),
                _ => None,
            })
            .collect()
    }

    fn assert_no_errors(&self) {
        assert_eq!(self.errors(), Vec::<String>::new());
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.clean();
    }
}

fn snapshot<'a>(vm: &'a VirtualMachine, name: &str) -> &'a Snapshot {
    vm.snapshots
        .iter()
        .find(|snapshot| snapshot.element_name == name)
        .unwrap_or_else(|| panic!("no snapshot {name} in {:?}", vm.snapshots))
}

#[test]
#[ignore = "creates a VM"]
fn create_gen2_and_boot_order() {
    let mut scratch = Scratch::new("gen2");
    let iso = scratch.file("setup.iso");
    std::fs::write(&iso, vec![0u8; 64 * 1024]).unwrap();
    let switch = scratch
        .vms
        .get_virtual_switches()
        .unwrap()
        .into_iter()
        .next();
    let config = NewVmConfig {
        dynamic_memory: true,
        startup_memory_mb: 1024,
        cpu_count: 2,
        iso_path: Some(iso.clone()),
        switch_name: switch.clone(),
        ..scratch.config(2)
    };
    scratch.create(&config);
    let (vms, guid) = (&scratch.vms, scratch.guid.as_str());

    let vm = scratch.vm();
    assert_eq!(vm.element_name, scratch.name);
    assert_eq!(vm.generation, 2);
    assert_eq!(vm.state, VmState::Off);
    assert_eq!(
        vm.network_adapters.len(),
        usize::from(switch.is_some()),
        "{:?}",
        vm.network_adapters
    );
    let memory = vms.get_memory_config(guid).unwrap();
    assert_eq!(
        (
            memory.startup_mb,
            memory.dynamic_enabled,
            memory.min_mb,
            memory.max_mb
        ),
        (1024, true, 512, 1024 * 1024)
    );
    assert_eq!(vms.get_processor_config(guid).unwrap().count, 2);
    let disks = vms.get_hard_disks(guid).unwrap();
    assert_eq!(disks.len(), 1);
    assert!(
        disks[0]
            .path
            .eq_ignore_ascii_case(config.vhd_path.as_deref().unwrap())
    );
    assert!(vms.get_boot_order_gen1(guid).unwrap().is_empty());

    let order = vms.get_boot_order(guid).unwrap();
    assert_eq!(order[0].kind, BootKind::Dvd, "{order:?}");
    assert_eq!(order[0].description, "DVD Drive (setup.iso)");
    assert!(
        order
            .iter()
            .any(|entry| entry.description == "Hard Drive (disk.vhdx)"),
        "{order:?}"
    );
    assert_eq!(
        order.iter().any(|entry| entry.kind == BootKind::Network),
        switch.is_some()
    );

    let reversed: Vec<String> = order.iter().rev().map(|e| e.reference.clone()).collect();
    vms.set_boot_order(guid, &reversed).unwrap();
    let kinds: Vec<_> = vms
        .get_boot_order(guid)
        .unwrap()
        .iter()
        .map(|e| e.kind)
        .collect();
    let expected: Vec<_> = order.iter().rev().map(|e| e.kind).collect();
    assert_eq!(kinds, expected);
    scratch.assert_no_errors();
}

#[test]
#[ignore = "creates a VM"]
fn create_gen1_and_boot_order() {
    let mut scratch = Scratch::new("gen1");
    let iso = scratch.file("setup.iso");
    std::fs::write(&iso, vec![0u8; 64 * 1024]).unwrap();
    let config = NewVmConfig {
        iso_path: Some(iso),
        ..scratch.config(1)
    };
    scratch.create(&config);
    let (vms, guid) = (&scratch.vms, scratch.guid.as_str());

    assert_eq!(scratch.vm().generation, 1);
    assert_eq!(vms.get_hard_disks(guid).unwrap().len(), 1);
    assert!(vms.get_boot_order(guid).unwrap().is_empty());
    let order = vms.get_boot_order_gen1(guid).unwrap();
    assert_eq!(order[0].code, 1, "{order:?}");
    assert_eq!(order[0].description, "CD/DVD Drive");

    let reversed: Vec<u16> = order.iter().rev().map(|entry| entry.code).collect();
    vms.set_boot_order_gen1(guid, &reversed).unwrap();
    let stored: Vec<u16> = vms
        .get_boot_order_gen1(guid)
        .unwrap()
        .iter()
        .map(|entry| entry.code)
        .collect();
    assert_eq!(stored, reversed);
    assert_ne!(vms.get_vm_security(guid).unwrap().tpm_enabled, Some(true));
    scratch.assert_no_errors();
}

#[test]
#[ignore = "creates a VM"]
fn create_reports_failed_device_steps() {
    let mut scratch = Scratch::new("partial");
    let created = scratch
        .vms
        .create_vm(&NewVmConfig {
            disk_mode: NewVmDisk::UseExisting,
            vhd_path: Some(scratch.file("missing.vhdx")),
            ..scratch.config(2)
        })
        .unwrap();
    scratch.guid = created.guid;
    assert_eq!(created.failures.len(), 1, "{:?}", created.failures);
    println!("reported: {}", created.failures[0]);
    assert_eq!(scratch.vm().state, VmState::Off);
}

#[test]
#[ignore = "creates a VM"]
fn settings_read_back() {
    let mut scratch = Scratch::new("settings");
    scratch.create(&scratch.config(2));
    let (vms, guid) = (&scratch.vms, scratch.guid.as_str());

    let dynamic = MemoryConfig {
        startup_mb: 1024,
        dynamic_enabled: true,
        min_mb: 512,
        max_mb: 4096,
        target_buffer_pct: 35,
        priority: 7500,
        max_memory_per_numa_node_mb: 8192,
    };
    vms.set_memory_config(guid, &dynamic).unwrap();
    assert_eq!(vms.get_memory_config(guid).unwrap(), dynamic);
    let fixed = MemoryConfig {
        startup_mb: 256,
        dynamic_enabled: false,
        ..dynamic
    };
    vms.set_memory_config(guid, &fixed).unwrap();
    let stored = vms.get_memory_config(guid).unwrap();
    assert_eq!((stored.startup_mb, stored.dynamic_enabled), (256, false));

    let processor = ProcessorConfig {
        count: 4,
        reservation_pct: 10_000,
        limit_pct: 75_000,
        weight: 200,
        limit_processor_features: true,
        max_processors_per_numa_node: 4,
        max_numa_nodes_per_socket: 1,
        hw_threads_per_core: 1,
    };
    vms.set_processor_config(guid, &processor).unwrap();
    assert_eq!(vms.get_processor_config(guid).unwrap(), processor);

    vms.set_secure_boot(guid, true, Some(UEFI_CA_TEMPLATE))
        .unwrap();
    vms.set_secure_boot(guid, false, Some(UEFI_CA_TEMPLATE))
        .unwrap();
    vms.set_secure_boot(guid, true, None).unwrap();

    vms.set_automatic_actions(guid, 4, 4, 90).unwrap();
    vms.set_automatic_actions(guid, 2, 3, 0).unwrap();
    vms.set_automatic_actions(guid, 3, 2, 100_000).unwrap();

    let folder = scratch.dir.join("moved");
    std::fs::create_dir_all(&folder).unwrap();
    let folder = folder.to_string_lossy();
    vms.set_smart_paging_file_location(guid, &folder).unwrap();
    for snapshot_type in [2, 3, 4, 5] {
        vms.set_checkpoint_config(guid, snapshot_type, snapshot_type == 3, None)
            .unwrap();
    }
    vms.set_checkpoint_config(guid, 5, false, Some(&folder))
        .unwrap();

    let services = vms.get_integration_services(guid).unwrap();
    assert_eq!(services.len(), 6, "{services:?}");
    for service in &services {
        assert!(!service.display_name.is_empty());
        for enabled in [!service.enabled, service.enabled] {
            vms.set_integration_service_enabled(guid, &service.class_name, enabled)
                .unwrap();
            let stored: Vec<IntegrationService> = vms.get_integration_services(guid).unwrap();
            let stored = stored
                .iter()
                .find(|s| s.class_name == service.class_name)
                .unwrap();
            assert_eq!(stored.enabled, enabled);
        }
    }

    let notes = "First line\r\nsecond & <third> \"quoted\" ünï";
    vms.set_notes(guid, notes).unwrap();
    let renamed = format!("{} & renamed", scratch.name);
    vms.rename_vm(guid, &renamed).unwrap();

    let vm = scratch.vm();
    assert_eq!(vm.element_name, renamed);
    assert_eq!(vm.notes.replace("\r\n", "\n"), notes.replace("\r\n", "\n"));
    assert_eq!(vm.secure_boot_enabled, Some(true));
    assert!(
        UEFI_CA_TEMPLATE.contains(&vm.secure_boot_template_id.to_lowercase())
            && !vm.secure_boot_template_id.is_empty()
    );
    assert_eq!((vm.auto_start_action, vm.auto_stop_action), (3, 2));
    assert_eq!(vm.auto_start_delay_seconds, 100_000);
    assert_eq!(vm.user_snapshot_type, 5);
    assert!(!vm.automatic_checkpoints_enabled);
    assert!(Path::new(&vm.snapshot_data_root).ends_with("moved"));
    assert!(Path::new(&vm.swap_file_data_root).ends_with("moved"));

    vms.set_notes(guid, "").unwrap();
    assert_eq!(scratch.vm().notes, "");
}

#[test]
#[ignore = "creates and starts a VM"]
fn power_states() {
    let mut scratch = Scratch::new("power");
    scratch.create(&scratch.config(2));
    let (vms, guid) = (&scratch.vms, scratch.guid.as_str());

    let rejected = vms.request_state_change(guid, VmStateChange::Quiesce);
    println!("pause while off: {:?}", rejected.as_ref().err());
    if rejected.is_ok() {
        scratch.wait("the rejected pause", |vm| vm.is_off());
        assert_eq!(scratch.errors().len(), 1);
    }

    scratch.change_state(VmStateChange::Enabled, VmState::Running);
    // The keyboard accepts input a moment after the VM reports Running.
    let deadline = Instant::now() + Duration::from_secs(15);
    while let Err(error) = vms.type_text(guid, "hello") {
        assert!(Instant::now() < deadline, "{error:#}");
        std::thread::sleep(Duration::from_millis(250));
    }
    vms.type_ctrl_alt_del(guid).unwrap();
    println!(
        "shutdown without a guest: {:?}",
        vms.shutdown_vm(guid, false)
    );

    let refused = vms.set_automatic_actions(guid, 2, 4, 0);
    println!("stop action while running: {refused:?}");
    assert!(refused.is_err());
    vms.set_automatic_actions(guid, 4, 3, 30).unwrap();

    scratch.change_state(VmStateChange::Quiesce, VmState::Paused);
    scratch.change_state(VmStateChange::Enabled, VmState::Running);
    scratch.change_state(VmStateChange::Offline, VmState::Saved);
    scratch.change_state(VmStateChange::Enabled, VmState::Running);
    scratch.change_state(VmStateChange::Reset, VmState::Running);
    scratch.change_state(VmStateChange::Disabled, VmState::Off);
    scratch.assert_no_errors();
}

#[test]
#[ignore = "creates and starts a VM"]
fn snapshots() {
    let mut scratch = Scratch::new("snapshots");
    scratch.create(&scratch.config(2));
    let (vms, guid) = (&scratch.vms, scratch.guid.as_str());
    vms.set_checkpoint_config(guid, 5, false, None).unwrap();
    scratch.change_state(VmStateChange::Enabled, VmState::Running);

    let take = |count: usize, name: &str| {
        vms.take_snapshot(guid).unwrap();
        let pending = vms.by_guid(guid).unwrap();
        assert_eq!(pending.pending_job_label, "Taking snapshot…");
        let vm = scratch.wait("the snapshot", |vm| vm.snapshots.len() == count);
        let newest = vm.snapshots.iter().find(|s| s.is_current).unwrap();
        vms.rename_snapshot(&newest.path, name).unwrap();
        scratch.wait("the new name", |vm| {
            vm.snapshots.iter().any(|s| s.element_name == name)
        });
    };
    take(1, "one & only");
    take(2, "two");
    take(3, "three");

    let vm = scratch.vm();
    vms.apply_snapshot(guid, &snapshot(&vm, "one & only").path)
        .unwrap();
    assert_eq!(
        vms.by_guid(guid).unwrap().pending_job_label,
        "Reverting snapshot…"
    );
    scratch.wait("the revert", |vm| {
        vm.is_running() && snapshot(vm, "one & only").is_current
    });

    scratch.change_state(VmStateChange::Quiesce, VmState::Paused);
    let vm = scratch.vm();
    vms.apply_snapshot(guid, &snapshot(&vm, "three").path)
        .unwrap();
    scratch.wait("the revert from paused", |vm| {
        vm.is_running() && snapshot(vm, "three").is_current
    });

    scratch.change_state(VmStateChange::Disabled, VmState::Off);
    let vm = scratch.vm();
    vms.apply_snapshot(guid, &snapshot(&vm, "two").path)
        .unwrap();
    scratch.wait("the revert while off", |vm| {
        !vm.is_running() && snapshot(vm, "two").is_current
    });

    let vm = scratch.vm();
    vms.delete_snapshot(guid, &snapshot(&vm, "two").path, false)
        .unwrap();
    let vm = scratch.wait("the delete", |vm| vm.snapshots.len() == 2);
    vms.delete_snapshot(guid, &snapshot(&vm, "one & only").path, true)
        .unwrap();
    scratch.wait("the subtree delete", |vm| vm.snapshots.is_empty());
    scratch.assert_no_errors();

    let gone = vms.apply_snapshot(guid, &snapshot(&vm, "one & only").path);
    println!("apply a deleted snapshot: {gone:?}");
    assert!(gone.is_err());
}

#[test]
#[ignore = "creates a VM"]
fn security() {
    let guardian = hyprv_core::wmi::init()
        .and_then(|()| hyprv_core::wmi::Scope::connect(r"root\Microsoft\Windows\Hgs"))
        .and_then(|hgs| {
            hgs.query_one("SELECT * FROM MSFT_HgsGuardian WHERE Name='UntrustedGuardian'")
        })
        .unwrap();
    if guardian.is_none() {
        println!("SKIPPED: the host has no UntrustedGuardian");
        return;
    }
    let mut scratch = Scratch::new("security");
    scratch.create(&scratch.config(2));
    let (vms, guid) = (&scratch.vms, scratch.guid.as_str());
    let read = || vms.get_vm_security(guid).unwrap();
    let info = |tpm, encrypt, shielded| SecurityInfo {
        tpm_enabled: Some(tpm),
        encrypt_state: Some(encrypt),
        shielded: Some(shielded),
    };

    assert_eq!(read(), info(false, false, false));
    vms.set_vm_tpm(guid, true).unwrap();
    assert_eq!(read(), info(true, false, false));
    vms.set_vm_tpm(guid, false).unwrap();
    assert_eq!(read(), info(false, false, false));
    vms.set_vm_state_encryption(guid, true).unwrap();
    assert_eq!(read(), info(false, true, false));
    vms.set_vm_shielded(guid, true).unwrap();
    assert_eq!(read(), info(true, true, true));
    vms.set_vm_shielded(guid, false).unwrap();
    assert_eq!(read(), info(true, true, false));
    vms.set_vm_state_encryption(guid, false).unwrap();
    assert_eq!(read(), info(true, false, false));
}

fn powershell(script: &str) -> String {
    let output = Command::new("powershell")
        .args(["-NoProfile", "-Command", script])
        // PowerShell 7's module path hides the modules of Windows PowerShell.
        .env_remove("PSModulePath")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn sha256(path: &Path) -> String {
    let hash = powershell(&format!("(Get-FileHash '{}').Hash", path.display()));
    assert_eq!(hash.len(), 64, "{hash}");
    hash
}

/// Fills the first `blocks` 2 MB blocks of a VHDX no VM holds, by appending the
/// data and pointing the block allocation table at it. Mounting the disk
/// instead would need elevation.
fn fill_vhdx(path: &Path, blocks: u64) {
    const MIB: u64 = 1 << 20;
    const REGION_TABLE: u64 = 192 * 1024;
    const BLOCK_TABLE_ID: [u8; 16] = [
        0x66, 0x77, 0xc2, 0x2d, 0x23, 0xf6, 0x00, 0x42, 0x9d, 0x64, 0x11, 0x5e, 0x9b, 0xfd, 0x4a,
        0x08,
    ];
    const FULLY_PRESENT: u64 = 6;

    let mut file = std::fs::File::options()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut regions = [0u8; 4096];
    file.seek(SeekFrom::Start(REGION_TABLE)).unwrap();
    file.read_exact(&mut regions).unwrap();
    let region = regions[16..]
        .as_chunks::<32>()
        .0
        .iter()
        .find(|region| region[..16] == BLOCK_TABLE_ID)
        .unwrap();
    let table = u64::from_le_bytes(region[16..24].try_into().unwrap());

    let data: Vec<u8> = (0..2 * MIB).map(|i| (i % 251) as u8 + 1).collect();
    let start = file.metadata().unwrap().len().next_multiple_of(MIB);
    file.seek(SeekFrom::Start(start)).unwrap();
    for _ in 0..blocks {
        file.write_all(&data).unwrap();
    }
    file.seek(SeekFrom::Start(table)).unwrap();
    for block in 0..blocks {
        let entry = (start + block * 2 * MIB) | FULLY_PRESENT;
        file.write_all(&entry.to_le_bytes()).unwrap();
    }
}

/// A diskless VM, plus a differencing disk with real data, made by hand on
/// `base.vhdx`.
fn scratch_with_clone(case: &str, clone: &str) -> (Scratch, PathBuf, PathBuf) {
    let mut scratch = Scratch::new(case);
    scratch.create(&NewVmConfig {
        disk_mode: NewVmDisk::None,
        ..scratch.config(2)
    });
    scratch
        .vms
        .set_checkpoint_config(&scratch.guid, 5, false, None)
        .unwrap();
    let base = scratch.dir.join("base.vhdx");
    let clone = scratch.dir.join(clone);
    // New-VHD refuses to create an .avhdx.
    let made = scratch.dir.join("made.vhdx");
    powershell(&format!(
        "$ErrorActionPreference = 'Stop'; \
         New-VHD '{base}' -SizeBytes 1GB | Out-Null; \
         New-VHD '{made}' -ParentPath '{base}' -Differencing | Out-Null",
        base = base.display(),
        made = made.display(),
    ));
    std::fs::rename(&made, &clone).unwrap();
    fill_vhdx(&clone, 50);
    (scratch, base, clone)
}

impl Scratch {
    fn attach(&self, disk: &Path) {
        self.vms
            .attach_vhd(&self.guid, &disk.to_string_lossy(), None, None)
            .unwrap();
    }

    fn take_snapshot(&self, count: usize) {
        self.vms.take_snapshot(&self.guid).unwrap();
        self.wait("the snapshot", |vm| vm.snapshots.len() == count);
    }

    /// Both kinds of delete are refused, and the message has `parts`.
    fn assert_refused(&self, parts: &[&str]) {
        for delete_vhds in [false, true] {
            let message = match self.vms.destroy_vm(&self.guid, delete_vhds) {
                Ok(()) => panic!("the delete was accepted (delete_vhds={delete_vhds})"),
                Err(error) => format!("{error:#}"),
            };
            for part in parts {
                assert!(message.contains(part), "no {part:?} in {message:?}");
            }
            if delete_vhds {
                println!("refused: {message}");
            }
        }
        assert_eq!(self.vm().state, VmState::Off);
    }

    fn detach_all(&self) {
        for disk in self.vms.get_hard_disks(&self.guid).unwrap() {
            self.vms
                .detach_vhd(&self.guid, Some(&disk.vhd_ref), &disk.drive_ref)
                .unwrap();
        }
    }

    /// Destroys the VM with its disks and returns the errors it reported.
    fn destroy(&self) -> Vec<String> {
        self.vms.destroy_vm(&self.guid, true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.fresh().is_some() {
            assert!(Instant::now() < deadline, "the VM remains");
        }
        // The files are handled right after the job, which can end after the
        // VM leaves the list.
        std::thread::sleep(Duration::from_secs(5));
        self.errors()
    }
}

#[test]
#[ignore = "creates a VM"]
fn destroy_refuses_an_attached_clone() {
    let (scratch, base, clone) = scratch_with_clone("clone", "clone.avhdx");
    let (base_hash, clone_hash) = (sha256(&base), sha256(&clone));
    scratch.attach(&clone);
    scratch.assert_refused(&["clone.avhdx", "base.vhdx"]);
    assert_eq!(sha256(&base), base_hash);

    scratch.detach_all();
    assert_eq!(scratch.destroy(), Vec::<String>::new());
    assert_eq!(sha256(&base), base_hash);
    assert_eq!(sha256(&clone), clone_hash);
}

#[test]
#[ignore = "creates a VM"]
fn destroy_refuses_a_clone_it_cannot_read() {
    let (scratch, base, clone) = scratch_with_clone("unreadable", "clone.avhdx");
    let base_hash = sha256(&base);
    scratch.attach(&clone);
    std::fs::rename(&clone, scratch.dir.join("hidden.avhdx")).unwrap();
    scratch.assert_refused(&["clone.avhdx", "couldn't be determined"]);

    scratch.detach_all();
    assert_eq!(scratch.destroy(), Vec::<String>::new());
    assert_eq!(sha256(&base), base_hash);
}

#[test]
#[ignore = "creates a VM"]
fn destroy_leaves_the_base_of_a_plain_differencing_disk() {
    let (scratch, base, clone) = scratch_with_clone("plain", "clone.vhdx");
    let base_hash = sha256(&base);
    scratch.attach(&clone);
    scratch.take_snapshot(1);
    scratch.take_snapshot(2);
    // Leaves two branches on the clone, which no snapshot holds any more.
    let snapshots = scratch.snapshots();
    scratch
        .vms
        .apply_snapshot(&scratch.guid, &snapshots[0].path)
        .unwrap();
    scratch.wait("the revert", |vm| {
        vm.snapshots
            .iter()
            .any(|s| s.is_current && s.path == snapshots[0].path)
    });
    scratch.delete(&snapshots[0], false, 1);
    assert_eq!(scratch.destroy(), Vec::<String>::new());
    assert!(!clone.exists());
    assert_eq!(sha256(&base), base_hash);
}

#[test]
#[ignore = "creates a VM"]
fn destroy_refuses_a_clone_with_snapshots() {
    let (scratch, base, clone) = scratch_with_clone("snapclone", "clone.avhdx");
    let base_hash = sha256(&base);
    scratch.attach(&clone);
    scratch.take_snapshot(1);
    scratch.take_snapshot(2);
    scratch.assert_refused(&["clone.avhdx' into", "base.vhdx", "won't be usable"]);
    assert_eq!(sha256(&base), base_hash);

    scratch.detach_all();
    assert_eq!(scratch.destroy(), Vec::<String>::new());
    assert_eq!(sha256(&base), base_hash);
}

#[test]
#[ignore = "creates a VM"]
fn destroy_refuses_a_clone_swapped_onto_a_snapshots_disk() {
    let (scratch, base, clone) = scratch_with_clone("swapped", "clone.avhdx");
    scratch.attach(&base);
    scratch.take_snapshot(1);
    let base_hash = sha256(&base);
    scratch.detach_all();
    scratch.attach(&clone);
    scratch.assert_refused(&["clone.avhdx", "base.vhdx"]);

    scratch.detach_all();
    assert_eq!(scratch.destroy(), Vec::<String>::new());
    assert_eq!(sha256(&base), base_hash);
    assert!(clone.exists());
}

impl Scratch {
    /// Deleting this snapshot is refused, and the message.
    fn refused_delete(&self, snapshot: &Snapshot, subtree: bool) -> String {
        let before = self.vm().snapshots.len();
        let message = match self
            .vms
            .delete_snapshot(&self.guid, &snapshot.path, subtree)
        {
            Ok(()) => panic!("the delete was accepted (subtree={subtree})"),
            Err(error) => format!("{error:#}"),
        };
        println!("refused (subtree={subtree}): {message}\n");
        assert_eq!(self.vm().snapshots.len(), before);
        message
    }

    fn delete(&self, snapshot: &Snapshot, subtree: bool, remaining: usize) {
        let started = Instant::now();
        self.vms
            .delete_snapshot(&self.guid, &snapshot.path, subtree)
            .unwrap();
        println!("delete accepted after {:?}", started.elapsed());
        self.wait("the snapshot delete", |vm| vm.snapshots.len() == remaining);
    }

    /// Hyper-V merges after the delete job has ended.
    fn wait_for_merges(&self) {
        powershell(&format!(
            "$quiet = 0; \
             foreach ($attempt in 1..120) {{ \
               if ((Get-VM '{name}').Status -eq 'Operating normally') {{ $quiet++ }} \
               else {{ $quiet = 0 }}; \
               if ($quiet -ge 4) {{ exit 0 }}; \
               Start-Sleep -Milliseconds 500 }}; \
             exit 1",
            name = self.name,
        ));
    }

    /// Snapshots in the order they were taken.
    fn snapshots(&self) -> Vec<Snapshot> {
        let mut snapshots = self.vm().snapshots;
        snapshots.sort_by_key(|snapshot| snapshot.depth);
        snapshots
    }
}

#[test]
#[ignore = "creates a VM"]
fn snapshot_delete_refuses_a_clone_with_snapshots() {
    let (scratch, base, clone) = scratch_with_clone("delclone", "clone.avhdx");
    let base_hash = sha256(&base);
    scratch.attach(&clone);
    scratch.take_snapshot(1);
    scratch.take_snapshot(2);
    let snapshots = scratch.snapshots();
    let (oldest, newest) = (&snapshots[0], &snapshots[1]);

    for (snapshot, subtree) in [
        (newest, false),
        (oldest, false),
        (newest, true),
        (oldest, true),
    ] {
        let message = scratch.refused_delete(snapshot, subtree);
        for part in [
            "clone.avhdx' into",
            "base.vhdx",
            "turn off",
            "is not enough",
        ] {
            assert!(message.contains(part), "no {part:?} in {message:?}");
        }
        assert!(message.contains(&format!("'{}' with its subtree", oldest.element_name)));
    }
    scratch.wait_for_merges();
    assert_eq!(sha256(&base), base_hash);

    scratch.detach_all();
    for (snapshot, subtree) in [(newest, false), (oldest, false), (newest, true)] {
        let message = scratch.refused_delete(snapshot, subtree);
        assert!(!message.contains("detach"), "{message:?}");
    }
    scratch.delete(oldest, true, 0);
    scratch.wait_for_merges();
    assert_eq!(sha256(&base), base_hash);
    assert!(!clone.exists());
    scratch.assert_no_errors();
}

#[test]
#[ignore = "creates a VM"]
fn snapshot_delete_refuses_a_clone_no_snapshot_holds() {
    // Another VM's snapshot disk, copied by hand, has a name Hyper-V chose.
    const CLONE: &str = "base_0A1B2C3D-1111-4222-8333-0123456789AB.avhdx";
    let (scratch, base, clone) = scratch_with_clone("dellate", CLONE);
    let (base_hash, clone_hash) = (sha256(&base), sha256(&clone));
    let own = scratch.dir.join("own.vhdx");
    scratch
        .vms
        .create_and_attach_vhd(&scratch.guid, &own.to_string_lossy(), GIB, true, None, None)
        .unwrap();
    scratch.take_snapshot(1);
    scratch.attach(&clone);
    let snapshot = &scratch.snapshots()[0];

    for subtree in [false, true] {
        let message = scratch.refused_delete(snapshot, subtree);
        for part in [CLONE, "base.vhdx', which", "detach", "Remove-VMSnapshot"] {
            assert!(message.contains(part), "no {part:?} in {message:?}");
        }
    }
    let hidden = scratch.dir.join("hidden.avhdx");
    std::fs::rename(&clone, &hidden).unwrap();
    let message = scratch.refused_delete(snapshot, false);
    assert!(message.contains("couldn't be determined"), "{message:?}");
    std::fs::rename(&hidden, &clone).unwrap();
    scratch.wait_for_merges();
    assert_eq!(sha256(&base), base_hash);

    let disks = scratch.vms.get_hard_disks(&scratch.guid).unwrap();
    let attached = disks
        .iter()
        .find(|disk| disk.path.ends_with(CLONE))
        .unwrap();
    scratch
        .vms
        .detach_vhd(&scratch.guid, Some(&attached.vhd_ref), &attached.drive_ref)
        .unwrap();
    scratch.delete(snapshot, false, 0);
    scratch.wait_for_merges();
    assert_eq!(sha256(&base), base_hash);
    assert_eq!(sha256(&clone), clone_hash);
    scratch.assert_no_errors();
}

/// The disk is a plain linked clone, so its own file takes the merges and the
/// base must not change.
#[test]
#[ignore = "creates a VM"]
fn snapshot_delete_merges_the_vms_own_disks() {
    let (scratch, base, clone) = scratch_with_clone("delown", "clone.vhdx");
    let base_hash = sha256(&base);
    scratch.attach(&clone);
    scratch.take_snapshot(1);
    let top = scratch.vms.get_hard_disks(&scratch.guid).unwrap();
    fill_vhdx(Path::new(&top[0].path), 400);
    scratch.take_snapshot(2);
    scratch.take_snapshot(3);

    // The first merge is still running when the second delete is requested.
    let snapshots = scratch.snapshots();
    let size = std::fs::metadata(&clone).unwrap().len();
    scratch
        .vms
        .delete_snapshot(&scratch.guid, &snapshots[0].path, false)
        .unwrap();
    scratch.delete(&snapshots[1], false, 1);
    scratch.wait_for_merges();
    assert!(std::fs::metadata(&clone).unwrap().len() > size + 256 * (1 << 20));

    // Two branches on a file that no snapshot holds once their root is gone.
    scratch.take_snapshot(2);
    let snapshots = scratch.snapshots();
    scratch
        .vms
        .apply_snapshot(&scratch.guid, &snapshots[0].path)
        .unwrap();
    scratch.wait("the revert", |vm| {
        vm.snapshots
            .iter()
            .any(|s| s.is_current && s.path == snapshots[0].path)
    });
    scratch.delete(&snapshots[0], false, 1);
    scratch.wait_for_merges();
    scratch
        .vms
        .apply_snapshot(&scratch.guid, &snapshots[1].path)
        .unwrap();
    scratch.wait("the other revert", |vm| {
        vm.snapshots.iter().all(|s| s.is_current)
    });
    scratch.delete(&snapshots[1], false, 0);
    scratch.wait_for_merges();
    assert_eq!(
        scratch.vms.get_hard_disks(&scratch.guid).unwrap()[0].path,
        clone.to_string_lossy()
    );
    assert_eq!(sha256(&base), base_hash);
    scratch.assert_no_errors();
}

#[test]
#[ignore = "creates and starts a VM"]
fn destroy_deletes_vhds_only_after_success() {
    let mut scratch = Scratch::new("destroy");
    scratch.create(&scratch.config(2));
    let (vms, guid) = (&scratch.vms, scratch.guid.as_str());
    let first = scratch.dir.join("disk.vhdx");
    let second = scratch.dir.join("second & last.vhdx");
    vms.create_and_attach_vhd(guid, &second.to_string_lossy(), GIB, true, None, None)
        .unwrap();
    vms.set_checkpoint_config(guid, 5, false, None).unwrap();
    vms.take_snapshot(guid).unwrap();
    scratch.wait("the first snapshot", |vm| vm.snapshots.len() == 1);
    vms.take_snapshot(guid).unwrap();
    scratch.wait("the second snapshot", |vm| vm.snapshots.len() == 2);

    scratch.change_state(VmStateChange::Enabled, VmState::Running);
    let refused = vms.destroy_vm(guid, true);
    println!("destroy while running: {refused:?}");
    if refused.is_ok() {
        scratch.wait("the refused destroy", |vm| vm.is_running());
        assert_eq!(scratch.errors().len(), 1);
    }
    assert!(first.exists() && second.exists());

    scratch.change_state(VmStateChange::Disabled, VmState::Off);
    vms.destroy_vm(guid, true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let remaining = (scratch.fresh().is_some(), first.exists(), second.exists());
        if remaining == (false, false, false) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "(VM, first disk, second disk) remain: {remaining:?}, errors {:?}, files {:?}",
            scratch.errors(),
            std::fs::read_dir(&scratch.dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    scratch.assert_no_errors();
}
