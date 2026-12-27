# Arcen

Arcen streams a real desktop from a host computer, the **Pier**, to a Mac
or a Windows PC, the **Deck**, over one encrypted QUIC connection on
**UDP 18444**. The host can run Linux, Windows or macOS; your applications
stay there, and you see and work on them from your Deck with its own
keyboard, cursor and pen tablet.
Free software under **AGPL-3.0-only** ([licence](#contributing-and-licence)).

## Quick start: try it in 10 minutes

### What you need, and why

| You need | Why |
| --- | --- |
| A Mac with **macOS 12 or later**, or a PC with **Windows 11 x64** or **Windows 10 x64 version 22H2** | It runs Arcen Deck, the client. On a Mac there are two apps: **Arcen Deck** for Apple silicon, **Arcen Deck Intel** for Intel Macs. On Windows it is one MSI. Windows 10 is supported until 12 October 2027, without USB forwarding for now ([details](docs/features.md#windows-10)). |
| A host with a desktop (next table) | It runs Arcen Pier, which captures that desktop and encodes it. |
| **UDP 18444** from the Deck to the host, on a LAN or VPN | The only port Arcen uses. The installers open it on the host's firewall where they recognise it. |
| An ordinary **user account on the host** | You sign in with it; Arcen keeps no user list of its own. |

| Host | Requirements |
| --- | --- |
| **Linux**, X11 | Rocky Linux 9 or 10 with Xorg. An **NVIDIA GPU** and driver give the hardware paths (NvFBC capture, NVENC, and Grading) and are needed for a headless desktop the Pier starts itself; without NVENC, Auto and Speed fall back to software H.264 (OpenH264) at the rate the CPU encodes, and Grading and HDR are refused. |
| **Linux**, GNOME Wayland | Rocky Linux 9 or 10 with GNOME 40+ and any GPU with a DRM render node. NVENC is used on NVIDIA; other GPUs get software H.264 at the rate the CPU encodes. Grading and HDR need GNOME 50+. |
| **Windows** | Windows 10 1809+, 11, or Server 2022+. Grading and HDR need an NVIDIA GPU; without one the Pier encodes H.264 in software. |
| **macOS** (preview) | **macOS 14.2 or later**, with a user **signed in** at the console (the preview serves that signed-in desktop). |

### Steps

1. **Download** from [Releases](https://github.com/Aanerud/arcen_public/releases):
   the Deck — `Arcen-Deck-0.25.2-macOS.zip` on an Apple silicon Mac,
   `Arcen-Deck-Intel-0.25.2-macOS.zip` on an Intel Mac (Apple menu → About
   This Mac shows which), `Arcen-Deck-0.25.2-windows-x64.msi` on Windows —
   and the Pier installer for your host. Check them
   against the release's `SHA256SUMS.txt`:
   `shasum -a 256 -c SHA256SUMS.txt --ignore-missing`.
2. **Install the Pier on the host** (one command; it creates the service, a
   TLS identity and the firewall opening, and starts the Pier):
   - Linux, as root:
     ```sh
     chmod +x install-arcen-pier-0.25.2-linux-x86_64
     sudo ./install-arcen-pier-0.25.2-linux-x86_64
     ```
     `--check` first shows what it found and would do, and changes nothing.
   - Windows, in **PowerShell as Administrator**, then **reboot** (Windows
     loads Arcen's sign-in provider only at boot):
     ```powershell
     .\install-arcen-pier-0.25.2-windows-x64.exe
     ```
   - macOS: open `ArcenPier-0.25.2.pkg` in **Installer.app** on that Mac
     (not the `installer` command), then, signed in as the account that will
     be served, approve **Screen & System Audio Recording** and
     **Accessibility** for **Arcen Agent Helper**, and **System Audio
     Recording** when the helper asks. The last one is a separate list:
     without it the host refuses sessions, because it cannot keep its own
     speakers silent.
3. **Open the port if the installer could not.** For example on a Linux host
   with firewalld: `sudo firewall-cmd --permanent --add-port=18444/udp && sudo firewall-cmd --reload`.
4. **Note the host's identity fingerprint** (SPKI SHA-256), to compare in the
   next step: Linux `/etc/arcen/host.spki-sha256`, Windows
   `C:\ProgramData\Arcen\tls\host.spki-sha256`, macOS
   `/Library/Application Support/Arcen/tls/host.spki-sha256`.
5. **Install the Deck.** Mac: unzip it and drag **Arcen Deck** (or **Arcen
   Deck Intel**) to Applications, then open it. Windows: open the MSI. It
   is signed by TUTTIFRUTTI AS. If SmartScreen still says "Windows protected
   your PC", as it can for a new release, check that publisher under **More
   info**, then choose **Run anyway**. Then start **Arcen Deck** from the Start menu.
6. **Connect:** add the host by address (for example `203.0.113.10` or
   `pier.example.internal`; the port is 18444). The first time, the Deck
   shows the host's fingerprint: if it matches step 4, choose **Trust and
   Remember**. Sign in with your account on the host.

**What you should see:** the host's desktop fills the Deck's window or screen,
your Deck's cursor moves on it, and typing reaches the host. The stream
starts in the Auto preset.

**If it doesn't connect:** use **Test connection** in the Deck, or run on the
Mac (Intel: `Arcen Deck Intel.app`):

```sh
"/Applications/Arcen Deck.app/Contents/MacOS/arcen-deck" diagnose 203.0.113.10 18444
```

It checks the network, the port and the host's identity without your
password and says what to fix. Then see
[Troubleshooting](docs/operations/troubleshooting.md).

## Optional extras

- **Native tablet:** use the pen tablet on your desk as if it were
  plugged into the host, with the host's own tablet driver. A Mac Deck needs
  **macOS 13 or later** (on Intel Macs it has not been tested with a real
  tablet); a Windows Deck needs its USB support, which its installer
  includes (a Deck updated from one without it offers **Install USB
  support…** in Settings › USB forwarding). Linux, macOS and Windows
  hosts offer it unless their administrator turned USB passthrough off
  (`usb.passthrough = "disabled"` in `pier.json`, the one switch for the
  tablet and every forwarded device). A Linux host needs the kernel's
  `vhci-hcd`; on Rocky Linux/RHEL the installer installs it with
  `--usb-passthrough`:
  ```sh
  sudo ./install-arcen-pier-<version>-linux-x86_64 --usb-passthrough --restart
  ```
  On an X11 host, restart the display manager once after installing while nobody is
  signed in at the console (`sudo systemctl restart gdm`), or reboot.
  [Pen and tablet guide](docs/operations/pen-tablet-input.md).
- **Tablet support** (default pen mode): pressure, tilt and eraser over any
  network where the host supports pen input, with no host driver.
  [User guide: pen](docs/user-guide.md).
- **Presets:** Auto (your display's refresh), Speed (lowest latency, at least 60 fps), Grading (10-bit) and HDR, each its own
  pipeline. [Presets and pipelines](docs/features.md#streaming-presets-and-independent-pipelines).
- **Several displays:** with **Match my layout** the host gives each of your
  Deck's displays (up to four) its own, on a Mac or a Windows PC.
  [Features](docs/features.md#what-a-session-carries).
- **Audio and microphone**, **clipboard** both ways, and your Mac keyboard
  mapped the way the host expects. [User guide](docs/user-guide.md).

## Keyboard and shortcuts

Every key goes to the remote computer, including Alt+Tab, the Windows key
and Print Screen (on a Mac, ⌘Tab, ⌘Space and Mission Control once you allow
it). One switch, **Ctrl+Alt+Home** (⌃⌥Home on a Mac), flips the keyboard
between **Remote** and **Local**, this computer; clicking the picture goes
back to Remote, and a short notice says where the keyboard went. A MacBook
keyboard has no Home key: Home is **Fn+←** (the 🌐 Globe key on newer Macs),
so on a laptop the switch is **Fn+⌃⌥←**. Choose another chord in
**Settings › Advanced › Input › Keyboard switch**. Keys your keyboard
lacks (Ctrl+Alt+Del, Print Screen, F13–F24) are in **Connection › Send Key**,
and **Help › Keyboard Shortcuts** lists the few keys the Deck keeps.
[User guide: Keyboard](docs/user-guide.md#6-keyboard).

## Status (0.25.2)

| Platform | State |
| --- | --- |
| Linux Pier, X11 | Works: joins your own desktop session at the workstation (disconnect locks it); Auto, Speed, Grading; several displays, one stream each; HDR served as Grading unless the desktop is declared PQ; Native tablet |
| Linux Pier, GNOME Wayland | Works where the installer's qualification proves it: Auto, Speed, Grading and HDR on GNOME 50+; Native tablet on native-seat desktops |
| Windows Pier | Works: Auto, Speed, Grading, HDR, several displays; Tablet support (Windows Ink); Native tablet with no driver (the Pier reads the pen and injects it as Windows Ink) |
| macOS Pier | Preview: Auto, Speed, Grading, HDR with headroom; Native tablet with pressure for the Wacom Intuos5 touch L and Intuos Pro M |
| macOS Deck | Works: Apple silicon and Intel apps (macOS 12+), signed and notarised; Native tablet on macOS 13+ (Intel untested with a real tablet) |
| Windows Deck | Works: Windows 11 x64 and Windows 10 22H2 x64 (Windows 10 not yet qualified on a real PC; USB forwarding offered there, first field test pending), signed MSI; Auto, Speed, and Grading/HDR where the GPU decodes HEVC 4:4:4 ten-bit; several displays (Match my layout); Tablet support (Windows Ink); Native tablet with its USB support (a feature of the Deck installer) |
| Linux Deck | Does not exist yet: [help wanted](docs/project.md#where-help-is-wanted) |

What each host does in detail, and what was tested on real hardware, is in
[Features and status](docs/features.md#what-works-today). Changes are in the
[CHANGELOG](CHANGELOG.md).

## Learn more

- [User guide](docs/user-guide.md): installing, connecting, presets, colour
  check, pen, keyboard, displays, signing out, and
  [every menu and shortcut](docs/user-guide.md#15-menus-and-keyboard-shortcuts).
- [Installing in detail](docs/install.md): every installer, the Linux desktop
  choice, uninstalling.
- [Features and status](docs/features.md): what works on each host, X11 and
  Wayland compared, keyboards, the presets.
- [Linux Pier on Wayland](docs/platforms/linux-wayland.md).
- [How Arcen works](docs/how-it-works.md): transport, Keel, security,
  architecture, writing a client.
- [Administration guide](docs/operations/pier-administration.md),
  [configuration reference](docs/operations/config-reference.md) and
  [error codes](docs/operations/error-codes.md).
- [Roadmap, help wanted, building from source](docs/project.md).

## Contributing and licence

Contributions are welcome: read [CONTRIBUTING.md](CONTRIBUTING.md) and accept
the [Contributor License Agreement](CLA.md) with a statement in your first pull
request. Arcen is licensed under the
[GNU AGPL 3.0 only](LICENSE) with the [Arcen Store Distribution Exception](LICENSE-EXCEPTION.md);
names and logos are covered by [TRADEMARKS.md](TRADEMARKS.md), and official
builds by [NOTICE](NOTICE) and [Licensing and official builds](docs/project.md#licensing-and-official-builds).
