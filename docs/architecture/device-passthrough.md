# HID device forwarding: Native tablet carries any admitted HID device

**Status: accepted 2026-11-28**, approved by the owner subject to the changes
recorded in [§17](#17-decisions): on by default, no device limit, the Linux
joined console admitted, a typed gamepad path for game controllers, and a
narrower macOS vendor-page rule. The shared admission is implemented (Phase
1), and so are on by default, several devices at once with a lifecycle each
([§5.1](#51-several-devices-on-one-connection)) and the joined console on
the Linux Pier. The
decision record is
[ADR 0030](../adr/0030-generic-device-passthrough.md). Written 2026-11-27,
revised 2026-11-28 against 0.21.6.

> Native tablet, the USB bridge, grows into HID device forwarding: a colour
> panel, a game controller or another unusual controller reaches the host as
> the real USB device, and the host's own drivers and applications use it.
> Tablet support's pen path is untouched. Keyboards, mice and pens keep their own
> paths. The change is as small as the working bridge allows.

## Contents

1. [Summary](#1-summary)
2. [Scope and non-goals](#2-scope-and-non-goals)
3. [The bridge today](#3-the-bridge-today)
4. [The first targets, in facts](#4-the-first-targets-in-facts)
5. [One USB/IP path for the Linux and Windows Piers](#5-one-usbip-path-for-the-linux-and-windows-piers)
6. [What changes, surface by surface](#6-what-changes-surface-by-surface)
7. [Admission](#7-admission)
8. [Composite devices: the HID view](#8-composite-devices-the-hid-view)
9. [Isolation and lifecycle](#9-isolation-and-lifecycle)
10. [The Windows Pier adapter](#10-the-windows-pier-adapter)
11. [What to learn from usbip-win2](#11-what-to-learn-from-usbip-win2)
12. [Game controllers](#12-game-controllers)
13. [Signing, packaging and licences](#13-signing-packaging-and-licences)
14. [Relation to other records](#14-relation-to-other-records)
15. [Phases](#15-phases)
16. [Risks](#16-risks)
17. [Decisions](#17-decisions)
18. [Proposed platform-difference rows](#18-proposed-platform-difference-rows)
19. [References](#19-references)

## 1. Summary

- **Two paths, as today.** Tablet support's pen path (the operating systems' own pen,
  pointer and keyboard paths) does not change. Native tablet, the USB bridge,
  learns to carry any *admitted HID device*, not only a pen tablet.
- **Admission widens; nothing else is rebuilt.** The shared tablet admission
  (`authorize_hard_usb_tablet`, `classify_pen_tablet`) becomes an
  admitted-HID policy. It refuses keyboards, mice and pens, which belong to
  Tablet support, and every non-HID class. The capture backends, the
  exporter, the URB wire and the descriptor guard stay as they are.
- **One USB/IP path for two Piers.** The Linux Pier already plays a bridged
  device to the in-tree `vhci-hcd` with the shared USB/IP server
  (`arcen_usb_bridge::usbip`). The Windows Pier plays the same device, with
  the same server, to **usbip-win2**, which the Pier installer installs, over a hardened
  loopback endpoint. Both hosts then see the real USB device, and their own
  drivers bind: Resolve finds its panel, and a DualSense binds its own
  driver. The macOS Pier keeps `IOHIDUserDevice`.
- **Composite devices show only their HID interfaces.** The panel's DFU
  (firmware update) and vendor interfaces are hidden by a rewritten
  configuration descriptor.
- **On by default.** No Arcen setting is needed on any Pier; an
  administrator can turn forwarding off or deny devices. A Windows Pier
  still needs usbip-win2, because Windows has no USB/IP client of its own;
  its installer adds it.
- **Several devices at once.** A panel, a pad and a tablet go to the host
  in the same connection. Any resource cap is a generous safety bound, not a
  limit.
- **Game controllers also get a typed path.** Xbox pads are not HID, so they
  are not forwarded; they and other pads get a typed gamepad path beside
  Tablet support ([§12](#12-game-controllers), ADR 0031, planned).
- **LAN only.** Server room to suite. No report streaming and no latency
  rework.

## 2. Scope and non-goals

**In scope:** a USB device whose admitted interfaces are HID class (`0x03`):
colour and edit panels, game controllers, 3D mice, button boxes and other
controllers, several at once. The device reaches the host whole, minus the
interfaces the HID view hides. Xbox pads, which are not HID, are not
forwarded; game controllers get a typed gamepad path
([§12](#12-game-controllers)).

**Out of scope:** mass storage, audio, video and webcams, printers, network
adapters, smart cards, firmware-update (DFU) interfaces and every other
non-HID class.

**Kept on their own paths:** keyboards and mice (Arcen's keyboard and
pointer input) and pens (Tablet support, and Native tablet's tablet route,
[ADR 0023](../adr/0023-one-native-tablet-pen-position-path.md)).

**Non-goals:**

- **WAN use.** Today the host keeps one interrupt transfer outstanding per
  interface (`HidHostAdapter`, "keeps one interrupt IN transfer outstanding
  per interface", `hid_host.rs`; Linux's own HID driver does the same over
  `vhci-hcd`). Each input report therefore waits one network round trip. On
  the LAN between a server room and a suite the round trip is a fraction of
  a millisecond, which is enough for a panel polling every 10 ms and for a
  pad. Over a WAN it is not, and streaming reports ahead of the host's
  requests would be a wire change. It is deferred; [ADR 0018](../adr/0018-unified-typed-devices.md)'s
  typed devices remain a possible later WAN option.
- **Latency rework.** The lanes, priorities and timeouts are unchanged.

**Several devices at once is the product.** An attachment carried one
bridged device when this design was written (`ClientHelloMsg::usb_hard_device`
is one device). It now carries several, each with its own lifecycle
([§5.1](#51-several-devices-on-one-connection)). A device that takes a
moment to start shows as starting, not as a fault.

## 3. The bridge today

| Piece | Where | What it does now |
| --- | --- | --- |
| Capture boundary | `backend.rs` `CapturedUsbDevice`, `CapturedDeviceFacts` | A platform captures the whole device and presents descriptors and transfers; acquisition stays in the platform (ADR 0019 §2) |
| Exporter | `exporter.rs` `UsbExporter`, `verify_captured_tablet`, `verify_forwarded_device`, `admissible_tablet`, `control_dispatch` | Runs in the process that holds the device; re-runs admission on the descriptors it read itself; binds URBs to a generation; answers some standard requests locally. A device that is not a tablet is admitted with `UsbExporter::forwarded` from the backend's raw device and configuration descriptors (`CapturedUsbDevice::raw_descriptors`) and shown only through its HID view ([§8](#8-composite-devices-the-hid-view)) |
| Admission | `tablet_claim.rs` `authorize_hard_usb_tablet`; `hid_digitizer.rs` `classify_pen_tablet`; `policy.rs` `evaluate_profile`, `is_permanently_prohibited_class` | Every interface HID; the device must classify as a pen tablet; joystick, gamepad and multi-axis collections refused; storage, hubs, wireless controllers and others permanently prohibited |
| Guard | `bridged_device_guard.rs` `BridgedDeviceGuard` | On the Pier, checks every descriptor the device serves against the claims: device class `0x00` or `0x03`, every interface HID, report descriptors exact |
| USB/IP server | `usbip.rs` `UsbipServerState`, `decode_command`, `encode_ret_submit`, `encode_ret_unlink` | The URB phase of the kernel's USB/IP protocol, bounded, no isochronous transfers |
| Linux seat rules | `bridge_seat.rs` `BridgeSeat`, `udev_rule`; `session_seat.rs` `admit_hard_usb_session` | Per-port udev rule before connect: own seat (Wayland) or `seat0` tagged for one Xorg desktop; `uaccess` stripped; headless and joined-console sessions refused |
| Host-side HID host | `hid_host.rs` `HidHostAdapter`; `hid_publish.rs` `HidPublishPolicy`, `publishable` | For Piers that publish HID devices (macOS) or read the pen themselves (macOS, Windows); one device per HID interface |
| Pen readers | `generic_pen.rs`, `host_pen.rs`, `host_pen_bridge.rs` `HostPenBridge` | The macOS and Windows Piers read a bridged pen themselves |
| Deck component state | `native_component.rs` `NativeUsbComponentState`; `winusb_package.rs` | The Deck's helper or service and its wording |
| Quarantined raw-HID relay | `raw_hid.rs` `RawHidAdmission`; frames `0x30`–`0x32` | Experimental, off by default, pens only |

The wire: `usb_hard_v1` in both hellos, the device facts in
`ClientHelloMsg::usb_hard_device` (`UsbHardDeviceMsg`, with every HID
interface's report descriptor), and URB frames `0x40`–`0x42` on the
`bulk_aux` lane ([ADR 0014](../adr/0014-quic-lanes-and-capture-contracts.md)).

| Product | Native tablet route today |
| --- | --- |
| macOS Deck | Root helper, `IOUSBHost` `DeviceCapture` of the whole device ([ADR 0011](../adr/0011-macos-privileged-usb-helper.md), [ADR 0019](../adr/0019-iousbhost-usb-backend.md)) |
| Windows Deck | `LocalSystem` USB component; WinUSB bound to the whole device by a per-model package, signed per install with a key generated on that machine ([ADR 0024](../adr/0024-windows-deck.md)) |
| Linux Pier | USB/IP into the in-tree `vhci-hcd`; the host's kernel driver binds; private seat ([ADR 0020](../adr/0020-linux-native-tablet-in-tree-vhci-hcd.md), [ADR 0021](../adr/0021-bridged-usb-devices-on-their-own-seat.md)) |
| Windows Pier | Publishes no device (`HidPublishPolicy::Nothing`); reads the pen and injects Windows Ink ([ADR 0023](../adr/0023-one-native-tablet-pen-position-path.md) amendment) |
| macOS Pier | `hid-injector` publishes `IOHIDUserDevice`s, pen and vendor interfaces only (`HidPublishPolicy::PenAndVendorOnly`, [ADR 0022](../adr/0022-macos-pier-native-tablet-hid-adapter.md)) |

## 4. The first targets, in facts

### 4.1 DaVinci Resolve Micro Color Panel

A colourist uses this panel with Resolve on a remote workstation through
another remote-desktop product's USB redirection, and asked for it on Arcen.

**What the panel is.** The descriptors below come from a public Linux
`usbmon` capture of the panel in use (repository
`ra100/micro-color-panel-controller`, file
`data/davinci_interaction_capture.pcapng`, commit `c32c8b77e801` of
2025-06-24, SHA-256 `d0525cc6…7cab`, 4,065 packets over 45 s). Arcen copies
nothing from that repository; it read the device's own descriptors from the
capture.

| Item | Value |
| --- | --- |
| Device | `1edb:da0f`, USB 2.0, class `EF/02/01` (composite with an interface association), bcdDevice 1.00, one configuration, 100 mA |
| Interface 0 | class `FF/03/00` (vendor-specific), **no endpoints**, a 10-byte class-specific descriptor; grouped with interface 1 by an association of function class `FF/03/00` |
| Interface 1 | class `FE/01/01`: **DFU runtime** (firmware update); DFU 1.01, detach timeout 1000 ms, transfer size 512 |
| Interface 2 | class `03/00/00`: **HID**, HID 1.10, 297-byte report descriptor, interrupt IN `0x81` and OUT `0x01`, 64 bytes, interval 10 |

**What the host did with it.** Every control request after enumeration was
addressed to interface 2, and all report traffic used its endpoints:

| Direction | Seen |
| --- | --- |
| Feature `GET_REPORT` | IDs `0x01` (8 bytes) and `0x08` (3 bytes) |
| Feature `SET_REPORT` | IDs `0x03` (3 bytes) and `0x0A` (2 bytes) |
| Output reports (interrupt OUT) | IDs `0x04` (7 bytes) and `0x02` (9 bytes) |
| Input reports (interrupt IN) | IDs `0x05` (37 bytes, 599×), `0x06` (65 bytes, 335×), `0x02` (9 bytes, 126×) |

Nothing addressed interface 0 or 1. The capture's repository says it shows
Resolve driving the panel; that attribution, and whether the capture began
before Resolve opened the device, are not independently verifiable, so the
confidence is **medium**.

**Supporting evidence.**

- The panel connects over USB-C or Bluetooth, and firmware updates need USB
  ([Blackmagic manual](https://documents.blackmagicdesign.com/in/InstallationGuides/DaVinciMicroColorPanelManual.pdf),
  retrieved 2026-11-27). Resolve therefore already works with a panel that
  has only its HID function.
- Blackmagic's Speed Editor (`1edb:da0e`) is HID and authenticates through
  feature report 6
  ([`smunaut/blackmagic-misc`](https://github.com/smunaut/blackmagic-misc),
  `bmd.py`). On Linux, Resolve reads it through `hidraw` with
  `HIDIOCGFEATURE` and rejects a reply whose length counts the report-ID byte
  differently
  ([`rudahssilva/speed-editor-davinci-resolve-linux-bluetooth`](https://github.com/rudahssilva/speed-editor-davinci-resolve-linux-bluetooth),
  Resolve 21.1, 2026). Over the bridge the host's kernel and the real device
  produce the replies, so that byte is right by construction.

**What this means for the design.** The real USB device reaches the Linux
and Windows hosts, so Resolve finds it as it finds a panel plugged in there,
by its USB parent, its interface number and its VID/PID. The HID view
([§8](#8-composite-devices-the-hid-view)) hides interfaces 0 and 1 by
default. Phase 0 proves that Resolve still accepts the panel without them;
if it does not, showing interface 0 is the decision recorded in §17.
Firmware updates stay on the Deck machine, with Blackmagic's own utility.

**Not known yet:** the 297-byte report descriptor (the capture holds no
`GET_DESCRIPTOR(Report)`), and whether it uses an Apple-assigned `0xFF00`
collection usage, which matters only for the macOS Pier
([§7.4](#74-the-macos-publish-policy)).

### 4.2 Game controllers

| Family | USB interfaces | How host software finds it |
| --- | --- | --- |
| DualSense (`054c:0ce6`), DualShock 4 | Audio-class interfaces (speaker, microphone, haptics) and one HID interface: input report `0x01`, output reports for rumble, light bar, player LEDs and adaptive triggers | Linux `hid-playstation` and SDL match VID/PID and probe feature reports at start ([`SDL_hidapi_ps5.c`](https://github.com/libsdl-org/SDL/blob/main/src/joystick/hidapi/SDL_hidapi_ps5.c)); Windows: DirectInput, Raw Input, Windows.Gaming.Input, Steam Input |
| Xbox One/Series | **Not HID**: GIP, class `FF/47/D0` ([`SDL_hidapi_xboxone.c`](https://github.com/libsdl-org/SDL/blob/main/src/joystick/hidapi/SDL_hidapi_xboxone.c); Linux [`xpad.c`](https://github.com/torvalds/linux/blob/master/drivers/input/joystick/xpad.c)), plus a headset audio interface and a security interface | Windows: XInput, which reads only XUSB-class controllers ([Microsoft](https://learn.microsoft.com/en-us/windows/win32/xinput/xinput-and-directinput)); Linux: `xpad` |
| Xbox 360 wired | **Not HID**: XUSB, class `FF/5D/01`, plus headset and security interfaces | Windows' in-box `xusb22`; Linux `xpad` |
| Generic HID pads | HID, Generic Desktop Joystick `0x04` or Gamepad `0x05` | Each OS's generic HID game-controller path; SDL's HIDAPI layer filters on those usages ([`SDL_hidapijoystick.c`](https://github.com/libsdl-org/SDL/blob/main/src/joystick/hidapi/SDL_hidapijoystick.c)) |

A forwarded HID pad reaches Linux and Windows hosts as the real device, so
their own drivers (`hid-playstation`, the generic HID game-controller
drivers) bind, and rumble and lights work as with a pad plugged in there.
Xbox pads are not HID, so the HID forward cannot carry them; they take the
typed gamepad path ([§12](#12-game-controllers)).

## 5. One USB/IP path for the Linux and Windows Piers

```text
Deck                                  Pier
────                                  ────
device ─ capture (IOUSBHost helper    URB frames 0x40–0x42, bulk_aux
         or WinUSB component)  ─────► shared USB/IP server (UsbipServerState)
UsbExporter (shared, unchanged          │
 + HID view)                            ├─ Linux:   socketpair → in-tree vhci-hcd
                                        │           (sysfs attach, ADR 0020)
                                        └─ Windows: loopback TCP → usbip-win2
                                                    (UDE USB/IP client)
                                        host's own USB stack and drivers bind
```

usbip-win2 is a USB/IP *client*: a UDE (USB Device Emulation) virtual host
controller with a companion upper filter, `usbip2_filter`. It is "fully
compatible with the USB/IP protocol", needs a server that speaks version
1.1.1, and works with Linux USB/IP servers for kernels 4.19 to 7.0. Its
drivers are "WHLK certified (or attestation signed)", the signing "made
possible by the Open Source Codesigning Initiative". It supports Windows 10
x64 1903 and later and Windows 11 ARM64, and is BSD-2-Clause. Latest release
v0.9.8.1, 2026-09-27
([README](https://github.com/vadimgrn/usbip-win2/blob/master/README.md),
[licence](https://github.com/vadimgrn/usbip-win2/blob/master/LICENSE.txt)).

So the Windows Pier does what the Linux Pier does, with one difference in
the opening: the Linux Pier hands `vhci-hcd` a connected socket through
sysfs and goes straight to URBs, while usbip-win2 dials a server and imports
a device by its bus ID first. The shared codec gains that import exchange
(`OP_REQ_IMPORT`, `OP_REP_IMPORT` with the device record), written from the
same kernel protocol description as the rest of `usbip.rs`
([USB/IP protocol](https://docs.kernel.org/usb/usbip_protocol.html)). The
URB phase is the code the Linux Pier runs today.


### 5.1 Several devices on one connection

Each device has its own lifecycle, and a device that stops leaves every
other device and the session running. The wire extension is additive:

- **Capability.** `usb_hard_devices_v1` in both hellos. A Pier states the
  most devices it holds for one connection at once (a number; the Linux
  Pier says 16, `MAX_HID_FORWARD_DEVICES`, a safety bound);
  a Deck says `true`. Without it on both sides, one device rides in
  `usb_hard_device`, exactly as before.
- **Handles.** The hello's device is device `0`; a Deck numbers the
  devices it attaches later from `1` and never reuses a handle in one
  connection.
- **Records,** on the bulk lane, so they are ordered with the URB frames:
  `usb_device_attach` (Deck: a device, its facts as in the hello, and why:
  ticked for this host, plugged in, chosen during the session), at any time
  after the hello; `usb_device_detach` (Deck: give it back); and
  `usb_device_result` (Pier: attached with its generation, refused, or
  stopped, with the reason), sent ahead of the device's first URB and again
  when it stops. A tablet in the hello also keeps its `tablet_mode_result`.
- **The handle on every frame** is the device's attachment generation,
  which every URB submit, cancel and completion already carries and the
  attach answer names: the frames themselves are unchanged, and a frame for
  a device given back is answered as disconnected. A Pier never names one
  generation twice.
- **Identity.** A device record may carry its serial number
  (`serial_number`, at most 126 characters); with the ids it tells two
  identical pads apart in the Deck's settings and when a component
  captures one. Without one, the ids name every such device, and a
  component captures the first of them it does not hold already: identical
  devices without serial numbers are interchangeable. Logs say only
  whether a device has a serial number, never the number.
- **Shared state.** `arcen_deck_core::runtime::usb::UsbDevices` is the
  Deck's set (attach, result, give back, route by generation, one device
  failing alone); `SessionCommand::UsbDevice` attaches or gives back during
  a session. `arcen_deck_core::hid_devices::ForwardSession` follows each
  ticked device's answer for the settings rows. The Linux Pier's set is
  `net::usb_devices`, on `usb_bridge::forwarded`.

On every Pier that speaks the records, each attach and detach request, the
session decision and the outcome are Level 2 records (`usb.forward.request`,
`usb.forward.session`, `usb.forward.attached`, `usb.forward.detached`), each
with the device's `handle` ([Monitoring § 8](../operations/monitoring.md#8-usb-forwarding-records)).

## 6. What changes, surface by surface

| Surface | Works today | The minimal change | Does not change |
| --- | --- | --- | --- |
| Shared `usb-bridge` | URB bridge, exporter, USB/IP server, guard, seat rules; admission = pen tablets | **Admission widened** to the admitted-HID policy ([§7](#7-admission)), with the administrator's policy, on by default; the **HID view** for composite devices ([§8](#8-composite-devices-the-hid-view)); the USB/IP **import exchange** ([§5](#5-one-usbip-path-for-the-linux-and-windows-piers)) | `CapturedUsbDevice`, `UsbExporter`'s URB engine, `BridgedDeviceGuard`'s checks, the URB ledger, the pen readers |
| Shared protocol | `usb_hard_v1`, `usb_hard_device`, URB frames `0x40`–`0x42` | **One capability flag**, `usb_hid_forward_v1`, in both hellos. A Deck puts a non-tablet device in `usb_hard_device` only for a Pier that advertised it, beside `tablet_mode_requested = local_termination`: the pen stays on Tablet support while other devices are forwarded; the Pier's answer reuses the Native tablet result path. Several devices at once: `usb_hard_devices_v1` and the per-device records ([§5.1](#51-several-devices-on-one-connection)) | Lanes, priorities, timeouts, the tablet-mode values |
| Shared session | `pier.json` `usb.passthrough` (on unless `"disabled"`) | **the same `usb.passthrough`**: absent = on, for every device the classifier admits and the route publishes; `"disabled"` turns it off with Native tablet ([§7.3](#73-administrator-policy)) | `UsbPassthroughPolicy` |
| Shared deck-core | Settings › Tablet: the tablet mode picker (Tablet support, Native tablet, Mouse only), the component's row, the pen buttons | **Settings › USB forwarding** replaces Settings › Tablet: the component, then a device list with the shared verdict, any number ticked; ticking a tablet is Native tablet. The mode picker goes: Tablet support is always on, its pen buttons move to **Settings › Input › Pen**, and Mouse only is removed (saved Mouse only becomes Tablet support with a one-time notice). A ticked tablet the Pier cannot take, before or after its hello, falls back to Tablet support, not to a mouse ([§6.1](#61-the-decks-device-list)) | Tablet support's pen path, the wire values of the tablet mode, `tablet_mode_requested` still written for older Decks |
| Linux Pier | `vhci-hcd` attach, seat rules (ADR 0021) | **Seat and udev rules** for the admitted classes: the session's seat, nodes owned by the session's user ([§9.1](#91-linux-pier)) | The attach mechanism, the kernel package, the tablet route |
| Windows Pier | Reads the pen, publishes nothing | **A thin adapter**: a loopback USB/IP endpoint on the shared server plus attach and detach through usbip-win2, which the Pier installer installs ([§10](#10-the-windows-pier-adapter)). Offered when a qualified usbip-win2 is present; no Arcen setting is needed, and the administrator can turn it off | Tablets keep today's route (`HostPenBridge`, Windows Ink) |
| macOS Pier | `IOHIDUserDevice`s, `PenAndVendorOnly` | **The publish policy changed** for the admitted classes ([§7.4](#74-the-macos-publish-policy)): only Apple-assigned `0xFF00` collection usages refused, Joystick and Gamepad admitted, Multi-axis refused, a driver check after publishing; the console watch stays. Non-HID interfaces (Xbox GIP and XUSB) are refused here | `hid-injector`, the entitlement, the console watch, the pen route |
| macOS Deck | Root helper captures the whole device | **The helper's admission widened** to the shared policy | `IOUSBHost` capture, the helper boundary |
| Windows Deck | `LocalSystem` component; whole-device WinUSB package per VID/PID | **Admission widened.** The whole device is exported, so no per-interface (`MI_xx`) package is needed | The component, its claim journal and restore |

### 6.1 The Deck's device list

**Settings › USB forwarding** takes Settings › Tablet's place in the
sidebar. It shows the Arcen USB component (one line, at most one action),
then the devices on this computer, each with the shared verdict:

```text
Arcen USB component
Installed and running.

Devices on this Mac
Ticked devices move to the host when you connect, and come back when you disconnect.

  [x] Colour panel           Control panel
  [x] Game pad               Game controller
  [ ] Intuos Pro M           Pen tablet       Your pen works without this. …
  [-] Magic Keyboard         Keyboard         Reaches the host through Input.
  [-] Card reader            Storage          Arcen forwards controllers and tablets, not storage.

During a session, the Devices menu changes them for that session only.
```

These ticks are this Deck's default for any host; Settings can't be opened
during a session. A session starts from them and changes them for itself
in its **Devices** menu (`arcen_deck_core::session_devices`): one box per
device, ticked when it is on the host, moved live with the per-device
records, greyed with a one-line reason, and never written back to Settings.
A resume asks for the session's own ticks.

- **A tablet is a device like the others.** Ticking it is Native tablet
  (`tablet_mode_requested = usb_tablet_bridge`); nothing ticked, or another
  device ticked, is Tablet support. There is no mode picker: Tablet support
  is always on, and **Settings › Input › Pen** carries its pen buttons (they
  apply at once) and a live status line that says when a host takes only a
  mouse, and why. Mouse only is removed; settings that held it use Tablet
  support and the Deck says so once. Saved Native tablet ticks the first pen
  tablet attached. `tablet_mode_requested` is still written, derived, so an
  older Deck reads a sensible mode.
- **A refused tablet falls back to Tablet support.** When the Pier's hello
  shows it cannot take the tablet (no `usb_hard_v1`), or this Deck's
  component did not capture it, the Deck asks for `local_termination`
  instead. A refusal after the hello keeps its wire answer,
  `disabled_mouse_compat`, which every Deck accepts; the tablet is back on
  the Deck, and the Deck's pen uses Tablet support whenever the host takes a
  typed pen (every Pier injects typed pen samples whatever mode it
  answered). The tablet's row says what happened: "Studio refused it:
  {reason}. It's back on this Mac. Your pen works as a pen instead."
- **Another device rides beside Tablet support.** A ticked non-tablet device
  is captured only for a Pier whose hello says `usb_hid_forward_v1` with
  forwarding on, and the pen stays on Tablet support.
- Any number of devices may be ticked, and they go to the host together.
  A Pier without the flag, with forwarding off, or without the bridge is
  named in the session's Devices menu. Keyboards,
  mice, pointers and pens are greyed with "Reaches the host through Input";
  refused classes are greyed with their reason. The Windows Deck shows
  **Prepare this device…** on a tablet whose model needs preparing.

## 7. Admission

### 7.1 The classifier

`classify_pen_tablet` answers "is this a pen tablet". The widened admission
answers "what is this device" from the same parsed facts, in the process that
holds the device (the Deck's helper or component) and again on the Pier:

| Verdict | Recognised by | Route |
| --- | --- | --- |
| `input_path` | A collection or input field on Generic Desktop Keyboard `0x06`, Keypad `0x07`, Mouse `0x02`, Pointer `0x01`, System Control `0x80`, or the Keyboard/Keypad page `0x07` | **Refused**: Arcen's keyboard and pointer, Tablet support |
| `tablet` | `classify_pen_tablet` succeeds | Native tablet, unchanged |
| `hid_device` | Every admitted interface's collections are Joystick `0x04`, Gamepad `0x05`, Multi-axis Controller `0x08` or vendor-defined (`0xFF00`–`0xFFFF`) | **Forwarded**, where the route publishes it |
| `refused` | A digitizer that is not a pen tablet (touch), a Power Device or Battery System page (a UPS can shut a host down), any device with no admitted interface, any permanently prohibited class | **Refused** |

Keyboards, mice and pens are excluded because they are the session's input
authority: keys pass Arcen's keyboard policy, translation and keymap proof,
everything shares one ordered stream that is released on disconnect, and the
lock screen and desk privacy depend on it. A forwarded keyboard would bypass
all of that. A tablet's express-key keyboard stays allowed *inside a tablet*,
as today (`tablet_claim.rs`): the device is a tablet, and the Deck can
already send any keystroke.

These refusals are safety rules, not opt-ins: no setting forwards a
keyboard, a mouse or a pen. A route's publish policy may refuse more: the
Windows route refuses digitizers and pointers (a tablet keeps its Windows
Ink route), and the macOS route refuses Multi-axis Controller
([§7.4](#74-the-macos-publish-policy)).

### 7.2 The checks that stay

- `evaluate_profile` and `is_permanently_prohibited_class` keep refusing
  storage, hubs, smart cards, wireless controllers and the rest.
- `BridgedDeviceGuard` checks the served descriptors against the claims. With
  the HID view, the served view has device class `0x00` and HID interfaces
  only, so its rules hold as written.
- The descriptors are parsed with the existing bounds
  (`MAX_HID_REPORT_DESCRIPTOR_BYTES`, `MAX_TOP_LEVEL_COLLECTIONS`,
  `MAX_CLAIMED_REPORT_DESCRIPTOR_BYTES`).
- After the host has bound its drivers, the Pier checks what they created and
  ends the attachment if a keyboard or pointer appeared. A host driver can bind
  by VID/PID and ignore the descriptor (Linux's `hid-logitech-dj` creates
  keyboards and mice from a receiver's vendor reports,
  [source](https://github.com/torvalds/linux/blob/master/drivers/hid/hid-logitech-dj.c)),
  so the descriptor alone is not the proof. Linux reads the evdev bits of the
  device's nodes; Windows looks for keyboard- or mouse-class child device
  nodes; macOS looks for keyboard or pointer services on what it published.
- On the Linux Pier no input report reaches the host kernel before that
  proof passes. Until then the completion of every interrupt IN transfer
  (the device's input reports) is held, not passed with no data; control
  and enumeration traffic pass, so the drivers bind and the nodes appear.
  When the proof passes the held reports go to the host in order; when it
  fails they are dropped. Every request the host sends is followed to its
  one answer (`arcen_usb_bridge::HostUrbLedger`, the same rules in the Pier's
  gate and in the bridge helper): a second answer to a held report, or an
  answer to a request the host never made or that was answered already,
  stops the device, so no copy of a held report slips past; a request the
  host cancelled may still be answered up to twice, and the helper gives
  neither answer back. A Deck answers a cancel exactly once, so the ledger
  remembers only the latest 128 cancelled requests and forgets the oldest;
  an answer for a forgotten one is refused as unknown, which ends the
  device rather than reaching the host. The proof ends the moment anything disqualifies
  the device, not at its deadline: a keyboard or pointer node, any keyboard
  key (`KEY_*` below `BTN_MISC`) on an event node, a node off the bridge
  rule, or a HID function bound to a driver other than `hid-generic`. After
  it passes, the Pier looks again every second while the device is
  attached, so a driver that binds late or a child keyboard that appears
  later stops it then. A device stopped this way is refused for the rest of
  the connection by its ids (not its serial number, which the Deck names);
  a reconnect tries it again.
- **Only `hid-generic` on Linux.** A vendor HID driver can make keys of a
  device's reports (`hid-logitech-dj`, `hid-asus`, `hid-lenovo`,
  `hid-uclogic`), and in-kernel handlers (the console keyboard, SysRq) and
  root remappers read evdev without regard to udev tags. Forcing
  `hid-generic` per device is not reliable on the kernels Arcen supports:
  the HID bus of a 5.14 Enterprise Linux 9 kernel has no `driver_override`
  (checked on a lab Pier), and `hid-generic` declines a device another
  driver claims unless the system-wide `hid.ignore_special_drivers` is set,
  which would change every HID device on the host. Newer kernels let a
  HID-BPF program set a per-device quirk that keeps every driver but
  `hid-generic` away
  ([HID: bpf: add a new hook to control hid-generic](https://lwn.net/Articles/992575/),
  2024); using it where the kernel has it is the follow-up. Until then the
  proof refuses a device any other HID driver took, whatever that driver
  would have done. On the Linux Pier that refuses, for now:
  - the DualSense (`hid-playstation`) and the DualShock 4 (`hid-sony` on
    kernels before 6.2, `hid-playstation` from 6.2), see
    [§12](#12-game-controllers);
  - older 3Dconnexion mice that carry Logitech ids, such as the
    SpaceNavigator (`046d:c626`) and the SpaceTraveller, which bind
    `hid-lg` (3Dconnexion's own ids, `256f`, bind `hid-generic`);
  - pads and wheels taken by `hid-nintendo` (Switch Pro, Joy-Con),
    `hid-steam` (the Steam Controller) and `hid-lg` (Logitech pads and
    wheels).

  The refusal names the driver (`usb.forward.detached`).

### 7.3 Administrator policy

Forwarding is **on by default**: nothing needs to be installed or set for
it beyond usbip-win2 on a Windows Pier. One key, shared with Native tablet
(#963), lets an administrator turn all USB passthrough off:

```json
{
  "usb": {
    "passthrough": "disabled"
  }
}
```

- `passthrough` absent or `"enabled"`: forwarding is on. The Pier forwards
  every device the classifier calls `hid_device` and its route publishes.
- `"disabled"` turns forwarding and Native tablet off together: the hello
  offers neither, and states the administrator's reason
  (`usb_passthrough_disabled`), which the Deck shows on every device's row.
- Nothing narrows forwarding by device: the classifier is the only filter.
  `input_path` and `refused` verdicts are never forwarded.
- There is no device limit. The cap on devices at once (16) is a generous
  safety bound against resource exhaustion, not a product limit.
- The resolution is shared (`arcen_session::pier_config::UsbConfig::passthrough`,
  `UsbPassthroughPolicy`). The 0.21.7 to 0.24.0 keys `usb.hid_devices` and
  `usb.native_tablet` are still accepted, so an upgraded configuration
  loads: `enabled: false` or `"disabled"` turns passthrough off; an
  `allow`, `deny` or `max_devices` restriction also holds passthrough off
  (the one switch cannot express it, and an upgrade must not widen it)
  until `usb.passthrough = "enabled"` accepts the broader policy; each logs
  a warning naming `usb.passthrough`, which wins when both are written.

### 7.4 The macOS publish policy

An `IOHIDUserDevice` is system-wide, and macOS places no usage-page limit on
it: it checks only the virtual-HID entitlement. The hazard is the drivers
macOS binds to what is published, not a page. The earlier blanket refusal of
page `0xFF00` (`APPLE_EVENT_PAGES`, [ADR 0022](../adr/0022-macos-pier-native-tablet-hid-adapter.md)
§5) was Arcen's own review hardening, not a macOS
limit. For an admitted HID device the macOS route
(`ForwardRoute::MacosHidUserDevice`, whose publish policy is the shared
`HidPublishPolicy::GameAndVendorOnly`):

- refuses only the Apple-assigned `0xFF00` collection usages: `0x04` (an
  ambient-light and colour sensor), `0x16` (the Touch Bar), `0x23` (vendor
  messages), and `0x17` (an NX event, which macOS turns into pointer
  events) inside `0x23`. They are refused as collections of any type, at
  any depth, because Apple's drivers and its vendor-message parser match a
  collection's usage wherever it is. Other vendor data inside an admitted
  collection is allowed;
- admits Joystick (`0x01:0x04`) and Gamepad (`0x01:0x05`) collections with
  any inputs, for the driver check to decide; games read them through the
  GameController framework or `IOHIDManager`. *Measured 2026-11-29 on macOS
  26.7 (the signed Pier, `IOHIDUserDevice`s published with no report sent;
  the runs are recorded in pull request #420):* a DualSense (`054c:0ce6`, Virtual transport) gets
  `IOHIDEventDummyService`, passes the check, and the GameController
  framework lists it as a DualSense with the extended gamepad profile; a
  generic Gamepad (`1209:a2d0`) gets the `AppleUserHIDEventDriver`
  extension (`GameControllerType` 1), not `AppleGCHIDEventDummyService`,
  so the check refuses it, and GameController does not list it. A vendor
  collection (`0xFF00:0x01`) binds nothing and is kept; `0xFF00:0x23` and a
  mouse get `AppleUserHIDEventDriver` and are refused within 0.4 s. Generic
  pads are therefore refused on the macOS Pier for now (fail closed), until
  the typed gamepad path (ADR 0030 decision 3, planned ADR 0031) serves
  them or evidence shows `AppleUserHIDEventDriver` makes no pointer or
  keyboard events from them (ADR 0030 decision 6, amended);
- refuses Multi-axis Controller (`0x01:0x08`), as an application
  collection or inside one, which macOS turns into pointer motion, scroll
  and clicks;
- refuses every other Application **or Physical** collection, at any
  depth, Consumer Control among them: only game controllers and vendor
  collections are published. macOS builds a device's `DeviceUsagePairs`
  from every Application and Physical collection, and an event driver
  matches any one pair, so a pen, pointer, mouse, keyboard, keypad or
  consumer control nested as a Physical collection would bind one, inside a
  game controller too (a joystick whose sticks sit in a Physical Pointer
  collection is refused on this route for that reason). Logical
  collections are not usage pairs;
- refuses Digitizer-page inputs anywhere;
- keeps refusing Apple's other event pages (`0xFF01` vendor keyboard,
  `0xFF02` mouse, `0xFF0C` motion, `0xFF11`/`0xFF12` Touch Bar, `0xFF50`,
  `0xFF60` multitouch, `0x00FF` top case) and Keyboard/Keypad, Consumer,
  Telephony and system-control usages anywhere.

A pen tablet keeps its own route and `PenAndVendorOnly` unchanged, page
`0xFF00` refused included ([ADR 0022](../adr/0022-macos-pier-native-tablet-hid-adapter.md)
§5): its outcome for every tablet descriptor the tests know is recorded
and replayed.

**The adapter check.** After creating a device and before its first
report, the adapter reads which driver bound it, and cancels the device if
an event driver did. Only no driver, or one of Apple's dummy services, may
hold a forwarded device; the decision is shared
(`arcen_usb_bridge::bound_driver_verdict`, `INERT_DRIVER_CLASSES`:
`IOHIDEventDummyService`, `AppleGCHIDEventDummyService`), and anything it
cannot name as inert fails closed. One read is not a verdict: an event
driver's personality may defer its matching (`IOMatchDefer`), so "nothing
bound yet" reads like "nothing bound". The shared `DriverGate` keeps a
device only after inert reads, with the host's matching quiet, spanning
`DRIVER_SETTLE` (1 s); any other driver refuses at once, and no verdict by
`DRIVER_DEADLINE` (5 s) refuses too. A read that could not list every
driver (`DriverRead::complete` false: the registry enumeration failed, was
still invalidated after three fresh walks, ran past its bound, or the device
was not found) never reads
as "no driver": it restarts the settle, and refuses a kept device at once.
Until it keeps the device it holds
every input report (at most `MAX_HELD_REPORTS`, the same rule as the
Linux `InputGate`), and the adapter keeps reading while the device exists.

On the macOS Pier the `hid-injector --bridged-usb --forwarded` child owns
the gates: it reads each published interface every 250 ms
(`IOServiceWaitQuiet` with a short bound says whether macOS is still
matching; the drivers are the classes under the device's `IOHIDInterface`
nubs, a driver extension's `IOUserClass` first, and anything else under the
device but a user client counts as a driver). It finds each device by its
`LocationID` and its serial number, which carries a random 64-bit nonce
of the child's: a location id alone repeats across attachments and
children, and a read that finds no such device, or several, is not
settled, so the gate refuses at its deadline. It then answers `Ready` only when
every gate keeps its device, and otherwise cancels the devices and answers
`Refused`. The session starts the device's interrupt transfers, the only
transfers that carry input, after `Ready` (the shared `ForwardedHidSession`
enforces that order), and every report still passes its gate. While the
devices exist the child reads again every second; a refusal closes the
gate, so no further report reaches the device, and the session ends the
child. A refused device is remembered for the connection by its ids, as on
Linux. A completion that arrives after its device went (a cancel's answer,
an interrupt transfer in flight) never reaches the tablet's bridge: the
device's ending log takes it, or it is dropped. This is the macOS form of the post-bind
check ([§7.2](#72-the-checks-that-stay)).

**Phase 0 checks on a macOS lab Pier:** which driver bound each published
device (`ioreg`), an event tap that shows no keyboard or pointer events
while the device reports, GameController discovery of a DualSense published
on the Virtual transport, and its rumble.

## 8. Composite devices: the HID view

Over USB/IP the host sees the whole device: for the panel, its vendor and DFU
interfaces too. **Decided: hide them.** The exporter presents a *HID view*: a
rewritten device descriptor and configuration descriptor that contain only
the admitted interfaces.

The rewrite, in shared code beside `UsbExporter`:

1. Keep the configuration header, the admitted interfaces, their HID class
   descriptors and endpoints, in order.
2. Drop every other interface, its alternate settings, class-specific
   descriptors and endpoints, and every interface association whose function
   lies wholly among dropped interfaces.
3. Recompute `wTotalLength` and `bNumInterfaces`.
4. When no association remains, set the device descriptor's class, subclass
   and protocol to `00/00/00` (the panel's `EF/02/01` exists only to announce
   associations). The guard then sees class `0x00`, as today.
5. Answer `GET_DESCRIPTOR(Device)` and `GET_DESCRIPTOR(Configuration)`
   (and other-speed configuration) from the view, as `control_dispatch`
   already answers some standard requests locally.
6. Stall, locally, every request whose recipient is a hidden interface or one
   of its endpoints. The device never sees one.

**Interface numbers.** Two ways, chosen by Phase 0:

- **Keep the original numbers** (the panel's HID interface stays `2`). No
  request needs translating, and a host application that looks for `MI_02`
  on Windows still finds it. The numbering then has gaps, which the USB
  specification does not expect; whether Linux and Windows accept it is the
  Phase 0 question. Linux reports gaps as a notice when it parses a
  configuration.
- **Renumber from 0**, and translate the interface field (`wIndex` low byte)
  of every interface-recipient request and of `SET_INTERFACE` in the
  exporter. The numbering is clean, but `MI_xx` changes.

The recommendation is to keep the numbers if both hosts accept them.

**Where it runs.** The Deck's exporter serves the view
(`UsbExporter::forwarded`): it answers the device and configuration
descriptors from the view, stalls every request to a hidden interface or
its endpoints, and offers the Pier the view's device class and the kept
interfaces' report descriptors. A Pier does no rewrite. Interface numbers
are kept. Lab builds emulate three such devices through the same path
(`EmulatedHidDevice`: a HID game pad, a game pad with DualSense ids and its
own report layout, and the colour panel's composite device, whose vendor and
DFU interfaces the view hides).

The view also hides any interface with isochronous endpoints (a DualSense's
audio), which the USB/IP codec refuses anyway
(`UsbipError::Isochronous`).

**What the host may still do.** A forwarded device gives the Pier the same
access a local HID host has to its shown HID interfaces, including feature
and output reports and, for an all-HID device, vendor control requests.
Forward only devices you would plug into that machine. On every forwarded
device, rewritten or not, the view stalls the MS OS 1.0 string `0xEE`, a
class request to an interface that is not a HID class request in its own
direction (`GET_REPORT`, `GET_IDLE`, `GET_PROTOCOL` as `0xA1`; `SET_REPORT`,
`SET_IDLE`, `SET_PROTOCOL` as `0x21`), so a DFU `DNLOAD` never reaches a kept
interface, and it never shows a firmware-update (DFU, `FE/01`) interface.

## 9. Isolation and lifecycle

### 9.1 Linux Pier

Native tablet's rules apply ([ADR 0021](../adr/0021-bridged-usb-devices-on-their-own-seat.md)):
a volatile per-port rule before connect, `uaccess` stripped, the
`arcen_bridge` Xorg tag that every X server ignores, and `LIBINPUT_IGNORE_DEVICE`.
One thing differs. A tablet's nodes are opened by its desktop's X server or
compositor; a panel's or a pad's are opened by applications running as the
user (Resolve reads `hidraw`, a game reads `event` and `hidraw`). So
`bridge_seat`'s rule for an admitted HID device also sets the owner of its
`hidraw`, `event` and `js` nodes to the session's user, mode `0600`, and the
desktop's own class does not re-admit it. The device's own USB node
(`/dev/bus/usb/<bus>/<device>`) gets the same owner and mode: whoever opens
it can claim an interface through usbfs, and a distribution's or a
vendor's rule may open a vendor ID to everyone (`MODE="0666"`), while the
remote user chooses the vendor ID.

The forwarded rule assigns one tag of its own (`TAG="arcen_forwarded"`)
rather than removing `uaccess`, `seat` and `power-switch` one by one:
`70-uaccess.rules` tags a joystick (`ID_INPUT_JOYSTICK`), an A/V production
controller, a 3D mouse's `hidraw` and more with `uaccess`, `71-seat.rules`
adds `seat`, and since systemd 247 a `TAG-=` removes only the current tag
while the sticky one stays and `73-seat-late.rules` still grants the
console user an ACL. A tag assignment clears both sets on systemd 239 to
256. The proof covers the USB node as well as the HID nodes, and waits for
it. For every node it requires the rule's tag, no `uaccess`, `seat` or
`power-switch` tag, the session user as the owner with mode `0600`, and no
ACL that names a user or group.

| Session (`HardUsbSessionSeat`) | Admitted HID device |
| --- | --- |
| `ArcenSeat` (native Wayland on its own seat) | Admitted: nodes on its seat, owned by its user |
| `X11Desktop` (dedicated Xorg) | Admitted: `seat0`, ignored by every X server, owned by its user. Native tablet's parking (ADR 0021 decision 3) does not apply: no X server must hold the device when it starts |
| `JoinedConsole` | **Admitted now**, with Level 2 logs for every decision. Nodes owned by the session's user, `LIBINPUT_IGNORE_DEVICE` and the Xorg tag set as for the other sessions; the existing guards stay, among them the X11 `seat0` keyboard guard, and the post-bind check ends the attachment if a keyboard or pointer appears |
| `Seatless`, `ConsoleSeat` | Refused, as today |

### 9.2 Windows Pier

A usbip-win2 device is machine-wide. The Pier attaches it only while the
Arcen session is the interactive console session, and detaches it on lock,
disconnect, console switch, sign-out, policy reload and Pier stop, as Native
tablet's rules require.

### 9.3 macOS Pier

`IOHIDUserDevice` is system-wide, so the existing console watch (ADR 0022 §6)
stays: the device owner is killed the moment the console leaves the account.
What it publishes follows [§7.4](#74-the-macos-publish-policy), including the
driver check after publishing.

### 9.4 Everywhere

The device belongs to one attachment and leaves with it. Native tablet's
release rules apply unchanged: the Deck gives the device back to its own
operating system when the attachment ends.

## 10. The Windows Pier adapter

1. **Detect.** usbip-win2 is installed (its UDE device `ROOT\USBIP_WIN2\UDE`
   present, `usbip.exe` in its install directory) and its version is one
   Arcen qualified. Otherwise the hello carries no `usb_hid_forward_v1`, and
   the Deck's row names the reason. No Arcen setting is needed; usbip-win2
   is the route's one prerequisite, because Windows has no USB/IP client of
   its own.
2. **Admit.** The session owns the console; `usb.passthrough` does not
   turn forwarding off; the classifier, the route's policy (no
   digitizer or pointer) and the guard pass.
3. **Open the endpoint.** A TCP listener on `127.0.0.1` for this attachment
   only:
   - a random port where `usbip.exe` accepts one, else USB/IP's port 3240,
     open only for the attach;
   - one connection;
   - a random bus ID per attachment;
   - a refusal of any import that names another bus ID.

   After the import the listener closes. The peer connection is made by the
   UDE driver from the kernel, so the Pier checks that its owner is the
   system process.
4. **Attach.** Spawn `usbip.exe attach -r 127.0.0.1 -b <bus id>` (and the
   port, if supported). Spawning keeps `libusbip` out of the Pier's link, so
   no third-party code is linked.
5. **Serve.** The shared `UsbipServerState` carries `CMD_SUBMIT` and
   `CMD_UNLINK` to the bridge, as the Linux Pier does.
6. **Prove.** No keyboard or mouse class device appeared under the attached
   device ([§7.2](#72-the-checks-that-stay)).
7. **Detach.** `usbip.exe detach -p <port>`, then close the connection;
   verify the device and port are gone. Never persistent ([§11](#11-what-to-learn-from-usbip-win2)).

Tablets do not take this route: a pen tablet keeps today's host-decoded route
(`HidPublishPolicy::Nothing`, Windows Ink).

**As built (2026-11-29).** The session agent runs the endpoint, the import,
the URB phase (`arcen_usb_bridge::UsbipUrbBridge`), the input gate and the
node proof (`windows_usbip::prove_nodes`, read through the configuration
manager every 250 ms until proved, then every second). Before any attach it
runs the shared admission with `ForwardRoute::WindowsUsbip` and
`windows_usbip::check_before_attach`. usbip-win2's controller is
administrators-only (the installer sets its security descriptor), so the
LocalSystem service runs every `usbip.exe` command for the agent. The agent
runs as the user, so the service does not trust it:

- **Before each attach** it checks:
  - that the endpoint is the only listener on its port, on loopback, and
    belongs to the agent's own process (the agent binds it with
    `SO_EXCLUSIVEADDRUSE`);
  - that the attachment's session is on the console and unlocked;
  - that the controller's *live* DACL (read from its device object, not the
    stored property) grants only SYSTEM and Administrators;
  - the lease count, taken under one lock.
- **While attached,** every 250 ms it re-checks the console and lock, and
  runs the shared `windows_usbip::refuse_nodes` on the device's nodes. Nodes
  that cannot be read, or more than `MAX_PNP_NODES` of them, are refused too.
  A refusal detaches every device of the attachment at once and ends
  forwarding for it.
- **Hub ports** come only from `usbip.exe`.
- **Leases.**
  - **Journal.** It journals each lease in an administrators-only file
    before the attach runs. If the lease cannot be journalled, the attach is
    refused.
  - **When the attachment ends,** whatever ended it, the service waits for
    the commands still running. It then detaches every device and always
    stops the driver's reconnects (`attach -x`).
  - **A device that will not go** stays in the journal, and the service
    retries it every ten seconds.
  - **At stop,** the service releases every attachment's devices within
    their own budget, before sessions are cancelled.
  - **At start,** before any Deck is served, it releases every journalled
    lease and removes only those it released. It then detaches any loopback
    import an earlier run left. Once the controller's live DACL is confirmed
    administrators-only, it purges stored persistent attaches.

The agent is created at **High integrity**, so the user's own processes,
which run at Medium, cannot write into it or its threads from creation on,
or hook it (UIPI). An administrator's elevated agent was already High. It
is also created:

- with the extension-point mitigation policy, so no global hook DLL,
  AppInit DLL or legacy IME loads into it;
- with process and thread descriptors that leave its own user only
  terminate, query, read-control and synchronize.

The agent's environment is the user's (`HKCU\Environment` included), so
nothing it runs or loads is located through an environment variable. Machine
folders come from the kernel and HKLM (`system_paths`); the usbip-win2
client is run only after its signature checks. At start, the agent also
clears the inherit flag on every handle the service passed in.

So code the user runs cannot inject into the agent or take its service
pipe. Checked on a
Windows lab Pier: the import connection belongs to the System process
(PID 4), the hub port `usbip attach` prints is the device's
`DEVPKEY_Device_Address` (location `Port_#0001.Hub_#0009`), a game pad
proves in about 0.35 s with its first input reports held until then, and
`usbip port` lists nothing after the give-back.

## 11. What to learn from usbip-win2

Read and cited, never copied.

- **`usbip2_filter`.** Its readme says UDE "doesn't propagate correctly
  `SELECT_CONFIGURATION`/`SELECT_INTERFACE`". The filter turns each into a
  control transfer so the UDE driver, and so the server, receives it
  ([`drivers/ude_filter/readme.txt`](https://github.com/vadimgrn/usbip-win2/blob/master/drivers/ude_filter/readme.txt)).
  **Lesson:** the shared server and `control_dispatch` must answer
  `SET_CONFIGURATION` and `SET_INTERFACE` arriving this way exactly as they
  do from `vhci-hcd`. An interop test records usbip-win2's enumeration
  sequence against the shared server. The same readme notes that installing
  the filter restarts every USB 3 hub once. The Pier installer installs the
  pinned release (amended 2026-11-29) and says so; an administrator who
  needs a maintenance window for that runs it in one, or passes
  `--without-usbip-win2`.
- **Its receive modes.** "Zero Copy" (the default: a receive thread per
  virtual device, data straight into the URB buffer) and "Low Latency" (WSK
  event callbacks, a ring buffer, no receive thread)
  ([README](https://github.com/vadimgrn/usbip-win2/blob/master/README.md)).
  **Lesson:** Phase 0 measures both with interrupt traffic from a pad and the
  panel, and the guide recommends one.
- **Interop and test practice.** Compatibility with Linux USB/IP servers for
  kernels 4.19 to 7.0, Driver Verifier (`verifier /driver usbip2_filter.sys
  usbip2_ude.sys` with its rule list), Static Driver Verifier and WHLK.
  **Lesson:** the shared server's interop suite runs against both
  `vhci-hcd` and the qualified usbip-win2 release. Qualification runs on a
  Windows lab Pier with Driver Verifier enabled for those two drivers.
- **Attach lifecycle.** `usbip.exe attach -r <host> -b <busid>`,
  `usbip.exe detach -p <port>` or `-all`. The driver also supports a
  *persistent* attach that re-attaches after a reboot or a lost connection
  (`drivers/ude/persistent.cpp`). **Lesson:** Arcen never uses persistent
  attach and checks after each detach that none names its endpoint, so a
  device is never plugged in outside a session.

## 12. Game controllers

Game controllers take two routes.

**A typed gamepad path, for every pad (ADR 0031, planned).** Established
game-streaming software never forwards a controller's USB: the client reads
the pad and sends typed state (buttons, axes, triggers, motion, touchpad,
battery), the host creates a virtual pad, and rumble and LEDs travel back.
Arcen takes the same route, beside Tablet support. The state model and the
wire records are shared; each Pier adapter is thin:

| Pier | Virtual pad |
| --- | --- |
| Linux | `uinput`, or `uhid` where the pad's own host driver should bind |
| macOS | `IOHIDUserDevice`, with the virtual-HID entitlement the Pier already holds |
| Windows | First a spike of `InputInjector.InitializeGamepadInjection`; the fallback is an Arcen-signed UMDF/VHF HID driver ([§13](#13-signing-packaging-and-licences)) |

It is specified in ADR 0031 (planned), not here, and it is the route for
Xbox pads.

**USB forwarding, for HID pads, where the route allows.** Xbox One/Series
pads speak GIP (`FF/47/D0`) and Xbox 360 pads XUSB (`FF/5D/01`). Those are
vendor classes, not HID, so the HID forward cannot carry them, and the
classifier refuses them as it refuses every non-HID class. A HID pad such as
the DualSense may still be forwarded:

| Pad | Linux Pier | Windows Pier | macOS Pier |
| --- | --- | --- | --- |
| DualSense, DS4 | Not yet: `hid-playstation` binds the DualSense, and the DS4 too from kernel 6.2 (`hid-sony` before), and the Linux Pier forwards only to `hid-generic` ([§7.2](#72-the-checks-that-stay)). A per-device route to `hid-generic`, or a reviewed list of vendor drivers that make no keys, is the follow-up | HID pad: DirectInput, Raw Input, Windows.Gaming.Input; XInput through Steam Input, as when plugged in | Published under [§7.4](#74-the-macos-publish-policy): its Gamepad collection is admitted with its vendor data. Its audio does not reach the host |
| Xbox One/Series, Xbox 360 | Not forwarded: the typed gamepad path | Not forwarded: the typed gamepad path | Not forwarded: the typed gamepad path |
| Generic HID pad | `hid-generic`, evdev | Generic HID game controller | Published |

Were a pad's node a pointer (the DualSense touchpad under
`hid-playstation`), the Linux Pier would refuse the device: the node proof
admits no pointer.

**A whole-device route on macOS.** `IOUSBHostControllerInterface` (public
since macOS 10.15) lets a process present a virtual USB host controller. A
device forwarded through it would reach the host whole, so it would carry
GIP and the DualSense's audio. It needs the managed entitlement
`com.apple.developer.usb.host-controller-interface`, which Apple grants on
request; the owner is to request it. Until it is granted, the macOS Pier
publishes HID interfaces with `IOHIDUserDevice`.

## 13. Signing, packaging and licences

| Product | Driver or entitlement | Signing | Packaging |
| --- | --- | --- | --- |
| Linux Pier | In-tree `vhci-hcd` (ADR 0020) | unchanged | unchanged |
| Windows Pier | usbip-win2, **installed by the Pier installer** (on by default, `--without-usbip-win2` leaves it out) | Upstream's (WHLK or attestation, through OSSign) | The unmodified upstream installer, embedded; version and SHA-256 pinned in `packaging/windows/usbip-win2/pin.toml`, signature checked at build and install; detected and qualified at run time |
| macOS Pier | `com.apple.developer.hid.virtual.device`, held; `com.apple.developer.usb.host-controller-interface` to be requested for a whole-device route ([§12](#12-game-controllers)) | unchanged | unchanged |
| macOS Deck | Root helper (ADR 0011) | unchanged | unchanged |
| Windows Deck | WinUSB, in-box | unchanged (per-install catalog key) | unchanged |

For forwarding, Arcen builds, ships and signs no driver. The typed gamepad
path's Windows fallback, a UMDF/VHF HID driver, would be Arcen's first. If
Arcen ever signs one of its own
through OSSign: OSSign asks for "an absolute minimum of 6 months of
activity" on the account, organization and project, and considers commercial
projects with an open-source licence under further requirements
([OSSign](https://ossign.org/)). Arcen's public repository dates from
2026-08-27.

Licences, from each project's repository metadata (2026-11-28); legal
conclusions are Release/Security's:

| Project | Licence | Use |
| --- | --- | --- |
| usbip-win2 | BSD-2-Clause | Redistributed unmodified inside the Pier installer (notice in `legal/THIRD_PARTY_NOTICES.md`); `usbip.exe` spawned, nothing linked |

No new Rust dependency; `deny.toml` is unchanged.

## 14. Relation to other records

- **[ADR 0018](../adr/0018-unified-typed-devices.md) (typed devices,
  proposed):** superseded *as the default* for the classes admitted here
  (control surfaces, HID game controllers, multi-axis, vendor), because only
  the real device keeps the identity Resolve needs. Game controllers also
  get a typed path, ADR 0031 (planned), which takes ADR 0018's typed
  approach for pads. It stays a possible later WAN option, where coalescable
  typed records beat a round trip per report.
- **[ADR 0017](../adr/0017-forward-only-pen-input.md):** its 2026-11-14
  proposed amendment (an operator-installed usbip-win2 on the shared USB/IP
  codec) is the Windows route here, for admitted HID devices. Pens are
  unchanged.
- **[ADR 0012](../adr/0012-hard-usb-on-windows-hosts.md):** stays not taken.
  Its scope rule (control and interrupt only, no isochronous) holds here.
- **ADRs 0019 to 0023:** the capture, exporter, `vhci-hcd`, seat and macOS
  publication designs are reused as they are, with the widened admission.
- **The quarantined raw-HID relay** (`raw_hid.rs`, frames `0x30`–`0x32`,
  `experimental_raw_hid`) is retired once Phase 1 ships: whole-device
  capture replaces it.

## 15. Phases

Lab hardware: a **Micro Color Panel**, a **DualSense**, an **Xbox Wireless
Controller**, a **generic HID pad** and a **SpaceMouse**, with Resolve on
each Pier OS and Steam on the Linux and Windows Piers.

| Phase | Work | Gate |
| --- | --- | --- |
| **0. Facts** (no product code) | The panel over today's bridge to a Linux lab Pier, with a local admission override; usbip-win2 on a Windows lab Pier attached to a reference USB/IP server, then to Arcen's shared server; a DualSense on both; the panel and a DualSense through `IOHIDUserDevice` on a macOS lab Pier, with the §7.4 checks (which driver bound, an event tap, GameController discovery of a Virtual-transport DualSense, rumble); the composite questions (hidden interfaces, keep or renumber); usbip-win2's receive modes; report rate against LAN round trip | A written answer to each, with the panel's report descriptor |
| **1. Shared admission, capability, Deck list, Linux seat rules** | §7, §8, the flag, the device list, §9.1, on by default, several devices at once, the joined console | Resolve driven by the panel on the Linux Pier; a DualSense with rumble beside the panel; a keyboard, a mouse and a pen refused; a vendor-only descriptor with a receiver's identity ends at the post-bind check; Level 2 logs for every joined-console decision |
| **2. Windows Pier usbip-win2 adapter** | §5 import exchange, §10 | Resolve on the Windows Pier; a DualSense with rumble; lock and disconnect detach; no persistent entry; Driver Verifier clean |
| **3. macOS Pier publish policy; Deck admission** | §7.4 for the macOS Pier, the macOS helper and the Windows component | The panel and a pad from both Decks; Resolve on the macOS Pier, or the reason; a device an event driver bound is cancelled before its first report |
| **4. Release** | Release/Security review (usbip-win2, the loopback endpoint, the admission, on by default), lab qualification, docs | Release |

The typed gamepad path, Xbox pads included, has its own phases in ADR 0031
(planned).

## 16. Risks

| Risk | Mitigation |
| --- | --- |
| **Machine-wide devices on Windows** reach every session | Console session only; detach on lock, disconnect, switch and stop; checked in Phase 2 |
| **The loopback endpoint** is reachable by any local process | `127.0.0.1`, one connection, a random bus ID, open only while attaching, the system process as peer, closed after import |
| **usbip-win2 is a third-party kernel driver** on the host | Operator-installed and version-qualified; Release/Security review; nothing linked; installs restart USB 3 hubs, so they happen in a maintenance window |
| **The `IOHIDUserDevice` transport is "Virtual"** on macOS (ADR 0022 §4, §13), so Resolve may not accept the panel there | Phase 0 test on a macOS lab Pier; if refused, the macOS Pier offers no panel and says so |
| **Apple's own `0xFF00` usages** become events on macOS (vendor messages and NX events, the Touch Bar, the ambient-light sensor) | The macOS route refuses exactly those collection usages ([§7.4](#74-the-macos-publish-policy)); the driver check after publishing cancels a device an event driver bound; Phase 0 confirms with an event tap |
| **A hidden interface is needed** (the panel's vendor interface) | Phase 0; showing one is an explicit decision |
| **Interface-number gaps** rejected by a host | Phase 0 chooses keep or renumber (§8) |
| **A host driver turns an admitted device into a keyboard** | The post-bind check (§7.2) |
| **A remote peer's descriptors reach the host kernel** | As today for tablets: authenticated attachment, the classifier, the guard, the administrator's policy |
| **On by default:** a paired Deck's user can present admitted HID devices to the host without an administrator's opt-in | Accepted by the owner: it is the same user, on a LAN, in an authenticated session. The classifier keeps keyboards, mice, pens and every non-HID class off this path, the post-bind check stays, and an administrator can turn forwarding off or deny devices |
| **The Linux joined console:** a display server could open a forwarded device's nodes | `LIBINPUT_IGNORE_DEVICE`, the Xorg tag, the X11 `seat0` keyboard guard and the post-bind check; Level 2 logs for every decision |
| **Several devices at once** take longer to start than one, and a delay looks like a fault | Each row says when its device is starting; any cap on devices at once is a generous safety bound, not a limit |

## 17. Decisions

**Decided (2026-11-28):**

1. Native tablet grows into HID device forwarding. Tablet support's pen
   path is untouched.
2. Change as little as possible; everything in §6's "does not change" column
   stays.
3. LAN only; no report streaming and no latency rework.
4. One USB/IP path for the Linux and Windows Piers; on Windows through an
   usbip-win2 (installed by the Pier installer). The macOS Pier keeps `IOHIDUserDevice`.
5. Composite devices: hide non-HID interfaces (the panel's DFU and vendor
   interfaces) with the HID view.
6. On by default on the Pier; an administrator can turn it off or deny
   devices.
7. Learn from usbip-win2; never copy from it.

**Decided for the Deck's settings (2026-11-28):**

- **D1:** ADR 0030 §6 and §6.1 change so that Tablet support's settings may
  change (decision 1 says so).
- **D2:** Mouse only is removed now, with no Advanced box to send the pen as
  a mouse. Settings that held it use Tablet support and say so once. Tablet
  support is always on; the mode picker goes.
- **D4:** a forwarded tablet the Pier refuses falls back to Tablet support,
  not to a plain mouse.
- **D5:** other devices (a panel, a game pad) may be forwarded while the pen
  stays on Tablet support.
- **Name:** the new settings page is **USB forwarding**; it replaces Tablet.

**Decided at approval (2026-11-28).** ADR 0030 is accepted subject to these
changes:

- **On by default.** Forwarding needs nothing set up on the Pier. Unless
  `usb.passthrough` is `"disabled"`, a Pier forwards every device the
  classifier admits and its route publishes.
  The classifier's refusals are safety rules, not opt-ins. A Windows Pier
  still needs usbip-win2 ([§10](#10-the-windows-pier-adapter)).
- **No device limit.** Several devices at once is the product; any cap is a
  generous safety bound. It is being implemented.
- **The Linux joined console is admitted now**, with Level 2 logs for every
  decision and the existing guards, among them the X11 `seat0` keyboard
  guard.
- **Game controllers get a typed gamepad path** (ADR 0031, planned); Xbox
  pads are not forwarded. HID pads such as the DualSense may still be
  forwarded where the route allows ([§12](#12-game-controllers)). This
  replaces the proposed Xbox interface exception.
- **The macOS vendor-page rule is narrowed** to Apple-assigned `0xFF00`
  collection usages, Joystick and Gamepad admitted, Multi-axis refused, and
  a driver check after publishing ([§7.4](#74-the-macos-publish-policy)).

**Still open:**

1. **Interface numbers:** keep or renumber, after Phase 0.
2. **The Windows gamepad spike:** whether
   `InputInjector.InitializeGamepadInjection` is enough, or the UMDF/VHF
   fallback is needed (ADR 0031, planned).
3. **The macOS host-controller entitlement:** the owner's request for
   `com.apple.developer.usb.host-controller-interface` ([§12](#12-game-controllers)).
4. **The macOS Phase 0 checks** of [§7.4](#74-the-macos-publish-policy).
5. **Lab hardware:** a Micro Color Panel, a DualSense, an Xbox pad, a generic
   HID pad and a SpaceMouse.

## 18. Proposed platform-difference rows

Proposed text, not yet in `scripts/ci/platform-differences.toml`; added with
the first product code.

```toml
[[difference]]
id = "PD-0xx"
area = "HID device forwarding route"
products = ["hosts/linux", "hosts/windows", "hosts/macos"]
difference = "How a Pier brings a forwarded HID device into the desktop. Linux and Windows play the real device with the shared USB/IP server (arcen_usb_bridge::usbip): Linux to the in-tree vhci-hcd, Windows to usbip-win2 (installed by the Pier installer) over a loopback endpoint, console session only. macOS publishes its HID interfaces with IOHIDUserDevice under its publish policy and refuses non-HID interfaces."
earned_by = "Linux has an in-tree USB/IP client (vhci-hcd); Windows has none in the box, and usbip-win2 is a signed UDE USB/IP client; macOS's virtual host controller (IOUSBHostControllerInterface) needs a managed entitlement Arcen has not been granted, so the macOS Pier publishes HID interfaces with IOHIDUserDevice, which is system-wide."
decision = "docs/adr/0030-generic-device-passthrough.md"

[[capability]]
id = "hid_device_forward"
description = "HID device forwarding over the USB bridge"
proof = 'usb_hid_forward_v1'
status = { "hosts/linux" = "present", "hosts/windows" = "present", "hosts/macos" = "present" }
```

## 19. References

Retrieved 2026-11-27 and 2026-11-28.

- usbip-win2 v0.9.8.1 (2026-09-27, BSD-2-Clause):
  <https://github.com/vadimgrn/usbip-win2>; `usbip2_filter`:
  <https://github.com/vadimgrn/usbip-win2/blob/master/drivers/ude_filter/readme.txt>
- OSSign: <https://ossign.org/>
- USB/IP protocol: <https://docs.kernel.org/usb/usbip_protocol.html>
- XInput and DirectInput:
  <https://learn.microsoft.com/en-us/windows/win32/xinput/xinput-and-directinput>
- Linux drivers `xpad`, `hid-logitech-dj`, `hid-playstation`:
  <https://github.com/torvalds/linux/tree/master/drivers>
- SDL HIDAPI joystick drivers:
  <https://github.com/libsdl-org/SDL/tree/main/src/joystick/hidapi>
- Micro Color Panel manual:
  <https://documents.blackmagicdesign.com/in/InstallationGuides/DaVinciMicroColorPanelManual.pdf>
- Panel capture: <https://github.com/ra100/micro-color-panel-controller>,
  `data/davinci_interaction_capture.pcapng` at `c32c8b77e801`
- Speed Editor: <https://github.com/smunaut/blackmagic-misc>;
  <https://github.com/rudahssilva/speed-editor-davinci-resolve-linux-bluetooth>
