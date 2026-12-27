# Windows Deck packaging

One MSI for Windows 11 x64 and Windows 10 x64 version 22H2, built by
[`build.ps1`](build.ps1), with two features (ADR 0024, amended 2026-11-30,
2026-12-02 and 2026-12-05):

| Feature | Installs | Privilege |
| --- | --- | --- |
| `Deck` (always) | `C:\Program Files\Arcen\Deck\arcen-deck.exe`, the five legal files, an all-users Start-menu shortcut "Arcen Deck", and WER LocalDumps for `arcen-deck.exe` | Per-machine install (one UAC prompt). The Deck itself never runs elevated; the package does not launch it. |
| `UsbComponent`, "USB support" | `C:\Program Files\Arcen\USB\{arcen-usb-service.exe, arcen-usb-prepare.exe}`, the LocalSystem service `ArcenUsbComponent` and its event-log source | The only privileged part of the Windows Deck. On for a fresh install and wherever USB support is already installed; **off when a Deck without it is updated**, so an update never adds a SYSTEM service. The same on Windows 10 22H2 as on Windows 11. |

The five legal files are `LICENSE`, `LICENSE-EXCEPTION.md`, `NOTICE`,
`TRADEMARKS.md` and `THIRD_PARTY_NOTICES.md`, beside the Deck, as in every
Arcen artefact.

The separate `Arcen USB Component.msi` (0.20.0 to 0.22.1) is retired; its
source, `wix/ArcenUsbComponent.wxs`, stays in the git history.

## Build

On a Windows x64 machine with Visual Studio's x64 C++ tools, the Windows SDK,
CMake, rustup and Python 3:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File packaging\windows-deck\build.ps1 `
    -OutputDirectory C:\arcen-build\wd-package\out `
    -CargoTargetDirectory C:\arcen-build\wd-package\target `
    -ToolsDirectory C:\arcen-build\wd-package\tools
```

`-BuildId` and `-SourceRevision` (or `ARCEN_BUILD_ID` / `ARCEN_SOURCE_REVISION`)
default to `<UTC stamp>-<version>-<commit>` and the commit when the tree is a
git checkout; a copied tree must pass both. Official builds use
`scripts/release/official-build-id.sh`. The script enters the MSVC
environment itself (`vswhere` + `vcvars64.bat`), so any shell works.

It then, in order:

1. checks that `legal/THIRD_PARTY_NOTICES.md` matches `Cargo.lock`
   (`scripts/generate-third-party-notices.py --check`) and verifies the
   vendored Opus source;
2. builds `arcen-deck.exe`, `arcen-usb-service.exe` and `arcen-usb-prepare.exe`
   in release with the pinned toolchain (`rust-toolchain.toml`, MSVC host),
   `+crt-static` and `/MT` like the Windows Pier, so no Visual C++
   Redistributable is needed, and with the build identity in
   `ARCEN_BUILD_ID`, `ARCEN_SOURCE_REVISION`, `ARCEN_FEATURE_PROFILE` and
   `ARCEN_SIGNING_STATE`;
3. links a **Win32 version resource** into each executable: company, product,
   `FileVersion` = the release version, `ProductVersion` =
   `<version> (build <build ID>)`, and `ArcenBuildId` / `ArcenSourceRevision`
   strings. The Deck also gets its icon (from `icon/`, the macOS Deck's
   artwork), and `arcen-usb-prepare.exe` a `requireAdministrator` manifest.
   The resource is compiled with `rc.exe` and handed to the final link only
   (`cargo rustc … -- -C link-arg=<res>`), so no crate manifest or build
   script changes and no dependency sees it. Explorer's Properties › Details
   shows the build ID;
4. refuses the build unless each version resource carries the build ID,
   `arcen-deck.exe --version` prints `build_id=<build ID>`, no executable
   imports a dynamic C runtime, neither USB executable is a placeholder, and the
   prepare tool's manifest requires elevation;
5. signs the executables when a certificate is configured (below);
6. builds the MSI with WiX and a new ProductCode (recorded in
   `build-manifest.json`; the package registers it, packed, under the
   retired component's UpgradeCode), runs ICE validation and
   [`verify-msi.ps1`](verify-msi.ps1), signs the MSI when configured;
7. writes `SHA256SUMS.txt` (LF, `sha256sum -c` format) and
   `build-manifest.json` (below) beside it.

## Release candidate or lab preview

Every build states which it is, in the MSI (`ARCENRELEASECANDIDATE`, and an
Apps & features comment beginning "Lab preview, not a release candidate.")
and in `build-manifest.json` (`release_candidate`, `not_a_candidate_because`).
A **release candidate** needs all of:

- one exact revision: a full 40-hex `SourceRevision`, and a clean tree
  (detected from git; a copied tree is `unknown` unless the copier passes
  `-SourceTreeState clean`, which a checkout contradicting it refuses);
- the real applications: `build.ps1` refuses the Deck's version-only stub and
  the USB placeholders.

`-LabPreview` packages a stub Deck for work on the installers themselves and
marks everything a lab preview. Evidence for Beta 1 (install, upgrade,
repair, uninstall, cleanup) counts only for a release candidate, and only for
the MSI hashes in that build's `SHA256SUMS.txt`. `build-manifest.json` binds
them to their inputs: revision and tree state, `rustc -vV`, the WiX hash, the
SHA-256 of `Cargo.lock`, of the five legal files and of the packaging sources,
and each executable's and MSI's hash, product version and Authenticode state.

## Why WiX 5.0.2, and no WiX extension

| Option | Licence and terms | Verdict |
| --- | --- | --- |
| **WiX Toolset 5.0.2** | Source and binaries under MS-RL; a build tool, not shipped | **Chosen.** Pinned by version and by the SHA-256 published in the release's `wix-cli-x64.metadata.json`; unpacked with `msiexec /a` (an administrative image), so nothing is installed or registered on the build machine and no .NET SDK is needed. |
| WiX 6 and 7 | Source MS-RL, but the released binaries carry the Open Source Maintenance Fee EULA (`OSMFEULA.txt`, from v6.0.0, April 2025): revenue-generating users above the threshold pay a fee | Not used. `build.ps1` refuses any `wix.exe` that is not 5.0.2. Building WiX 6 from source would avoid the EULA but makes us maintain a .NET toolchain. |
| Rust `msi` crate (MIT) | Clean | Writes MSI databases only; tables, sequences, the cabinet, ICE validation and service tables would all be ours to get right. Too much new surface for Beta 1. |
| `wixl` (msitools) | LGPL-2.1-or-later build tool | Runs off Windows, but implements only a subset of the WiX schema, and an LGPL tool in the release path needs a Release/Security decision. |

`deny.toml` governs Rust crates; WiX is not one, and none of it ships. That
holds only if no WiX code ends up **inside** an MSI. WiX extensions do exactly
that: `WixToolset.UI.wixext` adds dialogs and bitmaps, `WixToolset.Util.wixext`
adds a custom-action DLL. The package therefore uses only native Windows
Installer tables, and `verify-msi.ps1` fails a package with any Binary-table
row or any DLL, script or embedded-EXE custom action. The cost is basic UI: a
progress bar and UAC, with no licence or folder dialog.

## Package behaviour

**Install location and UI.** `Program Files\Arcen\Deck` and `…\USB`, beside
an existing `…\Pier`. Windows 10 version 22H2 (build 19045) or later, x64
only: the launch condition reads the real build number (the installer engine
reports 603 for every Windows 10/11) and refuses with "Arcen Deck needs
64-bit Windows 10 version 22H2 (build 19045) or Windows 11." The minimum is
`arcen_deck_core::client_os::WINDOWS_MIN_BUILD`, whose test reads this
package. **USB support follows the same rules on Windows 10 22H2 as on
Windows 11** (ADR 0024 amendment 2026-12-05; first field qualification on a
Windows 10 PC pending): no feature level reads the Windows build. A Windows
10 PC that ran an earlier Deck (0.23.x installed no USB support there) is
updated without it, like any Deck without USB support, and **Install USB
support…** adds it. `arcen_usb_bridge`'s test keeps the package in step with
`NATIVE_USB_QUALIFIED_ON_WINDOWS_10`, and `verify-msi.ps1` checks the built
package has no Windows-build level condition.

**Upgrade.** `MajorUpgrade` with `Schedule="afterInstallValidate"`: the
previous build is removed completely before the new one is installed, so two
builds of one release (equal file versions) can never leave an old file
behind. Builds of the same version upgrade each other; installing an older
version over a newer one is refused. ProductCode changes every build; the
UpgradeCodes are fixed:

| Package | UpgradeCode |
| --- | --- |
| Arcen Deck | `2DDC0F1A-DB47-42C2-AE74-EEFF30428FC4` |
| Arcen USB component (retired) | `652B4B54-163A-4D12-8DCC-53B868E76B4F` |

Never change them: a new UpgradeCode makes the next release install beside
the old one instead of replacing it. Feature states are never migrated
(`MigrateFeatures="no"`); USB support's level condition decides:

| On this PC before | USB support after the Deck install |
| --- | --- |
| Nothing | On |
| The separate USB component (with or without a Deck) | On; the separate product is removed by the same upgrade, keeping its prepared tablets |
| A Deck with USB support | On |
| A Deck without USB support | **Off**; Settings › USB forwarding offers **Install USB support…** |

"Installed" means the service `ArcenUsbComponent` exists, or a product is
registered under the retired component's UpgradeCode. An install or upgrade
that would leave USB support out while it is installed (`ADDLOCAL` without
`UsbComponent`, or `REMOVE=UsbComponent`, on an upgrade) is refused by the
error action `ArcenUsbKeepGuard`: the old product's uninstall skips its
cleanup inside an upgrade, and this package would not install the
executable that runs it. Remove USB support from an installed Deck instead
(`msiexec /i {ProductCode} REMOVE=UsbComponent`), which cleans up.

**Install USB support…** runs `msiexec.exe /i {ProductCode}
ADDLOCAL=UsbComponent /qb /norestart` elevated (one UAC prompt), the product
code found by the Deck's UpgradeCode (`MsiEnumRelatedProducts`). Windows
keeps the installed MSI without its files, so that needs the installer the
PC was last set up with, where it was (Windows' source list); when it is
gone, the Deck says so (exit code 1612) and opening that installer once
again lets the next try find it.

**Retired component MSIs.** While USB support is installed, the Deck's
ProductCode is also written, packed as Windows Installer stores it, under
`HKLM\SOFTWARE\Classes\Installer\UpgradeCodes\45B4B256A36121D4D8CC358B867EB6F4`
(the component's UpgradeCode). A 0.20.0 to 0.22.1 component MSI run
afterwards finds a newer "Arcen USB component" there and refuses with its
own message, "A newer Arcen USB component is already installed. Uninstall it
first to install this older build.", changing nothing. The value goes with
the feature. This is one value in Windows Installer's own registry, the
only way to make the published packages refuse; Release/Security reviews
it.

**Deck uninstall** removes the files, the shortcut and the WER key, and the
`Arcen` folder only when nothing else (a Pier) is in it. Per-user data stays,
as on the Mac: settings, saved connections and trusted pins in
`%APPDATA%\Arcen\Deck`, logs and crash dumps in `%LOCALAPPDATA%\Arcen\Deck`.

**WER LocalDumps.** `HKLM\SOFTWARE\Microsoft\Windows\Windows Error Reporting\LocalDumps\arcen-deck.exe`:
`DumpType` 1 (minidump only; a full dump could hold a password between
typing and zeroizing), `DumpCount` 5, `DumpFolder`
`%LOCALAPPDATA%\Arcen\Deck\CrashDumps` (`REG_EXPAND_SZ`, expanded for the
user whose Deck crashed). The Deck writes the same values per user (HKCU)
itself, so a Deck run without the MSI keeps dumps too.

**USB support (the USB component).** The service `ArcenUsbComponent` runs as LocalSystem, own
process, **automatic** start: the Deck reports a stopped component and greys
Native tablet out, and the service's start-up recovery gives a tablet its own
driver back after a crash. Failure actions: restart after 5 s, again after
30 s, then stay stopped (reset after a day), set by the in-box `sc.exe` as
SYSTEM whenever the feature is installed (fresh, upgrade, `ADDLOCAL`, repair), before the service starts, because Windows Installer's
`MsiServiceConfigFailureActions` fails with error 1939 and WiX's
`util:ServiceConfig` would embed a WiX DLL. Nothing is put in the driver store
and no certificate is trusted at install time; the service creates
`%ProgramData%\Arcen`, `Arcen\USB` and `Arcen\USB\packages` itself with its
own protected ACL (owner Administrators; SYSTEM and Administrators full,
Users read), checks each one after creating it, and stages a prepared
package only for the length of a session. The package lists no folder in
`%ProgramData%`: one Windows Installer creates there inherits
`%ProgramData%`'s grant that lets every user add files and folders, which the
service refuses. 0.22.0 and 0.22.1 listed `%ProgramData%\Arcen`, so on a PC
without a Pier their install failed with error 1920 and rolled back.

**USB support start.** Windows Installer does not start the service (its
`ServiceControl` start waits for "running" and turns anything else into
error 1920, which aborts the install). Before the start,
`arcen-usb-service.exe repair-root` runs as SYSTEM: an existing
`%ProgramData%\Arcen` owned by, or changeable by, an account other than
SYSTEM or Administrators is opened once, as itself (never through a link),
and checked on that handle. It is never adopted: a handle its maker opened
earlier keeps the rights it was opened with (`WRITE_DAC` included), whatever
owner and DACL the folder gets later. Instead it is moved aside, as it is and
with everything in it, into a new `%ProgramData%\Arcen-quarantine-<time>-<n>`
folder that only SYSTEM and Administrators can open (such handles follow it
there), and a new `Arcen` is created in its place with the component's
security (`FILE_CREATE`: if anything made `Arcen` again in between, the
repair refuses). The repair refuses too while a program holds the old
`Arcen` open in a way that forbids moving it. A `USB` or `packages` folder
someone else made inside a trusted `Arcen` goes to a `quarantine-<time>-<n>`
subfolder the same way, and the component's folders are made anew relative
to the held handle. The repair never sets a permission on, or walks into,
anything it did not make, so nothing outside (through a link or a hard
link) is touched. The quarantine stays, for an administrator to look at and
delete. An `Arcen` that is a link or not a folder, and the
`Arcen` of an installed Arcen Pier (whose installer protects it), are
refused unchanged and logged. Then the
in-box `sc.exe start` runs as SYSTEM; it returns once the service process has
reached the service control manager (at most its 30-second limit). Neither
step's exit code fails the install; both outcomes are in the install log.
The service reports running at once. When its folder still cannot be trusted
it stays running but refused: it serves nothing, writes the reason to the
Application event log (source `ArcenUsbComponent`, registered with the in-box
`EventCreate.exe` message table), records the reason as the `Refusal` value
of the volatile key `HKLM\SYSTEM\CurrentControlSet\Services\ArcenUsbComponent\State`
(SYSTEM and Administrators write, Users read; the service control manager
keeps no exit code for a running service), which Settings › USB forwarding
shows in words, and looks at the folder again every 5 seconds. The service itself never repairs or adopts a folder.
While it serves, it holds `Arcen` and `Arcen\USB` open without delete
sharing, each checked on its own handle, so neither can be renamed, moved
or replaced by a link under it: every file it writes by path (`service.log`,
`journal.json`) is inside the folders it checked, which only SYSTEM and
Administrators can add to.

Both install folders have private property Ids, so `msiexec` cannot be told
to install the LocalSystem service (or the Deck) somewhere a user could write.

**Removing USB support** (`REMOVE=UsbComponent`, or uninstalling the Deck) stops the service, then runs
`arcen-usb-service.exe uninstall` as SYSTEM (deferred, not impersonated)
before the service is deleted and the files removed. That command restores
any claimed tablet from the journal, removes every `arcen_usb_*` driver-store
package, removes every "Arcen USB component" certificate from
`LocalMachine\Root` and `TrustedPublisher`, deletes `%ProgramData%\Arcen\USB`,
checks again and exits non-zero on any leftover. It opens
`%ProgramData%\Arcen` once, as itself, and holds it without delete sharing;
only when that handle shows a trusted, plain folder and `USB`, opened
relative to it, is trusted too does it delete `USB`, relative to the held
handle and never following a link. Otherwise the component never used that
folder, so nothing below it is opened or deleted (the event log says so); a
standard user cannot turn the SYSTEM deletion against another folder with a
junction, mount point or object-manager link. A non-zero exit rolls the
uninstall back, so trust can never be left behind silently; the `LEFTOVER`
lines are then in the Application event log, in
`%ProgramData%\Arcen\usb-component-uninstall.txt` when that folder is trusted
(never anywhere a user can write), and running
`arcen-usb-service.exe uninstall` from an elevated prompt shows them too. The
step runs whenever the service executable is removed, except by a major
upgrade, so prepared tablets survive an update. The same command then
deletes a trusted `%ProgramData%\Arcen` through its held handle if it is
empty, which it is unless a Pier is installed.

## Signing

Set `ARCEN_WINDOWS_SIGN_CMD` to have `build.ps1` sign the three executables
through an external command before the MSI is built; see
[Signing Windows builds](../../docs/operations/windows-signing.md).

Arcen ships **unsigned**. The project has no code-signing certificate and
does not plan to obtain one, so nothing here depends on one. `build.ps1`
prints

```text
==> Authenticode: SKIPPED - ARCEN_SIGN_CERT_THUMBPRINT is not set. The executables and MSIs are UNSIGNED; …
```

and stamps `unsigned` into the build, which `arcen-deck.exe --version` and
`build-manifest.json` report. The script still has an unused hook
(`ARCEN_SIGN_CERT_THUMBPRINT` + `ARCEN_SIGN_TIMESTAMP_URL`, `signtool` with
SHA-256 and an RFC 3161 timestamp) so that a fork with its own certificate
does not need to change it; no signing material is ever stored in the
repository or the build directory. A build signed that way must sign
`arcen-deck.exe` and `arcen-usb-service.exe` with the same certificate, as
the hook does: a signed USB service serves only a Deck signed by its own
publisher (ADR 0024, amendment of 2026-12-07).

### What users see with an unsigned MSI

- **SmartScreen.** An MSI downloaded with a browser carries the Mark of the
  Web. Opening it shows "Windows protected your PC — Microsoft Defender
  SmartScreen prevented an unrecognized app from starting", with **Don't run**
  as the only button (seen on Windows 11 25H2 build 26200 with the Beta 1
  candidate, 2026-11-15; nothing is installed). The user chooses **More info**,
  then **Run anyway**. Copying the file without the mark (USB stick, network
  share, `scp`) or ticking **Unblock** in its Properties avoids the dialog.
- **UAC.** The elevation prompt for a per-machine install says
  "Publisher: Unknown" and shows the MSI's random temporary name instead of
  "Arcen Deck".
- **Smart App Control.** On a PC with Smart App Control in enforcement mode,
  an unsigned installer from the internet that Microsoft's cloud service has
  no verdict for is blocked, with no "Run anyway"
  ([Smart App Control](https://learn.microsoft.com/en-us/windows/apps/develop/smart-app-control/overview)).
  Such a PC can install Arcen only with Smart App Control turned off; say so
  plainly to testers.
- **USB support** additionally installs a LocalSystem service. Its trust
  is transient: no driver or certificate at install, a per-install
  self-signed catalog per prepared tablet model (key destroyed after signing),
  everything removed on uninstall, which rolls back rather than leave trust
  behind.

An MSI copied over the network or with `scp` has no Mark of the Web and
installs with `msiexec /i "Arcen Deck.msi"` without the SmartScreen dialog.

## Files

| Path | Is |
| --- | --- |
| `build.ps1` | The build: executables, resources, checks, signing, MSIs, checksums |
| `verify-msi.ps1` | Reads a built MSI and enforces the package contract above |
| `wix/ArcenDeck.wxs` | The package: the Deck and its USB support feature |
| `icon/` | Icon images (from `packaging/macos/AppIcon.svg`; regenerate with `icon/build-icon.sh`) |
| `tests/` | Portable checks of the WiX sources (`python3 -m unittest discover packaging/windows-deck/tests`) |
