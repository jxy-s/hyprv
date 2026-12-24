//! The byte pipe between hyprv and a session host, from either end.

use std::{
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use windows::{
    Win32::{
        Foundation::*,
        Storage::FileSystem::*,
        System::{IO::*, Pipes::*, Threading::*},
    },
    core::HSTRING,
};

use crate::ipc;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `None` waits forever.
pub(crate) fn millis(timeout: Option<Duration>) -> u32 {
    timeout.map_or(INFINITE, |t| t.as_millis() as u32)
}

/// A kernel handle closed on drop. Usable from any thread.
pub(crate) struct Handle(pub HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { _ = CloseHandle(self.0) };
    }
}

fn event() -> Result<Handle> {
    Ok(Handle(unsafe { CreateEventW(None, true, false, None)? }))
}

/// Overlapped so a pending read doesn't block writers.
pub struct Pipe {
    handle: Handle,
    /// The program at the other end, for messages.
    peer: &'static str,
    writer: Mutex<Writer>,
}

struct Writer {
    event: Handle,
    /// A partial frame went out, so nothing after it would parse.
    broken: bool,
}

impl Pipe {
    /// hyprv's end. The session host connects to it.
    pub(crate) fn create(name: &str) -> Result<Self> {
        let handle = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(name),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                ipc::PIPE_BUFFER,
                ipc::PIPE_BUFFER,
                0,
                None,
            )
        };
        if handle.is_invalid() {
            return Err(windows::core::Error::from_thread())
                .context("could not create the pipe for hyprv-rdphost.exe");
        }
        Self::new(handle, "hyprv-rdphost.exe")
    }

    /// The session host's end.
    pub fn open(name: &str, timeout: Duration) -> Result<Self> {
        let name = HSTRING::from(name);
        let handle = unsafe {
            WaitNamedPipeW(&name, millis(Some(timeout))).ok()?;
            CreateFileW(
                &name,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )?
        };
        Self::new(handle, "hyprv.exe")
    }

    fn new(handle: HANDLE, peer: &'static str) -> Result<Self> {
        Ok(Self {
            handle: Handle(handle),
            peer,
            writer: Mutex::new(Writer {
                event: event()?,
                broken: false,
            }),
        })
    }

    /// Waits for the session host to connect. Fails early when `process` exits first.
    pub(crate) fn accept(&self, process: &Handle, timeout: Duration) -> Result<()> {
        let event = event()?;
        self.overlapped(&event, Some(process), Some(timeout), |ov| unsafe {
            ConnectNamedPipe(self.handle.0, Some(ov))
        })?;
        Ok(())
    }

    /// Writes one whole frame. After a failure the pipe takes no more.
    pub fn send(&self, frame: &[u8], timeout: Option<Duration>) -> Result<()> {
        let peer = self.peer;
        let mut writer = lock(&self.writer);
        ensure!(!writer.broken, "the connection to {peer} is broken");
        let sent = self.overlapped(&writer.event, None, timeout, |ov| unsafe {
            WriteFile(self.handle.0, Some(frame), None, Some(ov))
        });
        if !matches!(sent, Ok(n) if n as usize == frame.len()) {
            writer.broken = true;
            sent.with_context(|| format!("could not send to {peer}"))?;
            bail!("could not send a whole message to {peer}");
        }
        Ok(())
    }

    /// Runs one overlapped request to completion and returns the bytes transferred.
    fn overlapped(
        &self,
        event: &Handle,
        process: Option<&Handle>,
        timeout: Option<Duration>,
        start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> Result<u32> {
        let mut ov = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        match start(&mut ov) {
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => return Ok(0),
            Err(e) if e.code() != ERROR_IO_PENDING.to_hresult() => return Err(e.into()),
            _ => {}
        }
        let handles = [event.0, process.map_or(event.0, |p| p.0)];
        let handles = &handles[..1 + usize::from(process.is_some())];
        let mut done = 0;
        unsafe {
            let completed =
                WaitForMultipleObjects(handles, false, millis(timeout)) == WAIT_OBJECT_0;
            if !completed {
                _ = CancelIoEx(self.handle.0, Some(&ov));
            }
            // The kernel owns `ov` until the request completes, even a cancelled one.
            match GetOverlappedResult(self.handle.0, &ov, &mut done, true) {
                Err(_) if !completed => bail!("{} did not respond", self.peer),
                result => result?,
            }
        }
        Ok(done)
    }
}

/// The read side. One exists per pipe, so its event and buffer are reused.
pub struct Reader {
    event: Handle,
    payload: Vec<u8>,
}

impl Reader {
    pub fn new() -> Result<Self> {
        Ok(Self {
            event: event()?,
            payload: Vec::new(),
        })
    }

    /// The type and payload of the next message. The error is [`ipc::Malformed`] when
    /// the stream is corrupt, anything else when it ended.
    pub fn next(&mut self, pipe: &Pipe, timeout: Option<Duration>) -> Result<(u8, &[u8])> {
        let mut header = [0; ipc::HEADER_SIZE];
        self.read_exact(pipe, &mut header, timeout)?;
        let (kind, size) = ipc::decode_header(header)?;
        let mut payload = std::mem::take(&mut self.payload);
        payload.resize(size, 0);
        self.read_exact(pipe, &mut payload, timeout)?;
        self.payload = payload;
        Ok((kind, &self.payload))
    }

    fn read_exact(&self, pipe: &Pipe, mut buf: &mut [u8], timeout: Option<Duration>) -> Result<()> {
        while !buf.is_empty() {
            let n = pipe.overlapped(&self.event, None, timeout, |ov| unsafe {
                ReadFile(pipe.handle.0, Some(&mut *buf), None, Some(ov))
            })?;
            ensure!(n > 0, "{} closed its pipe", pipe.peer);
            buf = &mut buf[n as usize..];
        }
        Ok(())
    }
}
