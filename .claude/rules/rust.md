---
paths:
  - "crates/**"
  - "Cargo.toml"
  - "packaging/**"
---

# crates/ — the Rust + GPUI app

`hyprv.exe` in Rust. It talks to the same C++ `hyprv-rdphost.exe` over the same wire contract (`src/shared/RdpIpc.h`) and shares `settings.json` with the C++ app in `src/app`.

## Layout

| Crate | Owns |
|---|---|
| `crates/hyprv-core` | No UI. `wmi.rs`, `vm/` (poller and every VM operation), `settings.rs`, `log.rs`, `ipc.rs`, `rdp.rs` |
| `crates/hyprv` | Windows, tabs, pages, dialogs, theme |

Every module starts with a `//!` line saying what it is for. Start there.

## Rules

- **WMI blocks.** The UI never calls it directly: use `app::act` for fire-and-forget on a VM, or `cx.background_spawn`. Only the cached reads (`all`, `by_guid`, `has_first_snapshot`, `connect_status`) are allowed in `render`.
- **Every edit is read back.** Hyper-V can report success and apply nothing. Use `storage::confirm`.
- **Never retry a method that changes something.** Reads retry by themselves during a provider outage. Read-only methods use `call_read_only`; changing ones use `power::request`, which gives `OutcomeUnknown` when Hyper-V drops out mid-call. That is not a failure, so don't roll back on it.
- **A VM missing from the list closes its tab.** The poller must never publish a partial list (gotcha #54).
- **Deleting a VM or a snapshot can corrupt a shared disk.** Both go through `DiskChains` first (gotcha #60).
- **Window calls to the rdphost popup are asynchronous.** A synchronous cross-process call re-enters GPUI. Call `popup.focus()` only from a spawned foreground task, and release the owner before destroying a window.
- **Pages never store a `Window` or an `HWND`.** Tabs move between windows.
- **Dialogs are real top-level windows** (`dialogs.rs`) and menus are Win32 menus (`menus.rs`), so both stack above the guest. Tooltips and in-window popups draw under it.
- **VM settings** compare two `Form`s (`vm_settings/changes.rs`). A new field is a `Form` field plus a `Change`; Save, the section markers and the apply step follow from that.
- No `unwrap` on anything Windows, WMI or a file can influence.

## Build, run, test

```powershell
cargo build -p hyprv
cargo clippy --workspace --all-targets
cargo test --workspace                 # offline
target\debug\hyprv.exe --data-dir <temp dir> --rdphost bin\x64\Debug\hyprv-rdphost.exe
```

- **Always pass `--data-dir` when testing.** Without it the app uses the real settings and reconnects the saved tabs.
- The rdphost comes from the C++ build (`build` skill). Without `--rdphost` it is looked up next to `hyprv.exe`.
- Live Hyper-V tests are ignored by default: `cargo test -p hyprv-core --test ops -- --ignored --test-threads=1` (about 4 minutes) and `--test devices`. They create and delete their own `hyprv-port-*` VMs. Keep them single-threaded, because Hyper-V's WMI provider drops out under parallel load.

## Release

`pwsh tools/make-msix-rust.ps1` builds, bundles and signs into `dist/rust/` (`-SkipSign` for an unsigned bundle). The version lives only in `Cargo.toml` (`[workspace.package]`). Gotchas #62 and #63.
