# hyprv architecture

How hyprv works and why. The layout and rules for working on it are in `.claude/CLAUDE.md` and `.claude/rules/rust.md`, the wire protocol in `docs/IPC.md`, and the traps in `docs/GOTCHAS.md`.

## Two processes

**`hyprv.exe`** (`crates/hyprv`) has the windows, tabs, pages and dialogs, drawn with GPUI. It talks to Hyper-V and owns the settings and the log through `crates/hyprv-core`, which has no UI.

**`hyprv-rdphost.exe`** (`crates/hyprv-rdphost`) holds the Remote Desktop control (`mstscax`) for **one** session. hyprv starts one per session tab.

The control leaks handles and memory each time it is used. VMPlex, the predecessor, hosted it in-process, and the leak stayed until the program closed. Here it ends with the tab. **Don't move the control back into `hyprv.exe`.**

```
hyprv.exe                                   hyprv-rdphost.exe (one per session)
┌──────────────────────────────┐            ┌────────────────────────────┐
│ Workspace (a window)         │   named    │ popup window (WS_POPUP)    │
│  └ VmTab / RemoteTab         │   pipe     │  └ AtlAxWin                │
│     └ Surface ── RdpClient ──┼────────────┼──   └ mstscax control      │
└──────────────────────────────┘            └────────────────────────────┘
        the popup is owned by the window and placed over its content area
```

### The popup

The host's window is a top-level popup, not a child window. hyprv makes its own window the popup's owner, so the popup stacks above it and minimizes with it, and keeps it over the tab's content area in physical pixels.

`Surface` (`crates/hyprv/src/session.rs`) does this for both kinds of session tab. `Workspace::place_sessions` gives each tab its window, area and DPI; `Surface::sync` turns that into the popup's owner, position and visibility. Three consequences:

- **Whatever hyprv draws in its own window is under the guest.** Dialogs are therefore real top-level windows (`dialogs.rs`) and context menus are Win32 menus (`menus.rs`). A dialog also disables the popups of the window it blocks.
- **The popup is exactly as large as the session** and centered. It follows the size the control reports (gotcha #1).
- **Calls to the popup are asynchronous**, because a synchronous one would let messages re-enter GPUI. `Popup::focus` is the exception and has its own rules (see its comment). It attaches the two input queues, which cross-process focus needs.

### Life of a session

1. `session::start` runs `RdpClient::spawn` in the background. It creates the pipe, starts the host suspended, puts it into a job object and resumes it, then does the handshake, which ends with the popup's `HWND`.
2. hyprv sets the popup's owner and position and sends `Connect` or `ConnectLocalVm`. The popup must have its final size by then.
3. Events arrive on the `rdp-events` thread and reach the tab through a channel. On `Connected` the popup is shown and gets the focus.
4. `Surface::stop` drops the client. A thread sends `Shutdown`, waits up to 2 s and terminates the host if it's still there. When hyprv exits it gives its hosts the same 2 s.

Each start and stop raises the surface's `epoch`, so events of an earlier host are dropped. The job object is kill-on-close: however hyprv ends, no host survives it.

`VmTab` (`vm_tab.rs`) decides *when* to do this: connecting while the VM still starts, reconnecting after a guest restart, and changing between basic and enhanced sessions. The reasons are in gotchas #41, #42, #55 and #57.

## Windows and tabs

`Workspace` (`workspace.rs`) is a window: tabs in the title bar, the rail (`rail.rs`) on the left, the info panel (`flyout.rs`) on the right. Rail and panel belong to the window, not to a tab.

`Tab` (`tabs.rs`) is an enum of the four kinds: `Welcome`, `Vm`, `Remote` and `Settings`. A new kind is a variant there plus an opener in `workspace.rs`; the compiler finds the rest.

- **A dragged tab is decided on release.** On a window's tab strip it moves there; anywhere else, window bodies and guests included, it gets a window of its own. No window appears during the drag. A window's only tab doesn't tear out.
- **A moved tab keeps its session.** `adopt` changes the popup's owner before the old window can close, because destroying an owner destroys its popup.
- **Pages never store a `Window` or an `HWND`**, since a tab can change windows.
- **Only the first window is saved and restored** (position, panels, tabs).
- Closing the last session tab opens a welcome tab. Closing the last tab of another kind closes the window.
- There is one settings tab per window. Welcome tabs can repeat.

At startup, restored VM tabs open before Hyper-V has answered. A VM that isn't in the list yet is "Loading…", not missing: `has_first_snapshot()` tells the two apart. Restored remote hosts wait for a click, or each would ask for a password.

## Remote hosts

A saved machine reached by plain RDP. `RemoteTab` uses the same `Surface` and host as a VM, without the Hyper-V parts; gotcha #43 has the differences. The password is asked for every time and never stored. The address is the key, compared without case.

This is not remote *Hyper-V management*, which doesn't exist yet.

## Hyper-V

`VmManager` (`crates/hyprv-core/src/vm/`) is the only way to Hyper-V. `wmi.rs` below it wraps WMI: `Scope`, `Object`, typed `get` and `set`, and methods. There are no generated classes. All of it runs in COM's multithreaded apartment, so objects can be used from any background thread.

**Reading.** `vm/poll.rs` polls every second and publishes a list of plain `VirtualMachine` values (`model.rs`).

- An idle poll reads the summary only; the configuration follows every 5 s or after a change.
- A subscription to `Msvm_ComputerSystem` changes brings the next poll forward.
- Guest IP addresses and key-value data come from a separate thread, because Hyper-V asks each guest in turn and can take over a second for each.
- A failed or doubtful answer never removes a VM from the list, since that would close its tab (gotcha #54).

**Writing.** Every edit does the same things:

1. Get the live settings object (`realized_vssd` or `component`).
2. Set the values and turn the object into XML (`cim_xml`).
3. Call the method and follow its job (`finish`).
4. **Read the value back** (`confirm`), because Hyper-V can report success and apply nothing.
5. `kick_poll`, so that the list catches up.

A changing call is never repeated. If Hyper-V drops out in the middle, the result is `OutcomeUnknown`: it may have worked, so nothing is rolled back and the user is told to check.

Long operations (state changes, snapshots) return once accepted. A thread follows the job, and `mark_pending` shows the VM as busy meanwhile. Later failures arrive as `VmEvent::Error`.

**What is allowed when** is decided in two places: `vm_menu` (`menus.rs`) for actions, and `Gates` (`vm_settings/form.rs`) for settings.

### The VM settings dialog

`Form` holds everything the dialog edits, once as loaded and once as edited. `vm_settings/changes.rs` compares the two and returns a list of `Change`s. Save, the section markers and the applying all use that list, so a new field is a `Form` field plus a `Change`. SCSI controllers are the exception: they change at once, because a new drive needs a real controller to point at.

## Settings

`settings.rs` keeps `%LOCALAPPDATA%\hyprv\settings.json` in memory and saves 500 ms after a change, through a temporary file and a rename. Keys it doesn't know are kept. A file it can't read is copied aside before it is overwritten.

| Section | Holds |
|---|---|
| `diagnostics` | `loggingEnabled` |
| `general` | `keepHomeTabOpen`, `restoreOpenTabs` |
| `debugger` | whether "Launch debugger" is offered, and the program |
| `window` | position, size, and the panels' width and visibility |
| `openTabs`, `selectedTabIndex` | `{type, identifier}`; the types are `welcome`, `vm`, `rdp` and `settings` |
| `appearance` | theme, backdrop, and an intensity for each backdrop |
| `rdpDefaults` | connection options of every VM without its own |
| `confirmations` | only what the user changed |
| `vmPrefs` | per VM: enhanced session on or off, whether it was ever available, its own RDP options, its debugger |
| `remoteHosts` | name, address, user name, domain, port, RDP options. Never a password |
| `recents` | what the welcome page offers first |

- **Confirmations.** Every action that needs one goes through `dialogs::confirm_and_act` with a key. Actions that lose nothing are off by default. An unknown key asks: an extra dialog beats a silent loss. A new key also needs a row on the settings page.
- **Enhanced sessions.** The preference can only turn them off; the guest must offer them as well. "Ever available" only goes from no to yes, so a VM at its boot screen doesn't lose the menu item.
- **Connection options** go through several steps to the control; gotcha #15 lists them.
- **Settings apply at once.** There is no Save button and no restart.

## Appearance

`theme.rs` owns the colors and the backdrop. Windows draws Mica or Acrylic behind the window (Windows 11 22H2 and later) and the root of each window paints one translucent layer over it. The intensity slider changes that layer's opacity. Pages paint no background of their own. "Black" is the same layer in near-black with a minimum opacity, not a missing backdrop.

Text is 12px and rows are 26px tall (`ui.rs`). Keep it that dense.

## Log

`hyprv.log` is next to `settings.json` and starts over with each launch. Other programs can read it while hyprv runs. It holds both processes: a session host sends its lines over the pipe, and they appear as `[rdphost <VM> pid=N]`.

## Threads

| Thread | Does |
|---|---|
| main | GPUI. Never blocks; Hyper-V calls go through `app::act` or `background_spawn` |
| `vm-poll`, `vm-events`, `vm-guests` | the poll, the change subscription, what guests report |
| `vm-operation` | follows one long operation |
| `rdp-events` | reads one session host's pipe |
| settings saver | writes `settings.json` |

In `hyprv-rdphost.exe` the control lives on the main thread. One thread reads the pipe and posts requests to it, another writes. The control raises events inside nested window callbacks, where a blocking write would deadlock.

## Packaging

`cargo xtask package` builds x64 and ARM64 and makes the MSIX bundle and the `.appinstaller` from the templates in `packaging/`. The version is the one in `Cargo.toml`. See the `release` skill and gotchas #51 to #53, #62 and #63.
