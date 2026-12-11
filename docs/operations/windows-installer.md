# Windows Installer

**Status:** the current single-file CLI installer embeds the exact verified
`arcen-pier.exe` and matching Credential Provider DLL, installs the service and
provider, and opens QUIC/UDP 18444.
`hosts\windows\build.cmd` produces it as
`target\arcen-windows-x64\install-arcen-pier.exe`; direct standalone Cargo
builds must explicitly provide both payload paths so an unrelated binary cannot
be embedded accidentally.

Upgrades retain rollback payloads and atomically migrate an existing
`%ProgramData%\Arcen\pier.json` from the legacy direct listener and TLS 1.2
floor to QUIC/UDP 18444 and TLS 1.3 while preserving unrelated fields.
If `ArcenPier` is running, a real upgrade stops it before replacing executable
payloads and starts it after installation. `--dry-run` reports that same plan
without requiring the operator to stop the live service first.

The installer succeeds only once the service control manager shows `ArcenPier`
running, and still running two seconds later. A starting Pier reports progress,
and the installer waits while that progress continues, for up to two minutes.
Otherwise it exits non-zero and names what it found: the start failed (the
service stopped, stopped reporting progress, or its process was replaced), the
Pier is still starting, or the service's state could not be read. The files are
installed in every case.

The future GUI and signed-driver-capable installer should present one explicit
optional component: **Arcen Microphone input driver**. The current CLI installer
does not install that optional driver.

## USB device forwarding: usbip-win2

A Windows Pier forwards a Deck's USB HID devices (game controllers, colour
panels, 3D mice) through usbip-win2, a signed USB/IP client for Windows
(BSD-2-Clause, its drivers attestation-signed by Microsoft). The installer
carries the unmodified upstream installer of one pinned release
(`packaging/windows/usbip-win2/pin.toml`) and installs it by default:

- It checks the pinned SHA-256 and the upstream signature, runs it silently
  with the driver and `usbip.exe`, and checks the result
  (`%ProgramData%\Arcen\usbip-win2.ps1`, log `usbip-win2-setup.log`).
- A usbip-win2 of that release or newer that is already installed is kept.
- Installing it loads its filter on every USB 3 root hub: Windows restarts
  those hubs once, so USB 3 devices on the host reconnect for a moment. No
  reboot is needed.
- **Only administrators and the Pier may attach devices.** As upstream
  installs it, usbip-win2's controller lets every local account attach a
  USB/IP device, or a persistent one that comes back at the sign-in screen.
  The installer therefore gives the controller's device node an
  administrator-only security descriptor, `D:P(A;;GA;;;SY)(A;;GA;;;BA)`,
  and restarts the controller so it applies; `usbip.exe attach` run by a
  standard user then fails with "Access is denied". It checks the
  controller's *live* DACL afterwards, not only the stored descriptor. If
  Windows vetoes the restart (something holds the controller open), the
  controller stays open and the installer says so; the Pier service then
  refuses every device and retries the restart until it takes. The
  installer also clears any persistent attaches usbip-win2 stored and
  stops its reconnects. It does all this on every run, also for a
  usbip-win2 it keeps, so rerun the Pier installer after upgrading
  usbip-win2 by hand: an upgrade recreates the device node without the
  descriptor (the Pier service also restricts it again at its next
  start). The Pier's LocalSystem service makes every attach, and only for
  the session agent's own loopback endpoint while that session is on the
  console and unlocked.
- A failure is a warning: the Pier installs, and refuses forwarded devices
  with the reason.
- `--without-usbip-win2` leaves it out; the Pier then forwards no device.
- `--uninstall` removes usbip-win2 only when the installer installed that
  version (`%ProgramData%\Arcen\usbip-win2.installed-by-arcen.json`),
  after detaching every device; a newer one an administrator installed
  since is kept, and so is any usbip-win2 with `--uninstall
  --without-usbip-win2`. The Microsoft Visual C++ runtime usbip-win2's
  installer may have added stays, and the `usbip2_ude` and `usbip2_filter`
  service entries stay, stopped, until Windows restarts.

Build machines fetch the pinned installer once with
`packaging\windows\usbip-win2\fetch.ps1` (`hosts\windows\build.cmd` runs it);
`ARCEN_INSTALLER_USBIP_WIN2=none` builds an installer without it.

## Credential Provider upgrade acceptance

Credential Provider replacement must be rollback-safe: retain the previous Pier
and DLL, stop `ArcenPier` while replacing Pier, and use the owned registration
scripts rather than editing another provider. A loaded CP DLL may require a
reboot before replacement. Development labs use `install-test.ps1` explicitly;
production still requires the signed `install.ps1` path.

Before completion, validate a reboot with no signed-in user:

1. `quser` reports no interactive user and LogonUI runs in the physical-console
   session. WTS may report that identityless local console as `Active` or
   `Connected`; both are valid cold-logon states.
2. `ArcenPier` is automatic LocalSystem and listens on the configured direct
   port.
3. Broker logs show a verified fresh LogonUI CP peer in that console session.
4. A credential available only through the authorized Deck/test mechanism
   creates or unlocks that exact SID session, starts the session agent, and
   streams. Never place a password in a script, file, command line, or log.

Cold `Active`/`Connected` identityless LogonUI uses `CPUS_LOGON`; only one exact
SID-matching locked `Active` physical console may use
`CPUS_UNLOCK_WORKSTATION`. Another account, RDP,
disconnected/stale state, old CP generation, or ambiguity must fail closed.
Autologon must remain disabled.

## Runtime account boundary

Installer elevation does not make the later signed-in session agent elevated,
and the agent never runs with an administrator's elevated linked token: every
account's agent, an administrator's or a standard account's, runs with the
signed-in user's ordinary token. `NvAPI_GPU_SetEDID`, which NVIDIA allows only
an administrator, is made by the Pier service (LocalSystem) on the agent's
behalf, over a channel of the agent's own: it writes only to a GPU that
permits EDID writes, and only a clear, an Arcen display the service generates
itself from the size, refresh and identity the agent asks for, or exactly the
display's own EDID read before the agent's first write (#765). The agent never
hands the service other bytes to write. Earlier builds
called it from the agent, so a standard account failed closed with
`NVAPI_INVALID_USER_PRIVILEGE` before capture; that the brokered write serves
a standard account is the open live check L21 on #708.

| Operator choice | Installer behavior | Generated config |
| --- | --- | --- |
| No | Do not stage or install a microphone driver. | `"microphone_input":{"enabled":false}` |
| Yes | Validate and install the bundled production driver package before starting `ArcenPier`. | `"microphone_input":{"enabled":true}` |

The installer must not infer the choice, enable microphone policy without the
device, or install the device while leaving policy off. Upgrade, rollback, and
uninstall must preserve the recorded component choice and stop `ArcenPier`
before PnP servicing.

## Signing boundary

Arcen's virtual microphone is a kernel-mode PortCls/WaveRT audio endpoint. A
normal Windows 10 1607+ or Windows 11 production system does not load a new
unsigned kernel driver; Secure Boot systems require a signature trusted by
Windows Code Integrity. Windows Server support can require the WHCP/HLK path.
The final signing offering and target matrix require Release/Security approval.

There is no production installer checkbox that can safely override this
boundary. Test signing is a separate development-machine procedure and must
never be presented as a production install option.

The referenced OSR thread shows a `simpleaudiosample.sys` kernel crash and does
not establish a driverless endpoint or signing exemption. The
VirtualDrivers/Virtual-Audio-Driver project likewise states that its beta
requires Windows test-signing mode. These projects may inform research but
their third-party source and binaries are not cleared for import into Arcen.

Microsoft references:

- [Driver signing policy](https://learn.microsoft.com/windows-hardware/drivers/install/kernel-mode-code-signing-policy--windows-vista-and-later-)
- [Driver code-signing requirements](https://learn.microsoft.com/windows-hardware/drivers/dashboard/code-signing-reqs)
- [SysVAD virtual audio sample](https://learn.microsoft.com/samples/microsoft/windows-driver-samples/sysvad-virtual-audio-device-driver-sample/)
