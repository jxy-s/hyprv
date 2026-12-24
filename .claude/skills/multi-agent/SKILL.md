---
name: multi-agent
description: Sub-area file-scoping for running multiple agents in parallel on the hyprv repo without stepping on each other. Use this when coordinating parallel/concurrent work, claiming an in-flight area, or deciding which files an agent may touch.
---

# Multi-agent guidance

Give each agent an area of its own. The files of one area may be edited together; crossing into another needs coordination.

| Area | Files |
|---|---|
| VM list, menus | `crates/hyprv/src/{rail,menus}.rs` |
| Info panel | `crates/hyprv/src/flyout.rs` |
| Welcome page | `crates/hyprv/src/welcome.rs` |
| Settings page | `crates/hyprv/src/app_settings.rs` |
| VM settings dialog | `crates/hyprv/src/vm_settings/` |
| New VM dialog | `crates/hyprv/src/new_vm.rs`, `crates/hyprv-core/src/vm/create.rs` |
| Remote hosts | `crates/hyprv/src/{remote_tab,remote_host_dialog}.rs` |
| Sessions | `crates/hyprv/src/{session,vm_tab}.rs`, `crates/hyprv-core/src/rdp.rs` |
| Windows, tabs, dragging | `crates/hyprv/src/{workspace,tabs,app}.rs` |
| Dialogs, theme, shared controls | `crates/hyprv/src/{dialogs,theme,ui,win,pickers}.rs` |
| Hyper-V | `crates/hyprv-core/src/{wmi,model}.rs`, `crates/hyprv-core/src/vm/` |
| Settings file, log | `crates/hyprv-core/src/{settings,log}.rs` |
| Session host | `crates/hyprv-rdphost/` |
| Packaging | `crates/xtask/`, `packaging/` |

- **One agent at a time for `crates/hyprv-core/src/{ipc,pipe}.rs`.** Both programs use them. The others wait until the change has landed.
- `workspace.rs`, `tabs.rs` and `settings.rs` are touched by many features. Give them one owner and send the others' changes there.
- Agents in one checkout share `target/`, so their builds wait for each other. Use a worktree each for longer work.
- **Only one agent runs live Hyper-V tests** (`rules/rust.md`).

Claim an area in `.claude/PLAN.md` under "In flight".
