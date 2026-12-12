# ADR 0030: Native tablet grows into HID device forwarding

**Status:** Accepted 2026-11-28, approved by the owner subject to these
changes: forwarding is on by default, there is no device limit, the Linux
joined console is admitted, game controllers get a typed path (decision 3),
and the macOS vendor-page rule is narrowed (decision 6). Proposed
2026-11-27, revised 2026-11-28. The shared admission, on by default and
several devices at once (each with its own lifecycle, design §5.1) are
implemented, with the Linux Pier forwarding and the Windows Pier
forwarding through usbip-win2; the macOS Pier and both Decks' USB
components are the remaining work. The design is
[`device-passthrough.md`](../architecture/device-passthrough.md).

**Amended 2026-12-11 (decision 7, #963):** the maintainers decided that one
Pier setting, `usb.passthrough` (on by default on every Pier), turns all USB
passthrough off when `"disabled"`: Native tablet and every forwarded
device. `usb.hid_devices` and its `allow`, `deny` and `max_devices` are
retired: the key is still accepted so an upgraded configuration loads
(`enabled: false` turns passthrough off; an `allow`, `deny` or
`max_devices` restriction, which the one switch cannot express, also holds
passthrough off until the administrator writes `usb.passthrough =
"enabled"`, so an upgrade never forwards a device the old policy refused;
each with a warning), and the shared classifier is the only filter on what can be
forwarded. The bound on devices at once stays 16 (`MAX_HID_FORWARD_DEVICES`).

**Amended 2026-11-29 (decision 5):** the Windows Pier installer installs
usbip-win2 itself, on by default, so a Windows Pier needs nothing else
installed for forwarding: the unmodified upstream release, pinned by
version and SHA-256 (`packaging/windows/usbip-win2/pin.toml`), with its
signature checked. `--without-usbip-win2` leaves it out. Uninstalling the
Pier removes usbip-win2 only when the Pier installed it. Release/Security
reviews the redistribution, the upper filter on every USB 3 root hub, and
upstream's statement that any local user may attach devices.

> Touches shared admission (who may reach a host kernel through the bridge),
> one wire capability, Pier policy in `pier.json`, and a third-party kernel
> driver the Windows Pier installer installs (amended 2026-11-29). Needs Shared/Architecture and
> Release/Security review.

## Context

A colourist asked to use a DaVinci Resolve Micro Color Panel with Resolve on
a remote workstation; it works through another remote-desktop product's USB
redirection. Game controllers and other unusual controllers raise the same
question. Arcen should support them without an integration per device.

Arcen has two input paths. **Tablet support** takes pen, pointer and keyboard
from the Deck's operating system and injects them through the host's own
paths. **Native tablet** bridges the real USB device: the Deck captures it
whole (`CapturedUsbDevice`: the macOS root helper with `IOUSBHost`, ADR 0011
and 0019; the Windows `LocalSystem` component with WinUSB, ADR 0024), the
shared `UsbExporter` serves URBs, and the Pier presents it. The Linux Pier
plays it to the in-tree `vhci-hcd` with the shared USB/IP server (ADR 0020,
0021). The macOS Pier publishes `IOHIDUserDevice`s (ADR 0022). The Windows
Pier reads the pen itself (ADR 0023). The whole bridge is admitted only for
pen tablets (`authorize_hard_usb_tablet`, `classify_pen_tablet`).

Facts gathered (detail and sources in the design, §4 and §5):

- The panel (`1edb:da0f`) is composite: a vendor interface without
  endpoints, a DFU interface and one HID interface. In a published capture of
  it in use, every request and report went to the HID interface.
- Xbox pads are not HID over USB (GIP, XUSB), and XInput sees only XUSB
  devices. Typed devices ([ADR 0018](0018-unified-typed-devices.md)) cannot
  give the panel its identity.
- Established game-streaming software never forwards a controller's USB.
  The client reads the pad and sends typed state (buttons, axes, triggers,
  motion, touchpad, battery), the host creates a virtual pad, and rumble and
  LEDs travel back.
- macOS places no usage-page limit on `IOHIDUserDevice`; it checks only the
  entitlement. Arcen's blanket refusal of page `0xFF00` was its own review
  hardening, not a macOS limit.
- usbip-win2 is a signed UDE USB/IP client for Windows (protocol 1.1.1,
  Linux-compatible, drivers signed through OSSign, BSD-2-Clause). With it, a
  Windows Pier can play a bridged device exactly as the Linux Pier plays it to
  `vhci-hcd`, with the same shared server.

## Decision

1. **Native tablet grows into HID device forwarding. Tablet support's pen
   path is untouched.** The USB bridge carries any *admitted HID device* as well as a
   pen tablet. Tablet support's pen path and its five surfaces do not
   change; its settings do: it is always on, its pen buttons move to
   Settings › Input › Pen, Mouse only goes, and Settings › USB forwarding
   replaces Settings › Tablet (design §6, §6.1).
2. **Admission widens from pen tablets to an admitted-HID policy.** A shared
   classifier sorts a device as `input_path` (keyboard, keypad, mouse,
   pointer, system control: refused, they are Arcen's own input), `tablet`
   (Native tablet, unchanged), `hid_device` (joystick, gamepad, multi-axis or
   vendor-defined collections: forwarded) or `refused` (touch digitizers,
   power devices, every non-HID class). It runs where the device is held and
   again on the Pier. These refusals are safety rules, not opt-ins:
   keyboards and mice stay on Arcen's own input and Tablet support, and the
   Windows route also refuses digitizers and pointers. `evaluate_profile`,
   the prohibited classes and `BridgedDeviceGuard` stay. After the host
   binds its drivers, the Pier checks that no keyboard or pointer appeared.
3. **Game controllers get a typed gamepad path; Xbox pads are not
   forwarded.** Xbox One/Series pads speak GIP (`FF/47/D0`) and Xbox 360
   pads XUSB (`FF/5D/01`), not HID, so the HID forward cannot carry them.
   Xbox pads and other game controllers get a typed *gamepad* input path
   beside Tablet support: the Deck reads the pad and sends typed state
   (buttons, axes, triggers, motion, touchpad, battery), the Pier creates a
   virtual pad, and rumble and LEDs come back. The logic is shared; the
   Pier adapters are thin: Linux `uinput`/`uhid`; macOS `IOHIDUserDevice`
   with the held virtual-HID entitlement; Windows first a spike of
   `InputInjector.InitializeGamepadInjection`, with an Arcen-signed
   UMDF/VHF HID driver as the fallback. It is specified in ADR 0031
   (planned). HID pads such as the DualSense may still be forwarded over USB
   where the route allows (not yet on the Linux Pier, which forwards only to
   `hid-generic`; design §7.2).
4. **Composite devices show only their admitted interfaces.** The exporter
   serves a rewritten device and configuration descriptor (the *HID view*)
   and stalls requests to hidden interfaces locally. The panel's DFU and
   vendor interfaces are hidden. So are isochronous interfaces. Whether
   interface numbers keep their gaps or are renumbered is settled in Phase 0.
5. **One USB/IP path for the Linux and Windows Piers.** The Linux Pier keeps
   `vhci-hcd`. The Windows Pier serves the same device with the same shared
   `UsbipServerState` over a hardened loopback endpoint to an
   unchanged usbip-win2, which the Pier installer installs by default
   (amended 2026-11-29; formerly operator-installed). It spawns `usbip.exe` to attach
   and detach, never uses persistent attach, and attaches only while the
   session owns the console. The shared codec gains the USB/IP import
   exchange. Arcen builds, ships and signs no driver. Tablets on a Windows
   Pier keep today's route.
6. **The macOS Pier keeps `IOHIDUserDevice`, with a narrow vendor-page
   rule.** It refuses only the Apple-assigned `0xFF00` collection usages
   (`0x04`, `0x16`, `0x23`, and `0x17` inside `0x23`) and allows other vendor
   data inside an admitted collection. It admits Joystick and Gamepad
   collections with any inputs, because Apple's dummy game-controller
   service binds them and they produce no keyboard or pointer events. It
   refuses Multi-axis Controller (`0x01:0x08`), which macOS turns into
   pointer motion, scroll and clicks. After creating a device and before its
   first report, the adapter checks which driver bound it, and cancels the
   device if an event driver did. The console watch stays, and non-HID
   interfaces are refused. A whole-device route,
   `IOUSBHostControllerInterface` (public since macOS 10.15), would carry
   GIP and the DualSense's audio; it needs the
   `com.apple.developer.usb.host-controller-interface` entitlement, which
   Apple grants on request, and the owner is to request it.

   *Amended 2026-11-29 after Phase 0 on macOS 26.7* (`IOHIDUserDevice`s
   published by the signed Pier with no report sent; the measurements are
   in pull request #420 and design §7.4). Apple's dummy service does not
   bind every game controller. A generic Gamepad gets Apple's
   `AppleUserHIDEventDriver` (a driver extension), not
   `AppleGCHIDEventDummyService`. A DualSense (`054c:0ce6`) gets
   `IOHIDEventDummyService`, passes the driver check, and the
   GameController framework lists it. A vendor panel's collection
   (`0xFF00:0x01`) binds nothing. The driver check fails closed, so generic
   pads are refused on the macOS Pier for now. That holds until the typed
   gamepad path (decision 3, planned ADR 0031) serves them, or evidence
   shows that `AppleUserHIDEventDriver` makes no pointer or keyboard events
   from such a pad.
7. **On by default, with no device limit.** There is one capability flag,
   `usb_hid_forward_v1`, in both hellos. It is additive; a Deck sends a
   non-tablet device only to a Pier that advertised it. Forwarding needs no
   setting on the Pier: unless `usb.passthrough` is `"disabled"` (amended
   2026-12-11; was `usb.hid_devices`, which could also deny devices), a Pier
   forwards every device the classifier admits and its route publishes. A Windows Pier's one
   prerequisite stays usbip-win2 (decision 5), which its installer adds,
   because Windows has no USB/IP client of its own. Several devices go to
   the host at once; any resource cap is a generous safety bound, not a
   limit. A second capability, `usb_hard_devices_v1`, gives each device its
   own lifecycle on one connection: a handle, attach and detach records on
   the bulk lane, and the device's attachment generation on every URB frame
   (design §5.1); without it a connection carries one device, as before.
8. **LAN only.** No report streaming and no latency rework. Each input report
   waits one round trip, as Native tablet's do today. That is acceptable from
   server room to suite and not across a WAN.
9. **Linux isolation.** `bridge_seat` rules give an admitted device's
   `hidraw`, `event` and `js` nodes to the session's user, on `seat0` with
   the bridge tag alone and `LIBINPUT_IGNORE_DEVICE`, so every display server
   ignores them. The joined console is admitted
   now, with Level 2 logs for every decision, and keeps the existing guards,
   among them the X11 `seat0` keyboard guard.

## Relation to other records

- **ADR 0018 is superseded as the default** for the classes admitted here. It
  stays a possible later option for WAN use, where typed, coalescable records
  avoid a round trip per report.
- **ADR 0017's 2026-11-14 proposed amendment** (usbip-win2 on the shared
  codec) is taken for admitted HID devices; pens are unchanged, so its
  decisions stand.
- **ADR 0012** stays not taken; its rule of control and interrupt only, no
  isochronous, holds.
- **ADRs 0019 to 0023** are reused as they are.
- **The quarantined raw-HID relay** (`raw_hid.rs`, frames `0x30`–`0x32`) is
  retired when Phase 1 ships.

## Security and privacy

- The trust boundary is Native tablet's: an authenticated Deck's device
  reaches the host kernel only after the shared classifier, the
  administrator's policy and the guard. Keyboards, mice and pens never
  take this path.
- **On by default.** A paired Deck's user can present admitted HID devices
  to the host without an administrator's opt-in. The owner accepts this:
  it is the same user who could sit at the host, on a LAN, in an
  authenticated session, and the classifier keeps keyboards, mice, pens
  and every non-HID class off this path. An administrator can turn
  forwarding off or deny devices.
- A Windows device is machine-wide, so it is attached only for the console
  session and detached on lock, disconnect, switch and stop.
- The loopback endpoint listens on `127.0.0.1`, accepts one connection, uses
  a random bus ID per attachment, opens only while attaching, and requires
  the system process as its peer.
- usbip-win2 is a third-party kernel driver: installed by the Pier
  installer from a pinned release (an administrator can leave it out),
  version-qualified, and reviewed by Release/Security.
- As with Native tablet today, the host reads the device's own descriptors,
  including its serial number.
- **A forwarded device gives the Pier the same access a local HID host has
  to its shown HID interfaces,** including feature and output reports
  (`SET_REPORT`, interrupt OUT) and, for an all-HID device, vendor control
  requests. That is inherent to forwarding: the host's own software (Resolve,
  a pad's configuration tool) writes such reports, and an allow-list would
  break real devices. Forward only devices you would plug into that machine;
  the Deck's Settings › USB forwarding says so. What the view never passes,
  on any forwarded device: a hidden interface or its endpoints, a firmware
  update (DFU) interface, the MS OS 1.0 string `0xEE`, and a class request
  to an interface other than a HID class request in its own direction
  ([device-passthrough §8](../architecture/device-passthrough.md#8-composite-devices-the-hid-view)).

## Consequences

- Resolve and other host software find the real panel on Linux and Windows
  Piers. HID pads bind their host drivers; Xbox pads wait for the typed
  gamepad path (ADR 0031, planned).
- The change is small: admission, the HID view, the import exchange, one
  flag, one key, a Deck list, seat rules, a Windows adapter and a macOS
  policy change.
- Several devices at once, LAN only.
- New shared surface: `arcen-usb-bridge` (classifier, HID view, import
  exchange), `arcen-protocol` (the flag), `arcen-session` (the key),
  `arcen-deck-core` (the list), and `consumers.json` records.

## Alternatives considered

- **Extend Tablet support with typed devices (ADR 0018).** Safe over a WAN,
  but it cannot give the panel its identity. For game controllers a typed
  path is taken after all (decision 3), because a controller needs no
  identity a virtual pad cannot give.
- **Report streaming and a report-level HID route** (the first draft of this
  record). Deferred: it is a wire change that a LAN does not need.
- **An Arcen virtual-HID or virtual-USB driver on Windows** (ADR 0012, VHF,
  UMDF) for forwarding. Not taken: it needs a signing pipeline Arcen does
  not have. OSSign requires six months of public activity, and Arcen's
  public repository dates from 2026-08-27. A UMDF/VHF HID driver stays the
  fallback for the typed gamepad path on Windows (decision 3).
- **Per-interface WinUSB on the Windows Deck.** Not needed: the whole device
  is exported, and the HID view hides interfaces on the Pier side.

## Open questions

See the design's §17: interface numbering, the Windows gamepad spike, the
macOS host-controller entitlement, the macOS Phase 0 checks, and lab
hardware.
