//! Device edits against real Hyper-V, each on a throwaway VM that stays off
//! unless the case is about a running one.
//!
//! `cargo test -p hyprv-core --test devices -- --ignored`
//!
//! Not covered: attaching a physical disk needs elevation and an offline host
//! disk, and a private VLAN needs an external switch.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use hyprv_core::model::{NetworkAdapter, NicAdvancedFeatures, NicOffloadFeatures, VlanConfig};
use hyprv_core::vm::{DvdDrive, HardDisk, StorageController, VmManager};

const MB: u64 = 1024 * 1024;

fn powershell(script: &str) -> Result<String, String> {
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("$ErrorActionPreference='Stop'; {script}"))
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

static MANAGER: LazyLock<Arc<VmManager>> = LazyLock::new(|| {
    hyprv_core::wmi::init().unwrap();
    VmManager::start()
});

struct TestVm {
    name: String,
    guid: String,
    dir: PathBuf,
}

impl TestVm {
    fn new(case: &str, generation: u8) -> Self {
        let name = format!("hyprv-port-dev-{case}-{}", std::process::id());
        let dir = std::env::temp_dir().join(&name);
        fs::create_dir_all(&dir).unwrap();
        // Owned before New-VM runs, so a failure in between still cleans up.
        let mut vm = Self {
            guid: String::new(),
            name,
            dir,
        };
        vm.guid = powershell(&format!(
            "(New-VM -Name '{}' -Generation {generation} -MemoryStartupBytes 64MB -NoVHD \
             -Path '{}').Id.Guid.ToUpper()",
            vm.name,
            vm.dir.display()
        ))
        .unwrap();
        assert_eq!(vm.guid.len(), 36, "{}", vm.guid);
        vm
    }

    fn file(&self, name: &str) -> String {
        self.dir.join(name).display().to_string()
    }

    /// An empty ISO 9660 image: a volume descriptor and the terminator.
    fn iso(&self, name: &str) -> String {
        let mut image = vec![0u8; 32 * 2048];
        for (sector, kind) in [(16, 1u8), (17, 255)] {
            let at = sector * 2048;
            image[at] = kind;
            image[at + 1..at + 6].copy_from_slice(b"CD001");
            image[at + 6] = 1;
        }
        let path = self.file(name);
        fs::write(&path, image).unwrap();
        path
    }

    fn controllers(&self) -> Vec<StorageController> {
        MANAGER.get_storage_controllers(&self.guid).unwrap()
    }

    fn dvds(&self) -> Vec<DvdDrive> {
        MANAGER.get_dvd_drives(&self.guid).unwrap()
    }

    fn disks(&self) -> Vec<HardDisk> {
        MANAGER.get_hard_disks(&self.guid).unwrap()
    }

    fn labels(&self) -> Vec<String> {
        self.controllers().into_iter().map(|c| c.label).collect()
    }

    /// Adapters as the VM list reports them, a separate path from the edits.
    fn nics(&self) -> Vec<NetworkAdapter> {
        assert!(MANAGER.kick_poll_and_wait(Duration::from_secs(30)));
        let vm = MANAGER.by_guid(&self.guid).unwrap();
        vm.network_adapters
    }

    fn nic(&self, guid: &str) -> NetworkAdapter {
        self.nics()
            .into_iter()
            .find(|n| n.nic_guid == guid)
            .unwrap()
    }
}

impl Drop for TestVm {
    fn drop(&mut self) {
        let removed = powershell(&format!(
            "Get-VM | Where-Object Name -eq '{}' | Remove-VM -Force",
            self.name
        ));
        if let Err(e) = removed {
            eprintln!("{} was not removed: {e}", self.name);
        }
        if let Err(e) = fs::remove_dir_all(&self.dir) {
            eprintln!("{} was not removed: {e}", self.dir.display());
        }
    }
}

#[test]
#[ignore = "creates a VM"]
fn scsi_controllers_gen2() {
    let vm = TestVm::new("scsi2", 2);
    assert_eq!(vm.labels(), ["SCSI Controller 0"]);
    for _ in 0..3 {
        MANAGER.add_scsi_controller(&vm.guid).unwrap();
    }
    let before = vm.controllers();
    assert_eq!(vm.labels().last().unwrap(), "SCSI Controller 3");
    assert!(
        before
            .iter()
            .all(|c| c.max_slots == 64 && c.used_slots.is_empty())
    );
    assert!(
        MANAGER.add_scsi_controller(&vm.guid).is_err(),
        "a fifth controller"
    );

    // A drive on the last controller must follow it to its new number.
    let last = &before[3].controller_ref;
    MANAGER
        .add_dvd_drive(&vm.guid, Some(last), Some(5))
        .unwrap();
    assert_eq!(vm.dvds()[0].controller, "SCSI Controller 3");

    MANAGER
        .remove_scsi_controller(&vm.guid, &before[1].controller_ref)
        .unwrap();
    let after = vm.controllers();
    assert_eq!(
        after.iter().map(|c| &c.controller_ref).collect::<Vec<_>>(),
        [0, 2, 3].map(|i| &before[i].controller_ref)
    );
    assert_eq!(
        after.iter().map(|c| c.number).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert_eq!(after[2].used_slots, [5]);
    assert_eq!(vm.dvds()[0].controller, "SCSI Controller 2");
    assert_eq!(vm.dvds()[0].slot, 5);
}

#[test]
#[ignore = "creates a VM"]
fn controllers_gen1() {
    let vm = TestVm::new("ctrl1", 1);
    let controllers = vm.controllers();
    assert_eq!(
        vm.labels(),
        ["IDE Controller 0", "IDE Controller 1", "SCSI Controller 0"]
    );
    assert_eq!(
        controllers.iter().map(|c| c.max_slots).collect::<Vec<_>>(),
        [2, 2, 64]
    );
    MANAGER.add_scsi_controller(&vm.guid).unwrap();
    assert_eq!(vm.labels().last().unwrap(), "SCSI Controller 1");

    // SCSI is preferred on either generation; without it, IDE is used.
    for controller in vm.controllers().iter().filter(|c| c.is_scsi) {
        MANAGER
            .remove_scsi_controller(&vm.guid, &controller.controller_ref)
            .unwrap();
    }
    assert_eq!(vm.labels(), ["IDE Controller 0", "IDE Controller 1"]);
    let disk = vm.file("ide.vhdx");
    MANAGER
        .create_and_attach_vhd(&vm.guid, &disk, 64 * MB, true, None, None)
        .unwrap();
    assert!(vm.disks()[0].controller.starts_with("IDE Controller"));
}

fn dvd(vm: &TestVm, controller: Option<&str>, slot: Option<u32>) {
    let existing = vm.dvds();
    MANAGER.add_dvd_drive(&vm.guid, controller, slot).unwrap();
    let added = |vm: &TestVm| {
        vm.dvds()
            .into_iter()
            .find(|d| existing.iter().all(|e| e.drive_ref != d.drive_ref))
    };
    let drive = added(vm).unwrap();
    assert_eq!(
        (drive.media_ref.as_str(), drive.media_path.as_str()),
        ("", "")
    );
    assert_eq!(drive.slot, slot.unwrap_or(0));
    assert!(!drive.controller.is_empty());

    let set = |media: &str, iso: &str| {
        MANAGER
            .set_dvd_media(&vm.guid, &drive.drive_ref, Some(media), Some(iso))
            .unwrap();
        added(vm).unwrap()
    };
    let (a, b) = (vm.iso("a.iso"), vm.iso("b.iso"));
    let mounted = set("", &a);
    assert_eq!(mounted.media_path, a);
    let changed = set(&mounted.media_ref, &b);
    assert_eq!(changed.media_path, b);
    let ejected = set(&changed.media_ref, "");
    assert_eq!(
        (ejected.media_ref.as_str(), ejected.media_path.as_str()),
        ("", "")
    );
    assert_eq!(set("", ""), ejected);

    let mounted = set("", &a);
    MANAGER
        .remove_dvd_drive(&vm.guid, &mounted.drive_ref, Some(&mounted.media_ref))
        .unwrap();
    assert_eq!(vm.dvds(), existing);

    let missing = vm.file("missing.iso");
    MANAGER.add_dvd_drive(&vm.guid, controller, slot).unwrap();
    let drive = added(vm).unwrap();
    assert!(
        MANAGER
            .set_dvd_media(&vm.guid, &drive.drive_ref, None, Some(&missing))
            .is_err()
    );
    MANAGER
        .remove_dvd_drive(&vm.guid, &drive.drive_ref, None)
        .unwrap();
    assert_eq!(vm.dvds(), existing);
}

#[test]
#[ignore = "creates a VM"]
fn dvd_gen2() {
    dvd(&TestVm::new("dvd2", 2), None, None);
}

#[test]
#[ignore = "creates a VM"]
fn dvd_gen1() {
    let vm = TestVm::new("dvd1", 1);
    let ide = vm.controllers().remove(0);
    dvd(&vm, Some(&ide.controller_ref), Some(1));
}

fn disks(vm: &TestVm, controller: &StorageController) {
    let on = Some(controller.controller_ref.as_str());
    let first = vm.file("first.vhdx");
    MANAGER
        .create_and_attach_vhd(&vm.guid, &first, 64 * MB, true, on, Some(1))
        .unwrap();
    let disk = vm.disks().remove(0);
    assert_eq!(disk.path, first);
    assert_eq!(
        (disk.controller.as_str(), disk.slot),
        (controller.label.as_str(), 1)
    );
    assert!(disk.file_size_bytes > 0 && disk.file_size_bytes < 64 * MB);
    assert!(!disk.is_passthrough);

    // A taken slot is refused, and the drive in it survives.
    let refused = MANAGER.attach_vhd(&vm.guid, &first, on, Some(1));
    assert!(refused.unwrap_err().to_string().contains("in use"));
    assert_eq!(vm.disks(), std::slice::from_ref(&disk));
    let beyond = Some(controller.max_slots);
    assert!(MANAGER.attach_vhd(&vm.guid, &first, on, beyond).is_err());

    // A disk that cannot be attached leaves no empty drive behind.
    let missing = vm.file("missing.vhdx");
    let error = MANAGER
        .attach_vhd(&vm.guid, &missing, on, None)
        .unwrap_err();
    println!("attaching a missing file: {error:#}");
    let used = |vm: &TestVm| {
        vm.controllers()
            .into_iter()
            .find(|c| c.controller_ref == controller.controller_ref)
            .unwrap()
            .used_slots
    };
    assert_eq!(used(vm), [1]);

    MANAGER
        .set_disk_qos(&vm.guid, &disk.vhd_ref, 100, 2000)
        .unwrap();
    let limited = vm.disks().remove(0);
    assert_eq!((limited.iops_min, limited.iops_max), (100, 2000));
    MANAGER.set_disk_qos(&vm.guid, &disk.vhd_ref, 0, 0).unwrap();
    assert_eq!(vm.disks(), std::slice::from_ref(&disk));

    MANAGER
        .detach_vhd(&vm.guid, Some(&disk.vhd_ref), &disk.drive_ref)
        .unwrap();
    assert_eq!(vm.disks(), []);
    assert!(used(vm).is_empty());
    assert!(fs::exists(&first).unwrap());

    // Reattaching the same file takes the lowest free slot.
    MANAGER.attach_vhd(&vm.guid, &first, on, None).unwrap();
    assert_eq!(
        (vm.disks()[0].path.as_str(), vm.disks()[0].slot),
        (first.as_str(), 0)
    );

    let fixed = vm.file("fixed.vhdx");
    MANAGER
        .create_and_attach_vhd(&vm.guid, &fixed, 16 * MB, false, on, None)
        .unwrap();
    let fixed = vm.disks().into_iter().find(|d| d.path == fixed).unwrap();
    assert_eq!(fixed.slot, 1);
    assert!(fixed.file_size_bytes >= 16 * MB);
}

#[test]
#[ignore = "creates a VM"]
fn disks_gen2() {
    let vm = TestVm::new("disk2", 2);
    disks(&vm, &vm.controllers()[0]);
}

#[test]
#[ignore = "creates a VM"]
fn disks_gen1() {
    let vm = TestVm::new("disk1", 1);
    disks(&vm, &vm.controllers()[0]);
}

/// SCSI drives come and go while a VM runs; IDE ones do not.
fn hot_drives(vm: &TestVm) {
    let controllers = vm.controllers();
    let scsi = match controllers.iter().find(|c| c.label.starts_with("SCSI")) {
        Some(c) => c.controller_ref.clone(),
        None => {
            MANAGER.add_scsi_controller(&vm.guid).unwrap();
            let added = vm.controllers();
            let scsi = added.iter().find(|c| c.label.starts_with("SCSI"));
            scsi.unwrap().controller_ref.clone()
        }
    };
    powershell(&format!("Start-VM -Name '{}'", vm.name)).unwrap();

    dvd(vm, Some(&scsi), None);

    let path = vm.file("hot.vhdx");
    MANAGER
        .create_and_attach_vhd(&vm.guid, &path, 64 * MB, true, Some(&scsi), None)
        .unwrap();
    let disk = vm.disks().remove(0);
    assert_eq!(disk.path, path);
    MANAGER
        .set_disk_qos(&vm.guid, &disk.vhd_ref, 100, 2000)
        .unwrap();
    let limited = vm.disks().remove(0);
    assert_eq!((limited.iops_min, limited.iops_max), (100, 2000));
    MANAGER
        .detach_vhd(&vm.guid, Some(&disk.vhd_ref), &disk.drive_ref)
        .unwrap();
    assert_eq!(vm.disks(), []);

    if let Some(ide) = controllers.iter().find(|c| c.label.starts_with("IDE")) {
        let error = MANAGER
            .attach_vhd(&vm.guid, &path, Some(&ide.controller_ref), None)
            .unwrap_err();
        println!("attaching to IDE while running: {error:#}");
        assert_eq!(vm.disks(), []);
    }
    let state = powershell(&format!("(Get-VM -Name '{}').State", vm.name));
    assert_eq!(state.unwrap(), "Running");
    powershell(&format!("Stop-VM -Name '{}' -TurnOff -Force", vm.name)).unwrap();
}

#[test]
#[ignore = "creates a VM"]
fn hot_drives_gen2() {
    hot_drives(&TestVm::new("hot2", 2));
}

#[test]
#[ignore = "creates a VM"]
fn hot_drives_gen1() {
    hot_drives(&TestVm::new("hot1", 1));
}

fn serial_ports(vm: &TestVm) {
    let ports = || MANAGER.get_serial_ports(&vm.guid).unwrap();
    let before = ports();
    assert_eq!(
        before.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["COM 1", "COM 2"]
    );
    assert!(before.iter().all(|p| p.path.is_empty()));

    let pipe = format!(r"\\.\pipe\{}", vm.name);
    let com2 = &before[1].port_ref;
    MANAGER
        .set_serial_port_connection(&vm.guid, com2, Some(&pipe))
        .unwrap();
    let connected = ports();
    assert_eq!(connected[0], before[0]);
    assert_eq!(connected[1].path, pipe);

    MANAGER
        .set_serial_port_connection(&vm.guid, com2, None)
        .unwrap();
    assert_eq!(ports(), before);
}

#[test]
#[ignore = "creates a VM"]
fn serial_ports_gen2() {
    serial_ports(&TestVm::new("com2", 2));
}

#[test]
#[ignore = "creates a VM"]
fn serial_ports_gen1() {
    serial_ports(&TestVm::new("com1", 1));
}

#[test]
#[ignore = "reads the host"]
fn physical_disks() {
    for disk in MANAGER.get_available_physical_disks().unwrap() {
        assert!(!disk.device_path.is_empty() && !disk.label.is_empty());
    }
}

/// Adds an adapter and returns its GUID.
fn add_nic(vm: &TestVm, switch: Option<&str>) -> String {
    let before = vm.nics();
    MANAGER.add_network_adapter(&vm.guid, switch).unwrap();
    let added = vm
        .nics()
        .into_iter()
        .find(|n| before.iter().all(|b| b.nic_guid != n.nic_guid))
        .unwrap();
    assert_eq!(added.name, "Network Adapter");
    assert!(added.dynamic_mac);
    added.nic_guid
}

fn adapters(vm: &TestVm) {
    let existing = vm.nics();
    let switches = MANAGER.get_virtual_switches().unwrap();
    let switch = switches
        .first()
        .expect("the host has no virtual switch")
        .as_str();

    let loose = add_nic(vm, None);
    assert!(!vm.nic(&loose).connected);
    assert_eq!(vm.nic(&loose).switch_name, "");
    let wired = add_nic(vm, Some(switch));
    assert!(vm.nic(&wired).connected);
    assert_eq!(vm.nic(&wired).switch_name, switch);

    let connect = |to| MANAGER.set_network_adapter_switch(&vm.guid, &loose, to);
    connect(Some(switch)).unwrap();
    assert!(vm.nic(&loose).connected);
    assert_eq!(vm.nic(&loose).switch_name, switch);
    assert!(connect(Some("hyprv-port-no-such-switch")).is_err());
    connect(None).unwrap();
    assert!(!vm.nic(&loose).connected);
    assert_eq!(vm.nic(&loose).switch_name, "");

    // A bad switch name fails before anything is added.
    let count = vm.nics().len();
    let unknown = Some("hyprv-port-no-such-switch");
    assert!(MANAGER.add_network_adapter(&vm.guid, unknown).is_err());
    assert_eq!(vm.nics().len(), count);

    for nic in [&loose, &wired] {
        MANAGER.remove_network_adapter(&vm.guid, nic).unwrap();
    }
    let left: Vec<_> = vm.nics().into_iter().map(|n| n.nic_guid).collect();
    let expected: Vec<_> = existing.into_iter().map(|n| n.nic_guid).collect();
    assert_eq!(left, expected);
    assert!(MANAGER.remove_network_adapter(&vm.guid, &loose).is_err());
}

#[test]
#[ignore = "creates a VM"]
fn adapters_gen2() {
    adapters(&TestVm::new("nic2", 2));
}

#[test]
#[ignore = "creates a VM"]
fn adapters_gen1() {
    adapters(&TestVm::new("nic1", 1));
}

#[test]
#[ignore = "creates a VM"]
fn adapter_port_settings() {
    let vm = TestVm::new("port", 2);
    let nic = add_nic(&vm, None);
    let mac = |dynamic, address| MANAGER.set_network_adapter_mac(&vm.guid, &nic, dynamic, address);

    mac(false, "00155DABCDEF").unwrap();
    let fixed = vm.nic(&nic);
    assert!(!fixed.dynamic_mac);
    assert_eq!(fixed.mac_address, "00155DABCDEF");
    assert!(mac(false, "00-15-5D-AB-CD-EF").is_err());
    mac(true, "").unwrap();
    let dynamic = vm.nic(&nic);
    assert!(dynamic.dynamic_mac);
    assert_ne!(dynamic.mac_address, "00155DABCDEF");

    for on in [false, true] {
        MANAGER
            .set_network_adapter_protected_network(&vm.guid, &nic, on)
            .unwrap();
        MANAGER
            .set_network_adapter_device_naming(&vm.guid, &nic, on)
            .unwrap();
        let read = vm.nic(&nic);
        assert_eq!((read.cluster_monitored, read.device_naming), (on, on));
    }
}

#[test]
#[ignore = "creates a VM"]
fn adapter_vlan() {
    let vm = TestVm::new("vlan", 2);
    let switches = MANAGER.get_virtual_switches().unwrap();
    let nic = add_nic(&vm, switches.first().map(String::as_str));
    let access = VlanConfig {
        mode: 1,
        access_vlan_id: 42,
        ..Default::default()
    };
    let trunk = VlanConfig {
        mode: 2,
        native_vlan_id: 7,
        trunk_vlan_list: vec![10, 20, 21, 4094],
        ..Default::default()
    };
    let narrower = VlanConfig {
        trunk_vlan_list: vec![20],
        ..trunk.clone()
    };
    let untagged = VlanConfig::default();
    // Adds, switches mode both ways, removes, and starts again from a trunk.
    for config in [
        &untagged, &access, &trunk, &narrower, &access, &untagged, &untagged, &trunk,
    ] {
        MANAGER
            .set_network_adapter_vlan(&vm.guid, &nic, config)
            .unwrap();
        assert_eq!(vm.nic(&nic).vlan, *config);
    }
}

#[test]
#[ignore = "creates a VM"]
fn adapter_features() {
    let vm = TestVm::new("feat", 2);
    let nic = add_nic(&vm, None);

    let all = NicAdvancedFeatures {
        mac_spoofing: true,
        dhcp_guard: true,
        router_guard: true,
        nic_teaming: true,
        port_mirroring: 2,
        ieee_priority_tag: true,
    };
    let some = NicAdvancedFeatures {
        dhcp_guard: true,
        port_mirroring: 1,
        ..Default::default()
    };
    for features in [all, some, NicAdvancedFeatures::default()] {
        MANAGER
            .set_network_adapter_advanced(&vm.guid, &nic, &features)
            .unwrap();
        assert_eq!(vm.nic(&nic).advanced, features);
    }

    for (max, min) in [(100_000_000, 10_000_000), (50_000_000, 0), (0, 0)] {
        MANAGER
            .set_network_adapter_bandwidth(&vm.guid, &nic, max, min)
            .unwrap();
        let read = vm.nic(&nic);
        assert_eq!((read.bandwidth_max_bps, read.bandwidth_min_bps), (max, min));
    }

    let on = NicOffloadFeatures {
        vmq: true,
        sriov: true,
        ipsec_offload: true,
        ipsec_offload_max_sa: 256,
    };
    for features in [on, NicOffloadFeatures::default()] {
        MANAGER
            .set_network_adapter_offload(&vm.guid, &nic, &features)
            .unwrap();
        assert_eq!(vm.nic(&nic).offload, features);
    }
}
