//! The poll thread: reads every VM once a second and publishes the result.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use windows::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, PSID, SECURITY_MAX_SID_SIZE,
    WinBuiltinAdministratorsSid, WinBuiltinHyperVAdminsSid,
};
use windows::core::BOOL;

use super::{Cache, ConnectStatus, MIN_PENDING, PollSignal, VmManager, lock};
use crate::model::{
    DiskKind, HISTORY_DEPTH, NetworkAdapter, NicAdvancedFeatures, NicOffloadFeatures, Snapshot,
    VirtualDisk, VirtualMachine, VlanConfig, VmState,
};
use crate::wmi::{FromVariant, Object, Scope, Subscription, is_transient};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Configuration rarely changes, so an idle poll reads it only this often.
const CONFIG_INTERVAL: Duration = Duration::from_secs(5);
/// How long to keep a VM as it was while answers about it are doubtful.
const DOUBT_LIMIT: Duration = Duration::from_secs(10);
/// A VM created or deleted between two queries is settled by the next poll, so
/// a new doubt brings that poll forward.
const DOUBT_RETRY: Duration = Duration::from_millis(250);
const EVENT_BURST: Duration = Duration::from_millis(50);
const RESUBSCRIBE_DELAY: Duration = Duration::from_secs(5);
const GUEST_INTERVAL: Duration = Duration::from_secs(5);

/// Drops a pending state whose operation never reported an end.
const PENDING_EXPIRY: Duration = Duration::from_secs(60);

const VM_EVENTS: &str = "SELECT * FROM __InstanceOperationEvent WITHIN 1 \
                         WHERE TargetInstance ISA 'Msvm_ComputerSystem'";

/// `Msvm_SummaryInformation` fields to compute. Fields left out come back NULL.
const SUMMARY_FIELDS: [u32; 12] = [
    0,   // Name
    1,   // ElementName
    2,   // CreationTime
    3,   // Notes
    4,   // NumberOfProcessors
    5,   // EnabledState
    10,  // Version
    101, // ProcessorLoad
    103, // MemoryUsage
    104, // Heartbeat
    105, // UpTime
    108, // AsynchronousTasks
];

const GUEST_SUMMARY_FIELDS: [u32; 2] = [
    0,   // Name
    106, // GuestOperatingSystem
];

/// What the guests report about themselves.
#[derive(Default, PartialEq)]
struct GuestInfo {
    /// IP addresses by the `InstanceID` of the adapter configuration.
    addresses: BTreeMap<String, Vec<String>>,
    /// `Msvm_KvpExchangeDataItem` XML by VM GUID.
    exchange_items: BTreeMap<String, Vec<String>>,
    /// `GuestOperatingSystem` by VM GUID.
    systems: BTreeMap<String, String>,
}

/// Starts the threads that keep `manager` current. They hold no strong
/// reference to it and end soon after it is dropped.
pub(super) fn spawn(manager: &Arc<VmManager>, scope: &Scope) -> Result<()> {
    let events = scope.subscribe(VM_EVENTS)?;

    let guests = Arc::<Mutex<GuestInfo>>::default();
    let mut poller = Poller::new(scope.clone(), guests.clone());
    let weak = Arc::downgrade(manager);
    let signal = manager.signal.clone();
    thread::Builder::new()
        .name("vm-poll".into())
        .spawn(move || poller.run(&weak, &signal))
        .context("Couldn't start the poll thread")?;
    lock(&manager.signal.state).running = true;

    let (events_scope, signal) = (scope.clone(), manager.signal.clone());
    let watcher = thread::Builder::new()
        .name("vm-events".into())
        .spawn(move || watch(&events_scope, events, &signal));
    if let Err(e) = watcher {
        crate::log!("[vmm] no event thread, polling only: {e}");
    }

    let (scope, signal) = (scope.clone(), manager.signal.clone());
    let reader = thread::Builder::new()
        .name("vm-guests".into())
        .spawn(move || read_guests(&scope, &guests, &signal));
    if let Err(e) = reader {
        crate::log!("[vmm] no guest thread: {e}");
    }
    Ok(())
}

/// Waits for `duration`. Returns false as soon as the manager is dropped.
fn pause(signal: &PollSignal, duration: Duration) -> bool {
    let state = lock(&signal.state);
    let (state, _) = signal
        .changed
        .wait_timeout_while(state, duration, |s| !s.stop)
        .unwrap_or_else(PoisonError::into_inner);
    !state.stop
}

/// Hyper-V answers these queries by asking each running guest in turn, which
/// can take over a second per VM. On the poll thread that would hold up
/// everything else.
fn read_guests(scope: &Scope, guests: &Mutex<GuestInfo>, signal: &PollSignal) {
    let lists = |wql: &str, key: &str, list: &str| -> Result<BTreeMap<String, Vec<String>>> {
        let rows = scope.query(wql)?;
        Ok(rows
            .iter()
            .map(|row| (value(row, key), value(row, list)))
            .collect())
    };
    let mut summary = None;
    let mut failing = false;
    loop {
        let fresh = lists(
            "SELECT SystemName, GuestIntrinsicExchangeItems FROM Msvm_KvpExchangeComponent",
            "SystemName",
            "GuestIntrinsicExchangeItems",
        )
        .and_then(|exchange_items| {
            let summary = match &summary {
                Some(summary) => summary,
                None => summary.insert(Summary::new(scope, &GUEST_SUMMARY_FIELDS)?),
            };
            Ok(GuestInfo {
                exchange_items,
                addresses: lists(
                    "SELECT InstanceID, IPAddresses FROM Msvm_GuestNetworkAdapterConfiguration",
                    "InstanceID",
                    "IPAddresses",
                )?,
                systems: summary
                    .read()?
                    .iter()
                    .map(|row| (value(row, "Name"), value(row, "GuestOperatingSystem")))
                    .collect(),
            })
        });
        match fresh {
            Ok(fresh) => {
                failing = false;
                let mut current = lock(guests);
                if *current != fresh {
                    *current = fresh;
                    drop(current);
                    signal.kick();
                }
            }
            Err(e) if !failing => {
                failing = true;
                crate::log!("[vmm] guest query failed: {e:#}");
            }
            Err(_) => {}
        }
        if !pause(signal, GUEST_INTERVAL) {
            return;
        }
    }
}

/// Polls early whenever a VM appears, disappears or changes.
fn watch(scope: &Scope, mut events: Subscription, signal: &PollSignal) {
    while !lock(&signal.state).stop {
        match events.next(POLL_INTERVAL) {
            Ok(Some(_)) => {
                // Changes arrive once a second, all together: one poll covers them.
                while matches!(events.next(EVENT_BURST), Ok(Some(_))) {}
                signal.kick();
            }
            Ok(None) => {}
            Err(e) => {
                crate::log!("[vmm] event query failed: {e:#}");
                while pause(signal, RESUBSCRIBE_DELAY) {
                    if let Ok(renewed) = scope.subscribe(VM_EVENTS) {
                        events = renewed;
                        break;
                    }
                }
            }
        }
    }
}

/// The namespace shows no `Msvm_VirtualSystemManagementService`. Hosts without
/// VMs can lack it too, so this alone does not mean that anything is wrong.
#[derive(Debug)]
struct ServiceMissing;

impl std::fmt::Display for ServiceMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Msvm_VirtualSystemManagementService has no instance")
    }
}

impl std::error::Error for ServiceMissing {}

/// Takes over the result of a read and returns the resulting status, and
/// whether the cache now holds what Hyper-V reported. A failed read leaves the
/// list alone: an outage says nothing about the VMs.
fn conclude(
    cache: &mut Cache,
    read: Result<Vec<VirtualMachine>>,
    may_manage: impl FnOnce() -> bool,
) -> (ConnectStatus, bool) {
    match read {
        Ok(vms) => {
            publish(cache, vms);
            cache.known = true;
            (ConnectStatus::Ok, true)
        }
        // Hyper-V hides its objects from users without access instead of
        // refusing them. The groups tell that apart from a host without VMs.
        Err(e) if e.is::<ServiceMissing>() => {
            let empty = cache.vms.is_empty();
            if empty && !may_manage() {
                (ConnectStatus::AccessDenied, true)
            } else {
                (ConnectStatus::Ok, empty)
            }
        }
        Err(_) if cache.known => (ConnectStatus::Ok, false),
        Err(e) => (ConnectStatus::Other(format!("{e:#}")), false),
    }
}

/// Keeps every VM of `previous` as it was while the answer about it looks
/// partial: listed by only one of the two queries, without settings, or gone
/// together with all others. The rest of `vms` stays as read. `systems` holds
/// the VMs that `Msvm_ComputerSystem` listed; `doubts` holds since when each
/// VM has been doubtful. After [`DOUBT_LIMIT`] the answer is believed.
fn keep_doubtful(
    previous: &[VirtualMachine],
    vms: &mut Vec<VirtualMachine>,
    systems: Option<&HashSet<String>>,
    doubts: &mut HashMap<String, Instant>,
    now: Instant,
) {
    let all_gone = previous.len() > 1 && vms.is_empty();
    let earlier = std::mem::take(doubts);
    for old in previous {
        let at = vms.iter().position(|vm| vm.guid == old.guid);
        let doubtful = all_gone
            || systems.is_some_and(|s| s.contains(&old.guid) != at.is_some())
            || at.is_some_and(|at| old.generation != 0 && vms[at].generation == 0);
        if !doubtful {
            continue;
        }
        let since = earlier.get(&old.guid).copied().unwrap_or(now);
        doubts.insert(old.guid.clone(), since);
        if now.duration_since(since) >= DOUBT_LIMIT {
            continue;
        }
        let kept = VirtualMachine {
            pending_state_change: false,
            pending_job_label: String::new(),
            ..old.clone()
        };
        match at {
            Some(at) => vms[at] = kept,
            None => vms.push(kept),
        }
    }
}

/// When to poll again on account of `doubts`, or `None` when no VM is being kept.
fn doubt_retry(doubts: &HashMap<String, Instant>, now: Instant) -> Option<Duration> {
    let ages = doubts.values().map(|since| now.duration_since(*since));
    let youngest = ages.filter(|age| *age < DOUBT_LIMIT).min()?;
    Some(if youngest < POLL_INTERVAL {
        DOUBT_RETRY
    } else {
        POLL_INTERVAL
    })
}

/// A VM as last read, without the fields that every poll reads.
fn configuration(vm: &VirtualMachine) -> VirtualMachine {
    let mut vm = VirtualMachine {
        pending_state_change: false,
        pending_job_label: String::new(),
        enhanced_session_available: false,
        shutdown_service_available: false,
        memory_pressure_pct: 0,
        cpu_history_pct: Vec::new(),
        memory_history_mb: Vec::new(),
        guest_os: String::new(),
        guest_ipv4: Vec::new(),
        guest_ipv6: Vec::new(),
        kvp_os_name: String::new(),
        kvp_os_version: String::new(),
        kvp_os_build_number: String::new(),
        kvp_fqdn: String::new(),
        kvp_integration_services_version: String::new(),
        ..vm.clone()
    };
    for nic in &mut vm.network_adapters {
        nic.ipv4.clear();
        nic.ipv6.clear();
    }
    vm
}

/// Whether a group that may manage Hyper-V is enabled in this process's token.
/// An unelevated administrator's token has Administrators disabled. If the
/// token cannot be read, assume that access is allowed.
fn may_manage_hyper_v() -> bool {
    [WinBuiltinAdministratorsSid, WinBuiltinHyperVAdminsSid]
        .into_iter()
        .any(|group| {
            let mut sid = [0u32; SECURITY_MAX_SID_SIZE.div_ceil(4) as usize];
            let mut size = SECURITY_MAX_SID_SIZE;
            let psid = PSID(sid.as_mut_ptr().cast());
            let mut member = BOOL(0);
            unsafe {
                CreateWellKnownSid(group, None, Some(psid), &mut size)
                    .and_then(|()| CheckTokenMembership(None, psid, &mut member))
            }
            .map_or(true, |()| member.as_bool())
        })
}

/// A prepared `GetSummaryInformation` call covering every VM on the host.
struct Summary {
    service: Object,
    params: Object,
}

impl Summary {
    fn new(scope: &Scope, fields: &[u32]) -> Result<Self> {
        let service = scope
            .query_one("SELECT * FROM Msvm_VirtualSystemManagementService")?
            .ok_or(ServiceMissing)?;
        let params = service.params("GetSummaryInformation")?;
        params.set("RequestedInformation", fields)?;
        Ok(Self { service, params })
    }

    fn read(&self) -> Result<Vec<Object>> {
        let out = self
            .service
            .call_read_only("GetSummaryInformation", Some(&self.params))?;
        match value::<u32>(&out, "ReturnValue") {
            0 => Ok(out.get("SummaryInformation")?.unwrap_or_default()),
            code => bail!("Hyper-V returned error {code}"),
        }
    }
}

struct Poller {
    scope: Scope,
    /// The memory balancer's counters live in another namespace.
    perf: Option<Scope>,
    summary: Option<Summary>,
    /// Reads that failed last time, so a lasting failure is logged once.
    failing: HashSet<&'static str>,
    /// Classes read successfully before. Losing one of them is an outage.
    working: HashSet<&'static str>,
    /// Demand as a percentage, and memory in MB, by VM name.
    pressure: Vec<(String, u32, u32)>,
    configured: Option<Instant>,
    /// VMs whose last answer looked partial, and since when.
    doubts: HashMap<String, Instant>,
    guests: Arc<Mutex<GuestInfo>>,
}

/// The VMs being assembled, addressable by GUID.
struct Batch {
    vms: Vec<VirtualMachine>,
    index: HashMap<String, usize>,
}

impl Batch {
    fn vm(&mut self, guid: &str) -> Option<&mut VirtualMachine> {
        self.vms.get_mut(*self.index.get(guid)?)
    }

    /// The VM owning a setting whose `InstanceID` starts with the VM's GUID.
    fn owner(&mut self, setting: &Object) -> Option<&mut VirtualMachine> {
        let id: String = value(setting, "InstanceID");
        self.vm(guids(&id).next()?)
    }

    /// The adapter a port or port feature setting belongs to.
    fn nic(&mut self, instance_id: &str) -> Option<&mut NetworkAdapter> {
        let mut ids = guids(instance_id);
        let vm = self.vm(ids.next()?)?;
        let nic = ids.next()?;
        vm.network_adapters.iter_mut().find(|n| n.nic_guid == nic)
    }
}

impl Poller {
    fn new(scope: Scope, guests: Arc<Mutex<GuestInfo>>) -> Self {
        Self {
            scope,
            perf: None,
            summary: None,
            failing: HashSet::new(),
            working: HashSet::new(),
            pressure: Vec::new(),
            configured: None,
            doubts: HashMap::new(),
            guests,
        }
    }

    fn run(&mut self, manager: &Weak<VmManager>, signal: &PollSignal) {
        match Scope::connect(r"root\cimv2") {
            Ok(perf) => self.perf = Some(perf),
            Err(e) => crate::log!("[vmm] no memory pressure counters: {e:#}"),
        }
        loop {
            // Only requests made before the reads begin are serviced by them.
            let (requested, kicked) = {
                let mut state = lock(&signal.state);
                let kicked = std::mem::take(&mut state.kick) || state.requested > state.serviced;
                (state.requested, kicked)
            };
            let Some(manager) = manager.upgrade() else {
                return;
            };
            let vms = self.read(&manager.all(), kicked);
            self.note("poll failed", vms.as_ref().err());
            let retry = doubt_retry(&self.doubts, Instant::now());
            let (status, current) = conclude(&mut lock(&manager.cache), vms, may_manage_hyper_v);
            {
                let mut connection = lock(&manager.connection);
                if connection.status != status {
                    crate::log!("[vmm] access changed: {status:?}");
                    connection.status = status;
                }
            }
            {
                let mut state = lock(&signal.state);
                state.completed += 1;
                if current && retry.is_none() {
                    state.serviced = requested;
                }
            }
            signal.changed.notify_all();
            manager.notify_changed();
            drop(manager);

            let state = lock(&signal.state);
            let (state, _) = signal
                .changed
                .wait_timeout_while(state, retry.unwrap_or(POLL_INTERVAL), |s| {
                    !s.stop && !s.kick
                })
                .unwrap_or_else(PoisonError::into_inner);
            if state.stop {
                return;
            }
        }
    }

    fn note(&mut self, what: &'static str, error: Option<&anyhow::Error>) {
        match error {
            Some(e) if self.failing.insert(what) => crate::log!("[vmm] {what}: {e:#}"),
            Some(_) => {}
            None => {
                self.failing.remove(what);
            }
        }
    }

    /// Rows of `class`. A class this host never served costs only the fields
    /// it fills; any other failure ends the poll.
    fn rows(&mut self, class: &'static str, wql: &str) -> Result<Vec<Object>> {
        let mut rows = Vec::new();
        match self.scope.query_into(wql, &mut rows) {
            Ok(()) => {
                self.working.insert(class);
                self.note(class, None);
            }
            Err(e) if is_transient(&e) || self.working.contains(class) => return Err(e),
            Err(e) => self.note(class, Some(&e)),
        }
        Ok(rows)
    }

    fn summaries(&mut self) -> Result<Vec<Object>> {
        match &self.summary {
            Some(summary) => summary.read(),
            None => self
                .summary
                .insert(Summary::new(&self.scope, &SUMMARY_FIELDS)?)
                .read(),
        }
    }

    /// Reads every VM. Unless `everything` is set, or it is time again, the
    /// configuration is carried over from `previous`.
    fn read(
        &mut self,
        previous: &[VirtualMachine],
        everything: bool,
    ) -> Result<Vec<VirtualMachine>> {
        const RECHECK: Duration = Duration::from_secs(1);
        let started = Instant::now();
        // Only consecutive answers count: a failed read in between starts over.
        let mut doubts = std::mem::take(&mut self.doubts);
        let lost = |rows: &[Object]| {
            let listed: HashSet<String> = rows.iter().map(|row| value(row, "Name")).collect();
            previous.iter().any(|vm| !listed.contains(&vm.guid))
        };
        let mut rows = self.summaries()?;
        if lost(&rows) {
            // Most likely deleted, but make sure: the UI closes its tab.
            thread::sleep(RECHECK);
            rows = self.summaries()?;
        }
        let everything = everything
            || self
                .configured
                .is_none_or(|at| at.elapsed() >= CONFIG_INTERVAL)
            || rows.len() != previous.len()
            || lost(&rows);
        if everything {
            // Set again on success, so a failure is made up for by the next poll.
            self.configured = None;
        }
        let vms: Vec<_> = rows
            .iter()
            .map(|row| {
                let guid: String = value(row, "Name");
                let known = previous.iter().find(|vm| !everything && vm.guid == guid);
                from_summary(row, known.map(configuration).unwrap_or_default())
            })
            .filter(|vm| !vm.guid.is_empty())
            .collect();
        let index = vms
            .iter()
            .enumerate()
            .map(|(i, vm)| (vm.guid.clone(), i))
            .collect();
        let mut batch = Batch { vms, index };

        let systems = self.read_systems(&mut batch)?;
        self.read_memory_pressure(&mut batch);
        if everything {
            self.read_settings(&mut batch)?;
            self.read_snapshots(&mut batch)?;
            self.read_adapters(&mut batch)?;
            self.read_disks(&mut batch)?;
        }
        merge_guests(&mut batch, &lock(&self.guests));

        let mut vms = batch.vms;
        keep_doubtful(
            previous,
            &mut vms,
            systems.as_ref(),
            &mut doubts,
            Instant::now(),
        );
        self.doubts = doubts;
        if everything && self.doubts.is_empty() {
            self.configured = Some(started);
        }
        vms.sort_by(|a, b| {
            let folded = |vm: &VirtualMachine| vm.element_name.to_ascii_lowercase();
            folded(a).cmp(&folded(b)).then_with(|| a.guid.cmp(&b.guid))
        });
        Ok(vms)
    }

    /// Returns the GUIDs listed, or `None` where the class is unavailable.
    fn read_systems(&mut self, batch: &mut Batch) -> Result<Option<HashSet<String>>> {
        /// The other values mean disallowed, or allowed but not usable now.
        const ALLOWED_AND_AVAILABLE: u16 = 2;
        let mut listed = HashSet::new();
        for row in self.rows(
            "Msvm_ComputerSystem",
            "SELECT Name, EnabledState, EnhancedSessionModeState FROM Msvm_ComputerSystem \
             WHERE Caption='Virtual Machine'",
        )? {
            let guid: String = value(&row, "Name");
            if let Some(vm) = batch.vm(&guid) {
                // The summary's EnabledState is NULL on some Windows builds.
                vm.state = value::<u16>(&row, "EnabledState").into();
                vm.enhanced_session_available =
                    value::<u16>(&row, "EnhancedSessionModeState") == ALLOWED_AND_AVAILABLE;
            }
            listed.insert(guid);
        }
        for row in self.rows(
            "Msvm_ShutdownComponent",
            "SELECT SystemName FROM Msvm_ShutdownComponent",
        )? {
            if let Some(vm) = batch.vm(&value::<String>(&row, "SystemName")) {
                vm.shutdown_service_available = true;
            }
        }
        Ok(self
            .working
            .contains("Msvm_ComputerSystem")
            .then_some(listed))
    }

    /// Demand comes from the balancer, which only tracks running VMs with
    /// dynamic memory. The summary's `MemoryAvailable` is a different measure.
    fn read_memory_pressure(&mut self, batch: &mut Batch) {
        let Some(perf) = &self.perf else {
            return;
        };
        let mut rows = Vec::new();
        // Broken counters are common and must not hold up the poll.
        let result = perf.query_once(
            "SELECT Name, CurrentPressure, PhysicalMemory \
             FROM Win32_PerfFormattedData_BalancerStats_HyperVDynamicMemoryVM",
            &mut rows,
        );
        self.note("HyperVDynamicMemoryVM", result.as_ref().err());
        if result.is_ok() {
            self.pressure = rows
                .iter()
                .map(|row| {
                    (
                        value(row, "Name"),
                        value(row, "CurrentPressure"),
                        value(row, "PhysicalMemory"),
                    )
                })
                .collect();
        }
        for (name, pressure, physical) in &self.pressure {
            // The counters identify a VM by display name only.
            for vm in batch.vms.iter_mut().filter(|vm| vm.element_name == *name) {
                let physical = match physical {
                    0 => vm.memory_assigned_mb,
                    mb => u64::from(*mb),
                };
                vm.memory_pressure_pct = *pressure;
                vm.memory_demand_mb = physical * u64::from(*pressure) / 100;
            }
        }
    }

    fn read_settings(&mut self, batch: &mut Batch) -> Result<()> {
        for row in self.rows(
            "Msvm_VirtualSystemSettingData",
            "SELECT VirtualSystemIdentifier, VirtualSystemSubType, SecureBootEnabled, \
             SecureBootTemplateId, ConfigurationDataRoot, SnapshotDataRoot, SwapFileDataRoot, \
             UserSnapshotType, AutomaticSnapshotsEnabled, AutomaticStartupActionDelay, \
             AutomaticStartupAction, AutomaticShutdownAction, BIOSGUID \
             FROM Msvm_VirtualSystemSettingData \
             WHERE VirtualSystemType='Microsoft:Hyper-V:System:Realized'",
        )? {
            let Some(vm) = batch.vm(&value::<String>(&row, "VirtualSystemIdentifier")) else {
                continue;
            };
            vm.generation = match value::<String>(&row, "VirtualSystemSubType").as_bytes() {
                [.., b'1'] => 1,
                [.., b'2'] => 2,
                _ => 0,
            };
            vm.secure_boot_enabled = optional(&row, "SecureBootEnabled");
            vm.secure_boot_template_id = value(&row, "SecureBootTemplateId");
            vm.config_data_root = value(&row, "ConfigurationDataRoot");
            vm.snapshot_data_root = value(&row, "SnapshotDataRoot");
            vm.swap_file_data_root = value(&row, "SwapFileDataRoot");
            vm.user_snapshot_type = value(&row, "UserSnapshotType");
            vm.automatic_checkpoints_enabled = value(&row, "AutomaticSnapshotsEnabled");
            vm.auto_start_delay_seconds =
                interval_seconds(&value::<String>(&row, "AutomaticStartupActionDelay"));
            vm.auto_start_action = value(&row, "AutomaticStartupAction");
            vm.auto_stop_action = value(&row, "AutomaticShutdownAction");
            vm.bios_guid = value(&row, "BIOSGUID");
        }

        for row in self.rows(
            "Msvm_SecuritySettingData",
            "SELECT InstanceID, TpmEnabled, EncryptStateAndVmMigrationTraffic \
             FROM Msvm_SecuritySettingData",
        )? {
            if let Some(vm) = batch.owner(&row) {
                vm.tpm_enabled = optional(&row, "TpmEnabled");
                vm.encrypt_state_enabled = optional(&row, "EncryptStateAndVmMigrationTraffic");
            }
        }

        for row in self.rows(
            "Msvm_MemorySettingData",
            "SELECT InstanceID, VirtualQuantity, Reservation, Limit, DynamicMemoryEnabled \
             FROM Msvm_MemorySettingData WHERE InstanceID LIKE 'Microsoft:%'",
        )? {
            if let Some(vm) = batch.owner(&row) {
                vm.mem_startup_mb = value(&row, "VirtualQuantity");
                vm.mem_min_mb = value(&row, "Reservation");
                vm.mem_max_mb = value(&row, "Limit");
                vm.dynamic_memory_enabled = value(&row, "DynamicMemoryEnabled");
            }
        }
        Ok(())
    }

    fn read_snapshots(&mut self, batch: &mut Batch) -> Result<()> {
        let current: HashSet<String> = self
            .rows(
                "Msvm_MostCurrentSnapshotInBranch",
                "SELECT * FROM Msvm_MostCurrentSnapshotInBranch",
            )?
            .iter()
            .filter_map(|row| {
                let dependent: String = value(row, "Dependent");
                path_key(&dependent, "InstanceID").map(Into::into)
            })
            .collect();

        // A column list drops `__PATH` but keeps `__RELPATH` when it names the
        // key, and is ten times faster than `SELECT *`.
        let namespace = self
            .summary
            .as_ref()
            .and_then(|summary| summary.service.path().ok())
            .and_then(|path| Some(path.split_once(':')?.0.to_owned()));
        let Some(namespace) = namespace else {
            return Ok(());
        };
        for row in self.rows(
            "Snapshots",
            "SELECT InstanceID, Parent, ElementName, CreationTime, VirtualSystemIdentifier \
             FROM Msvm_VirtualSystemSettingData \
             WHERE VirtualSystemType LIKE 'Microsoft:Hyper-V:Snapshot%'",
        )? {
            let Some(vm) = batch.vm(&value::<String>(&row, "VirtualSystemIdentifier")) else {
                continue;
            };
            let Some(relative) = optional::<String>(&row, "__RELPATH") else {
                continue;
            };
            let instance_id: String = value(&row, "InstanceID");
            let parent: String = value(&row, "Parent");
            vm.snapshots.push(Snapshot {
                path: format!("{namespace}:{relative}"),
                is_current: current.contains(&instance_id),
                instance_id,
                parent_instance_id: path_key(&parent, "InstanceID").unwrap_or_default().into(),
                element_name: value(&row, "ElementName"),
                depth: 0,
                creation_time: optional(&row, "CreationTime"),
            });
        }
        for vm in &mut batch.vms {
            vm.snapshots = order_as_tree(std::mem::take(&mut vm.snapshots));
        }
        Ok(())
    }

    fn read_adapters(&mut self, batch: &mut Batch) -> Result<()> {
        for row in self.rows(
            "Msvm_SyntheticEthernetPortSettingData",
            "SELECT InstanceID, ElementName, Address, StaticMacAddress, ClusterMonitored, \
             DeviceNamingEnabled FROM Msvm_SyntheticEthernetPortSettingData",
        )? {
            let id: String = value(&row, "InstanceID");
            let mut ids = guids(&id);
            let (Some(vm), Some(nic)) = (ids.next().and_then(|id| batch.vm(id)), ids.next()) else {
                continue;
            };
            vm.network_adapters.push(NetworkAdapter {
                nic_guid: nic.into(),
                name: value(&row, "ElementName"),
                mac_address: value(&row, "Address"),
                dynamic_mac: optional(&row, "StaticMacAddress") == Some(false),
                cluster_monitored: optional(&row, "ClusterMonitored").unwrap_or(true),
                device_naming: value(&row, "DeviceNamingEnabled"),
                ..Default::default()
            });
        }

        let switches: HashMap<String, String> = self
            .rows(
                "Msvm_VirtualEthernetSwitch",
                "SELECT Name, ElementName FROM Msvm_VirtualEthernetSwitch",
            )?
            .iter()
            .map(|row| (value(row, "Name"), value(row, "ElementName")))
            .collect();
        for row in self.rows(
            "Msvm_EthernetPortAllocationSettingData",
            "SELECT Parent, HostResource, EnabledState \
             FROM Msvm_EthernetPortAllocationSettingData",
        )? {
            const ENABLED: u16 = 2;
            let parent: String = value(&row, "Parent");
            let port = path_key(&parent, "InstanceID").unwrap_or_default();
            if let Some(nic) = batch.nic(port) {
                nic.connected = value::<u16>(&row, "EnabledState") == ENABLED;
                let hosts: Vec<String> = value(&row, "HostResource");
                if let Some(host) = hosts.first() {
                    let switch = path_key(host, "Name").unwrap_or_default();
                    nic.switch_name = switches
                        .get(switch)
                        .cloned()
                        .unwrap_or_else(|| switch.into());
                }
            }
        }

        for row in self.rows(
            "Msvm_EthernetSwitchPortVlanSettingData",
            "SELECT * FROM Msvm_EthernetSwitchPortVlanSettingData",
        )? {
            if let Some(nic) = batch.nic(&value::<String>(&row, "InstanceID")) {
                nic.vlan = vlan(&row);
            }
        }

        for row in self.rows(
            "Msvm_EthernetSwitchPortSecuritySettingData",
            "SELECT InstanceID, AllowMacSpoofing, EnableDhcpGuard, EnableRouterGuard, \
             AllowTeaming, MonitorMode, AllowIeeePriorityTag \
             FROM Msvm_EthernetSwitchPortSecuritySettingData",
        )? {
            if let Some(nic) = batch.nic(&value::<String>(&row, "InstanceID")) {
                nic.advanced = NicAdvancedFeatures {
                    mac_spoofing: value(&row, "AllowMacSpoofing"),
                    dhcp_guard: value(&row, "EnableDhcpGuard"),
                    router_guard: value(&row, "EnableRouterGuard"),
                    nic_teaming: value(&row, "AllowTeaming"),
                    port_mirroring: value(&row, "MonitorMode"),
                    ieee_priority_tag: value(&row, "AllowIeeePriorityTag"),
                };
            }
        }

        for row in self.rows(
            "Msvm_EthernetSwitchPortBandwidthSettingData",
            "SELECT InstanceID, Limit, Reservation \
             FROM Msvm_EthernetSwitchPortBandwidthSettingData",
        )? {
            if let Some(nic) = batch.nic(&value::<String>(&row, "InstanceID")) {
                nic.bandwidth_max_bps = value(&row, "Limit");
                nic.bandwidth_min_bps = value(&row, "Reservation");
            }
        }

        for row in self.rows(
            "Msvm_EthernetSwitchPortOffloadSettingData",
            "SELECT InstanceID, VMQOffloadWeight, IOVOffloadWeight, IPSecOffloadLimit \
             FROM Msvm_EthernetSwitchPortOffloadSettingData",
        )? {
            if let Some(nic) = batch.nic(&value::<String>(&row, "InstanceID")) {
                let max_sa: u32 = value(&row, "IPSecOffloadLimit");
                nic.offload = NicOffloadFeatures {
                    vmq: value::<u32>(&row, "VMQOffloadWeight") != 0,
                    sriov: value::<u32>(&row, "IOVOffloadWeight") != 0,
                    ipsec_offload: max_sa != 0,
                    ..Default::default()
                };
                if max_sa != 0 {
                    nic.offload.ipsec_offload_max_sa = max_sa;
                }
            }
        }

        for vm in &mut batch.vms {
            vm.network_adapters.sort_by(|a, b| {
                (&a.name, &a.mac_address, &a.nic_guid).cmp(&(&b.name, &b.mac_address, &b.nic_guid))
            });
        }
        Ok(())
    }

    fn read_disks(&mut self, batch: &mut Batch) -> Result<()> {
        for row in self.rows(
            "Msvm_StorageAllocationSettingData",
            "SELECT InstanceID, ResourceSubType, HostResource \
             FROM Msvm_StorageAllocationSettingData",
        )? {
            let Some(vm) = batch.owner(&row) else {
                continue;
            };
            let hosts: Vec<String> = value(&row, "HostResource");
            let Some(path) = hosts.into_iter().next().filter(|path| !path.is_empty()) else {
                continue;
            };
            let subtype: String = value(&row, "ResourceSubType");
            vm.disks.push(VirtualDisk {
                kind: if subtype.contains("Virtual Hard Disk") {
                    DiskKind::Hdd
                } else if subtype.contains("Virtual CD/DVD") || subtype.contains("Virtual DVD") {
                    DiskKind::Dvd
                } else {
                    DiskKind::Other
                },
                file_size_bytes: std::fs::metadata(&path).map_or(0, |m| m.len()),
                path,
            });
        }
        for vm in &mut batch.vms {
            vm.disks
                .sort_by(|a, b| (a.kind as u8, &a.path).cmp(&(b.kind as u8, &b.path)));
        }
        Ok(())
    }
}

fn merge_guests(batch: &mut Batch, guests: &GuestInfo) {
    // Reports can predate a shutdown, so they count only for running VMs.
    for (id, addresses) in &guests.addresses {
        let owner = guids(id).next();
        let Some(vm) = owner
            .and_then(|id| batch.vm(id))
            .filter(|vm| vm.is_running())
        else {
            continue;
        };
        let (v6, v4): (Vec<_>, Vec<_>) = addresses
            .iter()
            .filter(|ip| !ip.is_empty())
            .cloned()
            .partition(|ip| ip.contains(':'));
        vm.guest_ipv4.extend_from_slice(&v4);
        vm.guest_ipv6.extend_from_slice(&v6);
        if let Some(nic) = batch.nic(id) {
            nic.ipv4 = v4;
            nic.ipv6 = v6;
        }
    }
    for (guid, system) in &guests.systems {
        if let Some(vm) = batch.vm(guid) {
            vm.guest_os.clone_from(system);
        }
    }
    for (guid, items) in &guests.exchange_items {
        let Some(vm) = batch.vm(guid).filter(|vm| vm.is_running()) else {
            continue;
        };
        for item in items {
            let Some(name) = xml_property(item, "Name") else {
                continue;
            };
            let field = match name.as_str() {
                "OSName" => &mut vm.kvp_os_name,
                "OSVersion" => &mut vm.kvp_os_version,
                "OSBuildNumber" => &mut vm.kvp_os_build_number,
                "FullyQualifiedDomainName" => &mut vm.kvp_fqdn,
                "IntegrationServicesVersion" => &mut vm.kvp_integration_services_version,
                _ => continue,
            };
            *field = xml_property(item, "Data").unwrap_or_default();
        }
    }
}

/// Replaces the cached list, carrying over history and pending states.
fn publish(cache: &mut Cache, mut vms: Vec<VirtualMachine>) {
    let now = Instant::now();
    for vm in &mut vms {
        if let Some(pending) = cache.pending.get(&vm.guid.to_ascii_uppercase()) {
            let age = now.duration_since(pending.since);
            // A labeled operation can move the state partway through, so only
            // its owner ends it.
            let settled =
                pending.label.is_empty() && vm.state != pending.state && age >= MIN_PENDING;
            if settled || age > PENDING_EXPIRY {
                cache.pending.remove(&vm.guid.to_ascii_uppercase());
            } else {
                vm.pending_state_change = true;
                vm.pending_job_label.clone_from(&pending.label);
                if vm.status_text.is_empty() {
                    vm.status_text.clone_from(&pending.label);
                }
            }
        }
        if !vm.is_running() {
            continue;
        }
        if let Some(previous) = cache.vms.iter().find(|p| p.guid == vm.guid) {
            vm.cpu_history_pct = extend(&previous.cpu_history_pct, vm.processor_load_pct);
            vm.memory_history_mb = extend(&previous.memory_history_mb, vm.memory_demand_mb as u32);
        } else {
            vm.cpu_history_pct.push(vm.processor_load_pct);
            vm.memory_history_mb.push(vm.memory_demand_mb as u32);
        }
    }
    cache.vms = Arc::new(vms);
}

fn extend<T: Copy>(history: &[T], sample: T) -> Vec<T> {
    let excess = (history.len() + 1).saturating_sub(HISTORY_DEPTH);
    let kept = history.get(excess..).unwrap_or_default();
    let mut out = Vec::with_capacity(kept.len() + 1);
    out.extend_from_slice(kept);
    out.push(sample);
    out
}

fn optional<T: FromVariant>(row: &Object, name: &str) -> Option<T> {
    row.get(name).ok().flatten()
}

fn value<T: FromVariant + Default>(row: &Object, name: &str) -> T {
    optional(row, name).unwrap_or_default()
}

/// The fields of a summary, and all others from `rest`.
fn from_summary(row: &Object, rest: VirtualMachine) -> VirtualMachine {
    let assigned = value(row, "MemoryUsage");
    VirtualMachine {
        guid: value(row, "Name"),
        element_name: value(row, "ElementName"),
        state: VmState::from(value::<u16>(row, "EnabledState")),
        status_text: status_text(&value::<Vec<Object>>(row, "AsynchronousTasks")),
        num_processors: value(row, "NumberOfProcessors"),
        memory_assigned_mb: assigned,
        memory_demand_mb: assigned,
        processor_load_pct: value(row, "ProcessorLoad"),
        uptime_ms: value(row, "UpTime"),
        creation_time: optional(row, "CreationTime"),
        config_version: value(row, "Version"),
        notes: value(row, "Notes"),
        heartbeat_state: value(row, "Heartbeat"),
        ..rest
    }
}

fn status_text(jobs: &[Object]) -> String {
    /// Finished jobs stay in the list for a while.
    const RUNNING: u16 = 4;
    let running: Vec<String> = jobs
        .iter()
        .filter(|job| value::<u16>(job, "JobState") == RUNNING)
        .map(|job| {
            let caption: String = value(job, "Caption");
            let percent: u16 = value(job, "PercentComplete");
            if (1..100).contains(&percent) {
                return format!("{caption} ({percent}%)");
            }
            match value::<Vec<String>>(job, "StatusDescriptions").last() {
                Some(last) if !last.is_empty() => format!("{caption} - {last}"),
                _ => caption,
            }
        })
        .collect();
    running.join(", ")
}

fn vlan(row: &Object) -> VlanConfig {
    let mut vlan = VlanConfig {
        mode: value(row, "OperationMode"),
        ..Default::default()
    };
    match vlan.mode {
        1 => vlan.access_vlan_id = value(row, "AccessVlanId"),
        2 => {
            vlan.native_vlan_id = value(row, "NativeVlanId");
            vlan.trunk_vlan_list = value(row, "TrunkVlanIdArray");
        }
        3 => {
            vlan.primary_vlan_id = value(row, "PrimaryVlanId");
            vlan.secondary_vlan_id = value(row, "SecondaryVlanId");
            vlan.pvlan_mode = value(row, "PvlanMode");
            vlan.secondary_vlan_list = value(row, "SecondaryVlanIdArray");
        }
        _ => {}
    }
    vlan
}

/// Every GUID in a setting's `InstanceID`: the VM's first, then the device's.
fn guids(mut s: &str) -> impl Iterator<Item = &str> {
    const LENGTH: usize = 36;
    std::iter::from_fn(move || {
        let start = s.as_bytes().windows(LENGTH).position(|w| {
            w.iter().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => *b == b'-',
                _ => b.is_ascii_hexdigit(),
            })
        })?;
        let guid = &s[start..start + LENGTH];
        s = &s[start + LENGTH..];
        Some(guid)
    })
}

/// The value of `key` in an object path such as `\\HOST\ns:Class.A="1",B="2"`.
/// Escapes are left as they are; no key read here contains any that matter.
fn path_key<'a>(path: &'a str, key: &str) -> Option<&'a str> {
    let start = path.match_indices(key).find_map(|(at, _)| {
        // `Name` must not match inside `CreationClassName`.
        let anchored = path[..at].ends_with(['.', ',']);
        let after = at + key.len();
        (anchored && path[after..].starts_with("=\"")).then_some(after + 2)
    })?;
    let value = &path[start..];
    value.find('"').map(|end| &value[..end])
}

/// Whole seconds of a CIM interval, `ddddddddHHMMSS.mmmmmm:000`.
fn interval_seconds(s: &str) -> u32 {
    let field = |from, to| s.get(from..to).and_then(|f| f.parse::<u32>().ok());
    let parse = || {
        let (days, hours) = (field(0, 8)?, field(8, 10)?);
        let (minutes, seconds) = (field(10, 12)?, field(12, 14)?);
        days.checked_mul(86_400)?
            .checked_add(hours * 3600 + minutes * 60 + seconds)
    };
    parse().unwrap_or(0)
}

/// Orders snapshots parent first, siblings by creation time, and sets depths.
fn order_as_tree(flat: Vec<Snapshot>) -> Vec<Snapshot> {
    let index: HashMap<&str, usize> = flat
        .iter()
        .enumerate()
        .map(|(i, s)| (s.instance_id.as_str(), i))
        .collect();
    let mut roots = Vec::new();
    let mut children = vec![Vec::new(); flat.len()];
    for (i, snapshot) in flat.iter().enumerate() {
        match index.get(snapshot.parent_instance_id.as_str()) {
            Some(&parent) => children[parent].push(i),
            None => roots.push(i),
        }
    }
    // Newest first, undated ahead of all: the stack below reverses it.
    let newest_first = |a: &usize, b: &usize| match (flat[*a].creation_time, flat[*b].creation_time)
    {
        (Some(a), Some(b)) => b.cmp(&a),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    roots.sort_by(newest_first);
    for siblings in &mut children {
        siblings.sort_by(newest_first);
    }

    let mut order = Vec::with_capacity(flat.len());
    let mut stack: Vec<_> = roots.into_iter().map(|i| (i, 0)).collect();
    while let Some((i, depth)) = stack.pop() {
        order.push((i, depth));
        stack.extend(children[i].iter().map(|&child| (child, depth + 1)));
    }

    let mut flat: Vec<_> = flat.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|(i, depth)| {
            Some(Snapshot {
                depth,
                ..flat[i].take()?
            })
        })
        .collect()
}

/// The value of a property in an embedded instance:
/// `<PROPERTY NAME="Data" ...><VALUE>text</VALUE></PROPERTY>`.
fn xml_property(xml: &str, name: &str) -> Option<String> {
    xml.split("<PROPERTY ").skip(1).find_map(|property| {
        let (tag, body) = property.split_once('>')?;
        if !tag.contains(&format!("NAME=\"{name}\"")) {
            return None;
        }
        let body = body.split("</PROPERTY>").next()?;
        let (_, value) = body.split_once("<VALUE>")?;
        Some(unescape_xml(value.split_once("</VALUE>")?.0))
    })
}

fn unescape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let entity = rest.find(';').and_then(|end| {
            let c = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                other => {
                    let number = other.strip_prefix('#')?;
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16),
                        None => number.parse(),
                    };
                    char::from_u32(code.ok()?)?
                }
            };
            Some((c, end + 1))
        });
        let (c, length) = entity.unwrap_or(('&', 1));
        out.push(c);
        rest = &rest[length..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::vm::Pending;
    use crate::wmi::WmiError;
    use windows::Win32::System::Wmi::WBEM_E_PROVIDER_LOAD_FAILURE;
    use windows::core::HRESULT;

    #[test]
    fn snapshots_are_ordered_depth_first_with_orphans_as_roots() {
        let snapshot = |id: &str, parent: &str, second: Option<u64>| Snapshot {
            instance_id: id.into(),
            parent_instance_id: parent.into(),
            creation_time: second.map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s)),
            ..Default::default()
        };
        let ordered = order_as_tree(vec![
            snapshot("late", "root", Some(5)),
            snapshot("undated", "", None),
            snapshot("orphan", "deleted", Some(9)),
            snapshot("leaf", "early", Some(4)),
            snapshot("early", "root", Some(2)),
            snapshot("root", "", Some(1)),
        ]);
        let shape: Vec<_> = ordered
            .iter()
            .map(|s| (s.instance_id.as_str(), s.depth))
            .collect();
        assert_eq!(
            shape,
            [
                ("root", 0),
                ("early", 1),
                ("leaf", 2),
                ("late", 1),
                ("orphan", 0),
                ("undated", 0)
            ]
        );
    }

    #[test]
    fn pending_clears_only_by_its_rules() {
        let poll = |label: &str, state: VmState, age: u64| {
            let mut cache = Cache::default();
            cache.pending.insert(
                "A".into(),
                Pending {
                    state: VmState::Off,
                    since: Instant::now()
                        .checked_sub(Duration::from_millis(age))
                        .expect("uptime"),
                    label: label.into(),
                },
            );
            let vm = VirtualMachine {
                guid: "a".into(),
                state,
                ..Default::default()
            };
            publish(&mut cache, vec![vm]);
            cache.vms[0].pending_state_change
        };
        assert!(poll("", VmState::Running, 100));
        assert!(!poll("", VmState::Running, 1300));
        assert!(poll("", VmState::Off, 1300));
        assert!(!poll("", VmState::Off, 61_000));
        assert!(poll("Applying snapshot…", VmState::Running, 1300));
    }

    #[test]
    fn access_is_denied_only_when_every_sign_agrees() {
        let status = |read, vms: &[&str], may_manage| {
            let mut cache = Cache {
                vms: Arc::new(named(vms)),
                ..Default::default()
            };
            conclude(&mut cache, read, || may_manage).0
        };
        let missing = || Err(ServiceMissing.into());
        assert_eq!(status(missing(), &[], false), ConnectStatus::AccessDenied);
        assert_eq!(status(missing(), &[], true), ConnectStatus::Ok);
        assert_eq!(status(missing(), &["a"], false), ConnectStatus::Ok);
        assert_eq!(status(Ok(Vec::new()), &[], false), ConnectStatus::Ok);
    }

    fn named(guids: &[&str]) -> Vec<VirtualMachine> {
        let vm = |guid: &&str| VirtualMachine {
            guid: (*guid).into(),
            generation: 2,
            ..Default::default()
        };
        guids.iter().map(vm).collect()
    }

    #[test]
    fn an_outage_keeps_the_last_good_list() {
        let outage = || {
            Err(WmiError {
                hr: HRESULT(WBEM_E_PROVIDER_LOAD_FAILURE.0),
                context: "query".into(),
            }
            .into())
        };
        let mut cache = Cache::default();

        // Before the first good list nothing may count as deleted.
        let (status, current) = conclude(&mut cache, outage(), || true);
        assert!(matches!(status, ConnectStatus::Other(_)));
        assert!(!current && !cache.known);

        assert!(conclude(&mut cache, Ok(named(&["a", "b"])), || true).1);
        let good = cache.vms.clone();
        for failure in [outage(), Err(ServiceMissing.into())] {
            let verdict = conclude(&mut cache, failure, || true);
            assert_eq!(verdict, (ConnectStatus::Ok, false));
            assert!(Arc::ptr_eq(&good, &cache.vms));
        }
    }

    #[test]
    fn partial_answers_are_told_from_deletions() {
        let poll = |doubts: &mut HashMap<String, Instant>, vms, systems: &[&str], now| {
            let mut vms = vms;
            let systems = systems.iter().map(|g| g.to_string()).collect();
            let previous = named(&["a", "b"]);
            keep_doubtful(&previous, &mut vms, Some(&systems), doubts, now);
            vms.sort_by(|a, b| a.guid.cmp(&b.guid));
            let shown: Vec<_> = vms.iter().map(|vm| vm.guid.clone()).collect();
            assert!(vms.iter().all(|vm| vm.generation == 2));
            (shown.join(""), doubt_retry(doubts, now))
        };
        let start = Instant::now();
        let first = |vms, systems: &[&str]| poll(&mut HashMap::new(), vms, systems, start);
        let doubted = Some(DOUBT_RETRY);
        let shown = |list: &str, retry| (list.to_string(), retry);

        assert_eq!(first(named(&["a", "b"]), &["a", "b"]), shown("ab", None));
        assert_eq!(first(named(&["a"]), &["a"]), shown("a", None), "deleted");
        assert_eq!(
            first(named(&["a"]), &["a", "b"]),
            shown("ab", doubted),
            "missing from one list only"
        );
        assert_eq!(first(named(&["a", "b"]), &["a"]), shown("ab", doubted));
        assert_eq!(first(Vec::new(), &[]), shown("ab", doubted));
        let mut blank = named(&["a", "b"]);
        blank[1].generation = 0;
        assert_eq!(first(blank, &["a", "b"]), shown("ab", doubted));

        // A doubt holds back neither other VMs nor the next poll that settles it.
        let mut doubts = HashMap::new();
        let vms = named(&["b", "new"]);
        let step = poll(&mut doubts, vms, &["a", "b", "new"], start);
        assert_eq!(step, shown("abnew", doubted));
        let step = poll(&mut doubts, named(&["b"]), &["b"], start + DOUBT_RETRY);
        assert_eq!(step, shown("b", None));

        // A lasting doubt ends, even while other VMs keep raising new ones.
        let mut doubts = HashMap::new();
        poll(&mut doubts, named(&["b"]), &["a", "b"], start);
        let later = start + Duration::from_secs(2);
        let step = poll(&mut doubts, named(&["b"]), &["a", "b"], later);
        assert_eq!(step, shown("ab", Some(POLL_INTERVAL)));
        let step = poll(&mut doubts, Vec::new(), &["a", "b"], start + DOUBT_LIMIT);
        assert_eq!(step, shown("b", doubted));
    }

    #[test]
    fn carried_configuration_drops_what_every_poll_reads() {
        let old = VirtualMachine {
            notes: "kept".into(),
            pending_state_change: true,
            cpu_history_pct: vec![1],
            guest_ipv4: vec!["10.0.0.1".into()],
            network_adapters: vec![NetworkAdapter {
                switch_name: "kept".into(),
                ipv4: vec!["10.0.0.1".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let vm = configuration(&old);
        assert_eq!(vm.network_adapters[0].switch_name, "kept");
        assert!(vm.network_adapters[0].ipv4.is_empty() && vm.guest_ipv4.is_empty());
        assert!(!vm.pending_state_change && vm.cpu_history_pct.is_empty());
    }

    #[test]
    fn path_key_is_not_fooled_by_a_longer_key() {
        let path = r#"\\H\root:C.CreationClassName="Wrong",Name="Right""#;
        assert_eq!(path_key(path, "Name"), Some("Right"));
    }

    #[test]
    fn kvp_values_are_unescaped_and_may_be_absent() {
        let item = r#"<INSTANCE CLASSNAME="X"><PROPERTY NAME="Data" TYPE="string"></PROPERTY><PROPERTY NAME="Name" TYPE="string"><VALUE>a &amp;&#x41; &lt;b&gt; &bogus</VALUE></PROPERTY></INSTANCE>"#;
        assert_eq!(xml_property(item, "Data"), None);
        assert_eq!(
            xml_property(item, "Name").as_deref(),
            Some("a &A <b> &bogus")
        );
    }
}
