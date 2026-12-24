# hyprv ↔ rdphost IPC

Wire-protocol reference. Source of truth: `crates/hyprv-core/src/ipc.rs`, which both programs use. The pipe itself is `pipe.rs` next to it.

## Transport

- **Named pipe**, one per child. Name: `\\.\pipe\hyprv-rdp-<guid>` (the GUID is the pipe id passed to the child via `--pipe=<guid>` on the command line).
- Parent (`hyprv.exe`) is the **server**. Creates the pipe, spawns the child suspended, assigns to the kill-on-job-close job, resumes.
- Child (`hyprv-rdphost.exe`) connects, completes a `Hello`/`HelloAck` handshake, sends `HwndReady` once its popup HWND exists.
- **Protocol version: 3** (`PROTOCOL_VERSION`). The handshake negotiates min/max; both EXEs ship together so they always agree. v2 enriched `Disconnected` (added the `fatal` byte + trailing description string — see "Disconnect classification" below). v3 added a user name to `Connect`.

## Frame format

Every message is a fixed 8-byte header followed by `payloadSize` bytes:

| Offset | Size | Field |
|------:|-----:|-------|
| 0 | 1 | type |
| 1 | 3 | reserved, 0 |
| 4 | 4 | `payloadSize`, little-endian |

Direction is implicit in the sender. `type` enum values 0-127 are parent→child (P2C); 128-255 are child→parent (C2P). A printed dump can tell direction at a glance.

A payload is a packed little-endian structure, for some messages followed by UTF-8 text whose length is in the structure. Sizes below are those of the fixed part. The tests in `ipc.rs` pin every size and number, so an accidental layout change fails them. A payload of the wrong size, or one over 64 KB, is malformed and ends the session.

## P2C — parent to child

| Value | Name                          | Payload                                                          | When                                                 |
|------:|-------------------------------|------------------------------------------------------------------|------------------------------------------------------|
| 1     | `Hello`                       | `Hello` (4B)                                                     | First message after pipe-connect                     |
| 2     | `Connect`                     | `Connect` (28B) + UTF-8 server + domain + username               | Generic RDP connect (remote hosts)                   |
| 3     | `ConnectLocalVm`              | `ConnectLocalVm` (44B) + UTF-8 server                            | Start a Hyper-V VM session — vmGuid + RdpOptions     |
| 4     | `Disconnect`                  | _(none)_                                                         | Tear down mstscax session, keep child alive          |
| 5     | `Shutdown`                    | _(none)_                                                         | Child ends its message loop and exits                |
| 6     | `Resize`                      | `Resize` (4B)                                                    | (Ignored by the child)                               |
| 7     | `UpdateSessionDisplaySettings`| `UpdateSessionDisplaySettings` (28B)                             | Enhanced post-login dynamic resize                   |
| 8     | `SetEnhanced`                 | `SetEnhanced` (4B)                                               | (Ignored by the child)                               |
| 9     | `SendCtrlAltDel`              | _(none)_                                                         | (Ignored: hyprv types through `Msvm_Keyboard`)       |
| 10    | `TypeText`                    | `TypeText` (4B)                                                  | (Ignored: hyprv types through `Msvm_Keyboard`)       |

## C2P — child to parent

| Value | Name             | Payload                            | When                                                |
|------:|------------------|------------------------------------|-----------------------------------------------------|
| 128   | `HelloAck`       | `HelloAck` (4B)                    | Child responds to `Hello`                           |
| 129   | `HwndReady`      | `HwndReady` (8B — popup HWND)      | After popup window is created                       |
| 130   | `Connecting`     | _(none)_                           | mstscax `OnConnecting` (DISPID 1)                   |
| 131   | `Connected`      | `Connected` (12B)                  | mstscax `OnConnected` (DISPID 2)                    |
| 132   | `Disconnected`   | `Disconnected` (16B) + UTF-8 desc  | mstscax `OnDisconnected` (DISPID 4) — see below      |
| 133   | `EnhancedReady`  | `EnhancedReady` (4B)               | mstscax `OnLoginComplete` (DISPID 3) — enhanced ready |
| 134   | `DesktopResized` | `DesktopResized` (8B)              | mstscax `OnRemoteDesktopSizeChange` (DISPID 12)     |
| 135   | `Error`          | `Error` (4B — RdpErrorCode)        | Setup / connect failure (parent maps code → message) |
| 136   | `MouseActivated` | _(none)_                           | (Not sent)                                          |
| 137   | `LogLine`        | `LogLine` (8B) + UTF-8 text bytes  | A line for hyprv's log                              |

## Connect-flow timing

The handshake is strict: hyprv sends `Hello` and reads exactly `HelloAck` and `HwndReady`. **The child must not send anything else before that** (gotcha #5). `output.rs` in the host queues events and log lines until then. Afterwards the `rdp-events` thread reads the pipe and accepts every message. hyprv does all of this off the UI thread and waits up to 30 seconds, because a cold start loads the control from disk.

```
parent                                            child
  │                                                 │
  ├──── CreateProcess hyprv-rdphost --pipe=guid ──▶│
  │                                                  opens the pipe
  │ ◀──── (pipe connected) ───────────────────────┤
  │                                                 │
  ├──── P2C::Hello ──────────────────────────────▶│
  │                                                 │
  │ ◀──── C2P::HelloAck ─────────────────────────┤
  │                                                 │
  │                                                  CreateWindowEx (popup)
  │                                                  creates the control in it
  │                                                 │
  │ ◀──── C2P::HwndReady ────────────────────────┤
  │                                                 │
  ├──── sets the popup's owner and position ────▶│
  │     (window calls, not messages)                │ ← WM_SIZE if the size changed
  │                                                 │
  ├──── P2C::ConnectLocalVm (or Connect) ────────▶│
  │                                                  sets the control up
  │ ◀──── (async) C2P::DesktopResized ───────────┤  and calls its Connect()
  │ ◀──── (async) C2P::Connecting ───────────────┤   ← mstscax DISPID 1
  │ ◀──── (async) C2P::Connected ────────────────┤   ← mstscax DISPID 2
  │ ◀──── (async) C2P::EnhancedReady (enhanced) ─┤   ← mstscax DISPID 3
  │ ◀──── (async) C2P::LogLine x N (continuous) ─┤   ← lines for the log
  │                                                 │
  │ ◀── pipe break OR P2C::Shutdown ─ tear-down ──┤
```

## Disconnect classification (connect-error surfacing)

`Disconnected` carries the raw mstscax `discReason`/`extendedReason` **plus** a `fatal` byte and an optional trailing UTF-8 description (`descByteLen` bytes after the fixed struct):

- **`fatal`** — the child sets it to `discReason > 3`. mstscax reason codes 0..3 (NoInfo / LocalNotError / RemoteByUser / ByServer) are benign/expected (clean logoff, server-initiated, guest reboot); anything higher (socket / timeout / auth / protocol) is a real error.
- **description** — only populated when `fatal`; it's the localized text from `IMsRdpClient::GetErrorDescription(discReason, ext)`, i.e. the same message mstscax itself would show. Benign drops send `descByteLen = 0` to keep the common reboot/logoff frame small.

hyprv does not show every fatal drop. A session that was connected reconnects quietly, whatever the reason; only a tab that never connected gives up, after four failures in a row, and shows the description with a **Retry** button. Gotcha #42 has the details.

`Error` (1 basic session with a shielded VM, 2 host startup failed, 3 protocol error) ends the attempt and is shown the same way. The host only sends 2; hyprv raises 3 itself for a malformed frame.

## Adding a message

1. Add its number to `p2c` or `c2p` in `ipc.rs`. Append; don't reuse numbers.
2. Add a `Command` and a `Request` variant (to the child) or a `Message` or `RdpEvent` variant (to hyprv), with their encoding and decoding.
3. Add it to the layout and round-trip tests in the same file.
4. Handle it: `Host::on_request` in `crates/hyprv-rdphost/src/host.rs`, or `on_event` of the tabs in `crates/hyprv`.
5. Raise `PROTOCOL_VERSION` when the layout of an existing message changes.

Both programs are always built and shipped together, so there is no compatibility between versions to keep.
