//! User preferences, persisted as `settings.json`.
//!
//! Setters change memory and return; a thread writes the file 500 ms after the first change of a
//! burst. Keys this version does not know are kept and written back.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, KF_FLAG_CREATE, KF_FLAG_NO_PACKAGE_REDIRECTION, SHGetKnownFolderPath,
};

/// Length of the recently-opened list.
pub const MAX_RECENTS: usize = 10;

const SAVE_DELAY: Duration = Duration::from_millis(500);

/// The real `%LOCALAPPDATA%\hyprv`, also when running from an MSIX package.
pub fn default_dir() -> Result<PathBuf> {
    // Without NO_PACKAGE_REDIRECTION a packaged process gets its LocalCache folder, which the
    // manifest's write-virtualization exclusion does not cover.
    let flags = KF_FLAG_NO_PACKAGE_REDIRECTION | KF_FLAG_CREATE;
    let path = unsafe {
        let raw = SHGetKnownFolderPath(&FOLDERID_LocalAppData, flags, None)
            .context("Could not find the local application data folder")?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.as_ptr().cast()));
        path
    };
    let path = path.context("The local application data folder has an invalid name")?;
    Ok(PathBuf::from(path).join("hyprv"))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    /// Outer top left in screen pixels; `None` until first persisted.
    pub position: Option<(i32, i32)>,
    /// Outer size in pixels; 0 means the system default.
    pub width: i32,
    pub height: i32,
    /// Last width the user set, kept while the rail is hidden.
    pub rail_width: f64,
    pub flyout_width: f64,
    pub rail_visible: bool,
    pub flyout_visible: bool,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            position: None,
            width: 0,
            height: 0,
            rail_width: 190.0,
            flyout_width: 400.0,
            rail_visible: false,
            flyout_visible: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenTab {
    /// `welcome`, `vm`, `rdp` or `settings`.
    pub kind: String,
    /// `local` for welcome, the VM GUID, the host address, or `app` for settings.
    pub identifier: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecentKind {
    #[default]
    Vm,
    Remote,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recent {
    /// VM GUID, or the address of a remote host.
    pub guid: String,
    pub kind: RecentKind,
    pub last_opened: SystemTime,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Backdrop {
    #[default]
    Mica,
    Acrylic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
    Black,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Appearance {
    pub backdrop: Backdrop,
    pub theme: Theme,
    /// 0 is mostly wallpaper, 1 mostly tint. Applies while its backdrop is selected.
    pub acrylic_tint_opacity: f64,
    pub mica_tint_opacity: f64,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            backdrop: Backdrop::default(),
            theme: Theme::default(),
            acrylic_tint_opacity: 0.5,
            mica_tint_opacity: 0.5,
        }
    }
}

/// Discriminants match the `audioMode` byte sent to the RDP host process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum AudioMode {
    /// Play on this computer.
    #[default]
    Redirect = 0,
    PlayOnServer = 1,
    None = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdpOptions {
    pub audio_mode: AudioMode,
    pub redirect_clipboard: bool,
    pub redirect_drives: bool,
    pub redirect_devices: bool,
    pub redirect_smart_cards: bool,
    pub redirect_ports: bool,
    pub audio_capture_redirect: bool,
    /// Basic sessions only; an enhanced session follows the window.
    pub initial_desktop_width: u16,
    pub initial_desktop_height: u16,
    /// 16, 24 or 32.
    pub color_depth: u16,
    /// 100, 125, 150, 175 or 200; 0 follows the monitor.
    pub dpi_scale_override_percent: u16,
}

impl Default for RdpOptions {
    fn default() -> Self {
        Self {
            audio_mode: AudioMode::default(),
            redirect_clipboard: true,
            redirect_drives: false,
            redirect_devices: false,
            redirect_smart_cards: false,
            redirect_ports: false,
            audio_capture_redirect: false,
            initial_desktop_width: 1024,
            initial_desktop_height: 768,
            color_depth: 32,
            dpi_scale_override_percent: 0,
        }
    }
}

/// A machine reached by plain RDP. No password is ever stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteHost {
    /// May be empty; show the address then.
    pub name: String,
    /// Host name or IP; the key, compared without case.
    pub address: String,
    pub username: String,
    pub domain: String,
    pub port: u16,
    pub rdp: RdpOptions,
}

impl Default for RemoteHost {
    fn default() -> Self {
        Self {
            name: String::new(),
            address: String::new(),
            username: String::new(),
            domain: String::new(),
            port: 3389,
            rdp: RdpOptions::default(),
        }
    }
}

/// Shared as `Arc<Settings>`; dropping the last one writes pending changes.
pub struct Settings {
    shared: Arc<Shared>,
    saver: Option<JoinHandle<()>>,
    load_warning: Option<String>,
}

impl Settings {
    /// Reads `settings.json` in `dir`, creating the folder. Missing or damaged files give the
    /// defaults; a damaged one is first copied to `settings.corrupt.json`.
    pub fn load(dir: PathBuf) -> Arc<Settings> {
        let mut warnings = Vec::new();
        if let Err(e) = fs::create_dir_all(&dir) {
            warnings.push(format!("could not create {}: {e}", dir.display()));
        }
        let path = dir.join("settings.json");
        let mut state = State::default();
        let mut unpreserved = false;
        match read_document(&path) {
            Ok(Some(document)) => state = State::from_document(document),
            Ok(None) => {}
            Err(ReadError::Io(e)) => {
                unpreserved = true;
                warnings.push(format!("could not read {}: {e}", path.display()));
            }
            Err(ReadError::Corrupt(reason)) => match keep_copy(&path) {
                Ok(copy) => warnings.push(format!(
                    "{} is damaged ({reason}); using defaults, copy kept as {}",
                    path.display(),
                    copy.display()
                )),
                Err(e) => {
                    unpreserved = true;
                    warnings.push(format!(
                        "{} is damaged ({reason}); using defaults, copying it failed: {e}",
                        path.display()
                    ));
                }
            },
        }

        let shared = Arc::new(Shared {
            path,
            memory: Mutex::new(Memory {
                state,
                dirty: false,
                scheduled: false,
                shutdown: false,
            }),
            wake: Condvar::new(),
            disk: Mutex::new(Disk { unpreserved }),
        });
        let saver = thread::Builder::new().name("settings-save".into()).spawn({
            let shared = shared.clone();
            move || shared.save_loop()
        });
        if let Err(e) = &saver {
            warnings.push(format!("no save thread, saving only on exit: {e}"));
        }
        Arc::new(Settings {
            shared,
            saver: saver.ok(),
            load_warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
        })
    }

    /// What went wrong in [`Settings::load`], if anything.
    pub fn load_warning(&self) -> Option<&str> {
        self.load_warning.as_deref()
    }

    pub fn file_path(&self) -> &Path {
        &self.shared.path
    }

    /// Writes pending changes now. Call before exiting the process.
    pub fn flush(&self) {
        self.shared.save();
    }

    pub fn logging_enabled(&self) -> bool {
        self.read(|s| s.logging_enabled.load(Ordering::Relaxed))
    }

    pub fn set_logging_enabled(&self, on: bool) {
        self.update(|s| s.logging_enabled.swap(on, Ordering::Relaxed) != on);
    }

    pub(crate) fn logging_flag(&self) -> Arc<AtomicBool> {
        self.read(|s| s.logging_enabled.clone())
    }

    /// Opening a VM from a welcome tab leaves that tab open.
    pub fn keep_home_tab_open(&self) -> bool {
        self.read(|s| s.keep_home_tab_open)
    }

    pub fn set_keep_home_tab_open(&self, on: bool) {
        self.update(|s| replace(&mut s.keep_home_tab_open, on));
    }

    /// Launching reopens the tabs of the last run. They are saved either way.
    pub fn restore_open_tabs(&self) -> bool {
        self.read(|s| s.restore_open_tabs)
    }

    pub fn set_restore_open_tabs(&self, on: bool) {
        self.update(|s| replace(&mut s.restore_open_tabs, on));
    }

    pub fn debugger_enabled(&self) -> bool {
        self.read(|s| s.debugger_enabled)
    }

    pub fn set_debugger_enabled(&self, on: bool) {
        self.update(|s| replace(&mut s.debugger_enabled, on));
    }

    pub fn debugger_exe(&self) -> String {
        self.read(|s| s.debugger_exe.clone())
    }

    pub fn set_debugger_exe(&self, exe: &str) {
        self.update(|s| replace(&mut s.debugger_exe, exe.to_owned()));
    }

    /// The VM's own debugger, empty when it uses the global one.
    pub fn vm_debugger_exe(&self, guid: &str) -> String {
        self.vm(guid, |p| p.debugger_exe.clone())
            .unwrap_or_default()
    }

    /// Empty means the VM has no debugger configured.
    pub fn vm_debugger_args(&self, guid: &str) -> String {
        self.vm(guid, |p| p.debugger_args.clone())
            .unwrap_or_default()
    }

    /// The VM's own debugger, or the global one.
    pub fn effective_debugger_exe(&self, guid: &str) -> String {
        self.vm(guid, |p| {
            p.debugger_exe.clone().filter(|exe| !exe.is_empty())
        })
        .unwrap_or_else(|| self.debugger_exe())
    }

    pub fn set_vm_debugger(&self, guid: &str, exe_override: Option<&str>, args: Option<&str>) {
        let owned = |s: Option<&str>| s.filter(|s| !s.is_empty()).map(str::to_owned);
        let (exe, args) = (owned(exe_override), owned(args));
        self.update_vm(guid, |p| {
            let exe_changed = replace(&mut p.debugger_exe, exe);
            replace(&mut p.debugger_args, args) || exe_changed
        });
    }

    pub fn window_geometry(&self) -> Window {
        self.read(|s| s.window.clone())
    }

    pub fn set_window_geometry(&self, window: &Window) {
        self.update(|s| replace(&mut s.window, window.clone()));
    }

    /// Most recent first.
    pub fn recents(&self) -> Vec<Recent> {
        self.read(|s| values(&s.recents))
    }

    /// Moves `key` to the front, adding it if new.
    pub fn bump_recent(&self, key: &str, kind: RecentKind) {
        if key.is_empty() {
            return;
        }
        self.update(|s| {
            let extra = s
                .recents
                .iter()
                .position(|r| r.value.guid.eq_ignore_ascii_case(key))
                .map_or(Value::Null, |at| s.recents.remove(at).extra);
            let value = Recent {
                guid: key.to_owned(),
                kind,
                last_opened: SystemTime::now(),
            };
            s.recents.insert(0, Kept { value, extra });
            s.recents.truncate(MAX_RECENTS);
            true
        });
    }

    pub fn forget_recent(&self, key: &str) {
        self.update(|s| remove_where(&mut s.recents, |r| r.guid.eq_ignore_ascii_case(key)));
    }

    pub fn open_tabs(&self) -> Vec<OpenTab> {
        self.read(|s| values(&s.open_tabs))
    }

    pub fn selected_tab_index(&self) -> Option<usize> {
        self.read(|s| s.selected_tab_index)
    }

    pub fn set_open_tabs(&self, tabs: &[OpenTab], selected_index: Option<usize>) {
        self.update(|s| {
            let selection_changed = replace(&mut s.selected_tab_index, selected_index);
            if s.open_tabs.iter().map(|t| &t.value).eq(tabs) {
                return selection_changed;
            }
            s.open_tabs = tabs
                .iter()
                .map(|tab| Kept {
                    value: tab.clone(),
                    extra: s
                        .open_tabs
                        .iter()
                        .find(|old| old.value == *tab)
                        .map_or(Value::Null, |old| old.extra.clone()),
                })
                .collect();
            true
        });
    }

    /// In the order they were added.
    pub fn remote_hosts(&self) -> Vec<RemoteHost> {
        self.read(|s| values(&s.remote_hosts))
    }

    pub fn find_remote_host(&self, address: &str) -> Option<RemoteHost> {
        self.read(|s| {
            s.remote_hosts
                .iter()
                .find(|h| h.value.address.eq_ignore_ascii_case(address))
                .map(|h| h.value.clone())
        })
    }

    /// Replaces the host at `original_address`, whose address may change, or without one the host
    /// at `host.address`. Adds the host when there is none to replace.
    pub fn add_or_update_remote_host(&self, original_address: Option<&str>, host: &RemoteHost) {
        if host.address.is_empty() {
            return;
        }
        let key = original_address
            .filter(|a| !a.is_empty())
            .unwrap_or(&host.address);
        self.update(|s| {
            let existing = s
                .remote_hosts
                .iter_mut()
                .find(|h| h.value.address.eq_ignore_ascii_case(key));
            match existing {
                Some(existing) => replace(&mut existing.value, host.clone()),
                None => {
                    s.remote_hosts.push(Kept {
                        value: host.clone(),
                        extra: Value::Null,
                    });
                    true
                }
            }
        });
    }

    pub fn remove_remote_host(&self, address: &str) {
        self.update(|s| {
            remove_where(&mut s.remote_hosts, |h| {
                h.address.eq_ignore_ascii_case(address)
            })
        });
    }

    pub fn appearance_pref(&self) -> Appearance {
        self.read(|s| s.appearance)
    }

    pub fn set_appearance(&self, appearance: &Appearance) {
        self.update(|s| replace(&mut s.appearance, *appearance));
    }

    /// Whether to use an enhanced session when the VM offers one. On unless turned off.
    pub fn enhanced_session_pref(&self, vm_guid: &str) -> bool {
        self.vm(vm_guid, |p| p.enhanced_session).unwrap_or(true)
    }

    pub fn set_enhanced_session_pref(&self, vm_guid: &str, on: bool) {
        self.update_vm(vm_guid, |p| replace(&mut p.enhanced_session, Some(on)));
    }

    /// Whether the VM was ever seen offering an enhanced session; true for one never observed.
    pub fn enhanced_session_ever_supported(&self, vm_guid: &str) -> bool {
        self.vm(vm_guid, |p| p.enhanced_session_supported)
            .unwrap_or(true)
    }

    pub fn observe_enhanced_support(&self, vm_guid: &str) {
        self.update_vm(vm_guid, |p| {
            replace(&mut p.enhanced_session_supported, Some(true))
        });
    }

    /// Used by every VM without an override.
    pub fn rdp_defaults(&self) -> RdpOptions {
        self.read(|s| s.rdp_defaults)
    }

    pub fn set_rdp_defaults(&self, options: &RdpOptions) {
        self.update(|s| replace(&mut s.rdp_defaults, *options));
    }

    pub fn has_rdp_options_override(&self, vm_guid: &str) -> bool {
        self.vm(vm_guid, |p| p.rdp_options).is_some()
    }

    pub fn set_rdp_options_override(&self, vm_guid: &str, options: &RdpOptions) {
        self.update_vm(vm_guid, |p| replace(&mut p.rdp_options, Some(*options)));
    }

    pub fn clear_rdp_options_override(&self, vm_guid: &str) {
        let key = vm_guid.to_ascii_lowercase();
        self.update(|s| {
            // A leftover object of unknown keys would load as an override again.
            let forgotten = forget(&mut s.extra, &["vmPrefs", &key], "rdpOptions");
            let cleared = s
                .vm_prefs
                .get_mut(&key)
                .is_some_and(|p| p.rdp_options.take().is_some());
            cleared || forgotten
        });
    }

    /// The VM's override, or the defaults.
    pub fn rdp_options_for(&self, vm_guid: &str) -> RdpOptions {
        self.vm(vm_guid, |p| p.rdp_options)
            .unwrap_or_else(|| self.rdp_defaults())
    }

    /// Forgets everything stored for a VM, for when it is deleted.
    pub fn clear_vm_prefs(&self, vm_guid: &str) {
        let key = vm_guid.to_ascii_lowercase();
        self.update(|s| {
            let forgotten = forget(&mut s.extra, &["vmPrefs"], &key);
            s.vm_prefs.remove(&key).is_some() || forgotten
        });
    }

    /// Whether to ask before the action `key`, such as `deleteVm`.
    pub fn confirmation_enabled(&self, key: &str) -> bool {
        self.read(|s| s.confirmations.get(key).copied())
            .unwrap_or_else(|| default_confirmation_enabled(key))
    }

    pub fn set_confirmation_enabled(&self, key: &str, on: bool) {
        self.update(|s| s.confirmations.insert(key.to_owned(), on) != Some(on));
    }

    pub fn clear_confirmation_override(&self, key: &str) {
        self.update(|s| {
            let forgotten = forget(&mut s.extra, &["confirmations"], key);
            s.confirmations.remove(key).is_some() || forgotten
        });
    }

    fn read<R>(&self, read: impl FnOnce(&State) -> R) -> R {
        read(&lock(&self.shared.memory).state)
    }

    /// `change` returns whether anything changed; only then is a save scheduled.
    fn update(&self, change: impl FnOnce(&mut State) -> bool) {
        let mut memory = lock(&self.shared.memory);
        if change(&mut memory.state) {
            memory.dirty = true;
            memory.scheduled = true;
            drop(memory);
            self.shared.wake.notify_one();
        }
    }

    fn vm<R>(&self, guid: &str, read: impl FnOnce(&VmPrefs) -> Option<R>) -> Option<R> {
        self.read(|s| read(s.vm_prefs.get(&guid.to_ascii_lowercase())?))
    }

    fn update_vm(&self, guid: &str, change: impl FnOnce(&mut VmPrefs) -> bool) {
        if !guid.is_empty() {
            self.update(|s| change(s.vm_prefs.entry(guid.to_ascii_lowercase()).or_default()));
        }
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        lock(&self.shared.memory).shutdown = true;
        self.shared.wake.notify_one();
        if let Some(saver) = self.saver.take() {
            // A panicked saver must not stop the final save.
            let _ = saver.join();
        }
        self.shared.save();
    }
}

/// Unknown actions ask: an extra dialog beats a silent destructive action.
fn default_confirmation_enabled(key: &str) -> bool {
    !matches!(
        key,
        "save" | "pause" | "startResume" | "takeSnapshot" | "toggleEnhancedSession"
    )
}

struct Shared {
    path: PathBuf,
    memory: Mutex<Memory>,
    wake: Condvar,
    /// Held for a whole save and taken before `memory`, so saves land in order.
    disk: Mutex<Disk>,
}

struct Memory {
    state: State,
    /// Differs from the file. Stays set after a failed save, for the next one to retry.
    dirty: bool,
    /// The save thread has work.
    scheduled: bool,
    shutdown: bool,
}

struct Disk {
    /// The file on disk held something that was neither loaded nor copied.
    unpreserved: bool,
}

impl Shared {
    fn save_loop(&self) {
        let mut memory = lock(&self.memory);
        loop {
            memory = self
                .wake
                .wait_while(memory, |m| !m.scheduled && !m.shutdown)
                .unwrap_or_else(PoisonError::into_inner);
            memory = self
                .wake
                .wait_timeout_while(memory, SAVE_DELAY, |m| !m.shutdown)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if memory.shutdown {
                return;
            }
            memory.scheduled = false;
            drop(memory);
            self.save();
            memory = lock(&self.memory);
        }
    }

    fn save(&self) {
        let mut disk = lock(&self.disk);
        let document = {
            let mut memory = lock(&self.memory);
            if !memory.dirty {
                return;
            }
            memory.dirty = false;
            memory.state.to_document()
        };
        if let Err(e) = self.write(&mut disk, &document) {
            lock(&self.memory).dirty = true;
            crate::log!("[settings] saving {} failed: {e}", self.path.display());
        }
    }

    fn write(&self, disk: &mut Disk, document: &Value) -> io::Result<()> {
        if disk.unpreserved {
            match keep_copy(&self.path) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => disk.unpreserved = false,
            }
        }
        let mut text = serde_json::to_vec_pretty(document)?;
        text.push(b'\n');
        let temporary = self.path.with_extension("json.tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(&text)?;
        // Without this a power loss can leave the renamed file full of zeros.
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &self.path)
    }
}

enum ReadError {
    Io(io::Error),
    Corrupt(String),
}

/// `None` when the file is missing or empty.
fn read_document(path: &Path) -> Result<Option<Value>, ReadError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ReadError::Io(e)),
    };
    // Some editors add a byte order mark.
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    if text.is_empty() {
        return Ok(None);
    }
    match serde_json::from_slice(text) {
        Ok(document @ Value::Object(_)) => Ok(Some(document)),
        Ok(_) => Err(ReadError::Corrupt("not a JSON object".into())),
        Err(e) => Err(ReadError::Corrupt(e.to_string())),
    }
}

/// Copies the file beside itself without replacing a different earlier copy.
fn keep_copy(path: &Path) -> io::Result<PathBuf> {
    let bytes = fs::read(path)?;
    let mut copy = path.with_extension("corrupt.json");
    let mut number = 1;
    loop {
        match OpenOptions::new().write(true).create_new(true).open(&copy) {
            Ok(mut file) => {
                file.write_all(&bytes)?;
                return Ok(copy);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if fs::read(&copy)? == bytes {
                    return Ok(copy);
                }
                number += 1;
                copy = path.with_extension(format!("corrupt-{number}.json"));
            }
            Err(e) => return Err(e),
        }
    }
}

/// An array element with the keys of its JSON object that this version does not know.
struct Kept<T> {
    value: T,
    extra: Value,
}

struct State {
    logging_enabled: Arc<AtomicBool>,
    keep_home_tab_open: bool,
    restore_open_tabs: bool,
    debugger_enabled: bool,
    debugger_exe: String,
    window: Window,
    open_tabs: Vec<Kept<OpenTab>>,
    selected_tab_index: Option<usize>,
    appearance: Appearance,
    rdp_defaults: RdpOptions,
    /// Only what the user set; the rest comes from [`default_confirmation_enabled`].
    confirmations: BTreeMap<String, bool>,
    /// Keyed by lowercase GUID.
    vm_prefs: BTreeMap<String, VmPrefs>,
    remote_hosts: Vec<Kept<RemoteHost>>,
    recents: Vec<Kept<Recent>>,
    /// Unknown keys of the root and of every object nested in it outside arrays.
    extra: Value,
}

#[derive(Default, PartialEq)]
struct VmPrefs {
    enhanced_session: Option<bool>,
    enhanced_session_supported: Option<bool>,
    debugger_exe: Option<String>,
    debugger_args: Option<String>,
    rdp_options: Option<RdpOptions>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            logging_enabled: Arc::new(AtomicBool::new(cfg!(debug_assertions))),
            keep_home_tab_open: false,
            restore_open_tabs: true,
            debugger_enabled: false,
            debugger_exe: "windbgx".into(),
            window: Window::default(),
            open_tabs: Vec::new(),
            selected_tab_index: None,
            appearance: Appearance::default(),
            rdp_defaults: RdpOptions::default(),
            confirmations: BTreeMap::new(),
            vm_prefs: BTreeMap::new(),
            remote_hosts: Vec::new(),
            recents: Vec::new(),
            extra: Value::Null,
        }
    }
}

impl State {
    fn from_document(mut document: Value) -> Self {
        if let Some(Value::Object(prefs)) = document.get_mut("vmPrefs") {
            *prefs = std::mem::take(prefs)
                .into_iter()
                .map(|(guid, value)| (guid.to_ascii_lowercase(), value))
                .collect();
        }

        let mut state = State::default();
        if let Some(on) = boolean(&document["diagnostics"], "loggingEnabled") {
            state.logging_enabled.store(on, Ordering::Relaxed);
        }
        if let Some(on) = boolean(&document["general"], "keepHomeTabOpen") {
            state.keep_home_tab_open = on;
        }
        if let Some(on) = boolean(&document["general"], "restoreOpenTabs") {
            state.restore_open_tabs = on;
        }
        let debugger = &document["debugger"];
        if let Some(on) = boolean(debugger, "enabled") {
            state.debugger_enabled = on;
        }
        if let Some(exe) = string(debugger, "exe") {
            state.debugger_exe = exe;
        }
        state.window = window_from_json(&document["window"]);
        state.open_tabs = array(&document["openTabs"], open_tab_from_json, open_tab_to_json);
        if document["openTabs"].is_array() {
            state.selected_tab_index = number(&document, "selectedTabIndex")
                .filter(|index| *index >= 0.0)
                .map(|index| index as usize);
        }
        state.appearance = appearance_from_json(&document["appearance"]);
        state.rdp_defaults = rdp_from_json(&document["rdpDefaults"], RdpOptions::default());
        // Keys missing from an override or a host come from the user's defaults.
        let defaults = state.rdp_defaults;
        state.confirmations = entries(&document["confirmations"])
            .filter_map(|(key, on)| Some((key.clone(), on.as_bool()?)))
            .collect();
        state.vm_prefs = entries(&document["vmPrefs"])
            .map(|(guid, value)| (guid.clone(), vm_prefs_from_json(value, defaults)))
            .collect();
        state.remote_hosts = array(
            &document["remoteHosts"],
            |value| remote_host_from_json(value, defaults),
            remote_host_to_json,
        );
        state.recents = array(&document["recents"], recent_from_json, recent_to_json);
        state.recents.truncate(MAX_RECENTS);

        strip_known(&mut document, &state.to_document());
        state.extra = document;
        state
    }

    fn to_document(&self) -> Value {
        let vm_prefs: Map<String, Value> = self
            .vm_prefs
            .iter()
            .filter(|(_, prefs)| **prefs != VmPrefs::default())
            .map(|(guid, prefs)| (guid.clone(), vm_prefs_to_json(prefs)))
            .collect();
        let mut document = json!({
            "version": 1,
            "diagnostics": { "loggingEnabled": self.logging_enabled.load(Ordering::Relaxed) },
            "general": {
                "keepHomeTabOpen": self.keep_home_tab_open,
                "restoreOpenTabs": self.restore_open_tabs,
            },
            "debugger": { "enabled": self.debugger_enabled, "exe": self.debugger_exe },
            "window": window_to_json(&self.window),
            "openTabs": to_array(&self.open_tabs, open_tab_to_json),
            "selectedTabIndex": self.selected_tab_index.map_or(-1, |index| index as i64),
            "appearance": appearance_to_json(&self.appearance),
            "rdpDefaults": rdp_to_json(&self.rdp_defaults),
            "confirmations": self.confirmations,
            "vmPrefs": vm_prefs,
            "remoteHosts": to_array(&self.remote_hosts, remote_host_to_json),
            "recents": to_array(&self.recents, recent_to_json),
        });
        merge(&mut document, &self.extra);
        document
    }
}

fn window_from_json(value: &Value) -> Window {
    let default = Window::default();
    let int = |key| number(value, key).map(|v| v as i32);
    Window {
        position: int("x").zip(int("y")),
        width: int("width").unwrap_or(default.width),
        height: int("height").unwrap_or(default.height),
        rail_width: number(value, "railWidth").unwrap_or(default.rail_width),
        flyout_width: number(value, "flyoutWidth").unwrap_or(default.flyout_width),
        rail_visible: boolean(value, "railVisible").unwrap_or(default.rail_visible),
        flyout_visible: boolean(value, "flyoutVisible").unwrap_or(default.flyout_visible),
    }
}

fn window_to_json(window: &Window) -> Value {
    let mut map = Map::new();
    if let Some((x, y)) = window.position {
        map.insert("x".into(), x.into());
        map.insert("y".into(), y.into());
    }
    map.insert("width".into(), window.width.into());
    map.insert("height".into(), window.height.into());
    map.insert("railWidth".into(), real(window.rail_width));
    map.insert("flyoutWidth".into(), real(window.flyout_width));
    map.insert("railVisible".into(), window.rail_visible.into());
    map.insert("flyoutVisible".into(), window.flyout_visible.into());
    Value::Object(map)
}

fn open_tab_from_json(value: &Value) -> Option<OpenTab> {
    Some(OpenTab {
        kind: string(value, "type").filter(|kind| !kind.is_empty())?,
        identifier: string(value, "identifier").unwrap_or_default(),
    })
}

fn open_tab_to_json(tab: &OpenTab) -> Value {
    json!({ "type": tab.kind, "identifier": tab.identifier })
}

fn recent_from_json(value: &Value) -> Option<Recent> {
    let remote = string(value, "kind").is_some_and(|kind| kind.eq_ignore_ascii_case("remote"));
    Some(Recent {
        guid: string(value, "guid").filter(|guid| !guid.is_empty())?,
        kind: if remote {
            RecentKind::Remote
        } else {
            RecentKind::Vm
        },
        last_opened: number(value, "lastOpened")
            .and_then(|micros| {
                UNIX_EPOCH.checked_add(Duration::from_micros(micros.max(0.0) as u64))
            })
            .unwrap_or(UNIX_EPOCH),
    })
}

fn recent_to_json(recent: &Recent) -> Value {
    let since_epoch = recent.last_opened.duration_since(UNIX_EPOCH);
    json!({
        "guid": recent.guid,
        "kind": match recent.kind {
            RecentKind::Vm => "vm",
            RecentKind::Remote => "remote",
        },
        "lastOpened": since_epoch.unwrap_or_default().as_micros() as u64,
    })
}

fn appearance_from_json(value: &Value) -> Appearance {
    let default = Appearance::default();
    let opacity = |key, default| number(value, key).map_or(default, |v| v.clamp(0.0, 1.0));
    Appearance {
        backdrop: match value["backdrop"].as_str() {
            Some("acrylic") => Backdrop::Acrylic,
            _ => Backdrop::Mica,
        },
        theme: match value["theme"].as_str() {
            Some("light") => Theme::Light,
            Some("dark") => Theme::Dark,
            Some("black") => Theme::Black,
            _ => Theme::System,
        },
        acrylic_tint_opacity: opacity("acrylicTintOpacity", default.acrylic_tint_opacity),
        mica_tint_opacity: opacity("micaTintOpacity", default.mica_tint_opacity),
    }
}

fn appearance_to_json(appearance: &Appearance) -> Value {
    json!({
        "backdrop": match appearance.backdrop {
            Backdrop::Mica => "mica",
            Backdrop::Acrylic => "acrylic",
        },
        "theme": match appearance.theme {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
            Theme::Black => "black",
        },
        "acrylicTintOpacity": real(appearance.acrylic_tint_opacity),
        "micaTintOpacity": real(appearance.mica_tint_opacity),
    })
}

fn rdp_from_json(value: &Value, defaults: RdpOptions) -> RdpOptions {
    let flag = |key, default| boolean(value, key).unwrap_or(default);
    let size =
        |key, default, min, max| number(value, key).map_or(default, |v| v.clamp(min, max) as u16);
    let snapped = |key, default, allowed: &[u16], fallback| {
        number(value, key).map_or(default, |v| {
            let v = v as u16;
            if allowed.contains(&v) { v } else { fallback }
        })
    };
    RdpOptions {
        audio_mode: match string(value, "audioMode").as_deref() {
            None => defaults.audio_mode,
            Some("playOnServer") => AudioMode::PlayOnServer,
            Some("none") => AudioMode::None,
            Some(_) => AudioMode::Redirect,
        },
        redirect_clipboard: flag("redirectClipboard", defaults.redirect_clipboard),
        redirect_drives: flag("redirectDrives", defaults.redirect_drives),
        redirect_devices: flag("redirectDevices", defaults.redirect_devices),
        redirect_smart_cards: flag("redirectSmartCards", defaults.redirect_smart_cards),
        redirect_ports: flag("redirectPorts", defaults.redirect_ports),
        audio_capture_redirect: flag("audioCaptureRedirect", defaults.audio_capture_redirect),
        initial_desktop_width: size(
            "initialDesktopWidth",
            defaults.initial_desktop_width,
            320.0,
            7680.0,
        ),
        initial_desktop_height: size(
            "initialDesktopHeight",
            defaults.initial_desktop_height,
            240.0,
            4320.0,
        ),
        color_depth: snapped("colorDepth", defaults.color_depth, &[16, 24, 32], 32),
        dpi_scale_override_percent: snapped(
            "dpiScaleOverridePercent",
            defaults.dpi_scale_override_percent,
            &[0, 100, 125, 150, 175, 200],
            0,
        ),
    }
}

fn rdp_to_json(options: &RdpOptions) -> Value {
    json!({
        "audioMode": match options.audio_mode {
            AudioMode::Redirect => "redirect",
            AudioMode::PlayOnServer => "playOnServer",
            AudioMode::None => "none",
        },
        "redirectClipboard": options.redirect_clipboard,
        "redirectDrives": options.redirect_drives,
        "redirectDevices": options.redirect_devices,
        "redirectSmartCards": options.redirect_smart_cards,
        "redirectPorts": options.redirect_ports,
        "audioCaptureRedirect": options.audio_capture_redirect,
        "initialDesktopWidth": options.initial_desktop_width,
        "initialDesktopHeight": options.initial_desktop_height,
        "colorDepth": options.color_depth,
        "dpiScaleOverridePercent": options.dpi_scale_override_percent,
    })
}

fn vm_prefs_from_json(value: &Value, defaults: RdpOptions) -> VmPrefs {
    let rdp = &value["rdpOptions"];
    VmPrefs {
        enhanced_session: boolean(value, "enhancedSession"),
        enhanced_session_supported: boolean(value, "enhancedSessionSupported"),
        debugger_exe: string(value, "debuggerExe"),
        debugger_args: string(value, "debuggerArgs"),
        rdp_options: rdp.is_object().then(|| rdp_from_json(rdp, defaults)),
    }
}

fn vm_prefs_to_json(prefs: &VmPrefs) -> Value {
    let mut map = Map::new();
    if let Some(on) = prefs.enhanced_session {
        map.insert("enhancedSession".into(), on.into());
    }
    if let Some(on) = prefs.enhanced_session_supported {
        map.insert("enhancedSessionSupported".into(), on.into());
    }
    if let Some(exe) = &prefs.debugger_exe {
        map.insert("debuggerExe".into(), exe.as_str().into());
    }
    if let Some(args) = &prefs.debugger_args {
        map.insert("debuggerArgs".into(), args.as_str().into());
    }
    if let Some(options) = &prefs.rdp_options {
        map.insert("rdpOptions".into(), rdp_to_json(options));
    }
    Value::Object(map)
}

fn remote_host_from_json(value: &Value, defaults: RdpOptions) -> Option<RemoteHost> {
    Some(RemoteHost {
        name: string(value, "name").unwrap_or_default(),
        address: string(value, "address").filter(|address| !address.is_empty())?,
        username: string(value, "username").unwrap_or_default(),
        domain: string(value, "domain").unwrap_or_default(),
        port: number(value, "port")
            .filter(|port| (1.0..=65535.0).contains(port))
            .map_or(3389, |port| port as u16),
        rdp: rdp_from_json(&value["rdp"], defaults),
    })
}

fn remote_host_to_json(host: &RemoteHost) -> Value {
    json!({
        "name": host.name,
        "address": host.address,
        "username": host.username,
        "domain": host.domain,
        "port": host.port,
        "rdp": rdp_to_json(&host.rdp),
    })
}

fn boolean(value: &Value, key: &str) -> Option<bool> {
    value.get(key)?.as_bool()
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value.get(key)?.as_f64()
}

fn string(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::to_owned)
}

fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

/// Whole numbers without a fraction, as in `190` rather than `190.0`.
fn real(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        (value as i64).into()
    } else {
        value.into()
    }
}

fn array<T>(
    value: &Value,
    from_json: impl Fn(&Value) -> Option<T>,
    to_json: impl Fn(&T) -> Value,
) -> Vec<Kept<T>> {
    let elements = value.as_array().into_iter().flatten();
    elements
        .filter_map(|element| {
            let value = from_json(element)?;
            let mut extra = element.clone();
            strip_known(&mut extra, &to_json(&value));
            Some(Kept { value, extra })
        })
        .collect()
}

fn to_array<T>(kept: &[Kept<T>], to_json: impl Fn(&T) -> Value) -> Vec<Value> {
    kept.iter()
        .map(|kept| {
            let mut value = to_json(&kept.value);
            merge(&mut value, &kept.extra);
            value
        })
        .collect()
}

fn values<T: Clone>(kept: &[Kept<T>]) -> Vec<T> {
    kept.iter().map(|kept| kept.value.clone()).collect()
}

/// Reduces `loaded` to the keys `known` lacks, at every object level. False when none are left.
fn strip_known(loaded: &mut Value, known: &Value) -> bool {
    match (loaded, known) {
        (Value::Object(loaded), Value::Object(known)) => {
            loaded
                .retain(|key, value| known.get(key).is_none_or(|known| strip_known(value, known)));
            !loaded.is_empty()
        }
        _ => false,
    }
}

/// Adds the keys of `extra` that `document` lacks, at every object level.
fn merge(document: &mut Value, extra: &Value) {
    if let (Value::Object(document), Value::Object(extra)) = (document, extra) {
        for (key, value) in extra {
            match document.get_mut(key) {
                Some(existing) => merge(existing, value),
                None => {
                    document.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

/// Removes `key` from the object reached through `parents`.
fn forget(extra: &mut Value, parents: &[&str], key: &str) -> bool {
    parents
        .iter()
        .try_fold(extra, |value, parent| value.get_mut(parent))
        .and_then(Value::as_object_mut)
        .is_some_and(|object| object.remove(key).is_some())
}

fn remove_where<T>(kept: &mut Vec<Kept<T>>, matches: impl Fn(&T) -> bool) -> bool {
    let before = kept.len();
    kept.retain(|kept| !matches(&kept.value));
    kept.len() != before
}

fn replace<T: PartialEq>(slot: &mut T, value: T) -> bool {
    let changed = *slot != value;
    *slot = value;
    changed
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::AtomicU32;
    use std::time::Instant;

    use super::*;

    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "hyprv-core-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }

        fn load(&self) -> Arc<Settings> {
            Settings::load(self.0.clone())
        }

        fn file(&self) -> PathBuf {
            self.0.join("settings.json")
        }

        fn put(&self, document: &Value) {
            fs::write(self.file(), document.to_string()).unwrap();
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&fs::read(self.file()).unwrap()).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl Settings {
        fn rewrite(&self) {
            self.update(|_| true);
            self.flush();
        }
    }

    fn host(address: &str) -> RemoteHost {
        RemoteHost {
            address: address.into(),
            ..Default::default()
        }
    }

    fn tab(kind: &str, identifier: &str) -> OpenTab {
        OpenTab {
            kind: kind.into(),
            identifier: identifier.into(),
        }
    }

    fn full_document() -> Value {
        let rdp = json!({
            "audioMode": "none",
            "redirectClipboard": false,
            "redirectDrives": true,
            "redirectDevices": true,
            "redirectSmartCards": true,
            "redirectPorts": true,
            "audioCaptureRedirect": true,
            "initialDesktopWidth": 1920,
            "initialDesktopHeight": 1080,
            "colorDepth": 24,
            "dpiScaleOverridePercent": 150
        });
        json!({
            "version": 1,
            "diagnostics": { "loggingEnabled": !cfg!(debug_assertions) },
            "general": { "keepHomeTabOpen": true, "restoreOpenTabs": false },
            "debugger": { "enabled": true, "exe": "C:\\dbg\\kd.exe" },
            "window": {
                "x": -1200, "y": 0, "width": 1600, "height": 900,
                "railWidth": 212.5, "flyoutWidth": 380,
                "railVisible": true, "flyoutVisible": true
            },
            "openTabs": [
                { "type": "welcome", "identifier": "local" },
                { "type": "vm", "identifier": "aa-1" }
            ],
            "selectedTabIndex": 1,
            "appearance": {
                "backdrop": "acrylic", "theme": "black",
                "acrylicTintOpacity": 0.25, "micaTintOpacity": 1
            },
            "rdpDefaults": rdp,
            "confirmations": { "reset": false, "save": true },
            "vmPrefs": {
                "aa-1": {
                    "enhancedSession": false,
                    "enhancedSessionSupported": true,
                    "debuggerExe": "windbg \"x\"",
                    "debuggerArgs": "-k net:port=50000",
                    "rdpOptions": rdp
                },
                "bb-2": { "enhancedSessionSupported": true }
            },
            "remoteHosts": [{
                "name": "L\u{e4}b", "address": "lab.example", "username": "u", "domain": "d",
                "port": 3390, "rdp": rdp
            }],
            "recents": [
                { "guid": "lab.example", "kind": "remote", "lastOpened": 1_750_000_000_123_456_u64 },
                { "guid": "aa-1", "kind": "vm", "lastOpened": 1_740_000_000_000_001_u64 }
            ]
        })
    }

    #[test]
    fn full_document_round_trips() {
        let dir = TempDir::new();
        dir.put(&full_document());
        let settings = dir.load();
        assert_eq!(settings.load_warning(), None);
        settings.rewrite();
        assert_eq!(dir.json(), full_document());

        assert_eq!(settings.logging_enabled(), !cfg!(debug_assertions));
        assert_eq!(settings.window_geometry().position, Some((-1200, 0)));
        assert_eq!(settings.selected_tab_index(), Some(1));
        assert_eq!(settings.appearance_pref().theme, Theme::Black);
        assert_eq!(settings.rdp_defaults().audio_mode, AudioMode::None);
        assert_eq!(settings.effective_debugger_exe("AA-1"), "windbg \"x\"");
        assert_eq!(settings.effective_debugger_exe("bb-2"), "C:\\dbg\\kd.exe");
        assert_eq!(settings.recents()[0].kind, RecentKind::Remote);
        assert_eq!(settings.remote_hosts()[0].name, "L\u{e4}b");
    }

    #[test]
    fn setters_survive_a_reload() {
        let dir = TempDir::new();
        let rdp = RdpOptions {
            audio_mode: AudioMode::PlayOnServer,
            redirect_drives: true,
            dpi_scale_override_percent: 125,
            ..Default::default()
        };
        let window = Window {
            position: Some((0, 0)),
            width: 800,
            rail_width: 0.1 + 0.2,
            ..Default::default()
        };
        let appearance = Appearance {
            backdrop: Backdrop::Acrylic,
            theme: Theme::Light,
            acrylic_tint_opacity: 0.3,
            mica_tint_opacity: 0.0,
        };
        let tabs = [tab("settings", "app"), tab("rdp", "h")];
        let settings = dir.load();
        settings.set_logging_enabled(false);
        settings.set_keep_home_tab_open(true);
        assert!(settings.restore_open_tabs());
        settings.set_restore_open_tabs(false);
        settings.set_debugger_enabled(true);
        settings.set_debugger_exe("kd");
        settings.set_vm_debugger("AB", None, Some("-k com:1"));
        settings.set_window_geometry(&window);
        settings.set_open_tabs(&tabs, Some(0));
        settings.set_appearance(&appearance);
        settings.set_rdp_defaults(&rdp);
        settings.set_enhanced_session_pref("AB", false);
        settings.set_confirmation_enabled("reset", false);
        settings.add_or_update_remote_host(None, &host("h"));
        drop(settings);

        let settings = dir.load();
        assert!(!settings.logging_enabled());
        assert!(settings.keep_home_tab_open());
        assert!(!settings.restore_open_tabs());
        assert!(settings.debugger_enabled());
        assert_eq!(settings.effective_debugger_exe("ab"), "kd");
        assert_eq!(settings.vm_debugger_exe("ab"), "");
        assert_eq!(settings.vm_debugger_args("ab"), "-k com:1");
        assert_eq!(settings.window_geometry(), window);
        assert_eq!(settings.open_tabs(), tabs);
        assert_eq!(settings.selected_tab_index(), Some(0));
        assert_eq!(settings.appearance_pref(), appearance);
        assert_eq!(settings.rdp_defaults(), rdp);
        assert!(!settings.enhanced_session_pref("ab"));
        assert!(!settings.confirmation_enabled("reset"));
        assert_eq!(settings.remote_hosts(), [host("h")]);
    }

    #[test]
    fn unknown_keys_survive_edits() {
        let mut document = full_document();
        document["future"] = json!({ "a": [1, null, { "b": 2 }] });
        for section in [
            "diagnostics",
            "general",
            "debugger",
            "window",
            "appearance",
            "rdpDefaults",
            "confirmations",
            "vmPrefs",
        ] {
            document[section]["future"] = json!({ "in": section });
        }
        for pointer in [
            "/openTabs/1",
            "/recents/1",
            "/remoteHosts/0",
            "/remoteHosts/0/rdp",
            "/vmPrefs/aa-1",
            "/vmPrefs/aa-1/rdpOptions",
        ] {
            document.pointer_mut(pointer).unwrap()["future"] = json!(pointer);
        }
        let dir = TempDir::new();
        dir.put(&document);
        let settings = dir.load();
        settings.rewrite();
        assert_eq!(dir.json(), document);

        settings.set_open_tabs(&[tab("vm", "aa-1"), tab("vm", "new")], Some(0));
        settings.bump_recent("AA-1", RecentKind::Vm);
        settings.add_or_update_remote_host(Some("LAB.example"), &host("moved"));
        settings.set_enhanced_session_pref("aa-1", true);
        settings.flush();
        let saved = dir.json();
        assert_eq!(saved["openTabs"][0]["future"], "/openTabs/1");
        assert_eq!(saved["openTabs"][1].get("future"), None);
        assert_eq!(saved["recents"][0]["future"], "/recents/1");
        assert_eq!(saved["remoteHosts"][0]["address"], "moved");
        assert_eq!(saved["remoteHosts"][0]["future"], "/remoteHosts/0");
        assert_eq!(
            saved["remoteHosts"][0]["rdp"]["future"],
            "/remoteHosts/0/rdp"
        );
        assert_eq!(saved["vmPrefs"]["aa-1"]["future"], "/vmPrefs/aa-1");
    }

    #[test]
    fn clearing_removes_unknown_keys_too() {
        let mut document = full_document();
        document["vmPrefs"]["aa-1"]["rdpOptions"]["future"] = json!(1);
        document["vmPrefs"]["bb-2"]["future"] = json!(1);
        let dir = TempDir::new();
        dir.put(&document);
        let settings = dir.load();
        settings.clear_rdp_options_override("AA-1");
        settings.clear_vm_prefs("BB-2");
        drop(settings);

        assert_eq!(dir.json()["vmPrefs"].get("bb-2"), None);
        let settings = dir.load();
        assert!(!settings.has_rdp_options_override("aa-1"));
        assert!(!settings.enhanced_session_pref("aa-1"));
    }

    #[test]
    fn missing_keys_give_defaults() {
        let dir = TempDir::new();
        dir.put(&json!({
            "window": { "x": 5, "width": 700 },
            "selectedTabIndex": 3,
            "rdpDefaults": { "colorDepth": 16 },
            "vmPrefs": { "AA": { "rdpOptions": { "redirectDrives": true } } },
            "remoteHosts": [{ "address": "h" }, { "name": "no address" }],
            "recents": [{ "guid": "g" }]
        }));
        let settings = dir.load();
        assert_eq!(
            settings.window_geometry(),
            Window {
                width: 700,
                ..Default::default()
            }
        );
        assert_eq!(settings.selected_tab_index(), None);
        assert_eq!(settings.logging_enabled(), cfg!(debug_assertions));
        assert_eq!(settings.debugger_exe(), "windbgx");
        assert_eq!(settings.appearance_pref(), Appearance::default());

        let defaults = RdpOptions {
            color_depth: 16,
            ..Default::default()
        };
        assert_eq!(settings.rdp_defaults(), defaults);
        assert_eq!(
            settings.rdp_options_for("aa"),
            RdpOptions {
                redirect_drives: true,
                ..defaults
            }
        );
        assert_eq!(
            settings.remote_hosts(),
            [RemoteHost {
                rdp: defaults,
                ..host("h")
            }]
        );
        assert_eq!(settings.recents()[0].kind, RecentKind::Vm);
        assert_eq!(settings.recents()[0].last_opened, UNIX_EPOCH);
    }

    #[test]
    fn unset_position_is_omitted() {
        let dir = TempDir::new();
        let settings = dir.load();
        settings.rewrite();
        let saved = dir.json();
        assert_eq!(saved["window"].get("x"), None);
        assert_eq!(saved["window"].get("y"), None);
        assert_eq!(saved["selectedTabIndex"], -1);
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        let dir = TempDir::new();
        dir.put(&json!({
            "appearance": {
                "backdrop": "none", "theme": "?",
                "acrylicTintOpacity": -1, "micaTintOpacity": 7
            },
            "rdpDefaults": {
                "audioMode": "?", "initialDesktopWidth": 1, "initialDesktopHeight": 99999,
                "colorDepth": 15, "dpiScaleOverridePercent": 110
            },
            "remoteHosts": [{ "address": "h", "port": 70000 }]
        }));
        let settings = dir.load();
        assert_eq!(
            settings.appearance_pref(),
            Appearance {
                acrylic_tint_opacity: 0.0,
                mica_tint_opacity: 1.0,
                ..Default::default()
            }
        );
        assert_eq!(
            settings.rdp_defaults(),
            RdpOptions {
                initial_desktop_width: 320,
                initial_desktop_height: 4320,
                ..Default::default()
            }
        );
        assert_eq!(settings.remote_hosts()[0].port, 3389);
    }

    #[test]
    fn corrupt_files_are_copied_before_being_replaced() {
        let dir = TempDir::new();
        for (text, copy) in [
            ("{ \"version\": 1, ", "settings.corrupt.json"),
            ("[]", "settings.corrupt-2.json"),
        ] {
            fs::write(dir.file(), text).unwrap();
            // A second launch without a save must not add another copy.
            drop(dir.load());
            let settings = dir.load();
            assert!(settings.load_warning().unwrap().contains(copy));
            assert_eq!(fs::read_to_string(dir.file()).unwrap(), text);
            settings.set_debugger_exe("kd");
            drop(settings);
            assert_eq!(fs::read_to_string(dir.path().join(copy)).unwrap(), text);
            assert_eq!(dir.load().debugger_exe(), "kd");
        }
        assert!(!dir.path().join("settings.corrupt-3.json").exists());
    }

    #[test]
    fn unreadable_file_is_not_overwritten() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = TempDir::new();
        dir.put(&full_document());
        let exclusive = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.file())
            .unwrap();
        let settings = dir.load();
        assert!(settings.load_warning().is_some());
        settings.set_debugger_exe("kd");
        settings.flush();
        drop(exclusive);
        assert_eq!(dir.json(), full_document());

        // The failed save is still pending, and first copies what it could not read.
        settings.flush();
        assert_eq!(dir.json()["debugger"]["exe"], "kd");
        let copy = fs::read(dir.path().join("settings.corrupt.json")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&copy).unwrap(),
            full_document()
        );
    }

    #[test]
    fn byte_order_mark_is_accepted() {
        let dir = TempDir::new();
        fs::write(dir.file(), "\u{feff}{\"debugger\":{\"exe\":\"kd\"}}").unwrap();
        assert_eq!(dir.load().debugger_exe(), "kd");
    }

    #[test]
    fn sparse_maps_hold_only_overrides() {
        let dir = TempDir::new();
        let settings = dir.load();
        for key in ["reset", "deleteVm", "revertToLastSnapshot", "misspelled"] {
            assert!(settings.confirmation_enabled(key), "{key}");
        }
        for key in [
            "save",
            "pause",
            "startResume",
            "takeSnapshot",
            "toggleEnhancedSession",
        ] {
            assert!(!settings.confirmation_enabled(key), "{key}");
        }
        assert!(settings.enhanced_session_pref("vm"));
        assert!(settings.enhanced_session_ever_supported("vm"));
        assert_eq!(settings.rdp_options_for("vm"), settings.rdp_defaults());

        settings.set_confirmation_enabled("save", true);
        settings.set_confirmation_enabled("reset", false);
        settings.clear_confirmation_override("reset");
        settings.observe_enhanced_support("VM");
        settings.set_rdp_options_override("other", &RdpOptions::default());
        settings.clear_rdp_options_override("OTHER");
        settings.flush();
        let saved = dir.json();
        assert_eq!(saved["confirmations"], json!({ "save": true }));
        assert_eq!(
            saved["vmPrefs"],
            json!({ "vm": { "enhancedSessionSupported": true } })
        );
        assert!(settings.confirmation_enabled("reset"));
    }

    #[test]
    fn host_edits_ignore_case() {
        let dir = TempDir::new();
        let settings = dir.load();
        settings.add_or_update_remote_host(None, &host("Alpha"));
        settings.add_or_update_remote_host(None, &host("beta"));
        settings.add_or_update_remote_host(None, &host(""));

        let renamed = RemoteHost {
            name: "A".into(),
            ..host("ALPHA")
        };
        settings.add_or_update_remote_host(None, &renamed);
        assert_eq!(settings.remote_hosts(), [renamed, host("beta")]);

        settings.add_or_update_remote_host(Some("alpha"), &host("gamma"));
        assert_eq!(settings.remote_hosts(), [host("gamma"), host("beta")]);
        assert_eq!(settings.find_remote_host("BETA"), Some(host("beta")));
        settings.remove_remote_host("GAMMA");
        assert_eq!(settings.remote_hosts(), [host("beta")]);
    }

    #[test]
    fn recents_are_most_recent_first_and_capped() {
        let dir = TempDir::new();
        let settings = dir.load();
        for i in 0..MAX_RECENTS + 2 {
            settings.bump_recent(&format!("vm-{i}"), RecentKind::Vm);
        }
        settings.bump_recent("VM-5", RecentKind::Remote);
        settings.bump_recent("", RecentKind::Vm);
        let keys = |settings: &Settings| -> Vec<String> {
            settings.recents().into_iter().map(|r| r.guid).collect()
        };
        let expected = [
            "VM-5", "vm-11", "vm-10", "vm-9", "vm-8", "vm-7", "vm-6", "vm-4", "vm-3", "vm-2",
        ];
        assert_eq!(keys(&settings), expected);
        assert_eq!(settings.recents()[0].kind, RecentKind::Remote);
        settings.forget_recent("vm-5");
        assert_eq!(keys(&settings), expected[1..]);
    }

    #[test]
    fn a_burst_of_changes_is_written_once() {
        let dir = TempDir::new();
        let settings = dir.load();
        let resize = |width| {
            settings.set_window_geometry(&Window {
                width,
                ..Default::default()
            })
        };
        let start = Instant::now();
        for width in 1..=20 {
            resize(width);
            thread::sleep(Duration::from_millis(10));
        }
        let written = dir.file().exists();
        // A stalled test machine may legitimately have saved by now.
        assert!(!written || start.elapsed() >= SAVE_DELAY);

        let deadline = start + Duration::from_secs(10);
        while !dir.file().exists() || dir.json()["window"]["width"] != 20 {
            assert!(Instant::now() < deadline, "never saved");
            thread::sleep(Duration::from_millis(20));
        }
        // Neither an unchanged value nor the earlier burst causes another write.
        fs::remove_file(dir.file()).unwrap();
        resize(20);
        thread::sleep(SAVE_DELAY + Duration::from_millis(200));
        settings.flush();
        assert!(!dir.file().exists());
    }

    /// Only copies the real file. Prints none of it.
    #[test]
    #[ignore = "needs a settings.json written by an installed hyprv"]
    fn real_settings_round_trip() {
        let dir = TempDir::new();
        fs::copy(default_dir().unwrap().join("settings.json"), dir.file()).unwrap();
        let before = dir.json();
        let settings = dir.load();
        assert!(settings.load_warning().is_none());
        settings.rewrite();
        assert!(dir.json() == before, "the saved document differs");
    }
}
