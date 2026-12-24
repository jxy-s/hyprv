//! Owns one `hyprv-rdphost.exe`: spawn, handshake, event pump, popup placement, teardown.

use std::{
    cell::Cell,
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use async_channel::{Receiver, Sender};
use windows::{
    Win32::{
        Foundation::*,
        System::{JobObjects::*, Threading::*},
        UI::{
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
            WindowsAndMessaging::*,
        },
    },
    core::{GUID, PWSTR},
};

pub use crate::ipc::{
    AudioMode, LOCAL_VM_PORT, REMOTE_PORT, RdpErrorCode, RdpEvent, RdpFlags, RdpOptions,
};
use crate::{
    ipc::{self, Command, DisplaySettings, Malformed, Message},
    pipe::{Handle, Pipe, Reader, lock, millis},
};

/// Generous: a cold start loads mstscax from disk. An early exit is noticed at once.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// Reaps every rdphost when this process dies, however it dies.
static CHILD_JOB: LazyLock<windows::core::Result<Handle>> = LazyLock::new(|| unsafe {
    let job = Handle(CreateJobObjectW(None, None)?);
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    SetInformationJobObject(
        job.0,
        JobObjectExtendedLimitInformation,
        (&raw const info).cast(),
        size_of_val(&info) as u32,
    )?;
    Ok(job)
});

/// Terminated on drop if it is still running.
struct Child {
    handle: Handle,
    pid: u32,
}

impl Child {
    fn spawn(exe: &Path, args: &str) -> Result<Self> {
        let mut command_line: Vec<u16> = std::iter::once(u16::from(b'"'))
            .chain(exe.as_os_str().encode_wide())
            .chain(format!("\" {args}\0").encode_utf16())
            .collect();
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        unsafe {
            // Suspended until it is in the job, so it cannot outlive a crash here.
            CreateProcessW(
                None,
                Some(PWSTR(command_line.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW | CREATE_SUSPENDED,
                None,
                None,
                &startup,
                &mut info,
            )
            .with_context(|| format!("could not start {}", exe.display()))?;
            let thread = Handle(info.hThread);
            let child = Self {
                handle: Handle(info.hProcess),
                pid: info.dwProcessId,
            };
            let assigned = match &*CHILD_JOB {
                Ok(job) => AssignProcessToJobObject(job.0, child.handle.0),
                Err(e) => Err(e.clone()),
            };
            if let Err(e) = assigned {
                crate::log!(
                    "[rdp] pid={} is not in the job and would survive a crash: {e}",
                    child.pid
                );
            }
            if ResumeThread(thread.0) == u32::MAX {
                return Err(windows::core::Error::from_thread())
                    .with_context(|| format!("could not start {}", exe.display()));
            }
            Ok(child)
        }
    }

    /// `None` while it is still running after `timeout`.
    fn wait(&self, timeout: Duration) -> Option<u32> {
        unsafe {
            if WaitForSingleObject(self.handle.0, millis(Some(timeout))) != WAIT_OBJECT_0 {
                return None;
            }
            let mut code = 0;
            GetExitCodeProcess(self.handle.0, &mut code).ok()?;
            Some(code)
        }
    }

    fn terminate(&self) {
        unsafe { _ = TerminateProcess(self.handle.0, 1) };
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.terminate();
    }
}

struct Session {
    pipe: Pipe,
    child: Child,
    label: Mutex<String>,
}

fn next<'a>(reader: &'a mut Reader, pipe: &Pipe, timeout: Option<Duration>) -> Result<Message<'a>> {
    let (kind, payload) = reader.next(pipe, timeout)?;
    Ok(ipc::decode(kind, payload)?)
}

impl Session {
    fn send(&self, command: Command) -> Result<()> {
        self.pipe.send(&command.encode(), Some(WRITE_TIMEOUT))
    }

    fn handshake(&self, reader: &mut Reader) -> Result<isize> {
        let pipe = &self.pipe;
        pipe.accept(&self.child.handle, HANDSHAKE_TIMEOUT)?;
        self.send(Command::Hello {
            min_version: ipc::PROTOCOL_VERSION,
            max_version: ipc::PROTOCOL_VERSION,
        })?;
        match next(reader, pipe, Some(HANDSHAKE_TIMEOUT))? {
            Message::HelloAck {
                version: ipc::PROTOCOL_VERSION,
                status: 0,
            } => {}
            Message::HelloAck { version, .. } => {
                bail!("hyprv-rdphost.exe speaks protocol {version}; reinstall hyprv")
            }
            other => bail!("unexpected {other:?} from hyprv-rdphost.exe"),
        }
        match next(reader, pipe, Some(HANDSHAKE_TIMEOUT))? {
            Message::HwndReady(popup) if popup != 0 => Ok(popup as isize),
            other => bail!("unexpected {other:?} from hyprv-rdphost.exe"),
        }
    }

    /// Reads until the child goes away. Keeps draining after the client is dropped:
    /// a child blocked on a full pipe could not shut down.
    fn pump(&self, mut reader: Reader, events: &Sender<RdpEvent>) {
        let error = loop {
            match next(&mut reader, &self.pipe, None) {
                Ok(Message::Event(event)) => _ = events.try_send(event),
                Ok(Message::LogLine { text, .. }) => self.log(&text),
                Ok(other) => crate::log!("[rdp] ignoring {other:?}"),
                Err(e) => break e,
            }
        };
        if error.is::<Malformed>() {
            crate::log!("[rdp] pid={} terminated: {error}", self.child.pid);
            self.child.terminate();
            _ = events.try_send(RdpEvent::Error(RdpErrorCode::ProtocolError));
        }
        let exit_code = self.child.wait(SHUTDOWN_WAIT).unwrap_or_else(|| {
            self.child.terminate();
            self.child.wait(SHUTDOWN_WAIT).unwrap_or(1)
        });
        crate::log!("[rdp] pid={} exited with code {exit_code}", self.child.pid);
        _ = events.try_send(RdpEvent::ChildExited { exit_code });
    }

    fn log(&self, text: &str) {
        let (label, pid) = (lock(&self.label), self.child.pid);
        if label.is_empty() {
            crate::log!("[rdphost pid={pid}] {text}");
        } else {
            crate::log!("[rdphost {label} pid={pid}] {text}");
        }
    }

    fn shut_down(&self) {
        let deadline = Instant::now() + SHUTDOWN_WAIT;
        if let Err(e) = self.send(Command::Shutdown) {
            crate::log!("[rdp] pid={}: {e:#}", self.child.pid);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if self.child.wait(left).is_none() {
            crate::log!("[rdp] pid={} ignored Shutdown", self.child.pid);
            self.child.terminate();
        }
    }
}

/// Physical screen pixels.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// rdphost's top-level window. A clone can outlive its [`RdpClient`]; every call
/// does nothing once the window is gone.
#[derive(Clone, Debug)]
pub struct Popup {
    hwnd: isize,
    pid: u32,
    input_attached: Arc<AtomicBool>,
}

impl Popup {
    /// The raw `HWND`.
    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    /// The window and its thread. Destroying an owner destroys the popup too, and
    /// Windows may then hand its `HWND` to another process.
    fn live(&self) -> Option<(HWND, u32)> {
        let hwnd = HWND(self.hwnd as *mut _);
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        (thread != 0 && pid == self.pid).then_some((hwnd, thread))
    }

    pub fn is_alive(&self) -> bool {
        self.live().is_some()
    }

    /// Moves keyboard focus into the guest, sharing input queues with rdphost first.
    /// Call on the UI thread.
    ///
    /// NEVER call this while GPUI's `App` or an entity is borrowed, nor from inside a
    /// window activation. It sends focus messages synchronously, including to our own
    /// windows, which re-enters GPUI's window procedure. Clone the `Popup`, then call
    /// this from a spawned foreground task without updating `App`.
    pub fn focus(&self) {
        let Some((hwnd, thread)) = self.live() else {
            return;
        };
        unsafe {
            if !self.input_attached.swap(true, Ordering::Relaxed)
                && !AttachThreadInput(GetCurrentThreadId(), thread, true).as_bool()
            {
                self.input_attached.store(false, Ordering::Relaxed);
                crate::log!(
                    "[rdp] pid={} AttachThreadInput: {}",
                    self.pid,
                    windows::core::Error::from_thread()
                );
            }
            _ = SetFocus(Some(hwnd));
        }
    }

    /// Restacks the popup directly under `above`, such as one of our dialogs.
    pub fn stack_below(&self, above: isize) {
        let Some((hwnd, _)) = self.live() else {
            return;
        };
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        unsafe { _ = SetWindowPos(hwnd, Some(HWND(above as *mut _)), 0, 0, 0, 0, flags) };
    }
}

/// Requested state, applied by whichever worker holds the lock last.
struct Enabled {
    want: AtomicBool,
    applying: Mutex<()>,
}

/// One rdphost process and its popup.
///
/// Window calls are asynchronous: a synchronous cross-process call would dispatch sent
/// messages into GPUI's window procedure while `App` is borrowed. [`Popup::focus`] is
/// the exception. Dropping the client shuts the process down without blocking.
pub struct RdpClient {
    session: Arc<Session>,
    events: Receiver<RdpEvent>,
    popup: Popup,
    enabled: Arc<Enabled>,
    owner: Cell<isize>,
    placed: Cell<Option<Rect>>,
    visible: Cell<bool>,
    display: Cell<Option<(u32, u32, u32)>>,
}

impl RdpClient {
    /// Blocks until rdphost has created its popup, which stays hidden. Call off the UI
    /// thread. `label` tags the child's lines in the log.
    pub fn spawn(rdphost: &Path, label: &str) -> Result<Self> {
        let id = format!("{:?}", GUID::new()?);
        let pipe = Pipe::create(&format!("{}{id}", ipc::PIPE_PREFIX))?;
        let session = Arc::new(Session {
            pipe,
            child: Child::spawn(rdphost, &format!("--pipe={id}"))?,
            label: Mutex::new(label.to_owned()),
        });
        let pid = session.child.pid;
        crate::log!("[rdp] spawned pid={pid} for {label:?}");

        let mut reader = Reader::new()?;
        let hwnd = match session.handshake(&mut reader) {
            Ok(hwnd) => hwnd,
            Err(e) => match session.child.wait(Duration::from_millis(500)) {
                Some(code) => {
                    return Err(e.context(format!(
                        "hyprv-rdphost.exe exited with code {code} while starting"
                    )));
                }
                None => return Err(e),
            },
        };
        crate::log!("[rdp] pid={pid} ready, popup={hwnd:#x}");

        let (tx, events) = async_channel::unbounded();
        let pumped = session.clone();
        thread::Builder::new()
            .name("rdp-events".into())
            .spawn(move || pumped.pump(reader, &tx))
            .context("could not start the RDP event thread")?;
        Ok(Self {
            session,
            events,
            popup: Popup {
                hwnd,
                pid,
                input_attached: Arc::default(),
            },
            enabled: Arc::new(Enabled {
                want: AtomicBool::new(true),
                applying: Mutex::new(()),
            }),
            owner: Cell::new(0),
            placed: Cell::new(None),
            visible: Cell::new(false),
            display: Cell::new(None),
        })
    }

    /// Clones share one queue: each event reaches a single receiver. Ends with
    /// [`RdpEvent::ChildExited`].
    pub fn events(&self) -> Receiver<RdpEvent> {
        self.events.clone()
    }

    pub fn pid(&self) -> u32 {
        self.session.child.pid
    }

    pub fn popup(&self) -> &Popup {
        &self.popup
    }

    /// Takes effect from the next log line.
    pub fn set_label(&self, label: &str) {
        label.clone_into(&mut lock(&self.session.label));
    }

    /// Opens a VM's console. `vm_guid` has no braces.
    pub fn connect_local_vm(&self, vm_guid: &str, options: &RdpOptions) -> Result<()> {
        let vm = &GUID::try_from(vm_guid)
            .with_context(|| format!("{vm_guid:?} is not a virtual machine ID"))?;
        self.session.send(Command::ConnectLocalVm { vm, options })
    }

    /// Opens a session to an RDP server. The control prompts for the password itself.
    pub fn connect_host(
        &self,
        server: &str,
        domain: Option<&str>,
        username: Option<&str>,
        options: &RdpOptions,
    ) -> Result<()> {
        self.session.send(Command::Connect {
            options,
            server,
            domain: domain.unwrap_or_default(),
            username: username.unwrap_or_default(),
        })
    }

    /// Ends the RDP session but keeps the process, so it can connect again.
    pub fn disconnect(&self) {
        self.placed.set(None);
        self.display.set(None);
        self.send(Command::Disconnect);
    }

    /// Reports the host area to a basic session.
    pub fn resize(&self, width: u16, height: u16) {
        self.send(Command::Resize { width, height });
    }

    /// Resizes an enhanced session. `width` and `height` are physical pixels, `dpi` is
    /// 96-based. Repeating the last request does nothing: the server would redraw.
    pub fn update_display_settings(&self, width: u32, height: u32, dpi: u32) {
        let request = Some((width, height, dpi));
        if self.display.get() == request {
            return;
        }
        let millimeters = |pixels: u32| (f64::from(pixels) * 25.4 / f64::from(dpi)) as u32;
        let sent = self.send(Command::UpdateSessionDisplaySettings(DisplaySettings {
            width,
            height,
            physical_width_mm: millimeters(width),
            physical_height_mm: millimeters(height),
            orientation: 0,
            desktop_scale: desktop_scale(dpi),
            device_scale: 100,
        }));
        if sent {
            self.display.set(request);
        }
    }

    /// Lets the next [`Self::update_display_settings`] through even if it repeats the
    /// last one. The control rejects resizes for a while after login without saying so.
    pub fn invalidate_display_settings(&self) {
        self.display.set(None);
    }

    /// Makes `owner` the popup's owner, so it stacks above and minimizes with it. 0
    /// releases it; do that before destroying the owner, or the popup goes with it.
    pub fn set_owner(&self, owner: isize) {
        if self.owner.get() == owner {
            return;
        }
        if let Some((hwnd, _)) = self.popup.live() {
            unsafe { SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, owner) };
            self.owner.set(owner);
            self.placed.set(None);
        }
    }

    /// Repeating the last rectangle does nothing: the child would repaint.
    pub fn place(&self, rect: Rect) {
        if self.placed.get() == Some(rect) {
            return;
        }
        let Some((hwnd, _)) = self.popup.live() else {
            return;
        };
        let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        if unsafe { SetWindowPos(hwnd, None, rect.x, rect.y, rect.w, rect.h, flags) }.is_ok() {
            self.placed.set(Some(rect));
        }
    }

    /// Shows without activating, or hides.
    pub fn show(&self, visible: bool) {
        if self.visible.get() == visible {
            return;
        }
        if let Some((hwnd, _)) = self.popup.live() {
            let command = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
            unsafe { _ = ShowWindowAsync(hwnd, command) };
            self.visible.set(visible);
        }
    }

    /// See [`Popup::focus`]: NEVER call this inside a GPUI borrow.
    pub fn focus(&self) {
        self.popup.focus();
    }

    /// Blocks mouse and keyboard input to the guest while one of our modals is open.
    pub fn set_enabled(&self, enabled: bool) {
        if self.enabled.want.swap(enabled, Ordering::Relaxed) == enabled {
            return;
        }
        let (popup, state) = (self.popup.clone(), self.enabled.clone());
        // EnableWindow has no asynchronous form and waits for the child's message loop.
        let worker = thread::Builder::new().spawn(move || {
            let _applying = lock(&state.applying);
            if let Some((hwnd, _)) = popup.live() {
                unsafe { _ = EnableWindow(hwnd, state.want.load(Ordering::Relaxed)) };
            }
        });
        if let Err(e) = worker {
            self.enabled.want.store(!enabled, Ordering::Relaxed);
            crate::log!("[rdp] pid={} set_enabled({enabled}): {e}", self.pid());
        }
    }

    /// A failure means the child is gone, which [`RdpEvent::ChildExited`] reports.
    fn send(&self, command: Command) -> bool {
        self.session
            .send(command)
            .inspect_err(|e| crate::log!("[rdp] pid={}: {e:#}", self.pid()))
            .is_ok()
    }
}

impl Drop for RdpClient {
    fn drop(&mut self) {
        self.show(false);
        let session = self.session.clone();
        let worker = thread::Builder::new()
            .name("rdp-shutdown".into())
            .spawn(move || session.shut_down());
        if let Err(e) = worker {
            crate::log!("[rdp] pid={} terminated: {e}", self.pid());
            self.session.child.terminate();
        }
    }
}

/// The control rejects any other `DesktopScaleFactor`.
fn desktop_scale(dpi: u32) -> u32 {
    const VALID: [u32; 9] = [100, 125, 150, 175, 200, 250, 300, 400, 500];
    let percent = (dpi.saturating_mul(100).saturating_add(48)) / 96;
    VALID
        .into_iter()
        .min_by_key(|v| v.abs_diff(percent))
        .unwrap_or(VALID[0])
}

#[cfg(test)]
mod tests {
    use std::{fs::File, io::Write};

    use super::*;

    #[test]
    fn desktop_scale_snaps_to_the_nearest_valid_percent() {
        for (dpi, percent) in [
            (0, 100),
            (96, 100),
            (120, 125),
            (144, 150),
            (216, 200),
            (240, 250),
            (336, 300),
            (u32::MAX, 500),
        ] {
            assert_eq!(desktop_scale(dpi), percent, "{dpi}");
        }
    }

    /// A session whose child is an unrelated process and whose pipe peer is the test.
    fn session() -> (Arc<Session>, File) {
        let name = format!("{}{:?}", ipc::PIPE_PREFIX, GUID::new().unwrap());
        let pipe = Pipe::create(&name).unwrap();
        let peer = File::options().read(true).write(true).open(&name).unwrap();
        let ping = Path::new(r"C:\Windows\System32\PING.EXE");
        let session = Session {
            pipe,
            child: Child::spawn(ping, "-n 60 127.0.0.1").unwrap(),
            label: Mutex::default(),
        };
        (Arc::new(session), peer)
    }

    fn pump(bytes: &[u8]) -> Vec<RdpEvent> {
        let (session, mut peer) = session();
        peer.write_all(bytes).unwrap();
        let (tx, rx) = async_channel::unbounded();
        session.pump(Reader::new().unwrap(), &tx);
        assert!(session.child.wait(Duration::ZERO).is_some());
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn a_corrupt_stream_ends_the_session_with_an_error() {
        let connecting = [130, 0, 0, 0, 0, 0, 0, 0];
        for bad in [
            &[137, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF][..],
            &[131, 0, 0, 0, 1, 0, 0, 0, 0],
            &[200, 0, 0, 0, 0, 0, 0, 0],
        ] {
            let started = Instant::now();
            assert_eq!(
                pump(&[&connecting, bad].concat()),
                [
                    RdpEvent::Connecting,
                    RdpEvent::Error(RdpErrorCode::ProtocolError),
                    RdpEvent::ChildExited { exit_code: 1 },
                ]
            );
            assert!(started.elapsed() < SHUTDOWN_WAIT);
        }
    }

    #[test]
    fn a_child_that_dies_early_fails_the_spawn_promptly() {
        let started = Instant::now();
        let error = RdpClient::spawn(Path::new(r"C:\Windows\System32\whoami.exe"), "test")
            .err()
            .unwrap();
        assert!(error.to_string().contains("exited with code"), "{error:#}");
        assert!(started.elapsed() < HANDSHAKE_TIMEOUT);
    }

    fn eventually(what: &str, mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !check() {
            assert!(Instant::now() < deadline, "timed out: {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "needs hyprv-rdphost.exe (or HYPRV_RDPHOST) and a desktop session"]
    fn rdphost_round_trip() {
        use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;

        let exe = std::env::var_os("HYPRV_RDPHOST").map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/hyprv-rdphost.exe"),
            Into::into,
        );
        let exe = exe.canonicalize().unwrap();
        let client = RdpClient::spawn(&exe, "round trip").unwrap();
        let popup = client.popup().clone();
        let (hwnd, _) = popup.live().unwrap();
        let process = unsafe {
            Handle(
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    client.pid(),
                )
                .unwrap(),
            )
        };
        let events = client.events();

        client.set_label("renamed");
        client.set_enabled(false);
        eventually("disabled", || unsafe { !IsWindowEnabled(hwnd).as_bool() });
        client.set_enabled(true);
        eventually("enabled", || unsafe { IsWindowEnabled(hwnd).as_bool() });
        client.place(Rect {
            x: 10,
            y: 20,
            w: 640,
            h: 480,
        });
        eventually("placed", || unsafe {
            let mut r = RECT::default();
            GetWindowRect(hwnd, &mut r).unwrap();
            (r.left, r.top, r.right, r.bottom) == (10, 20, 650, 500)
        });

        let started = Instant::now();
        drop(client);
        assert!(started.elapsed() < Duration::from_millis(200));
        let mut code = 1;
        unsafe {
            assert_eq!(WaitForSingleObject(process.0, 5000), WAIT_OBJECT_0);
            GetExitCodeProcess(process.0, &mut code).unwrap();
        }
        assert_eq!(code, 0, "shut down on request, not terminated");
        assert!(!popup.is_alive());
        popup.focus();
        assert_eq!(
            events.recv_blocking(),
            Ok(RdpEvent::ChildExited { exit_code: 0 })
        );
    }
}
