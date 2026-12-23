//! The live list of Hyper-V VMs and every operation on them.

mod config;
mod create;
mod network;
mod poll;
mod power;
mod security;
mod snapshots;
mod storage;

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use async_channel::{Receiver, Sender};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::System::Wmi::{WBEM_E_ACCESS_DENIED, WBEM_E_INVALID_NAMESPACE};

use crate::model::{VirtualMachine, VmState};
use crate::wmi::{Object, Scope, WmiError, is_transient, quote};

pub use config::*;
pub use create::*;
pub use security::*;
pub use storage::*;

const NAMESPACE: &str = r"root\virtualization\v2";

/// The shortest time a pending state stays visible, so fast changes still pulse.
const MIN_PENDING: Duration = Duration::from_millis(1200);

/// A job that reports no progress for this long is treated as failed.
const JOB_STALL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectStatus {
    Ok,
    HyperVUnavailable,
    AccessDenied,
    Other(String),
}

impl ConnectStatus {
    /// What to tell the user; empty when connected.
    pub fn message(&self) -> String {
        match self {
            Self::Ok => String::new(),
            Self::HyperVUnavailable => "Hyper-V isn't enabled on this PC. Turn it on in Windows \
                                        Features and restart hyprv."
                .into(),
            Self::AccessDenied => "hyprv can't access Hyper-V. Run it as administrator, or add \
                                   your account to the Hyper-V Administrators group and sign \
                                   back in."
                .into(),
            Self::Other(detail) => format!("Couldn't connect to Hyper-V on this PC. {detail}"),
        }
    }
}

impl From<&anyhow::Error> for ConnectStatus {
    fn from(error: &anyhow::Error) -> Self {
        match error.downcast_ref::<WmiError>().map(|e| e.hr.0) {
            Some(hr) if hr == WBEM_E_INVALID_NAMESPACE.0 => Self::HyperVUnavailable,
            Some(hr) if hr == WBEM_E_ACCESS_DENIED.0 || hr == E_ACCESSDENIED.0 => {
                Self::AccessDenied
            }
            _ => Self::Other(format!("{error:#}")),
        }
    }
}

/// Hyper-V accepted or may have accepted a request, but never said how it
/// ended. Not a failure: do not undo or repeat the request because of it.
#[derive(Clone, Debug)]
pub struct OutcomeUnknown {
    what: String,
}

impl std::fmt::Display for OutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Hyper-V stopped responding to the request to {}, so it may or may not have \
             completed. Check the virtual machine before you try again.",
            self.what
        )
    }
}

impl std::error::Error for OutcomeUnknown {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmEvent {
    /// The list from [`VmManager::all`] or the connection may differ.
    Changed,
    /// An operation went wrong after its caller moved on.
    Error {
        vm_name: String,
        message: String,
        /// It may have succeeded; see [`OutcomeUnknown`].
        outcome_unknown: bool,
    },
}

struct Connection {
    status: ConnectStatus,
    scope: Option<Scope>,
    service: Option<Object>,
}

struct Pending {
    state: VmState,
    since: Instant,
    label: String,
}

#[derive(Default)]
struct Cache {
    vms: Arc<Vec<VirtualMachine>>,
    /// Hyper-V has reported its VMs at least once.
    known: bool,
    /// Keyed by uppercase GUID.
    pending: HashMap<String, Pending>,
}

#[derive(Default)]
struct PollState {
    running: bool,
    stop: bool,
    kick: bool,
    requested: u64,
    serviced: u64,
    completed: u64,
}

#[derive(Default)]
struct PollSignal {
    state: Mutex<PollState>,
    changed: Condvar,
}

impl PollSignal {
    fn kick(&self) {
        lock(&self.state).kick = true;
        self.changed.notify_all();
    }

    fn stop(&self) {
        lock(&self.state).stop = true;
        self.changed.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct VmManager {
    /// Held across a connection attempt so that only one poller ever starts.
    connecting: Mutex<()>,
    connection: Mutex<Connection>,
    cache: Mutex<Cache>,
    subscribers: Mutex<Vec<Sender<VmEvent>>>,
    signal: Arc<PollSignal>,
}

impl Drop for VmManager {
    fn drop(&mut self) {
        self.signal.stop();
    }
}

impl VmManager {
    /// Connects to Hyper-V and starts polling. Blocks for the connection. A
    /// failure is reported by [`connect_status`](Self::connect_status).
    pub fn start() -> Arc<Self> {
        let manager = Arc::new(Self {
            connecting: Mutex::new(()),
            connection: Mutex::new(Connection {
                status: ConnectStatus::Other(String::new()),
                scope: None,
                service: None,
            }),
            cache: Mutex::default(),
            subscribers: Mutex::default(),
            signal: Arc::default(),
        });
        manager.retry_connect();
        manager
    }

    pub fn connect_status(&self) -> ConnectStatus {
        lock(&self.connection).status.clone()
    }

    /// Tries to connect again. Returns whether the manager is now connected.
    pub fn retry_connect(self: &Arc<Self>) -> bool {
        const RECHECK: Duration = Duration::from_secs(15);
        let _attempt = lock(&self.connecting);
        if self.connect_status() == ConnectStatus::Ok {
            return true;
        }
        if lock(&self.connection).scope.is_some() {
            // The poller is running and denied access; its next cycle decides.
            self.kick_poll_and_wait(RECHECK);
            return self.connect_status() == ConnectStatus::Ok;
        }
        let scope = Scope::connect(NAMESPACE);
        // Held while the poller starts: its first verdict must come after this one.
        let mut connection = lock(&self.connection);
        let connected = scope.and_then(|scope| {
            poll::spawn(self, &scope)?;
            Ok(scope)
        });
        match connected {
            Ok(scope) => {
                crate::log!("[vmm] connected to {NAMESPACE}");
                connection.status = ConnectStatus::Ok;
                connection.scope = Some(scope);
                true
            }
            Err(e) => {
                crate::log!("[vmm] connect failed: {e:#}");
                connection.status = ConnectStatus::from(&e);
                false
            }
        }
    }

    /// The current VMs, sorted by name.
    pub fn all(&self) -> Arc<Vec<VirtualMachine>> {
        lock(&self.cache).vms.clone()
    }

    pub fn by_guid(&self, guid: &str) -> Option<VirtualMachine> {
        self.all()
            .iter()
            .find(|vm| vm.guid.eq_ignore_ascii_case(guid))
            .cloned()
    }

    /// True once Hyper-V has reported its VMs. Until then a VM missing from
    /// [`all`](Self::all) is merely unread, not deleted.
    pub fn has_first_snapshot(&self) -> bool {
        lock(&self.cache).known
    }

    /// True once a poll has ended, whether or not it could read the VMs.
    pub fn has_polled(&self) -> bool {
        lock(&self.signal.state).completed > 0
    }

    /// Adds a subscriber. Dropping the receiver removes it.
    pub fn events(&self) -> Receiver<VmEvent> {
        let (sender, receiver) = async_channel::unbounded();
        lock(&self.subscribers).push(sender);
        receiver
    }

    pub fn kick_poll(&self) {
        self.signal.kick();
    }

    /// Blocks until a poll cycle that began after this call completes, so the
    /// cache reflects every change made before it. Returns false on timeout.
    pub fn kick_poll_and_wait(&self, timeout: Duration) -> bool {
        let mut state = lock(&self.signal.state);
        if !state.running {
            return false;
        }
        state.requested += 1;
        state.kick = true;
        let request = state.requested;
        self.signal.changed.notify_all();
        let (state, _) = self
            .signal
            .changed
            .wait_timeout_while(state, timeout, |s| s.serviced < request && !s.stop)
            .unwrap_or_else(PoisonError::into_inner);
        state.serviced >= request
    }

    pub(crate) fn scope(&self) -> Result<Scope> {
        let connection = lock(&self.connection);
        connection
            .scope
            .clone()
            .ok_or_else(|| anyhow!(connection.status.message()))
    }

    /// `Msvm_VirtualSystemManagementService`.
    pub(crate) fn service(&self) -> Result<Object> {
        if let Some(service) = &lock(&self.connection).service {
            return Ok(service.clone());
        }
        let service = self
            .scope()?
            .instance_of("Msvm_VirtualSystemManagementService")
            .with_context(|| match self.connect_status() {
                ConnectStatus::Ok => "The Hyper-V management service isn't available.".into(),
                status => status.message(),
            })?;
        lock(&self.connection).service = Some(service.clone());
        Ok(service)
    }

    pub(crate) fn computer_system(&self, guid: &str) -> Result<Object> {
        self.scope()?
            .query_one(&format!(
                "SELECT * FROM Msvm_ComputerSystem WHERE Name={}",
                quote(guid)
            ))?
            .ok_or_else(|| anyhow!("The virtual machine no longer exists."))
    }

    /// The live configuration, as opposed to a snapshot's.
    pub(crate) fn realized_vssd(&self, guid: &str) -> Result<Object> {
        self.scope()?
            .query_one(&format!(
                "SELECT * FROM Msvm_VirtualSystemSettingData \
                 WHERE VirtualSystemType='Microsoft:Hyper-V:System:Realized' AND InstanceID={}",
                quote(&format!("Microsoft:{guid}"))
            ))?
            .ok_or_else(|| anyhow!("The virtual machine no longer exists."))
    }

    /// Checks a method's out-parameters and waits for the job it started, if
    /// any. `what` completes the sentence "Couldn't ...", such as "rename the
    /// virtual machine". Hyper-V's own description wins over it when present.
    pub(crate) fn finish(&self, what: &str, out: &Object) -> Result<()> {
        const JOB_STARTED: u32 = 4096;
        match out.get::<u32>("ReturnValue")?.unwrap_or(0) {
            0 => Ok(()),
            JOB_STARTED => match out.get::<String>("Job")? {
                Some(path) => self.wait_for_job(what, &path),
                None => Ok(()),
            },
            code => bail!("Couldn't {what}. Hyper-V returned error {code}."),
        }
    }

    fn wait_for_job(&self, what: &str, path: &str) -> Result<()> {
        let scope = self.scope()?;
        await_job(what, JOB_STALL, || {
            let job = scope.get(path)?;
            Ok(Job {
                state: job.get("JobState")?.unwrap_or(0),
                code: job.get("ErrorCode")?.unwrap_or(0),
                description: job.get("ErrorDescription")?.unwrap_or_default(),
                percent: job.get("PercentComplete")?,
            })
        })
    }

    fn call_service(
        &self,
        what: &str,
        method: &str,
        fill: impl FnOnce(&Object) -> Result<()>,
    ) -> Result<()> {
        let service = self.service()?;
        let params = service.params(method)?;
        fill(&params)?;
        let out = service.call(method, Some(&params)).map_err(|e| {
            if is_transient(&e) {
                crate::log!("[vmm] {method}: {e:#}");
                OutcomeUnknown { what: what.into() }.into()
            } else {
                e.context(format!("Couldn't {what}"))
            }
        })?;
        self.finish(what, &out)
    }

    pub(crate) fn modify_system(&self, what: &str, vssd: &Object) -> Result<()> {
        self.call_service(what, "ModifySystemSettings", |params| {
            params.set("SystemSettings", vssd.cim_xml()?)
        })
    }

    pub(crate) fn modify_resource(&self, what: &str, rasd: &Object) -> Result<()> {
        self.call_service(what, "ModifyResourceSettings", |params| {
            params.set("ResourceSettings", &[rasd.cim_xml()?])
        })
    }

    pub(crate) fn add_resource(&self, what: &str, vssd: &Object, rasd: &Object) -> Result<()> {
        self.call_service(what, "AddResourceSettings", |params| {
            params.set("AffectedConfiguration", vssd.path()?)?;
            params.set("ResourceSettings", &[rasd.cim_xml()?])
        })
    }

    pub(crate) fn remove_resource(&self, what: &str, path: &str) -> Result<()> {
        self.call_service(what, "RemoveResourceSettings", |params| {
            params.set("ResourceSettings", &[path])
        })
    }

    /// Shows the VM as busy from now until its state moves, or, when `label`
    /// is set, until [`clear_pending`](Self::clear_pending).
    pub(crate) fn mark_pending(&self, guid: &str, label: Option<&str>) {
        let label = label.unwrap_or_default();
        {
            let mut cache = lock(&self.cache);
            let mut state = VmState::Unknown;
            if let Some(vm) = cached_vm(&mut cache.vms, guid) {
                state = vm.state;
                vm.pending_state_change = true;
                vm.pending_job_label = label.into();
                if vm.status_text.is_empty() {
                    vm.status_text = label.into();
                }
            }
            cache.pending.insert(
                guid.to_ascii_uppercase(),
                Pending {
                    state,
                    since: Instant::now(),
                    label: label.into(),
                },
            );
        }
        self.notify_changed();
    }

    /// Call when the operation ends. Blocks until the pending state has been
    /// visible for [`MIN_PENDING`]. To have the result on screen when the
    /// label goes away, call [`kick_poll_and_wait`](Self::kick_poll_and_wait) first.
    pub(crate) fn clear_pending(&self, guid: &str) {
        let key = guid.to_ascii_uppercase();
        let since = lock(&self.cache).pending.get(&key).map(|p| p.since);
        if let Some(since) = since {
            std::thread::sleep(MIN_PENDING.saturating_sub(since.elapsed()));
        }
        let changed = {
            let mut cache = lock(&self.cache);
            // A newer operation on the same VM owns the pending state now.
            if cache
                .pending
                .get(&key)
                .is_some_and(|p| Some(p.since) != since)
            {
                return;
            }
            let removed = cache.pending.remove(&key);
            let label = removed.as_ref().map_or("", |p| p.label.as_str());
            let stale = cache.vms.iter().any(|vm| {
                vm.guid.eq_ignore_ascii_case(guid)
                    && (vm.pending_state_change || !vm.pending_job_label.is_empty())
            });
            if stale && let Some(vm) = cached_vm(&mut cache.vms, guid) {
                vm.pending_state_change = false;
                vm.pending_job_label.clear();
                if vm.status_text == label {
                    vm.status_text.clear();
                }
            }
            stale || removed.is_some()
        };
        if changed {
            self.notify_changed();
        }
    }

    /// Tells every subscriber that an operation on this VM went wrong.
    pub(crate) fn report_error(&self, guid: &str, error: &anyhow::Error) {
        let message = format!("{error:#}");
        let vm_name = self
            .all()
            .iter()
            .find(|vm| vm.guid.eq_ignore_ascii_case(guid))
            .map(|vm| vm.element_name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| guid.into());
        crate::log!("[vmm] {vm_name}: {message}");
        // `notify_changed` skips non-empty queues, so a queue must never hold
        // an error without a `Changed` behind it.
        lock(&self.subscribers).retain(|subscriber| {
            subscriber
                .try_send(VmEvent::Error {
                    vm_name: vm_name.clone(),
                    message: message.clone(),
                    outcome_unknown: error.is::<OutcomeUnknown>(),
                })
                .and_then(|()| subscriber.try_send(VmEvent::Changed))
                .is_ok()
        });
    }

    fn notify_changed(&self) {
        lock(&self.subscribers).retain(|subscriber| {
            if subscriber.is_empty() {
                subscriber.try_send(VmEvent::Changed).is_ok()
            } else {
                !subscriber.is_closed()
            }
        });
    }
}

#[derive(Default)]
struct Job {
    state: u16,
    code: u32,
    description: String,
    percent: Option<u16>,
}

/// Waits until the job `fetch` reads has ended, or has shown no progress for
/// `stall`. Failing to read a job says nothing about how it went.
fn await_job(what: &str, stall: Duration, mut fetch: impl FnMut() -> Result<Job>) -> Result<()> {
    const COMPLETED: u16 = 7;
    const SERVICE: u16 = 11;
    let mut progress = None;
    let mut progressed = Instant::now();
    let mut lost = false;
    loop {
        match fetch() {
            Ok(job) if job.state >= COMPLETED && job.state != SERVICE => {
                if job.state == COMPLETED && job.code == 0 {
                    return Ok(());
                }
                let Job {
                    state,
                    code,
                    description,
                    ..
                } = job;
                crate::log!("[vmm] job failed ({what}): state={state} code={code} {description}");
                if !description.trim().is_empty() {
                    bail!(strip_vm_ids(&description));
                }
                bail!("Couldn't {what}. Hyper-V returned error {code}.");
            }
            Ok(job) => {
                lost = false;
                if job.percent != progress {
                    progress = job.percent;
                    progressed = Instant::now();
                }
            }
            Err(e) => {
                if !lost {
                    crate::log!("[vmm] lost the job ({what}): {e:#}");
                }
                lost = true;
            }
        }
        if progressed.elapsed() >= stall {
            if lost {
                return Err(OutcomeUnknown { what: what.into() }.into());
            }
            bail!("Couldn't {what}. The operation timed out.");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn cached_vm<'a>(
    vms: &'a mut Arc<Vec<VirtualMachine>>,
    guid: &str,
) -> Option<&'a mut VirtualMachine> {
    let index = vms
        .iter()
        .position(|vm| vm.guid.eq_ignore_ascii_case(guid))?;
    Arc::make_mut(vms).get_mut(index)
}

/// Hyper-V repeats " (Virtual machine ID <guid>)" on every line of a job
/// error. The UI already names the VM.
fn strip_vm_ids(description: &str) -> String {
    const MARKER: &str = "(Virtual machine ID ";
    let mut out = String::with_capacity(description.len());
    let mut rest = description;
    while let Some(start) = rest.find(MARKER) {
        let Some(length) = rest[start..].find(')') else {
            break;
        };
        let before = &rest[..start];
        out.push_str(before.strip_suffix(' ').unwrap_or(before));
        rest = &rest[start + length + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_that_cannot_be_read_is_not_a_failed_job() {
        let run = |stall, replies: Vec<Option<u16>>| {
            let mut replies = replies.into_iter();
            await_job("save the notes", stall, || {
                let state = replies.next().flatten().context("provider out")?;
                Ok(Job {
                    state,
                    ..Default::default()
                })
            })
        };
        let long = Duration::from_secs(60);
        assert!(run(long, vec![Some(4), None, None, Some(7)]).is_ok());

        let gone = run(Duration::ZERO, vec![None]).expect_err("unknown");
        assert!(gone.is::<OutcomeUnknown>());
        let failed = run(long, vec![None, Some(10)]).expect_err("failed");
        assert!(!failed.is::<OutcomeUnknown>());
    }
}
