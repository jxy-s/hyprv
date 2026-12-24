//! Hosts the Remote Desktop control for one session, so that what the control leaks goes
//! away with the tab. hyprv starts it with `--pipe=<id>` and drives it over that pipe.

#![windows_subsystem = "windows"]

mod host;
mod mstsc;
mod output;
mod sink;

use std::{env, process, sync::Arc, thread, time::Duration};

use anyhow::{Context as _, Result, bail};
use hyprv_core::{
    ipc::{self, Message, Request},
    pipe::{Pipe, Reader},
};
use windows::{
    Win32::{
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
            Diagnostics::Debug::OutputDebugStringW,
        },
        UI::WindowsAndMessaging::*,
    },
    core::HSTRING,
};

use crate::{host::Window, output::log};

const PIPE_WAIT: Duration = Duration::from_secs(5);

fn main() {
    let code = match run() {
        Ok(()) => 0,
        Err(e) => {
            // hyprv only learns that the process ended.
            unsafe { OutputDebugStringW(&HSTRING::from(format!("hyprv-rdphost: {e:#}\n"))) };
            1
        }
    };
    // Ends the pipe threads, which can be blocked in the kernel.
    process::exit(code);
}

fn run() -> Result<()> {
    let id = env::args()
        .find_map(|arg| arg.strip_prefix("--pipe=").map(str::to_owned))
        .context("started without --pipe")?;
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let queue = output::init();

    let pipe = Arc::new(Pipe::open(&format!("{}{id}", ipc::PIPE_PREFIX), PIPE_WAIT)?);
    let mut reader = Reader::new()?;
    handshake(&pipe, &mut reader)?;

    let window = Window::create()?;
    host::activate(window)?;
    pipe.send(&Message::HwndReady(window.0.0 as u64).encode(), None)?;
    output::start(queue, pipe.clone());
    log!("[main] ready");
    thread::spawn(move || {
        if let Err(e) = receive(&pipe, &mut reader, window) {
            log!("[main] {e:#}");
        }
        window.pipe_lost();
    });

    let mut message = MSG::default();
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    host::destroy(window);
    Ok(())
}

fn handshake(pipe: &Pipe, reader: &mut Reader) -> Result<()> {
    let (kind, payload) = reader.next(pipe, Some(PIPE_WAIT))?;
    let Request::Hello {
        min_version,
        max_version,
    } = ipc::decode_request(kind, payload)?
    else {
        bail!("hyprv did not say hello");
    };
    let version = ipc::PROTOCOL_VERSION;
    let supported = (min_version..=max_version).contains(&version);
    let ack = Message::HelloAck {
        version,
        status: !supported as u8,
    };
    pipe.send(&ack.encode(), None)?;
    if !supported {
        bail!("hyprv speaks another protocol version");
    }
    Ok(())
}

fn receive(pipe: &Pipe, reader: &mut Reader, window: Window) -> Result<()> {
    loop {
        let (kind, payload) = reader.next(pipe, None)?;
        window.post(ipc::decode_request(kind, payload)?);
    }
}
