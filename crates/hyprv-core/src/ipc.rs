//! Wire contract with `hyprv-rdphost.exe`; the layout is defined by `src/shared/RdpIpc.h`.
//!
//! A frame is an 8-byte header followed by a packed little-endian struct and, for some
//! messages, trailing UTF-8.

use std::{borrow::Cow, fmt};

use windows::core::GUID;

pub const PROTOCOL_VERSION: u8 = 3;
pub const PIPE_PREFIX: &str = r"\\.\pipe\hyprv-rdp-";
pub const PIPE_BUFFER: u32 = 64 * 1024;
/// Far above anything rdphost sends; a larger size means the stream is corrupt.
pub const MAX_PAYLOAD: usize = 64 * 1024;
pub const HEADER_SIZE: usize = 8;

/// Hyper-V's console endpoint, for [`Command::ConnectLocalVm`].
pub const LOCAL_VM_PORT: u16 = 2179;
pub const REMOTE_PORT: u16 = 3389;

const LOCAL_VM_SERVER: &str = "localhost";

mod p2c {
    pub const HELLO: u8 = 1;
    pub const CONNECT: u8 = 2;
    pub const CONNECT_LOCAL_VM: u8 = 3;
    pub const DISCONNECT: u8 = 4;
    pub const SHUTDOWN: u8 = 5;
    pub const RESIZE: u8 = 6;
    pub const UPDATE_SESSION_DISPLAY_SETTINGS: u8 = 7;
    pub const SET_ENHANCED: u8 = 8;
    pub const SEND_CTRL_ALT_DEL: u8 = 9;
    pub const TYPE_TEXT: u8 = 10;
}

mod c2p {
    pub const HELLO_ACK: u8 = 128;
    pub const HWND_READY: u8 = 129;
    pub const CONNECTING: u8 = 130;
    pub const CONNECTED: u8 = 131;
    pub const DISCONNECTED: u8 = 132;
    pub const ENHANCED_READY: u8 = 133;
    pub const DESKTOP_RESIZED: u8 = 134;
    pub const ERROR: u8 = 135;
    pub const MOUSE_ACTIVATED: u8 = 136;
    pub const LOG_LINE: u8 = 137;
}

/// Bitmask in [`RdpOptions::flags`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdpFlags(pub u32);

impl RdpFlags {
    pub const ENHANCED_SESSION: Self = Self(1 << 0);
    pub const FRAME_BUFFER_REDIRECTION: Self = Self(1 << 1);
    pub const MULTI_MONITOR: Self = Self(1 << 2);
    pub const ENHANCED_GRAPHICS: Self = Self(1 << 3);
    pub const FONT_SMOOTHING: Self = Self(1 << 4);
    pub const DESKTOP_COMPOSITION: Self = Self(1 << 5);
    pub const HARDWARE_ASSIST: Self = Self(1 << 6);
    pub const REDIRECT_CLIPBOARD: Self = Self(1 << 7);
    pub const REDIRECT_DRIVES: Self = Self(1 << 8);
    pub const REDIRECT_DEVICES: Self = Self(1 << 9);
    pub const REDIRECT_PORTS: Self = Self(1 << 10);
    pub const REDIRECT_SMART_CARDS: Self = Self(1 << 11);
    pub const AUDIO_CAPTURE_REDIRECT: Self = Self(1 << 12);

    pub fn set(&mut self, flag: Self, on: bool) {
        if on {
            self.0 |= flag.0;
        } else {
            self.0 &= !flag.0;
        }
    }

    pub fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }
}

impl std::ops::BitOr for RdpFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum AudioMode {
    /// Play on this machine.
    #[default]
    Redirect = 0,
    PlayOnServer = 1,
    None = 2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdpOptions {
    pub port: u16,
    pub desktop_width: u16,
    pub desktop_height: u16,
    /// 16, 24 or 32.
    pub color_depth: u16,
    pub flags: RdpFlags,
    pub audio_mode: AudioMode,
    /// 100 at 96 DPI; 0 lets rdphost assume 100.
    pub dpi_scale_percent: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplaySettings {
    pub width: u32,
    pub height: u32,
    pub physical_width_mm: u32,
    pub physical_height_mm: u32,
    pub orientation: u32,
    pub desktop_scale: u32,
    pub device_scale: u32,
}

/// Parent to child.
#[derive(Clone, Copy, Debug)]
pub enum Command<'a> {
    Hello {
        min_version: u8,
        max_version: u8,
    },
    Connect {
        options: &'a RdpOptions,
        server: &'a str,
        domain: &'a str,
        username: &'a str,
    },
    ConnectLocalVm {
        vm: &'a GUID,
        options: &'a RdpOptions,
    },
    Disconnect,
    Shutdown,
    Resize {
        width: u16,
        height: u16,
    },
    UpdateSessionDisplaySettings(DisplaySettings),
    SetEnhanced(bool),
    SendCtrlAltDel,
    TypeText(&'a str),
}

impl Command<'_> {
    /// A complete frame, header included.
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(128);
        b.extend([self.kind(), 0, 0, 0, 0, 0, 0, 0]);
        match *self {
            Self::Hello {
                min_version,
                max_version,
            } => b.extend([min_version, max_version, 0, 0]),
            Self::Connect {
                options,
                server,
                domain,
                username,
            } => put_options(&mut b, options, [server, domain, username]),
            Self::ConnectLocalVm { vm, options } => {
                b.extend(vm.data1.to_le_bytes());
                b.extend(vm.data2.to_le_bytes());
                b.extend(vm.data3.to_le_bytes());
                b.extend(vm.data4);
                put_options(&mut b, options, [LOCAL_VM_SERVER, "", ""]);
            }
            Self::Resize { width, height } => {
                b.extend(width.to_le_bytes());
                b.extend(height.to_le_bytes());
            }
            Self::UpdateSessionDisplaySettings(d) => {
                for v in [
                    d.width,
                    d.height,
                    d.physical_width_mm,
                    d.physical_height_mm,
                    d.orientation,
                    d.desktop_scale,
                    d.device_scale,
                ] {
                    b.extend(v.to_le_bytes());
                }
            }
            Self::SetEnhanced(on) => b.extend([on as u8, 0, 0, 0]),
            Self::TypeText(text) => {
                b.extend((text.len() as u32).to_le_bytes());
                b.extend(text.as_bytes());
            }
            Self::Disconnect | Self::Shutdown | Self::SendCtrlAltDel => {}
        }
        let payload = (b.len() - HEADER_SIZE) as u32;
        b[4..HEADER_SIZE].copy_from_slice(&payload.to_le_bytes());
        b
    }

    fn kind(&self) -> u8 {
        match self {
            Self::Hello { .. } => p2c::HELLO,
            Self::Connect { .. } => p2c::CONNECT,
            Self::ConnectLocalVm { .. } => p2c::CONNECT_LOCAL_VM,
            Self::Disconnect => p2c::DISCONNECT,
            Self::Shutdown => p2c::SHUTDOWN,
            Self::Resize { .. } => p2c::RESIZE,
            Self::UpdateSessionDisplaySettings(_) => p2c::UPDATE_SESSION_DISPLAY_SETTINGS,
            Self::SetEnhanced(_) => p2c::SET_ENHANCED,
            Self::SendCtrlAltDel => p2c::SEND_CTRL_ALT_DEL,
            Self::TypeText(_) => p2c::TYPE_TEXT,
        }
    }
}

fn put_options(b: &mut Vec<u8>, o: &RdpOptions, strings: [&str; 3]) {
    for v in [o.port, o.desktop_width, o.desktop_height, o.color_depth] {
        b.extend(v.to_le_bytes());
    }
    b.extend(o.flags.0.to_le_bytes());
    b.push(o.audio_mode as u8);
    b.extend(o.dpi_scale_percent.to_le_bytes());
    b.push(0);
    for s in strings {
        b.extend((s.len() as u32).to_le_bytes());
    }
    for s in strings {
        b.extend(s.as_bytes());
    }
}

/// A [`Command`] as the session host receives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Hello {
        min_version: u8,
        max_version: u8,
    },
    /// The username and domain are not here: supplying them without a password makes the
    /// control fail a sign-in before it prompts (gotcha #43).
    Connect {
        options: RdpOptions,
        server: String,
    },
    ConnectLocalVm {
        vm: GUID,
        options: RdpOptions,
    },
    Disconnect,
    Shutdown,
    UpdateSessionDisplaySettings(DisplaySettings),
    /// Valid, but hyprv handles it itself or the next command makes up for it.
    Ignored,
}

pub fn decode_request(kind: u8, payload: &[u8]) -> Result<Request, Malformed> {
    let fixed = |size: usize| {
        if payload.len() == size {
            Ok(payload)
        } else {
            Err(wrong_size(kind, payload))
        }
    };
    Ok(match kind {
        p2c::HELLO => {
            let p = fixed(4)?;
            Request::Hello {
                min_version: p[0],
                max_version: p[1],
            }
        }
        p2c::CONNECT => {
            let (options, server) = get_options(kind, payload)?;
            Request::Connect { options, server }
        }
        p2c::CONNECT_LOCAL_VM => {
            let (vm, rest) = payload
                .split_first_chunk::<16>()
                .ok_or_else(|| wrong_size(kind, payload))?;
            let (options, _) = get_options(kind, rest)?;
            let vm = GUID {
                data1: u32_at(vm, 0),
                data2: u16_at(vm, 4),
                data3: u16_at(vm, 6),
                data4: std::array::from_fn(|i| vm[8 + i]),
            };
            Request::ConnectLocalVm { vm, options }
        }
        p2c::DISCONNECT => {
            fixed(0)?;
            Request::Disconnect
        }
        p2c::SHUTDOWN => {
            fixed(0)?;
            Request::Shutdown
        }
        p2c::UPDATE_SESSION_DISPLAY_SETTINGS => {
            let p = fixed(28)?;
            Request::UpdateSessionDisplaySettings(DisplaySettings {
                width: u32_at(p, 0),
                height: u32_at(p, 4),
                physical_width_mm: u32_at(p, 8),
                physical_height_mm: u32_at(p, 12),
                orientation: u32_at(p, 16),
                desktop_scale: u32_at(p, 20),
                device_scale: u32_at(p, 24),
            })
        }
        p2c::RESIZE | p2c::SET_ENHANCED | p2c::SEND_CTRL_ALT_DEL | p2c::TYPE_TEXT => {
            Request::Ignored
        }
        _ => return Err(Malformed(format!("unknown type {kind}"))),
    })
}

/// The options and the server name behind them.
fn get_options(kind: u8, p: &[u8]) -> Result<(RdpOptions, String), Malformed> {
    const SIZE: usize = 28;
    if p.len() < SIZE {
        return Err(wrong_size(kind, p));
    }
    let (head, text) = p.split_at(SIZE);
    let [server, domain, user] = [16, 20, 24].map(|at| u32_at(head, at) as usize);
    if server.checked_add(domain).and_then(|n| n.checked_add(user)) != Some(text.len()) {
        return Err(wrong_size(kind, p));
    }
    let options = RdpOptions {
        port: u16_at(head, 0),
        desktop_width: u16_at(head, 2),
        desktop_height: u16_at(head, 4),
        color_depth: u16_at(head, 6),
        flags: RdpFlags(u32_at(head, 8)),
        audio_mode: match head[12] {
            1 => AudioMode::PlayOnServer,
            2 => AudioMode::None,
            _ => AudioMode::Redirect,
        },
        dpi_scale_percent: u16_at(head, 13),
    };
    let server = String::from_utf8_lossy(&text[..server]).into_owned();
    Ok((options, server))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RdpErrorCode {
    None,
    BasicSessionWithShieldedVm,
    HostStartupFailed,
    ProtocolError,
    Other(u32),
}

impl From<u32> for RdpErrorCode {
    fn from(raw: u32) -> Self {
        match raw {
            0 => Self::None,
            1 => Self::BasicSessionWithShieldedVm,
            2 => Self::HostStartupFailed,
            3 => Self::ProtocolError,
            _ => Self::Other(raw),
        }
    }
}

impl From<RdpErrorCode> for u32 {
    fn from(code: RdpErrorCode) -> Self {
        match code {
            RdpErrorCode::None => 0,
            RdpErrorCode::BasicSessionWithShieldedVm => 1,
            RdpErrorCode::HostStartupFailed => 2,
            RdpErrorCode::ProtocolError => 3,
            RdpErrorCode::Other(raw) => raw,
        }
    }
}

/// What a session reports to its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RdpEvent {
    Connecting,
    Connected {
        enhanced: bool,
        width: u32,
        height: u32,
    },
    /// An enhanced session finished logging in.
    EnhancedReady(bool),
    Disconnected {
        reason: i32,
        extended_reason: i32,
        /// False for a sign-out, a server-side close or a guest reboot.
        fatal: bool,
        /// Localized; empty unless `fatal`.
        description: String,
    },
    DesktopResized {
        width: u32,
        height: u32,
    },
    Error(RdpErrorCode),
    MouseActivated,
    /// Always the last event. Not a wire message.
    ChildExited {
        exit_code: u32,
    },
}

/// Child to parent.
#[derive(Debug, PartialEq, Eq)]
pub enum Message<'a> {
    HelloAck { version: u8, status: u8 },
    HwndReady(u64),
    LogLine { level: u8, text: Cow<'a, str> },
    Event(RdpEvent),
}

impl Message<'_> {
    /// A complete frame, header included.
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0; HEADER_SIZE];
        let with_text = |b: &mut Vec<u8>, text: &str| {
            b.extend((text.len() as u32).to_le_bytes());
            b.extend(text.as_bytes());
        };
        b[0] = match self {
            Self::HelloAck { version, status } => {
                b.extend([*version, *status, 0, 0]);
                c2p::HELLO_ACK
            }
            Self::HwndReady(hwnd) => {
                b.extend(hwnd.to_le_bytes());
                c2p::HWND_READY
            }
            Self::LogLine { level, text } => {
                b.extend([*level, 0, 0, 0]);
                with_text(&mut b, text);
                c2p::LOG_LINE
            }
            Self::Event(event) => match event {
                RdpEvent::Connecting => c2p::CONNECTING,
                RdpEvent::Connected {
                    enhanced,
                    width,
                    height,
                } => {
                    b.extend([*enhanced as u8, 0, 0, 0]);
                    b.extend(width.to_le_bytes());
                    b.extend(height.to_le_bytes());
                    c2p::CONNECTED
                }
                RdpEvent::EnhancedReady(ready) => {
                    b.extend([*ready as u8, 0, 0, 0]);
                    c2p::ENHANCED_READY
                }
                RdpEvent::Disconnected {
                    reason,
                    extended_reason,
                    fatal,
                    description,
                } => {
                    b.extend(reason.to_le_bytes());
                    b.extend(extended_reason.to_le_bytes());
                    b.extend([*fatal as u8, 0, 0, 0]);
                    with_text(&mut b, description);
                    c2p::DISCONNECTED
                }
                RdpEvent::DesktopResized { width, height } => {
                    b.extend(width.to_le_bytes());
                    b.extend(height.to_le_bytes());
                    c2p::DESKTOP_RESIZED
                }
                RdpEvent::Error(code) => {
                    b.extend(u32::from(*code).to_le_bytes());
                    c2p::ERROR
                }
                RdpEvent::MouseActivated => c2p::MOUSE_ACTIVATED,
                RdpEvent::ChildExited { .. } => unreachable!("not a wire message"),
            },
        };
        let payload = (b.len() - HEADER_SIZE) as u32;
        b[4..HEADER_SIZE].copy_from_slice(&payload.to_le_bytes());
        b
    }
}

/// The stream broke the protocol and cannot be resynchronized.
#[derive(Debug, PartialEq, Eq)]
pub struct Malformed(String);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "malformed message from hyprv-rdphost.exe: {}", self.0)
    }
}

impl std::error::Error for Malformed {}

/// Message type and payload size.
pub fn decode_header(h: [u8; HEADER_SIZE]) -> Result<(u8, usize), Malformed> {
    let size = u32_at(&h, 4) as usize;
    if size > MAX_PAYLOAD {
        return Err(Malformed(format!("type {} with {size} bytes", h[0])));
    }
    Ok((h[0], size))
}

pub fn decode(kind: u8, payload: &[u8]) -> Result<Message<'_>, Malformed> {
    let fixed = |size: usize| {
        if payload.len() == size {
            Ok(payload)
        } else {
            Err(wrong_size(kind, payload))
        }
    };
    // The text length is the last field of the fixed part.
    let with_text = |size: usize| {
        if payload.len() < size {
            return Err(wrong_size(kind, payload));
        }
        let (head, text) = payload.split_at(size);
        if u32_at(head, size - 4) as usize != text.len() {
            return Err(wrong_size(kind, payload));
        }
        Ok((head, String::from_utf8_lossy(text)))
    };
    Ok(match kind {
        c2p::HELLO_ACK => {
            let p = fixed(4)?;
            Message::HelloAck {
                version: p[0],
                status: p[1],
            }
        }
        c2p::HWND_READY => {
            let p = fixed(8)?;
            Message::HwndReady(u64::from(u32_at(p, 0)) | u64::from(u32_at(p, 4)) << 32)
        }
        c2p::LOG_LINE => {
            let (p, text) = with_text(8)?;
            Message::LogLine { level: p[0], text }
        }
        c2p::CONNECTING => {
            fixed(0)?;
            Message::Event(RdpEvent::Connecting)
        }
        c2p::CONNECTED => {
            let p = fixed(12)?;
            Message::Event(RdpEvent::Connected {
                enhanced: p[0] != 0,
                width: u32_at(p, 4),
                height: u32_at(p, 8),
            })
        }
        c2p::DISCONNECTED => {
            let (p, text) = with_text(16)?;
            Message::Event(RdpEvent::Disconnected {
                reason: u32_at(p, 0) as i32,
                extended_reason: u32_at(p, 4) as i32,
                fatal: p[8] != 0,
                description: text.into_owned(),
            })
        }
        c2p::ENHANCED_READY => Message::Event(RdpEvent::EnhancedReady(fixed(4)?[0] != 0)),
        c2p::DESKTOP_RESIZED => {
            let p = fixed(8)?;
            Message::Event(RdpEvent::DesktopResized {
                width: u32_at(p, 0),
                height: u32_at(p, 4),
            })
        }
        c2p::ERROR => Message::Event(RdpEvent::Error(u32_at(fixed(4)?, 0).into())),
        c2p::MOUSE_ACTIVATED => {
            fixed(0)?;
            Message::Event(RdpEvent::MouseActivated)
        }
        _ => return Err(Malformed(format!("unknown type {kind}"))),
    })
}

fn wrong_size(kind: u8, payload: &[u8]) -> Malformed {
    Malformed(format!("type {kind} with {} bytes", payload.len()))
}

/// `at + 4` must be within `b`.
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// `at + 2` must be within `b`.
fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER_FILE: &str = include_str!("../../../src/shared/RdpIpc.h");

    fn options() -> RdpOptions {
        RdpOptions {
            port: 0x0102,
            desktop_width: 0x0304,
            desktop_height: 0x0506,
            color_depth: 32,
            flags: RdpFlags::ENHANCED_SESSION | RdpFlags::AUDIO_CAPTURE_REDIRECT,
            audio_mode: AudioMode::None,
            dpi_scale_percent: 0x0708,
        }
    }

    fn header_size_of(name: &str) -> usize {
        HEADER_FILE
            .lines()
            .find_map(|l| {
                let rest = l.trim().strip_prefix("static_assert(sizeof(")?;
                let (found, rest) = rest.split_once(')')?;
                let size = rest.trim().strip_prefix("==")?.split(',').next()?;
                (found == name).then(|| size.trim().parse().unwrap())
            })
            .unwrap_or_else(|| panic!("no static_assert for {name}"))
    }

    #[test]
    fn command_sizes_match_the_header() {
        let o = options();
        let vm = GUID::zeroed();
        let display = DisplaySettings {
            width: 1,
            height: 2,
            physical_width_mm: 3,
            physical_height_mm: 4,
            orientation: 5,
            desktop_scale: 6,
            device_scale: 7,
        };
        let connect = Command::Connect {
            options: &o,
            server: "",
            domain: "",
            username: "",
        };
        let local = Command::ConnectLocalVm {
            vm: &vm,
            options: &o,
        };
        let resize = Command::Resize {
            width: 1,
            height: 2,
        };
        let hello = Command::Hello {
            min_version: 3,
            max_version: 3,
        };
        assert_eq!(header_size_of("Header"), HEADER_SIZE);
        for (command, name, kind, tail) in [
            (hello, "Hello", 1, 0),
            (connect, "Connect", 2, 0),
            (connect, "RdpOptions", 2, 0),
            (local, "ConnectLocalVm", 3, LOCAL_VM_SERVER.len()),
            (resize, "Resize", 6, 0),
            (
                Command::UpdateSessionDisplaySettings(display),
                "UpdateSessionDisplaySettings",
                7,
                0,
            ),
            (Command::SetEnhanced(true), "SetEnhanced", 8, 0),
            (Command::TypeText(""), "TypeText", 10, 0),
        ] {
            let frame = command.encode();
            assert_eq!(frame.len(), HEADER_SIZE + header_size_of(name) + tail);
            assert_eq!(frame[0], kind, "{name}");
            assert_eq!(u32_at(&frame, 4) as usize, frame.len() - HEADER_SIZE);
        }
        for (command, kind) in [
            (Command::Disconnect, 4),
            (Command::Shutdown, 5),
            (Command::SendCtrlAltDel, 9),
        ] {
            assert_eq!(command.encode(), [kind, 0, 0, 0, 0, 0, 0, 0]);
        }
    }

    #[test]
    fn message_sizes_match_the_header() {
        for (name, kind) in [
            ("HelloAck", 128),
            ("HwndReady", 129),
            ("Connected", 131),
            ("Disconnected", 132),
            ("EnhancedReady", 133),
            ("DesktopResized", 134),
            ("Error", 135),
            ("LogLine", 137),
        ] {
            let size = header_size_of(name);
            let zeros = vec![0; size + 1];
            assert!(decode(kind, &zeros[..size]).is_ok(), "{name}");
            for wrong in [0, size - 1, size + 1] {
                assert!(decode(kind, &zeros[..wrong]).is_err(), "{name} {wrong}");
            }
        }
        for kind in [130, 136] {
            assert!(decode(kind, &[]).is_ok());
            assert!(decode(kind, &[0]).is_err());
        }
    }

    #[test]
    fn connect_places_every_field_and_string() {
        let frame = Command::Connect {
            options: &options(),
            server: "höst",
            domain: "dom",
            username: "me",
        }
        .encode();
        let mut want = vec![2, 0, 0, 0, 38, 0, 0, 0];
        want.extend([0x02, 0x01, 0x04, 0x03, 0x06, 0x05, 32, 0]);
        want.extend([0x01, 0x10, 0, 0, 2, 0x08, 0x07, 0]);
        want.extend([5, 0, 0, 0, 3, 0, 0, 0, 2, 0, 0, 0]);
        want.extend("höstdomme".as_bytes());
        assert_eq!(frame, want);
    }

    #[test]
    fn connect_local_vm_uses_guid_memory_order() {
        let vm = GUID::try_from("01020304-0506-0708-090A-0B0C0D0E0F10").unwrap();
        let frame = Command::ConnectLocalVm {
            vm: &vm,
            options: &options(),
        }
        .encode();
        let guid = [4, 3, 2, 1, 6, 5, 8, 7, 9, 10, 11, 12, 13, 14, 15, 16];
        assert_eq!(frame[8..24], guid);
        assert_eq!(frame[40..52], [9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&frame[52..], b"localhost");
    }

    #[test]
    fn decodes_fields() {
        let mut p = Vec::new();
        p.extend(2308i32.to_le_bytes());
        p.extend((-1i32).to_le_bytes());
        p.extend([1, 0, 0, 0, 4, 0, 0, 0]);
        p.extend(b"gone");
        assert_eq!(
            decode(132, &p),
            Ok(Message::Event(RdpEvent::Disconnected {
                reason: 2308,
                extended_reason: -1,
                fatal: true,
                description: "gone".into(),
            }))
        );
        assert_eq!(
            decode(131, &[1, 0, 0, 0, 0, 4, 0, 0, 0, 3, 0, 0]),
            Ok(Message::Event(RdpEvent::Connected {
                enhanced: true,
                width: 1024,
                height: 768,
            }))
        );
        assert_eq!(
            decode(129, &[1, 0, 0, 0, 2, 0, 0, 0]),
            Ok(Message::HwndReady(0x2_0000_0001))
        );
        assert_eq!(
            decode(137, &[1, 0, 0, 0, 2, 0, 0, 0, b'h', b'i']),
            Ok(Message::LogLine {
                level: 1,
                text: "hi".into(),
            })
        );
        assert_eq!(
            decode(135, &[9, 0, 0, 0]),
            Ok(Message::Event(RdpEvent::Error(RdpErrorCode::Other(9))))
        );
    }

    #[test]
    fn requests_survive_the_trip() {
        let options = options();
        let vm = GUID::try_from("01020304-0506-0708-090A-0B0C0D0E0F10").unwrap();
        let display = DisplaySettings {
            width: 1,
            height: 2,
            physical_width_mm: 3,
            physical_height_mm: 4,
            orientation: 5,
            desktop_scale: 6,
            device_scale: 7,
        };
        let connect = Command::Connect {
            options: &options,
            server: "höst",
            domain: "dom",
            username: "me",
        };
        let local = Command::ConnectLocalVm {
            vm: &vm,
            options: &options,
        };
        for (command, want) in [
            (
                connect,
                Request::Connect {
                    options: options.clone(),
                    server: "höst".into(),
                },
            ),
            (
                local,
                Request::ConnectLocalVm {
                    vm,
                    options: options.clone(),
                },
            ),
            (Command::Disconnect, Request::Disconnect),
            (Command::Shutdown, Request::Shutdown),
            (
                Command::UpdateSessionDisplaySettings(display),
                Request::UpdateSessionDisplaySettings(display),
            ),
            (Command::TypeText("x"), Request::Ignored),
        ] {
            let frame = command.encode();
            let payload = &frame[HEADER_SIZE..];
            assert_eq!(decode_request(frame[0], payload), Ok(want));
        }
        let frame = connect.encode();
        for cut in [HEADER_SIZE, frame.len() - 1] {
            assert!(decode_request(frame[0], &frame[HEADER_SIZE..cut]).is_err());
        }
    }

    #[test]
    fn messages_survive_the_trip() {
        for message in [
            Message::HelloAck {
                version: 3,
                status: 1,
            },
            Message::HwndReady(0x2_0000_0001),
            Message::LogLine {
                level: 1,
                text: "höst".into(),
            },
            Message::Event(RdpEvent::Connecting),
            Message::Event(RdpEvent::Connected {
                enhanced: true,
                width: 1024,
                height: 768,
            }),
            Message::Event(RdpEvent::EnhancedReady(true)),
            Message::Event(RdpEvent::Disconnected {
                reason: 2308,
                extended_reason: -1,
                fatal: true,
                description: "gone".into(),
            }),
            Message::Event(RdpEvent::DesktopResized {
                width: 1,
                height: 2,
            }),
            Message::Event(RdpEvent::Error(RdpErrorCode::HostStartupFailed)),
            Message::Event(RdpEvent::MouseActivated),
        ] {
            let frame = message.encode();
            let header = std::array::from_fn(|i| frame[i]);
            assert_eq!(
                decode_header(header),
                Ok((frame[0], frame.len() - HEADER_SIZE))
            );
            assert_eq!(decode(frame[0], &frame[HEADER_SIZE..]), Ok(message));
        }
    }

    #[test]
    fn rejects_malformed_frames() {
        assert!(decode(137, &[1, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, b'x']).is_err());
        assert!(decode(0, &[]).is_err());
        assert!(decode(138, &[]).is_err());
        assert_eq!(decode_header([137, 0, 0, 0, 0, 0, 1, 0]), Ok((137, 65536)));
        assert!(decode_header([137, 0, 0, 0, 1, 0, 1, 0]).is_err());
        assert!(decode_header([137, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF]).is_err());
    }
}
