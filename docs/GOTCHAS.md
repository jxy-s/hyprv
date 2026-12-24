# hyprv: hard-won gotchas

Subtle behavior of Hyper-V, the Remote Desktop control and MSIX that cost a lot to find out. **This file is the single source of truth for gotchas.** `CLAUDE.md` only points here.

**Found a new one? Add it here** with the next number (**68**), in the matching section, and leave a short note at the code site. Code and docs cite these numbers, so they never change. Missing numbers belonged to the WinUI app this one replaced; don't reuse them.

Paths without a leading folder are in `crates/hyprv-core/src/`.

**The silent no-op.** Many entries come down to this: a `Modify*Settings` or `Add*Settings` returns `4096`, its `Msvm_ConcreteJob` finishes cleanly (`JobState=7`, `ErrorCode=0`), and nothing was applied. Hyper-V rejected a value (wrong format) or the VM's state, and says so nowhere. That is why every edit is read back (`confirm` in `vm/storage.rs`). To find the cause, compare our XML with what the equivalent PowerShell cmdlet sends.

## Session host and the Remote Desktop control

1. **The control's size is the popup's size when it is created.** Any mismatch makes it render smaller than the popup and paint a letterbox. `activate` in `crates/hyprv-rdphost/src/host.rs` reads the popup's client rect first. For the same reason hyprv keeps the popup exactly as large as the session (`Surface::rect` in `crates/hyprv/src/session.rs`).

2. **VM connections need the extended property `EnableFrameBufferRedirection`.** Without it the sign-in screen has a fixed size in the upper left corner.

3. **Ctrl+Alt+Del and typed text go through `Msvm_Keyboard`, not through the control** (`vm/power.rs`). An enhanced session swallows this input, so the menu offers both only for a basic session.

5. **During the handshake the host may send nothing but `HelloAck` and `HwndReady`.** hyprv reads exactly those two, so a log line in between fails the handshake. `crates/hyprv-rdphost/src/output.rs` queues everything until `HwndReady` went out.

15. **An RDP option must be applied to the control, not just sent.** The way is: `settings.rs` (field, load, save) → both settings pages (`crates/hyprv/src/app_settings.rs`, `vm_settings/rdp.rs`) → `options` in `crates/hyprv/src/session.rs` → the wire (`ipc.rs`) → a `put_*` call in `crates/hyprv-rdphost/src/host.rs`. Skipping the last step gives a setting that saves fine and does nothing.
    - "Devices" is `put_RedirectPrinters`; the control doesn't separate the two.
    - The scale is needed in two places. `DesktopScaleFactor` sets it at connect, but every resize of an enhanced session sends a DPI too, and the monitor's DPI there would undo the user's override. `VmTab` keeps the override in `dpi_override` for that.
    - The initial size matters for basic sessions only.

24. **Windows-key combinations reach the guest only with `KeyboardHookMode=1`.** The default, 2, sends them only in full screen, and our control always sits in a window. The property is on `IMsRdpClientSecuredSettings`, which `get_SecuredSettings2` returns. The older `get_SecuredSettings` returns an interface without it, and the advanced settings don't have it either. It takes effect at the next connect.

43. **A plain RDP connection is set up differently from a VM console** (`connect_remote` and `connect_vm` in `host.rs`).
    - Only the console takes the PCB, `AuthenticationServiceClass` ("Microsoft Virtual Console Service"), port 2179, `NegotiateSecurityLayer=FALSE`, `EnableFrameBufferRedirection` and enhanced mode. All of them are wrong for a real RDP server, which listens on 3389.
    - The password is asked for every time and never stored or sent. `EnableCredSspSupport` (`IMsRdpClientNonScriptable3`) and `PromptForCredsOnClient` (`IMsRdpClientNonScriptable4`, not 3) make the control show its own prompt.
    - **Don't pass on the user name or domain.** With a name but no password, the control tries to sign in at once, fails, and the prompt opens with "The logon attempt failed". Windows remembers the name for the next connection by itself. It still travels in the `Connect` message.

49. **hyprv and its session host must both be PerMonitorV2.** hyprv positions the host's window in physical pixels. If the host is not DPI-aware, Windows virtualizes its coordinates, and above 100% scaling the session shrinks into a corner. At 100% nothing shows. The host's manifest is `crates/hyprv-rdphost/resources/app.manifest`; GPUI brings hyprv's (#62).
    - `UpdateSessionDisplaySettings` accepts only 100, 125, 150, 175, 200, 250, 300, 400 and 500 percent and returns `E_INVALIDARG` for anything else, so `desktop_scale` in `rdp.rs` rounds to the nearest.
    - A basic session can't be scaled. The guest decides its resolution and gets shown 1:1. `SmartSizing` was tried and looked worse.

55. **An enhanced session must connect at its full size.** The size given at connect always holds. `UpdateSessionDisplaySettings` fails with `E_UNEXPECTED` until the guest's display channel is up: about half a second after a first sign-in, up to 7 seconds after a reconnect, whatever the size.
    - `VmTab::connect` therefore asks for the whole content area.
    - `VmTab::start_fit` covers a window that is resized during sign-in. It repeats the request every 200 ms until the session reports the size, and changes it by one pixel each time, because the control ignores a size it was already asked for.

57. **A guest stopped in a kernel debugger still counts as Running, but its RDP side is dead.** The connection drops and has to come back by itself.
    - `EnableAutoReconnect` is off. The control would otherwise show its own "Attempting to reconnect" overlay and retry without raising an event.
    - A tab that connected once never gives up while the VM runs (`ever_connected`), and one that had an enhanced session doesn't fall back to a basic one (`ever_enhanced`).
    - A session that reconnects while hyprv is in the background can stay unpainted until hyprv is activated. `RedrawWindow`, resize nudges and synthetic activation were all tried; none worked without side effects.

64. **The control's COM methods are called by vtable slot, so a wrong number silently calls a neighbor.** `crates/hyprv-rdphost/src/mstsc.rs` lists slot, name and argument types; its test compares all three with the type library in the installed `mstscax.dll`. Run it after adding a method. The container is the system's `atl.dll` (class `AtlAxWin`), not a toolset's `AtlAxWin140`.

65. **The control draws nothing while the monitor is off.** A `PrintWindow` capture of the popup is then black with scroll bars. Wake the display before judging a screenshot.

## Connecting to a VM

41. **Start connects before the VM runs, and a successful connection must not end that mode.** Otherwise the session host starts too late to catch "Press any key to boot from CD". `VmTab::start_vm` sets `preconnect`, and an attempt that comes too early is retried.
    - The connection can succeed before the poller sees the VM running. If connecting cleared `preconnect`, the tab would find neither a running VM nor a pending start, close the session and open another. Two sessions then fight for the console. In the log: two hosts spawned, then a disconnect with reason 2.
    - Only a running VM or the 25 s limit clears it.
    - After a drop, a basic session reconnects after 700 ms (fast enough for the boot prompt after a restart) and an enhanced one after 2 s, because its endpoint isn't ready sooner. An enhanced session that fails before sign-in makes the tab use basic ones for 20 s, except under #57.

42. **Most disconnects are not errors.** Reasons 0 to 3 are ordinary: no information, local, by the user, by the server. The host marks anything higher `fatal` and adds the control's own text (`GetErrorDescription`).
    - Guests restart all the time, so a session that was connected just reconnects. Only a tab that never connected gives up, after 4 fatal failures in a row on a running VM. Failures while the VM is still starting don't count.
    - The error appears in the tab with a Retry button. A dialog would pop up over and over during a reconnect loop.

54. **At startup, don't crash, don't hang, and don't guess whether Hyper-V is enabled.**
    - Connecting to `root\virtualization\v2` fails with `0x8004100E` (no such namespace) without Hyper-V, and with `0x80041003` or `0x80070005` without access. `ConnectStatus` keeps them apart and the welcome page shows them with a Retry button.
    - **A missing `Msvm_VirtualSystemManagementService` does not mean Hyper-V is off.** A healthy host without VMs can lack it.
    - **Missing access usually raises no error; Hyper-V just hides its objects.** The connection and the event subscription succeed and the service is absent, which looks like the case above. The poller reports `AccessDenied` only when the service is missing, the VM list is empty and the token has neither group enabled (S-1-5-32-544, S-1-5-32-578). Polling goes on, so access that appears later is picked up. Joining a group needs a new sign-in, because a token never changes.
    - **A failed or partial read is an outage, not news.** Under load the provider drops out briefly (`0x80041032`, `0x80041013`, `0x8004106C`). The poller keeps the last good list, because the window closes the tab of any VM missing from it. An answer can also succeed and still be partial. So a VM listed by only one of `GetSummaryInformation` and `Msvm_ComputerSystem`, or suddenly without settings, or gone together with all others, stays as it was for up to 10 s while the rest updates. An ordinary delete between the two queries looks the same for one poll, so a new doubt is polled again after 250 ms.
    - `has_first_snapshot()` means "Hyper-V has reported its VMs once". Only then does a missing VM count as deleted, and restored tabs wait for it. `has_polled()` only ends "Loading VMs…".

## WMI fundamentals

4. **Use `SELECT *` when you need `__PATH`.** A list of columns leaves out the system properties.

7. **`Modify*Settings` takes WMI DTD 2.0 XML, not MOF.** `Object::cim_xml` in `wmi.rs` produces it; MOF returns 32773. Keep the system properties and qualifiers in it: PowerShell sends them too. Processor and memory edits need a VM that is **Off**. On a Saved one they are silently ignored.

9. **`ResultingResourceSettings` holds XML strings, not objects**, although the schema says otherwise. Look a new object up by something you chose, such as its controller and slot (`add_drive`) or an ID (`add_network_adapter`).

29. **After an edit, wait for a poll that *started* after it.** One already under way may have read the old values, and a dialog reopened then shows them. `kick_poll_and_wait` in `vm/mod.rs` counts requests and serviced requests for this.

33. **A method parameter that names an existing object is a reference: pass its path.** An embedded object fails with `0x80041005` (type mismatch) when the parameter is set. This applies to `AffectedSystem`, `AffectedConfiguration`, `Snapshot`, `AffectedSnapshot`, `SnapshotSettingData` and what `Remove*Settings` takes. New or changed settings go in as XML. `(Get-CimClass <class>).CimClassMethods[<method>].Parameters` tells which is which.

## Power and state changes

22. **A VM that is changing state refuses `RequestStateChange` with 32775.** Shutting down through it puts the VM into Stopping, and it then can't be turned off. `shutdown_vm` in `vm/power.rs` therefore calls `Msvm_ShutdownComponent.InitiateShutdown`, which leaves the VM Running until the guest halts. It needs integration services. Restart still uses `RequestStateChange(10)`; `InitiateReboot` on the same component would be the replacement if turning off during a restart ever matters.

## Firmware

16. **`SecureBootTemplateId` must have no braces.** With braces the whole modify is a silent no-op, `SecureBootEnabled` included. Case doesn't matter. `set_secure_boot` in `vm/config.rs` strips them.

17. **Boot order.**
    - **Generation 2:** `BootSourceOrder` is a list of references. Write back the exact strings you read, in another order. They are replaced after each write, so read them again before the next one.
    - **Generation 1:** `BootOrder` is a list of codes: 0 floppy, 1 CD, 2 IDE disk, 3 legacy network adapter. The VM must be Off, otherwise a silent no-op.

40. **Generation 2 boot entries only say "EFI SCSI Device" or "EFI Network".** To name them, find the device: the entry's `InstanceID` is the device's plus `\B`. `ResourceType` 17 is a disk and 16 a DVD drive; `BootSourceType` 2 is the network. `get_boot_order` does this and tags each entry with a `BootKind`, which is how a new VM finds its DVD drive. The file name comes from the storage object whose `Parent` is the drive's `__PATH`. Compare paths with paths and IDs with IDs: backslashes are doubled inside a path.

## Storage

18. **A DVD drive and its disc are separate objects, and the disc exists only while one is mounted.** Mounting adds it (`AddResourceSettings`), changing modifies it, ejecting **removes** it. Clearing `HostResource` instead fails with 32773. The drive is `ResourceType` 16, the disc 31 ("Virtual CD/DVD Disk"). Discs can change in any state; drives can be added and removed while the VM is Off, or on a running VM's SCSI controller.

23. **Attaching a disk takes two steps: a drive on the controller, then the VHD on the drive.** Controllers are `ResourceType` 6 (SCSI) and 5 (IDE), a drive is 17, and the VHD is an `Msvm_StorageAllocationSettingData` with the file in `HostResource`. `AddressOnParent` (the slot) is a string.
    - The second step can report success before the disk is linked. `attach_vhd` in `vm/storage.rs` waits for the link and removes the empty drive when it doesn't come.
    - Templates to clone match `InstanceID LIKE 'Microsoft:Definition%Default'` and a `ResourceSubType`. There are Minimum, Maximum and Increment variants as well.
    - IDE disks need the VM Off.

30. **SCSI controllers have no number.** `Address` is empty and all names are equal; "SCSI Controller 1" is only their order. We sort by `InstanceID`, so removing one renumbers those after it. IDE controllers do have an `Address`.
    - Adding or removing a controller needs the VM Off (job error 32770 otherwise). A VM can have four. Only an empty one can be removed, and IDE ones never.
    - Controller paths stay valid when drives are added. Drive paths don't.

36. **Only an elevated process sees the host's offline disks.** Membership in Hyper-V Administrators is not enough: the query succeeds and the disks are missing. The page therefore says "Run hyprv as administrator" when the list is empty and hyprv isn't elevated.
    - Pass-through is a single step: a drive from the "Physical Disk Drive" template with the `Msvm_DiskDrive` path in `HostResource`. There is no VHD object, so no QoS either.
    - The disk must be offline. Removable media can't be taken offline. To test, mount a scratch VHD on the host and take that offline.
    - Disk QoS (`IOPSReservation`, `IOPSLimit`) counts normalized 8 KB operations and can change at any time.

60. **Deleting a VM merges every attached `.avhdx` into its parent. Hyper-V goes by the file EXTENSION, not by whether a checkpoint created it.** Attach a hand-made differencing disk `clone.avhdx` that sits on a shared `base.vhdx`, call `DestroySystem`, and Hyper-V folds the clone into the base and deletes the clone. That corrupts the base for every other VM that uses it. It has nothing to do with "also delete the virtual hard disks"; the plain delete does it too. Verified by filling the disks with real data and comparing the base's SHA-256 (an EMPTY clone hides the problem: the clone vanishes and the base looks untouched):
    - **A plain `.vhdx` differencing disk is NOT merged**, with or without checkpoints on top. Checkpoints fold down to the `.vhdx` and stop there; its parent's hash is unchanged.
    - **The merge runs INSIDE the destroy job, and the VM object disappears FIRST.** `Msvm_ComputerSystem` was usually gone at the first sample while the job sat at `JobState=4` and the base was still growing (4 GB took about 3 s); the `.avhdx` files were gone by the time the job reached 7. So wait for the job, never for the VM to vanish, before touching its files. And a vanished `.avhdx` does NOT prove its parent belonged to the VM.
    - **Deleting the checkpoints first is NOT a way out; it merges by extension as well.** With checkpoints on top of `clone.avhdx`, removing them folds the chain through the clone into `base.vhdx` and leaves the VM attached to the base (deleting only the NEWEST of two already changed the base).
    - **Detaching the disk first IS safe**, with none, one, several or branched checkpoints on it: the base's hash is unchanged after the destroy. With checkpoints, Hyper-V then deletes the files the snapshots hold (including the clone itself), so the detached top `.avhdx` is left without its parent.
    - **Deleting ANY checkpoint folds EVERY chain that is still in use: the current disks plus the remaining checkpoints' disks, not just the deleted checkpoint's.** So a clone gets merged into its base by deleting a checkpoint that predates it and holds only another disk, VM Off or Running. **Detaching the clone first does NOT help while a remaining checkpoint holds it** (unlike `DestroySystem` above). What did leave the base unchanged: the clone detached AND every checkpoint that holds it deleted in the same `DestroySnapshotTree` (or it being the only holder). Files used only by deleted checkpoints are removed, not merged, so the clone's data is lost. A clone no checkpoint holds just needs detaching. `ApplySnapshot` never changed the base (Off, or save → apply → resume).
    - **The checkpoint merge runs AFTER the `DestroySnapshot` job reports 7** (the opposite of `DestroySystem`). Meanwhile `Msvm_ComputerSystem.OperationalStatus` is `{2, 32772}`; once the merge ends, the settings keep naming the deleted `.avhdx` for about 0.5 s, so a chain walk can hit a missing file on a healthy VM. Retry before believing it. A second `DestroySnapshot` during a merge is accepted.
    - **Telling a real checkpoint disk from a clone:** the child must be named `<disk>_<GUID>.avhdx` AND its parent (or a file further down the chain, with only such names in between) must be shown to be the VM's own: the `HostResource` of one of its snapshots (`Msvm_SnapshotOfVirtualSystem` → storage settings), or a file whose ACL has an explicit, NON-inherited write entry for the VM's account (`S-1-5-83-1-<GUID as 4 DWORDs>`). Either test alone can be fooled: a clone swapped in by hand can sit on a base that a snapshot also holds. **Snapshots alone are not enough for a normal VM:** revert to an older checkpoint, delete it, and its file stays as the parent of both branches with no checkpoint holding it. Attaching a disk grants that entry and it outlives the checkpoint; the parent of an attached differencing disk only gets a read entry for the `Virtual Machines` group. `destroy_vm` and `delete_snapshot` (`vm/power.rs`, `vm/snapshots.rs`) refuse before calling Hyper-V when any link fails.

## Network adapters

21. **A dynamic MAC address is an EMPTY `Address` with `StaticMacAddress=false`, not zeros.** Hyper-V then picks one from the host's pool. `Set-VMNetworkAdapter -DynamicMacAddress` writes zeros and gets rejected.

28. **An adapter is two objects: the port (`Msvm_SyntheticEthernetPortSettingData`) and its connection (`Msvm_EthernetPortAllocationSettingData`).** `AddResourceSettings` with a port creates no connection, and an adapter without one can never be given a switch. `add_network_adapter` in `vm/network.rs` adds both; removal goes connection first.
    - Give a new port one `VirtualSystemIdentifiers` GUID, in braces, and find it by that. Hyper-V adds a second one and picks the MAC address.
    - A connected port has the switch path in `HostResource` and `EnabledState=2`; for a disconnected one see #61.
    - VLAN, security and bandwidth are *feature settings* on the **connection**. A new adapter has none, so an edit modifies the existing one or adds one from the template (`edit_nic_feature`).
    - VLAN `OperationMode`: 1 access, 2 trunk, 3 private. Security holds MAC spoofing, DHCP and router guard, teaming and `MonitorMode` (0 none, 1 destination, 2 source). Bandwidth `Limit` and `Reservation` are bits per second, shown as decimal Mbps. A switch in weight mode rejects an absolute `Reservation`.
    - Adding and removing adapters works while Off, and on a running generation 2 VM. A Saved VM ignores it silently.
    - The PowerShell cmdlets show changes about a second late. A raw query is right at once.

61. **Adding a DISCONNECTED adapter to a running VM needs `HostResource=[""]`, not `[]`.** An empty array fails the job with 32773; one empty string works in every state. `point_at_switch` always sends that. If the connection fails, remove the port again.

## Memory, processor and automatic actions

26. **The automatic stop action can change only while the VM is Off.** A changed value in any other state makes the whole modify a silent no-op, start action and delay included. Writing the unchanged value is fine. The start delay is a CIM interval string (`00000000000130.000000:000` is 90 s).

31. **Processor `Reservation` and `Limit` are percent × 1000.** `ProcessorConfig` keeps them that way and the number field converts. `TargetMemoryBuffer` is a plain percentage. `MaxMemoryBlocksPerNumaNode` counts blocks of 1 MB. The poller doesn't read any of these, so a page must read them itself instead of showing defaults.

## Security (TPM, encryption, shielding)

27. **Hyper-V ignores every security change on a VM without a key protector.** That includes state encryption: its flag reads back as set and has no effect.
    - `GetKeyProtector` returns 4 bytes (`00 00 00 04`) when there is none, not an empty array. A real one has thousands. `ensure_key_protector` in `vm/security.rs` checks the length.
    - A local one comes from `root\Microsoft\Windows\Hgs`: `MSFT_HgsKeyProtector.NewByGuardians`, owned by the host's `UntrustedGuardian`, which `MSFT_HgsGuardian.NewByGenerateCertificates` creates. Both are class methods.
    - The methods are on `Msvm_SecurityService` and take the settings as XML, not as a path.
    - `Msvm_SecuritySettingData` is associated with the VM's settings, but not through `Msvm_VirtualSystemSettingDataComponent`. Filter by the result class alone.
    - Setting a protector replaces the settings object: read it again before the modify.
    - Generation 2 and Off only.

32. **`ShieldingRequested` alone does nothing.** A shielded VM needs the TPM and encrypted state too, so `set_vm_shielded` sets all three in one modify. Turning shielding off leaves the other two on, like the cmdlet. `Get-VMSecurity` lags by up to a second or two. Without a Host Guardian Service, shielding protects little, and it can block the console.

## Snapshots

34. **Applying a snapshot needs the VM Off or Saved** (32775 otherwise). For a running VM, `apply_snapshot` in `vm/snapshots.rs` saves it, applies, and starts it again. If the apply fails, starting it restores the old state, which is why it saves instead of turning off. Taking and deleting work in any state; for deleting see #60.
    - A snapshot's `InstanceID` is `Microsoft:<its own GUID>`. The VM's GUID isn't in there. It is in `ConfigurationID`, which WQL can't filter by.
    - A snapshot is an `Msvm_VirtualSystemSettingData`, so renaming it is an ordinary `ModifySystemSettings`.
    - `Msvm_MostCurrentSnapshotInBranch` links the VM to the snapshot its current state descends from. `Msvm_LastAppliedSnapshot` exists only after a revert.

## COM ports

35. **Disconnecting a COM port takes `Connection=[""]`.** An empty array is a silent no-op.
    - The pipe appears or disappears when the VM is **turned off and started**. Restarting the guest isn't enough, because the worker process that owns the pipe stays.
    - Generation 2 guests don't list their COM ports in Device Manager; they exist only for debugging. On generation 1 a port used by the kernel debugger is hidden as well.
    - Kernel debugging on generation 2 needs Secure Boot off.

## Creating a VM

38. **`DefineSystem` creates a bare VM**, unlike `New-VM`: no network adapter and no DVD drive. Generation 1 gets two IDE controllers, generation 2 no controller at all, so `create_vm` in `vm/create.rs` adds a SCSI one before any disk.
    - `ResourceSettings` is an empty array and `ReferenceConfiguration` stays null. The new VM's path comes back in `ResultingSystem`.
    - For a custom location set `ConfigurationDataRoot`, `SnapshotDataRoot` and `SwapFileDataRoot`. Hyper-V creates the folder.
    - The host's defaults are `DefaultExternalDataRoot` and `DefaultVirtualHardDiskPath`.
    - A step that fails after `DefineSystem` leaves a usable VM and is reported, not rolled back.

## Windows and menus

66. **Opening a window without bounds copies the active window's state, maximized included.** Tearing a tab off a maximized window then made a maximized window that `SetWindowPos` moved and sized without restoring: square, with the thick maximized frame, until the user dragged it. `workspace.rs` `tear_out` always passes windowed bounds.

67. **Win32 menus have a light and a dark look but no way to set their colors**, so `popup_menu.rs` draws the items itself. The frame isn't an item: it is painted by subclassing the menu's window (class `#32768`), found during the first `WM_DRAWITEM`. Once rounded, the menu also gets a DWM shadow, and the old square one (`SysShadow`) has to be hidden on `WM_ENTERIDLE`, because it doesn't exist earlier.

## Packaging and release

51. **The `.appinstaller` is a versioned file per release, not a pointer to the latest one.** Installed apps fetch it again from its root `Uri` and compare its root `Version` with their own. They never look at the bundle.
    - So the root `Uri` is the stable `releases/latest/download/hyprv.appinstaller`, and the bundle's `Uri` is the one of its tag.
    - The versions of the package, the bundle and the file must be equal. `cargo xtask package` takes all of them from `Cargo.toml`.
    - Use the 2021 schema. Older ones ignore parts of `UpdateSettings`.
    - `ms-appinstaller:` links have been disabled by default since December 2023. Users download the file and open it.
    - The file must be ASCII without a byte order mark.

52. **x64 and ARM64 ship as one `.msixbundle`**, because an `.appinstaller` has room for a single app. Only the bundle is signed; its signature covers the packages inside. Signing goes through Azure Trusted Signing with the maintainer's own `az login`. Never handle those credentials.

53. **The real `%LOCALAPPDATA%\hyprv` needs two things in a package. With only one of them the file silently lands in the package's `LocalCache`.**
    - The path: `KF_FLAG_NO_PACKAGE_REDIRECTION` in `SHGetKnownFolderPath` (`default_dir` in `settings.rs`).
    - The writes: the `unvirtualizedResources` capability plus the excluded folder in `packaging/AppxManifest.xml`.
    - Both must name the same folder. The files survive an uninstall, on purpose.

62. **Don't add an application manifest to `hyprv.exe`. GPUI already embeds one** (PerMonitorV2, the Windows 10 compatibility ID, Common Controls 6, SegmentHeap). `crates/hyprv/build.rs` embeds only the icon and the version information. The icon must keep resource ID 1, which is where GPUI loads the window icon from.

63. **`resources.pri` must be indexed from the package ROOT**, or the logo paths in the manifest don't resolve (`packaging/priconfig.xml`, `crates/xtask`). The package has no framework dependency because `cargo xtask package` links the CRT statically into both programs; a plain `cargo build` still needs the VC++ runtime.
