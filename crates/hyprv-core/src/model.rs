//! Plain data describing a Hyper-V VM. No COM types, so it crosses threads freely.

use std::time::SystemTime;

/// Samples kept per VM for the flyout charts: one minute at one per second.
pub const HISTORY_DEPTH: usize = 60;

/// `Msvm_ComputerSystem.EnabledState`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VmState {
    #[default]
    Unknown,
    Other,
    Running,
    Off,
    Stopping,
    Saved,
    Paused,
    Starting,
    Reset,
    Saving,
    Pausing,
    Resuming,
    FastSaved,
    FastSaving,
    Hibernated,
}

impl From<u16> for VmState {
    fn from(raw: u16) -> Self {
        match raw {
            1 => Self::Other,
            2 => Self::Running,
            3 => Self::Off,
            4 => Self::Stopping,
            6 => Self::Saved,
            9 => Self::Paused,
            10 => Self::Starting,
            11 => Self::Reset,
            32773 => Self::Saving,
            32776 => Self::Pausing,
            32777 => Self::Resuming,
            32779 => Self::FastSaved,
            32780 => Self::FastSaving,
            32781 => Self::Hibernated,
            _ => Self::Unknown,
        }
    }
}

/// Target states for `Msvm_ComputerSystem::RequestStateChange`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum VmStateChange {
    /// Start, or resume from Saved or Paused.
    Enabled = 2,
    /// Turn off without involving the guest.
    Disabled = 3,
    /// Save to disk.
    Offline = 6,
    /// Pause in memory.
    Quiesce = 9,
    /// Restart through the guest.
    Reboot = 10,
    /// Hard reset.
    Reset = 11,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiskKind {
    Hdd,
    Dvd,
    #[default]
    Other,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VirtualDisk {
    pub kind: DiskKind,
    pub path: String,
    /// Size of the file on the host, not the virtual capacity.
    pub file_size_bytes: u64,
}

/// `Msvm_EthernetSwitchPortVlanSettingData`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VlanConfig {
    /// 0 untagged, 1 access, 2 trunk, 3 private.
    pub mode: u16,
    pub access_vlan_id: u16,
    pub native_vlan_id: u16,
    pub trunk_vlan_list: Vec<u16>,
    pub primary_vlan_id: u16,
    pub secondary_vlan_id: u16,
    /// 1 isolated, 2 community, 3 promiscuous.
    pub pvlan_mode: u8,
    pub secondary_vlan_list: Vec<u16>,
}

/// `Msvm_EthernetSwitchPortSecuritySettingData`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NicAdvancedFeatures {
    pub mac_spoofing: bool,
    pub dhcp_guard: bool,
    pub router_guard: bool,
    pub nic_teaming: bool,
    /// 0 none, 1 destination, 2 source.
    pub port_mirroring: u8,
    pub ieee_priority_tag: bool,
}

/// `Msvm_EthernetSwitchPortOffloadSettingData`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NicOffloadFeatures {
    pub vmq: bool,
    pub sriov: bool,
    pub ipsec_offload: bool,
    pub ipsec_offload_max_sa: u32,
}

impl Default for NicOffloadFeatures {
    fn default() -> Self {
        Self {
            vmq: false,
            sriov: false,
            ipsec_offload: false,
            ipsec_offload_max_sa: 512,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NetworkAdapter {
    /// Second GUID in the port's `InstanceID`; addresses every per-NIC edit.
    pub nic_guid: String,
    pub name: String,
    /// Twelve hex digits, no separators.
    pub mac_address: String,
    pub dynamic_mac: bool,
    /// Empty when disconnected.
    pub switch_name: String,
    pub vlan: VlanConfig,
    pub advanced: NicAdvancedFeatures,
    pub offload: NicOffloadFeatures,
    pub cluster_monitored: bool,
    /// Bits per second; 0 means unlimited.
    pub bandwidth_max_bps: u64,
    /// Bits per second; 0 means no reservation.
    pub bandwidth_min_bps: u64,
    pub device_naming: bool,
    pub ipv4: Vec<String>,
    pub ipv6: Vec<String>,
    pub connected: bool,
}

impl Default for NetworkAdapter {
    fn default() -> Self {
        Self {
            nic_guid: String::new(),
            name: String::new(),
            mac_address: String::new(),
            dynamic_mac: false,
            switch_name: String::new(),
            vlan: VlanConfig::default(),
            advanced: NicAdvancedFeatures::default(),
            offload: NicOffloadFeatures::default(),
            cluster_monitored: true,
            bandwidth_max_bps: 0,
            bandwidth_min_bps: 0,
            device_naming: false,
            ipv4: Vec::new(),
            ipv6: Vec::new(),
            connected: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// WMI `__PATH` of the snapshot's `Msvm_VirtualSystemSettingData`.
    pub path: String,
    /// Holds the snapshot's own GUID, not the VM's.
    pub instance_id: String,
    /// Empty for a root snapshot.
    pub parent_instance_id: String,
    pub element_name: String,
    pub depth: usize,
    pub creation_time: Option<SystemTime>,
    /// The VM's live state descends from this snapshot.
    pub is_current: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VirtualMachine {
    pub guid: String,
    pub element_name: String,
    pub state: VmState,
    /// Set when the user requests a change, until Hyper-V reports it.
    pub pending_state_change: bool,
    /// Label of an in-flight snapshot operation, such as "Taking snapshot…".
    pub pending_job_label: String,
    /// Hyper-V's own job text, such as "Saving Virtual Machine (35%)".
    pub status_text: String,
    pub enhanced_session_available: bool,

    pub num_processors: u16,
    pub memory_assigned_mb: u64,
    pub memory_demand_mb: u64,
    /// Demand as a percentage of assigned memory; 0 when not reported.
    pub memory_pressure_pct: u32,
    pub processor_load_pct: u16,
    pub uptime_ms: u64,
    pub creation_time: Option<SystemTime>,
    pub guest_os: String,
    pub config_version: String,
    /// 1 or 2; 0 until reported.
    pub generation: u8,
    pub notes: String,
    /// 2 OK, 6 error, 12 no contact, 13 lost communication, 0 not running.
    pub heartbeat_state: u16,
    /// Graceful shutdown is possible only while this is set.
    pub shutdown_service_available: bool,

    /// Oldest first, at most [`HISTORY_DEPTH`]; cleared when the VM stops.
    pub cpu_history_pct: Vec<u16>,
    pub memory_history_mb: Vec<u32>,

    /// Preorder: each root followed by its descendants.
    pub snapshots: Vec<Snapshot>,

    pub secure_boot_enabled: Option<bool>,
    pub secure_boot_template_id: String,
    /// 2 nothing, 3 start if it was running, 4 always; 0 unknown.
    pub auto_start_action: u16,
    /// 2 turn off, 3 save, 4 shut down; 0 unknown.
    pub auto_stop_action: u16,
    pub auto_start_delay_seconds: u32,
    pub tpm_enabled: Option<bool>,
    pub encrypt_state_enabled: Option<bool>,
    pub config_data_root: String,
    pub snapshot_data_root: String,
    pub swap_file_data_root: String,
    /// 2 disabled, 3 production, 4 production only, 5 standard; 0 unknown.
    pub user_snapshot_type: u16,
    pub automatic_checkpoints_enabled: bool,
    pub bios_guid: String,

    pub mem_startup_mb: u64,
    pub dynamic_memory_enabled: bool,
    pub mem_min_mb: u64,
    pub mem_max_mb: u64,

    pub guest_ipv4: Vec<String>,
    pub guest_ipv6: Vec<String>,
    pub network_adapters: Vec<NetworkAdapter>,
    pub disks: Vec<VirtualDisk>,

    pub kvp_os_name: String,
    pub kvp_os_version: String,
    pub kvp_os_build_number: String,
    pub kvp_fqdn: String,
    pub kvp_integration_services_version: String,
}

impl VirtualMachine {
    pub fn is_running(&self) -> bool {
        self.state == VmState::Running
    }

    pub fn is_paused(&self) -> bool {
        self.state == VmState::Paused
    }

    pub fn is_saved(&self) -> bool {
        self.state == VmState::Saved
    }

    pub fn is_off(&self) -> bool {
        self.state == VmState::Off
    }

    pub fn is_transitioning(&self) -> bool {
        matches!(
            self.state,
            VmState::Stopping
                | VmState::Starting
                | VmState::Reset
                | VmState::Saving
                | VmState::Pausing
                | VmState::Resuming
                | VmState::FastSaving
        )
    }

    /// Empty while transitioning; `status_text` describes the job then.
    pub fn stable_status_label(&self) -> &'static str {
        match self.state {
            VmState::Running => "Running",
            VmState::Off => "Off",
            VmState::Paused => "Paused",
            VmState::Saved => "Saved",
            VmState::Hibernated => "Hibernated",
            _ => "",
        }
    }
}
