# hyprv: Claude project briefing

Read this before touching anything. It's deliberately small. Conventions for the code are in `.claude/rules/rust.md`, which loads when you open a file under `crates/` or `packaging/`. Detail is in `docs/`, recipes are in skills.

## What hyprv is

A Hyper-V VM client for Windows, in Rust with GPUI. Successor of VMPlex (C#/WPF, sibling repo). Ships as a signed MSIX bundle (`release` skill). How it works: `docs/ARCHITECTURE.md`; wire protocol: `docs/IPC.md`. Two points drive most of the design:

- **Out-of-process RDP host (`hyprv-rdphost.exe`).** The Remote Desktop control (`mstscax`) leaks handles and memory. hyprv starts one host process per session tab and talks to it over a named pipe, so closing the tab gets everything back. Never move the control into `hyprv.exe`.
- **The guest is a separate window on top of ours.** The host's popup covers the tab's content area, so anything hyprv draws in its own window is hidden under it. Dialogs are real windows and menus are Win32 menus for that reason. Tabs can move between windows and take their popup along.

## Repository layout

| Path | Holds |
|---|---|
| `crates/hyprv` | the app |
| `crates/hyprv-core` | Hyper-V, settings, log, session host client, IPC. No UI |
| `crates/hyprv-rdphost` | the session host |
| `crates/xtask` | `cargo xtask package` |
| `packaging/` | MSIX manifest, `.appinstaller` template, tile images |
| `assets/` | the icon |
| `docs/` | architecture, IPC, gotchas |

`target/` and `dist/` are build output.

## Build, check, release

`build`, `verify` and `launch` skills for daily work, `release` for a signed bundle. Always pass `--data-dir <temp dir>` when testing: without it the app uses the real settings and reconnects the saved tabs.

## Gotchas: two strict rules

**`docs/GOTCHAS.md` is the single source of truth** for every subtle, expensive-to-rediscover fact about Hyper-V, the Remote Desktop control and MSIX, grouped by area and numbered.

1. **Consult it, always.** Before touching WMI `Modify*`/`Add*`/`Remove*` calls, RDP options, the popup, the IPC format, connect and reconnect logic, boot order, storage, network adapters, security, snapshots, COM ports, VM creation or packaging, read the matching section FIRST. It's also the first place to look for anything that "saves fine but nothing happens".
2. **Record new ones there, never here.** Next number, right section, and a short note at the code site.

## See also

- `.claude/rules/rust.md`: crate layout, rules, commands
- `.claude/PLAN.md`: roadmap index into `.claude/plans/`
- `.claude/skills/`: `build`, `launch`, `verify`, `release`, `multi-agent`
