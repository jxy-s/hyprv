//! Messages to hyprv. They go through one thread because the control raises its events
//! inside nested window callbacks, where a blocking write deadlocks.

use std::{
    borrow::Cow,
    fmt,
    sync::{
        Arc, OnceLock,
        mpsc::{Receiver, Sender, channel},
    },
    thread,
};

use hyprv_core::{ipc::Message, pipe::Pipe, rdp::RdpEvent};

static QUEUE: OnceLock<Sender<Vec<u8>>> = OnceLock::new();

/// Messages sent from now on wait for [`start`].
pub fn init() -> Receiver<Vec<u8>> {
    let (tx, rx) = channel();
    _ = QUEUE.set(tx);
    rx
}

/// Call after HwndReady went out: during the handshake hyprv accepts nothing else
/// (gotcha #5).
pub fn start(queue: Receiver<Vec<u8>>, pipe: Arc<Pipe>) {
    thread::spawn(move || {
        for frame in queue {
            // The reader notices a lost pipe and ends the process.
            if pipe.send(&frame, None).is_err() {
                return;
            }
        }
    });
}

fn send(message: Message) {
    if let Some(queue) = QUEUE.get() {
        _ = queue.send(message.encode());
    }
}

pub fn event(event: RdpEvent) {
    send(Message::Event(event));
}

/// Use through [`log!`].
pub fn line(text: fmt::Arguments) {
    send(Message::LogLine {
        level: 1,
        text: Cow::Owned(text.to_string()),
    });
}

/// A line in hyprv's log.
macro_rules! log {
    ($($arg:tt)*) => { crate::output::line(format_args!($($arg)*)) };
}
pub(crate) use log;
