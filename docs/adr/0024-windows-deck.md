# ADR 0024: The Windows Deck

**Status:** Accepted 2026-11-16. Proposed 2026-11-14; revised 2026-11-14
(first-beta scope, decoder reasoning, Native tablet without an Arcen kernel
driver, gamepads); shipped in 0.20.0 (status note below). Amended
2026-11-30: the USB component ships inside the Deck installer as an
optional feature ([amendment](#amendment-2026-11-30-usb-support-inside-the-deck-installer)).
Amended 2026-12-02: Windows 10 version 22H2 is a supported client OS until
12 October 2027 ([amendment](#amendment-2026-12-02-windows-10-22h2)).
Amended 2026-12-05: USB forwarding and Native tablet are offered on
Windows 10 22H2 too ([amendment](#amendment-2026-12-05-usb-forwarding-on-windows-10)).
Starts step 3 of [ADR 0004](0004-platform-scope.md) for Windows. Builds on
[ADR 0001](0001-workspace-boundaries.md),
[ADR 0014](0014-quic-lanes-and-capture-contracts.md),
[ADR 0016](0016-lossless-refinement.md) and
[ADR 0017](0017-forward-only-pen-input.md).

> Scope: a new product, `clients/windows`, and a twelfth shared crate,
> `shared/deck-core`, extracted from the macOS Deck. No wire change is
> needed for the first release; the shared changes are listed below.

**0.20.0 status note (2026-11-16):** the Windows Deck ships in 0.20.0 as
decided here: `clients/windows` over `shared/deck-core`, its own D3D11
decoder and DirectComposition presenter, the four contracts with the
decoder probe, Tablet support through `WM_POINTER`, and Native tablet
through the optional USB component (WinUSB, a per-install catalog, no Arcen
kernel driver), packaged as two unsigned MSIs
([packaging](../../packaging/windows-deck/README.md)). Presentation follows
the shared per-pipeline timing. Lost connections resume through the shared
reconnect flow, as on the Mac. The Deck has the Mac Deck's display
settings (Match my layout with one fullscreen window per display, up to
four; Primary display only; Windowed), decided by shared code, and greys
out Grading and HDR with the reason when its decoder probe fails, so it
never asks for them. The MSIs ship unsigned: Arcen has no code-signing
certificate, and SmartScreen is documented with the packages. Not yet: a
Windows Pier as a qualified target; the scope in items 6 and 7 below is
otherwise unchanged.

## Context

**The macOS Deck is mostly portable already.** Of its roughly 73,000
production lines, about 15,000 touch macOS at all. A type-check of the whole
Deck crate for `x86_64-pc-windows-msvc` passes for every third-party
dependency (eframe, egui-wgpu, wgpu on DX12, winit, quinn, tokio, rustls,
cpal) and fails in only eight files, all of them Metal, AppKit or
CoreVideo glue; a trial of the first extraction step gated those and the
whole library then type-checked, with the macOS tests unchanged. The obstacle to a second Deck is where the portable code
lives, not the operating system: the controller and every screen sit in one
`ArcenApp` type (`clients/macos/src/ui/app.rs`), and the session engine
(`clients/macos/src/transport/websocket.rs`) imports macOS presenter types.

**Windows forbids less than it seems, but it forbids a few things.**

- The Media Foundation HEVC decoder handles Main and Main10 4:2:0 only.
  Grading and HDR are HEVC 4:4:4 ten-bit
  (`shared/media/src/video/pipeline/mod.rs`, `grading_reference`,
  `hdr10`), so they need the D3D11 video decoder API's HEVC range-extension
  profiles (4:4:4 ten-bit to `Y410`), which drivers expose unevenly: a
  probe found the profile on a Turing-generation NVIDIA GPU and not on a
  Volta-generation one, and neither exposed AV1.
- `egui-wgpu` always chooses an eight-bit swapchain, and wgpu's DX12
  backend never sets a DXGI colour space, so the egui surface cannot carry
  Grading or HDR — the same reason the macOS Deck has dedicated Metal
  layers beneath egui.
- FFmpeg, which most Windows streaming clients use, does not help with
  those profiles: upstream FFmpeg's D3D11 and DXVA hardware paths decode
  HEVC Main and Main10 only, and enabling them compiles in FFmpeg's complete
  software HEVC and H.264 decoders. Its licence is not the obstacle: an
  LGPL-only, dynamically linked build can be combined with an AGPL-3.0
  application, and Arcen's policy (`deny.toml`) admits such a component as
  a recorded exception, which is a blocker for store builds only.
- Native tablet needs real USB transfers from the client, not HID reports:
  the bridge carries control and interrupt transfers
  (`arcen_usb_bridge::CapturedUsbDevice`), and the Linux and macOS hosts
  enumerate the device through it. Windows already ships a signed user-mode
  USB driver, WinUSB; binding it to one device needs only a driver package
  whose catalog the machine trusts, not a new kernel driver. Presenting a
  virtual USB device on a Windows *host* does need a kernel driver, the
  pipeline [ADR 0017](0017-forward-only-pen-input.md) declines to fund.

**Industry practice** for Windows remote-desktop clients is a thin Windows
shell (window, GPU decode and present, input capture, audio) over a portable
session core; decode capability probed from the GPU before it is offered;
a waitable flip-model swapchain; and pen input through the pointer API.
Clients that let their Windows and macOS front ends share nothing have
drifted apart in features.

## Decision

1. **Extract a shared Deck core.** `shared/deck-core` (package
   `arcen-deck-core`) takes the portable Deck logic: settings, saved
   connections and pins, screen state, reconnect state, stream statistics,
   display topology, region, pen and text input. Its default graph is pure
   std and serde. Non-default features add the session engine and lane
   workers (`runtime`: tokio and `arcen-transport/quic`), the portable egui
   screens as view-state functions (`egui`: egui only, no eframe or wgpu),
   and the portable wgpu presenter (`wgpu-presenter`). A tree proof in CI
   keeps tokio, quinn, egui and wgpu out of the default graph. Code that
   belongs to an existing crate goes there: bitstream parsing and decode
   capabilities to `arcen-media`, reconnect policy to `arcen-session`.
   The platform answers the core's questions through one trait,
   `DeckServices` (clipboard, microphone, decode capabilities, display
   colour, typed-pen capability, build identity, config and log
   directories), and decoders implement `VideoDecoderBackend` with an
   associated native-frame type. The existing platform profile,
   `arcen_media::deck_platform::DeckPlatform`, gains a Windows variant.
2. **Extract in order, protecting the macOS Deck at each step:** honest
   `cfg` gates and a Windows type-check gate first; then leaves; then
   settings with golden on-disk fixtures; then bitstream code; then the
   session engine; then the media worker; and last the `ArcenApp` screens,
   one screen per change. Every step keeps the macOS Deck tests and its
   named input and sign-in invariants unchanged.
3. **`clients/windows` is a thin shell.** Package `arcen-deck-windows`, x64.
   It owns only:
   - **Decode.** Media Foundation H.264 into a D3D11 texture for the first
     release; then the D3D11 video decoder API directly, first for HEVC
     4:4:4 ten-bit (brought up on HEVC 4:2:0 first). The bitstream
     parsing, picture buffer and reference-list logic is portable and lives
     in `arcen-media`; the shell only fills the DXVA structures. Parsing is
     scoped to what Arcen Piers emit and anything else is refused with a
     reason. Decoder and presenter share one D3D11 device, on the adapter
     that drives the window's monitor. (Amended 2026-11-18: the decoder
     now runs on a device of its own on that adapter, and each window
     presents on its own device, with pictures shared through NT-handle
     textures and fences, wherever the shared rule
     `decode_device_split` qualifies the driver; otherwise one device as
     before. See `clients/windows/AGENTS.md` and
     [Deck presentation timing](../architecture/deck-presentation-timing.md).)
   - **Present.** A Deck-owned DirectComposition tree: a D3D11 flip-model
     composition swapchain for video at the bottom, and egui drawn by wgpu
     into a caller-owned composition visual on top. The session window
     uses egui-winit and egui-wgpu directly. Video formats and colour
     spaces follow the contract: eight-bit sRGB for Auto and Speed,
     `R10G10B10A2` BT.709 for Grading, `R10G10B10A2` with the PQ/BT.2020
     colour space and HDR10 metadata for HDR — set only when the host
     returns PQ. Ten bits are measured at the output, not assumed: if the
     desktop compositor reduces the picture to eight bits, the Deck reports
     it as a degradation with a visible warning. A waitable object paces
     each monitor's presenter thread; tearing is allowed in Speed only.
     When each frame is presented follows the shared per-pipeline rule
     ([deck presentation timing](../architecture/deck-presentation-timing.md),
     2026-11-15): Auto at once without tearing, Speed at
     once with tearing allowed, Grading and HDR on the refresh.
   - **Input.** Physical scancodes through a shared PC key-position table
     and a PC-keyboard flavour of the shared shortcut policy (Ctrl, Win,
     Alt and AltGr pass through as themselves), committed text as
     `text_commit`, pen through `WM_POINTER` into the existing typed pen
     record, cursor images and positions through the shared pointer
     authority. Pen, pointer and key messages are taken from the window
     procedure before the UI toolkit sees them and never wait for an egui
     pass.
   - **Audio, clipboard, displays.** WASAPI output and microphone (cpal),
     the Win32 clipboard behind the shared clipboard state, Per-Monitor-V2
     DPI and per-monitor colour facts.
   - **Native tablet, as an optional component.** A separately installed
     "Arcen USB component" — a minimal service, separate from the Deck as
     the macOS USB helper is ([ADR 0011](0011-macos-privileged-usb-helper.md))
     — (since the 2026-11-30 amendment, an optional feature of the Deck's
     own installer instead of a second installer) binds the in-box WinUSB driver to the chosen tablet for the length
     of a session and restores the tablet's own driver afterwards. Its
     driver package is signed with a certificate generated on that machine
     for that purpose (code signing only, private key destroyed after
     signing, removed on uninstall). The service re-checks the device with
     the shared tablet admission and serves the same USB frames as the
     macOS helper. Until the component is installed and working, the Deck
     shows Native tablet greyed out with the reason and an install action,
     and advertises it as unavailable; it never falls back silently.
4. **The four contracts on Windows:**

   | Contract | Decode | Present | Offered when |
   | --- | --- | --- | --- |
   | Auto | H.264, then HEVC, 4:2:0 8-bit (AV1 later) | eight-bit, sRGB, each frame at once, no tearing | the H.264 probe passes |
   | Speed | as Auto, low-latency output | as Auto, tearing allowed | as Auto |
   | Grading | HEVC 4:4:4 10-bit to `Y410` | `R10G10B10A2`, BT.709, no HDR metadata, depth measured | the range-extension decoder probe passes |
   | HDR | as Grading | `R10G10B10A2`, PQ/BT.2020, HDR10 metadata | the probe passes and a display reports HDR |

   The probe checks the decoder profile and output format, creates a
   decoder at the advertised size and decodes one embedded keyframe before
   the hello claims the capability. Where it fails, the Deck says why and
   does not fall back silently. Exact still image runs on Grading and HDR
   through a D3D11 implementation of `arcen_media::refine::hub::RefineCompositor`,
   with uploads ordered on the presenter's own device context before the
   conversion pass, as ADR 0016 requires.
5. **Secrets and files mirror the macOS Deck.** No password is stored;
   trust-on-first-use pins and settings live under `%APPDATA%\Arcen\Deck`,
   logs under `%LOCALAPPDATA%\Arcen\Deck\Logs`.
6. **Out of scope for the first release:** general USB redirection, any
   Arcen kernel driver, ARM64 releases, AV1, touch, Windows Server
   multi-session clients, remembered passwords. Windows 11 is the supported
   client OS (amended 2026-12-02: Windows 10 version 22H2 too, until
   12 October 2027, [below](#amendment-2026-12-02-windows-10-22h2)). Gamepads follow in a later release through the typed devices
   of [ADR 0018](0018-unified-typed-devices.md), captured on both Decks
   through SDL3's gamepad layer (zlib).
7. **The first beta** connects to Linux hosts (X11 and Wayland) and the
   macOS host, with Auto and Speed, Grading and HDR where the decoder probe
   passes, keyboard, pointer, clipboard and audio, and pen tablets in both
   modes: Tablet support (pointer-API pen, no driver) and Native tablet
   (the optional component above). Windows hosts as targets, a tablet on a
   Windows host and store distribution follow the beta.

## Consequences

- A twelfth shared crate, with its consumer register, validation profile,
  purity proof and the root crate table. The macOS Deck shrinks to its
  AppKit, Metal and VideoToolbox shell.
- `cargo xwin check --target x86_64-pc-windows-msvc -p arcen-deck-macos --lib`
  (later `-p arcen-deck-core --all-features`) becomes a pre-merge gate, so
  a portable change cannot silently become macOS-only again. It runs on
  developer machines first; running it in CI, which downloads the Windows
  SDK, is a Release/Security decision.
- Shared additions: the PC key-position table and keyboard policy in
  `arcen-input`; a
  Windows constructor for `arcen_media::display_color` (headroom from the
  display's maximum luminance and the SDR white level); the bitstream and
  decode-capability model, H.264/HEVC parsing and picture-buffer logic in
  `arcen-media`; `DeckServices` in `arcen-deck-core`; the Native tablet
  component's state and its user-facing reasons, shared by both Decks. None
  changes the wire.
- Grading and HDR on Windows depend on GPU drivers that expose HEVC 4:4:4
  ten-bit through D3D11. Where they do not, those presets are refused with
  a reason until another route (Vulkan Video, or a vendor decode API) is
  built; that is tracked work, not a statement that it is impossible.
- No codec is redistributed: Media Foundation and the GPU driver implement
  decoding. Codec licensing for Arcen's own parsing code is reviewed before
  the D3D11 decoder ships.
- The Native tablet component adds a machine-trusted, per-install
  certificate. It is optional, constrained to code signing, its key is
  destroyed after use, and its removal on uninstall is a release check.
  Whether the driver package installs with Secure Boot on is proven on real
  hardware before the beta.
- A route for Native tablet on Windows hosts exists without an Arcen kernel
  driver: an operator-installed, unchanged copy of usbip-win2 (BSD-2-Clause),
  whose releases are Microsoft-signed, attached to a USB/IP server in the
  host built on the shared `arcen_usb_bridge` USB/IP codec. That is a
  proposed amendment to ADR 0017, not part of this decision. (2026-11-16:
  the Windows Pier takes Native tablet by another driverless route instead,
  reading the pen itself; ADR 0023 amendment.)
- The Windows Deck needs Authenticode signing for its executable and
  installer before release; that is a Release/Security decision, as are the
  installer format and the third-party notices for the new dependencies.
  (2026-11-16: decided for 0.20.0 — the MSIs ship unsigned, with the
  SmartScreen steps documented; the notices ship in both MSIs.)
- A Linux Deck becomes a decoder, a presenter and adapters over the same
  core.

## Amendment 2026-11-30: USB support inside the Deck installer

**Decision.** The Windows Deck ships as one MSI. The Arcen USB component
(the LocalSystem service `ArcenUsbComponent` and `arcen-usb-prepare.exe`) is
its feature `UsbComponent`, shown to people as "USB support":

- **on** for a fresh install, and wherever USB support is already installed
  (the separate component, or an earlier Deck with the feature);
- **off** when a Deck that has no USB support is updated, so an update never
  adds a privileged service the person did not choose. Settings › USB
  forwarding then offers **Install USB support…**, which runs Windows
  Installer, elevated with one administrator approval, to add the feature to
  the installed Deck (`msiexec /i {ProductCode} ADDLOCAL=UsbComponent`);
- the separate "Arcen USB component" MSI is retired. The Deck's upgrade
  removes it (its own uninstall keeps the prepared tablets because it runs
  as part of an upgrade), and while USB support is installed the Deck is
  registered under the component's UpgradeCode, so an old component MSI run
  afterwards refuses with its own message ("A newer Arcen USB component is
  already installed");
- an install or upgrade that would leave USB support out while it is
  installed is refused, because the old product's cleanup does not run
  inside an upgrade; removing the feature, or the Deck, runs the component's
  own cleanup as SYSTEM with the rules of 0.22.2 (through held handles of a
  trusted `ProgramData\Arcen` only).

**Why.** The people who use Native tablet are artists, not administrators.
Two installers, one of them for a part whose name says nothing to them,
made the most valued feature of the Windows Deck its hardest to reach, and
the field installs of 0.22.0 and 0.22.1 failed on exactly that second
installer. The owner's requirement is that USB forwarding "must be simple
for VFX artists". One installer with the part included by default is the
simplest form that keeps the original reason for separation: an ordinary
*update* of a Deck installed without USB support still carries no
privileged process, and turning it on remains one explicit, approved step.
The macOS Deck already ships its helper inside the app and registers it only
when the person asks ([ADR 0011](0011-macos-privileged-usb-helper.md)); a
fresh Windows install differs in that the service is registered at install,
because Windows Installer, not the Deck, owns a LocalSystem service's
lifetime, and the Deck never runs elevated to register one itself.

**Consequences.** One Windows Deck release asset instead of two. Release
evidence for an upgrade covers four paths: a fresh install, the separate
component with an earlier Deck, an earlier Deck alone, and uninstall.
Windows keeps the installed MSI without its files, so adding the feature
later needs the installer the PC was set up with (Windows' source list);
when it is gone, Settings says so. Registering the Deck under the retired
component's UpgradeCode writes one value into Windows Installer's own
registry (`HKLM\SOFTWARE\Classes\Installer\UpgradeCodes`), removed with the
feature; it is the only way to make the already published component MSIs
refuse, and it needs Release/Security review.

## Amendment 2026-12-02: Windows 10 22H2

**Decision (owner, issue #493).** The Windows Deck supports **Windows 10
version 22H2 (build 19045)** as well as Windows 11, on x64, **until 12
October 2027**, the end of Microsoft's consumer Extended Security Updates
for Windows 10. The next release after that date raises the installer's
minimum back to Windows 11 (build 22000). Earlier Windows 10 builds stay
refused: 22H2 is the only general-availability Windows 10 release Microsoft
still services, and only for PCs enrolled in ESU. Enterprise and IoT LTSC
2021 (build 19044) are not admitted.

What Windows 10 cannot do, or what has not been qualified there, is greyed
out with the reason; nothing fails silently. Every decision is shared
(`arcen_deck_core::client_os`, from the build the Windows shell reads):

- **Grading and HDR** stay decided by the decoder probe, as on every PC.
  They stream HEVC Main 4:4:4 10-bit, whose hardware decoding Microsoft
  documents from Windows 11 version 24H2 (`DXVA_PicParams_HEVC_RangeExt`);
  whether a Windows 10 driver still offers it is the driver's choice. When
  the probe finds HEVC but not 4:4:4 on Windows 10, Settings names Windows
  10 as the likely cause instead of only the GPU. HDR presentation itself
  (`G2084_P2020`, HDR10 metadata) works on Windows 10.
- **USB forwarding and Native tablet** are greyed out on Windows 10 ("not
  yet qualified on Windows 10") until the USB component's Secure Boot
  staging proof (prepare, claim, release, rollback), so far run on Windows 11
  only, passes on Windows 10 22H2. The component's APIs need nothing newer
  than Windows 10 1607, its package installs no kernel binary, and its
  catalog already declares Windows 10, so the gate is qualification, not
  capability. Until then nothing on Windows 10 reaches the component: the
  installer disables its USB support feature there (no LocalSystem
  service), the Deck advertises no bridge or device forwarding in its hello
  and captures nothing whatever its saved ticks say (they are kept for a
  Windows 11 PC), and the component service and prepare tool refuse to
  claim or prepare a device. One shared switch,
  `arcen_usb_bridge::NATIVE_USB_QUALIFIED_ON_WINDOWS_10`, with the
  installer's matching level condition, lifts it. *Lifted by the amendment
  of 2026-12-05.*
- **Ten bits at the glass in a window** on an SDR display: Windows 10 has no
  Advanced Color for SDR displays, so windowed Grading keeps the existing
  persistent "reduced to eight bits" warning; fullscreen 1:1 can still
  reach ten bits.
- **Background throttling:** the Deck's opt-out drops the timer-resolution
  control Windows 10 does not know and keeps the execution-speed one.

A quiet line in Settings › Logs and in the support bundle (`deck/about.json`
`os_servicing`, and the public summary) states that Arcen supports the PC
until 12 October 2027 and that Windows 10 gets security updates only with
Extended Security Updates. There is no prompt.

**Security.** Arcen's TLS stays inside the application: rustls with aws-lc-rs
over QUIC (TLS 1.3 with the X25519MLKEM768 key exchange, ADR 0032), the same handshake and cryptography on every Windows
version; no Schannel or CNG TLS. The Windows root store is read only for
the High ("System CA") certificate mode; on a Windows 10 PC whose root
updates stop, Medium (trust on first use) or a private CA bundle does not
depend on it. No control of the Deck or its USB component relies on
Windows 11 (the per-user folders, the password-file ACL check, the USB
service's folder and pipe ACLs, the pipe's server-process check, the
per-install signing key destroyed after use, minidump-only crash dumps):
lowering the floor changes none of them. Arcen cannot make an unpatched PC
a trustworthy endpoint; the operating system's patch level is the
customer's responsibility, which the servicing line says.

**Why.** People asked to reach their desktop from a home PC still on
Windows 10. An audit of every API the Deck and its USB component call found
nothing above Windows 10 1809; the Windows 11 floor was a lifecycle choice.

**Consequences.** Every release until the end date is smoke-tested on
Windows 10 22H2 (install, Auto, keyboard, pointer, pen, clipboard, audio),
or the claim is dropped. The Deck build is not yet qualified on real
Windows 10: the lab has no Windows 10 machine. The ledger rows are PD-049
(the release-dependent decisions) and GAP-065 (USB forwarding on Windows
10, closed by the amendment of 2026-12-05).

## Amendment 2026-12-05: USB forwarding on Windows 10

**Decision (owner, issue #607).** USB forwarding and Native tablet are
offered on Windows 10 22H2 as on Windows 11, without waiting for the Secure
Boot staging proof on a Windows 10 lab PC. The API audit of 2026-12-02
found nothing in the Deck or its USB component newer than Windows 10 1809,
the WinUSB package installs no kernel binary and its catalog declares
Windows 10 (`OSAttr 2:10.0`): the gate was qualification, not capability.
A Windows 10 user who asked for USB forwarding (a colour-grading control
panel) runs the first field qualification from the next preview or release;
if it fails, issue #607 is reopened and the switch turned off again.

- `arcen_usb_bridge::NATIVE_USB_QUALIFIED_ON_WINDOWS_10` is on, so
  `windows_native_usb` answers `Supported` for Windows 10 22H2 x64. The
  Deck offers both options, advertises `usb_tablet_bridge`,
  `usb_hid_forward_v1` and `usb_hard_devices_v1` in its hello, and the USB
  client, service and prepare tool prepare and claim devices there.
- The installer's `UsbComponent` feature has no Windows-build level
  condition any more: Level 1, and Level 200 for an update of a Deck
  without USB support, on Windows 10 22H2 and Windows 11 alike. A Windows
  10 PC updated from 0.23.x, which left USB support out, is such an update
  and shows **Install USB support…**. The launch condition (build 19045 or
  later, x64) is unchanged.
- The Windows wording of `NativeUsbComponentState::UnsupportedOs`, now
  reached only on a PC that is not x64 or whose build cannot be read, names
  Windows 10 22H2 or later on x64 instead of Windows 11.
- `NativeUsbComponentState::NotQualifiedOs` and `NativeUsbSystem::NotQualified`
  stay, unreached, so turning the switch off again is the change in code it
  was; tests keep the installer and the wording in step with the switch.

**Not yet proven on Windows 10:** install, upgrade and uninstall of USB
support, and the Secure Boot staging proof (prepare, claim, release,
rollback with Secure Boot on and no test signing). GAP-065 is closed in the
ledger because the difference it recorded no longer exists in the product;
the field qualification is tracked in #607.

## Amendment 2026-12-07: which Deck the USB service serves

**Decision (#791, the Windows side of R5-09; #715 R6-02).** The USB
service checked *who* connects (the console session's user, through a held
process handle) and *which path* the program runs from, not whose program
it is, and gave a connection that named no device the first attached
tablet. Both now follow the macOS helper ([ADR 0011](0011-macos-privileged-usb-helper.md),
amendments of 2026-12-07):

- **A Deck that names no device is refused** (shared
  `arcen_usb_bridge::component_ipc::SilentDeck`, default `Refused`). An
  administrator may give such a Deck the first tablet again by putting a
  file `allow-unnamed-capture` in the component's folder
  (`ProgramData\Arcen\USB`), honoured only when only SYSTEM or
  Administrators can change it; `console --allow-unnamed-capture` does the
  same for a lab run. A Deck that went away before naming a device is no
  longer mistaken for one that named none.
- **A release-signed service serves only the Deck its own publisher
  signed.** Before anything is captured, the service verifies the
  Authenticode signature of the image of the process that opened its pipe
  (`WinVerifyTrust`, no network) and compares the leaf certificate's full
  subject with its own; the rule is shared
  (`arcen_identity::code_identity::signed_client`). That path names the
  running image only while no user can rename or replace it, so the image
  and every folder above it (below the volume root) must be changeable by
  SYSTEM, Administrators or `TrustedInstaller` only. A Deck that fails is
  told `component_ipc::PROOF_REFUSED`. A service that is not itself signed
  (every Arcen build today: Windows builds ship unsigned, see Consequences)
  cannot tell a release Deck from another program and keeps the user and
  path checks alone, as the unsigned macOS helper does.
- **No nonce proof on Windows.** The macOS helper asks for a `TAG_PROVE`
  nonce over Mach because a Unix socket's peer credentials do not name the
  program reliably. The pipe's client process is named by the kernel for
  the connection (`GetNamedPipeClientProcessId`) and held by handle before
  it is checked, so a second channel would attribute the proof to the same
  process and add nothing. The Windows service never sends `TAG_PROVE`.
- **The opening is watched from the lease on** (shared
  `component_lease::OpeningPhase`). A revocation, a component stop or the
  request deadline (`REQUEST_DEADLINE`, the select wait plus one second)
  cancels the read of the Deck's request; the claim checks the lease once
  it holds the journal lock and again once the device is bound, and gives a
  device bound under a revoked lease back at once.

**Why the service's own publisher.** Arcen holds no Windows code-signing
certificate, so there is no release publisher to name in code. Taking the
service's own signer as the publisher makes the check active, unchanged,
for any build signed with `ARCEN_SIGN_CERT_THUMBPRINT`, and the Deck and
the service are signed together in one MSI. If Arcen obtains a certificate,
whether to pin its subject in `code_identity` as the macOS team is pinned
is a Release/Security decision.

**What it does not close.** A program of the same user can still inject
code into a running, genuine Deck, or duplicate its pipe handle: Windows
protects a process from its own user only as Protected Process Light, which
a Deck cannot be. The check binds a capture to the signed Deck program, not
to an uncompromised one; the macOS hardened runtime has no Windows
equivalent here. Not yet run on a signed build or on hardware: the signed
path, the refusal text at a Deck and an interrupted opening are live checks
for #708.

## Alternatives considered

- **A Windows Deck written from scratch** in a Windows UI framework: fastest
  first picture, then permanent drift from the macOS Deck's session,
  reconnect, input and refinement behaviour.
- **FFmpeg's D3D11 hardware decoding:** admissible as an LGPL-only,
  dynamically linked build in direct downloads, but upstream FFmpeg does
  not decode HEVC 4:4:4 through D3D11, its error concealment conflicts with
  keyframe recovery and exact still images, and it ships a complete
  software decoder. It remains a recorded fallback for the eight-bit HEVC
  path if Arcen's own decoder slips.
- **Raw HID reports for Native tablet:** cannot answer the standard USB
  requests the hosts send, and Windows opens pen collections exclusively.
- **UsbDk, libusbK or an own filter driver** for capture: each is a kernel
  driver with its own signing question; WinUSB is already in the box.
- **Media Foundation only:** cannot decode HEVC 4:4:4, so no Grading or HDR.
- **A setup program that chains the Deck and component MSIs** (2026-11-30
  amendment): still two products to keep consistent, and a WiX Burn bundle
  ships WiX's own engine in the release, against the no-extension rule.
- **The feature on for every update, too** (2026-11-30): simplest for the
  person updating, but it would add a LocalSystem service to every PC that
  had chosen a Deck without one, silently, on the next update.
- **Video through egui's own surface:** eight-bit only and no colour-space
  control; acceptable for an early Auto build, not for the fidelity
  contracts.
- **A child window for video under a transparent UI window:** wgpu already
  takes the window's lower composition target for egui, so a child window
  would sit above the overlay unless the overlay moved to the topmost
  target; and a child window costs input routing and independent-flip
  eligibility. One Deck-owned composition tree avoids all three.
