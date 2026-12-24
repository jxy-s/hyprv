---
name: build
description: Build hyprv with cargo. Use this when verifying that a code change compiles, or after touching anything under crates/ or packaging/.
---

# Build hyprv

```powershell
cargo build                              # hyprv.exe and hyprv-rdphost.exe, in target\debug
cargo fmt --all
cargo clippy --workspace --all-targets   # must be clean
cargo test --workspace                   # offline tests, seconds
```

`cargo build` leaves out `crates/xtask`; clippy and test with `--workspace` include it.

## Prerequisites

The Rust toolchain, the Visual Studio C++ build tools (linker) and the Windows SDK. No developer shell is needed. The first build compiles GPUI and takes minutes.

## Things to know

- **`cargo test` alone does not rebuild `target\debug\hyprv-rdphost.exe`.** Run `cargo build` before starting the app or the round-trip test, or you test the old host.
- **"Access is denied" while linking** means the app is running. Close it, or stop the processes you started yourself.
- A release package (`cargo xtask package`) builds both architectures; see the `release` skill.
