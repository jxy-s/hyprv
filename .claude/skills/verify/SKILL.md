---
name: verify
description: Validate a hyprv code change by running the built binary and inspecting its log. Use after build succeeds and the change is observable (UI behavior, IPC, settings persistence, VM action wiring).
---

# Verify a hyprv change

A build proves that the code compiles. Verifying proves that it does what you meant. Skip this for refactors with identical behavior and for docs.

## Steps

1. `cargo build`, then `cargo clippy --workspace --all-targets` and `cargo test --workspace`.
2. For the host or the IPC, the round trip with the real host:
   ```powershell
   $env:HYPRV_RDPHOST = "$PWD\target\debug\hyprv-rdphost.exe"
   cargo test -p hyprv-core --lib rdp -- --ignored
   ```
3. For Hyper-V operations, the live tests. They create and delete their own `hyprv-port-*` VMs and must stay single-threaded:
   ```powershell
   cargo test -p hyprv-core --test ops -- --ignored --test-threads=1       # about 4 minutes
   cargo test -p hyprv-core --test devices -- --ignored --test-threads=1
   ```
4. For anything visible, run the app with **`--data-dir <temp dir>`** and exercise the change. You can drive the UI yourself with `SendInput` and `PrintWindow`; wake the display first (gotcha #65).

Never change or connect to the user's existing VMs. Use a throwaway one.

## The log

`hyprv.log` is in the data folder, starts over with each launch, and can be read while hyprv runs. In debug builds it is always on; otherwise `diagnostics.loggingEnabled` in `settings.json` decides.

| Line | Means |
|---|---|
| `[window] restored N tabs` | startup finished |
| `[tab <guid>] connecting enhanced=… running=…` | a VM tab starts a session |
| `[remote] connecting to …` | the same for a remote host |
| `[rdp] spawned pid=N`, `[rdp] pid=N ready` | the host started, and its handshake succeeded |
| `[rdphost <VM> pid=N] …` | a line from the host |
| `… [host] connect vm pcb=…` | the control was set up, with size and scale |
| `… [cb] connected WxH enhanced=…` | the session is up |
| `… [cb] disconnected reason=… fatal=…` | it ended; 0 to 3 are ordinary |
| `[tab <guid>] reconnecting` | expected after a guest restart. Two hosts at once are not (gotcha #41) |
| `[rdp] pid=N exited with code 0` | the host closed cleanly |
| `[ui] operation failed: …` | what the user saw as an error |

## Report

Name the behavior you saw, the log line that proves it, and anything odd next to it. If you couldn't run it, say so. Reading the source and finding it plausible is not verification.
