# hyprv: roadmap

Work that isn't done. What shipped is in [`completed/changelog.md`](completed/changelog.md). Index: [`../PLAN.md`](../PLAN.md). Names in brackets say who asked for it.

## Features

- **Virtual Switch Manager [user, 2026-05-31].** Like Hyper-V Manager's: create, edit and delete external, internal and private switches; for external ones choose the host adapter and "allow management OS to share"; rename; show which VMs are attached. WMI: `Msvm_VirtualEthernetSwitchManagementService` (`DefineSystem`, `DestroySystem`, `AddResourceSettings`), `Msvm_VirtualEthernetSwitch`, `Msvm_ExternalEthernetPort`, `Msvm_InternalEthernetPort`. These touch the HOST's network: binding an external switch briefly drops the adapter, so test on a spare one. Was deferred until after the first MSIX release.
- **Embedded terminal for Windows VMs [user, 2026-05-31].** A tab with an interactive PowerShell session to a VM, without RDP.
  - First **PowerShell Direct** (`Enter-PSSession -VMName`). It runs over the VMBus, so the guest needs no network or setup. Needs a running Windows guest, its credentials, and Hyper-V administrator rights on the host. Linux guests would need SSH or serial.
  - Later **WinRM** for saved remote hosts, which needs WinRM enabled there.
  - The user wants an embedded terminal, not an external window: ConPTY (`CreatePseudoConsole`) plus a VT renderer with input, scrollback and resizing.
- **Remote Hyper-V hosts.** Manage another server's VMs: a saved list, credentials in Windows Credential Manager (not in `settings.json`), WMI scopes for remote namespaces. `+` on the tab strip then becomes a menu (this PC, each host, "Add remote host…"), and each host gets its own welcome tab. Not to be confused with the saved remote hosts, which are plain RDP.
- **Command palette (Ctrl+Shift+P).** Fuzzy search over commands.
- **Snapshot retention.** Prune beyond a number, or ask on delete. Not before snapshot management grows beyond the info panel.

## Hyper-V Manager parity, all niche

- Say whether a VM's key protector is local or attested by a Host Guardian Service (gotcha #27).
- Legacy network adapter for generation 1 (`Msvm_EmulatedEthernetPortSettingData`).
- Floppy drive for generation 1 (`Msvm_DisketteDrive`).
- Fibre Channel adapter and the Virtual SAN Manager. Both need an NPIV-capable adapter in the host, which the development machine doesn't have.

## Not tested yet

ARM64 on real hardware, displays above 100% scaling, sound and device redirection.
