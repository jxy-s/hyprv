# hyprv: significant decisions

Settled calls, so that nobody second-guesses them by accident. Read this before reworking an area. Index: [`../PLAN.md`](../PLAN.md).

## Structure

- **Rust with GPUI**, replacing the first version in C++/WinRT and WinUI 3.
- **The session host stays a process of its own**, even if it costs IPC. The Remote Desktop control leaks; this is why the project exists.
- **New third-party dependencies need a strong reason.** Ask the maintainer first.
- **Settings and log are in the real `%LOCALAPPDATA%\hyprv`**, in a package too (gotcha #53). They survive an uninstall.
- **Other programs can read the log while hyprv writes it.**

## Windows and tabs

- **Rail and info panel belong to the window**, not to a tab.
- **A dragged tab is decided on release.** No window appears during the drag [user]; one that flashed up was rejected.
- **App settings are a tab, not a dialog.** One can stay open while trying things out. Every change applies at once.
- **Closing the last tab closes the window, unless it was a session.** Then a welcome tab opens, so that the way back to the VMs isn't lost.
- **Restored VM tabs open without checking that the VM exists.** At that point Hyper-V hasn't answered yet, and skipping unknown VMs once erased everyone's saved tabs.
- **Restored remote hosts don't connect by themselves**, or each would ask for a password at startup.

## Welcome tab

- **It is the home of a host, not a start page.** Its title is the machine's name. With remote Hyper-V there will be one for each host.
- **Saved remote hosts are on it too**, next to the VMs. Extend this page instead of adding another one for them.
- **Opening something from it replaces it**, unless the user turned that off.
- **Say "remote hosts", never "remote RDP".** The D already stands for a remote desktop.

## Sessions

- **Passwords for remote hosts are asked for every time** [user]. Never stored, never sent to the session host.
- **The enhanced session preference only turns it off.** On a guest that doesn't offer one it does nothing.
- **`vmPrefs` holds only VMs the user touched.** That a VM ever offered an enhanced session is remembered and never taken back.
- **Connection errors show in the tab**, never as a dialog.

## Look and behavior

- **Compact.** 12px text, 26px rows, no decorative headers [user].
- **Black is a tint on the backdrop**, not a missing backdrop.
- **All confirmations go through one function** (`dialogs::confirm_and_act`). Only what the user changed is saved, so a new default reaches everyone else. Unknown keys ask.
- **A switch or setting Hyper-V would refuse is disabled**, and what it refuses anyway is always shown as an error [user].
