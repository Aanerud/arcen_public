# Typed pen/tablet input (local termination)

**Vendor neutrality.** Pen and tablet support is not tied to any
tablet maker. Every decision about *whether* a device is a pen tablet is made
from its HID report descriptor by shared code
(`arcen_usb_bridge::classify_pen_tablet`, see
[Pen-tablet classification](#pen-tablet-classification-vendor-neutral)), and
every pressure, tilt and rotation conversion goes through one shared,
vendor-neutral contract (`arcen_input::pen_axes`, see
[Axis normalisation](#axis-normalisation-vendor-neutral)). Vendor ids are
logged for readability and never used as a gate. Where this page names a
tablet, it is the one physically tested, not a list of what is supported.

**Status.** The wire contract, macOS capture, the Linux and Windows injection
backends and the raw-HID quarantine described below are implemented; their
provenance is in [`legal/ORIGINS.md`](../../legal/ORIGINS.md). A physical
pen's motion, pressure (0.0–1.0), tilt and clicks pass through the Deck's
Tablet Monitor to both a Linux (Xorg uinput) and a Windows (PT_PEN) Pier. See
[capability coverage](#capability-coverage-and-improvement-boundaries) for the
confirmed supported subset, known limits, and what requires USB redirect.

### macOS AppKit event gate

Tablet drivers on macOS deliver pen motion as **mouse/drag events with a
`TabletPoint` subtype**, not as standalone `NSTabletPoint` events, and for
those events `vendorID()` and `pointingDeviceType()` both return **0**. A gate
that dropped `vendor_id = 0` would therefore pass only proximity enter/leave
and silently discard every position, pressure, tilt and button event.

The gate in `clients/macos/src/tablet/monitor.rs` blocks only
`vendor_id = 0x05AC` (Apple — the sole source of false-positive tablet-shaped
events, from trackpads) and promotes everything else that passed the
`effective_kind` gate to `Pen`. It requires the absence of the known-bad
vendor, never a known good one; there is no vendor allowlist.

## Problem and scope

A partial raw-HID-over-IP path (`clients/macos/src/hid/`, Linux `/dev/uhid`
admission) cannot provide full tablet passthrough: it has no host-to-client
control/feature/output/USB transfer channel, and it hands client-supplied HID
descriptors to the host's kernel-facing parser. That path is quarantined (see
["Experimental raw-HID passthrough (quarantined)"](#experimental-raw-hid-passthrough-quarantined)
below) and is not part of default builds.

**Local termination** is the shipped feature this document describes: the
tablet driver already installed on the macOS client (any make) decodes the
physical tablet, AppKit delivers typed pressure/tilt/rotation/tool/proximity events to
Deck, Deck maps and forwards one small typed sample over the negotiated input
protocol, and each active Pier injects a native virtual pen device that any
ordinary Linux or Windows creative application already understands. Neither
host runs, needs, or requires a tablet vendor's driver.

**True USB bridging** — Native tablet (USB bridged), where the host owns the
physical device and bidirectional USB semantics traverse the network — is a
different feature, driver, latency, and security boundary. It is **not** what
the raw-HID quarantine enables; see
["Native tablet: where each piece lives"](#native-tablet-where-each-piece-lives).

## Data path

```text
Any pen tablet + its macOS driver          Any pen tablet + Windows Ink
  -> AppKit NSEvent tabletPoint/Proximity    -> WM_POINTER + POINTER_PEN_INFO
  -> clients/macos/src/tablet/monitor.rs     -> clients/windows/src/input/pen.rs
  -> clients/macos/src/ui/pen_input.rs          (window procedure)
  -> arcen_input::deck_pen::AppKitPenPoint   -> arcen_input::deck_pen::WindowsInkSample
         \_____ arcen_input::deck_pen::DeckPenSample ______/
  -> arcen_input::deck_pen::DeckPen + PenClock   (one pen model: proximity, tool, contact,
                                                  pressure rule, buttons, driver clicks)
  -> arcen_deck_core::input::pen_path            (one gate, edges via PenForwardingDispatcher,
                                                  the pointer fallback, the wire)
  -> DeckRegionRuntime                           (the pen holds the pointer: no window's mouse
                                                  moves or presses it meanwhile)
  -> input/cursor lane, arcen_input::InputLaneOutbox (back-pressure: hover folds, ink kept)
  -> arcen_protocol::messages::PenEventMsg (negotiated input protocol v3; PenEventMsg::validate())
  -> Linux hosts/linux/src/input/uinput.rs "Arcen Virtual Tablet Pen" uinput device
     OR Windows hosts/windows/src/input.rs PenInjector (synthetic PT_PEN pointer device)
  -> remote creative application (Krita, GIMP, Photoshop, ...)
```

**One pen path for every Deck** ([ED-0001](../earned-differences/ED-0001-shared-deck-pen-path.md), #948).
The two Decks differ only in how they read their operating system's pen;
what is sent, and when, is shared:

- **Who owns the pointer.** While a pen is in range (Tablet support, or the
  pointer fallback), the session's region runtime
  (`DeckRegionRuntime::pen_holds_pointer`) sends no mouse motion and no
  press of buttons 1-3 from any window — the root window, every Match My
  Layout window, on either Deck. The mouse may still release a button it
  holds, where the pointer already is. The wheel scrolls where the
  fallback's pen is; while a typed pen is in range it sends nothing, since
  the host's pointer is not where the pen is. A mouse event between pen
  samples switches the X pointer's source device on a Linux Pier, which
  lost pressure and clicks mid-stroke.
- **Driver clicks.** A right or middle click while the pen is in range is
  the tablet driver's click for a pen button: it rides on the pen
  (`DeckPen::on_driver_click`), whether it arrives as `WM_RBUTTONDOWN`/
  `WM_MBUTTONDOWN` on Windows or as a right/other-mouse event without
  tablet data on a Mac (`TabletMonitorEvent::DriverClick`).
- **The gate and the fallback.** `PenSendMode::for_session` picks typed
  pen, the Native tablet channel, or the pointer fallback; the fallback
  moves the pointer, its tip is the left button, the pen's right and middle
  click are those mouse buttons (never swapped for an older Linux Pier's
  pen layout). When the mode changes while a pen is in range,
  `PenOutlet::set_mode` releases it on its old path first, so no button
  stays down and the mouse is not locked out.
- **Pressure without a pressure axis.** A pen in contact whose system
  reports no pressure axis presses at 0.5 (`CONTACT_WITHOUT_PRESSURE`);
  a reported pressure, zero included, is sent as it is.
- **Stamping.** Edges are never coalescable and motion is
  (`PenForwardingDispatcher`); the timestamp is the Unix epoch less the
  event's dispatch age, strictly increasing (`PenClock`); the sequence is
  the session's, taken as the sample is sent.
- A golden test feeds one stroke through both readings and requires the
  identical wire stream (`pen_path` tests).

No vendor SDK, vendor report parsing, or proprietary dependency is used
anywhere in this path. AppKit — not raw HID report decoding — is the capture
boundary; the tablet's own driver remains responsible for device-specific
decoding and pressure curves (AppKit hands Arcen pressure already scaled to
`0..1`, whatever the pen's native resolution), while Arcen owns a small,
stable, vendor-neutral pen contract (`arcen_input::PenEvent`,
`arcen_protocol::messages::PenEventMsg`).

## Pen-tablet classification (vendor-neutral)

Module: `shared/usb-bridge/src/hid_digitizer.rs` (pure, bounded, no OS calls;
tests with hand-written descriptors in `hid_digitizer_tests.rs`).

`parse_report_descriptor` walks a HID report descriptor (short and long
items, global Push/Pop, usage ranges, 32-bit extended usages, signed/unsigned
extents) into one summary per Application collection — top-level ones and
any nested inside them, each a device function of its own, with inputs
attributed to the innermost Application collection as a host does — refusing
descriptors over 4096 bytes, deeper than 32 collections, with more than 64
Application collections or 256 usages on one item, or that are truncated or
unbalanced. An opaque `0xFF0D` Digitizer/Pen application that wraps a
nested non-digitizer Application collection (say, a keyboard) is a wrapper,
not a pen, and does not classify as one.

`classify_pen_tablet` decides from all of a device's HID interfaces:

- **Pen tablet** when a standard Digitizers-page (`0x0D`) collection whose
  usage is Pen (`0x02`) or Digitizer (`0x01`), or that nests a Stylus
  (`0x20`), reports X and Y plus at least one of Tip Switch (`0x42`), Tip
  Pressure (`0x30`) or In Range (`0x32`). Touch-shaped collections (Finger,
  Contact Identifier, Touch Screen/Pad without a stylus) are not pens.
- **Vendor-defined Digitizers page** (`0xFF0D`, whose usage ids mirror the
  Digitizers page — the Linux HID stack treats it the same way). A top-level
  application collection there whose usage is Digitizer (`0x01`) or Pen
  (`0x02`) is a pen tablet even when its reports are opaque vendor bytes
  (`PenTabletEvidence::VendorDigitizerPen`), provided the device publishes no
  Generic Desktop Joystick, Gamepad or Multi-axis Controller collection
  (`NotPenTablet::DisqualifyingCollection`). Keyboard and keypad collections
  (express keys) are allowed, exactly as beside a standard pen. Its
  capabilities are only what it declares: an opaque collection reports none,
  and no pressure range is invented. This is how an Intuos5-style tablet
  (`0xFF0D` pen, `0xFF00` vendor control, Generic Desktop mouse) qualifies.
  Any other `0xFF0D` collection counts only beside a standard Digitizers
  collection; other vendor pages (a lone `0xFF00`) never qualify.
- **Refused** (fail closed): keyboards, mice (relative or absolute), gamepads,
  vendor-only devices, touch-only digitizers (including a keyboard beside a
  touch pad), digitizers without position or contact, and any device with a
  malformed descriptor. A keyboard or mouse is accepted only as part of a
  device that has a pen digitizer.

It also reports the declared surface (`PenCapabilities`): pressure range and
level count, X/Y tilt ranges with physical units, twist, eraser/invert, and the
number of barrel switches (Barrel `0x44`, Secondary Barrel `0x5A`).

Where it is used:

| Where | What it decides |
| --- | --- |
| Deck `tablet::presence` | whether a pen tablet is present, from every HID device's `ReportDescriptor` in the I/O Registry (no open, no permission), plus "AppKit already delivered a pen sample this run". Informational only (Tablet Monitor, diagnostics): typed pen is offered whenever capture is possible (`tablet::typed_pen_capability`), because the hello cannot be renegotiated when a tablet appears later. |
| Deck raw-HID capture (`hid/session.rs`) | match by digitizer usage page; offer an interface only if its descriptor declares a digitizer; forward reports only from pen-declaring interfaces. |
| `arcen-usb-helper` (root, macOS) | Hard USB candidate: every interface HID, and the same shared `authorize_hard_usb_tablet` the host applies (pen tablet, no game-controller collection, aggregate size). Descriptors come from the I/O Registry (`IOHIDDevice` `ReportDescriptor`, matched by vendor/product id, a known and equal `LocationID` when two identical devices are attached, and the interface's `bInterfaceNumber`; conflicting entries refuse the device), so no device is opened to be examined. The handshake size is checked before the device is seized. `GET_DESCRIPTOR(Report)` is sent only for an interface the registry left undescribed, on a device the registry already shows to be a digitizer and that has no boot-keyboard interface. After capture the shared exporter engine (`arcen_usb_bridge::UsbExporter`, ADR 0019) re-runs the same checks on the descriptors the backend read (`verify_captured_tablet`) and releases a refused device at once. |
| Linux Pier `usb_bridge::authorize_device` | before creating the `usb-vhci` device: `authorize_hard_usb_tablet` over the Deck's claimed descriptors; afterwards `BridgedDeviceGuard` checks every device, configuration and report descriptor the device returns before giveback. |
| Linux Pier raw HID (`net/server.rs`) | `RawHidAdmission`: a `/dev/uhid` device only for a pen-bearing interface of a device that classifies as a pen tablet, and never for a descriptor that also carries a joystick, gamepad or multi-axis controller collection. Express-key keyboard collections in the pen's descriptor are admitted with it. |

### Security: what bridging forwards, and why

Hard USB forwards every collection of every interface of the device, and raw
HID every collection of an admitted descriptor. That is the point: a whole
tablet — pen, touch strip, mouse mode and express keys — reaches the host's
own driver.

**Express keys are forwarded.** Many tablets (Huion, XP-Pen, Gaomon and some
Wacom models) present their express keys and buttons as a Generic Desktop
Keyboard or Keypad collection, often as a boot-keyboard interface. A device
that classifies as a pen tablet may carry those, and they are bridged with it.
This grants nothing new: the authenticated Deck can already send any
keystroke to the host session through the ordinary input channel, so
forwarding a composite tablet's keyboard is not an escalation. What does
matter, and stays enforced:

- **It must be a pen tablet.** The device must classify as one
  (`classify_pen_tablet`): a plain keyboard, or a keyboard beside a
  touch-pad-only digitizer, is never forwarded.
- **No non-tablet functions.** `authorize_hard_usb_tablet` refuses a device
  if any interface's descriptor carries a Generic Desktop Joystick, Gamepad
  or Multi-axis Controller collection at any depth — top-level, nested as an
  Application collection, or named by a physical/logical collection
  (`ForwardsNonPenInput`); raw HID refuses such a descriptor
  (`RawHidRefusal::NonPenCollection`).
- **Bounded claims.** The descriptors together may not exceed
  `MAX_CLAIMED_REPORT_DESCRIPTOR_BYTES` (12 KiB, which always fits the helper
  handshake frame).
- **HID only, bound to the claims.** `BridgedDeviceGuard` (`shared/usb-bridge/src/bridged_device_guard.rs`)
  binds the device's own answers to the authorization: device and
  device-qualifier descriptors must keep class `0x00`/`0x03`, the authorized
  vendor/product/revision and one configuration; configuration and
  other-speed configuration descriptors must parse within bounds with
  interrupt endpoints only, every interface and alternate setting HID (a
  mass-storage or any other non-HID interface ends it), and exactly the
  authorized interface numbers (only the 9-byte header may be read
  partially), and each interface's HID class descriptor must be well formed
  (`bLength` exactly `6 + 3 × bNumDescriptors`, at most 16 entries) with
  exactly one Report entry — hosts disagree on which of several wins, Linux
  taking the last — advertising exactly the authorized report-descriptor
  length, so the host never reads a
  shorter prefix that hides the pen; a report-descriptor completion must be
  exactly `min(wLength, authorized length)` bytes of the classified
  descriptor, so a prefix is accepted only when the host asked for fewer
  bytes. A violation ends the attachment
  (`usb_hard_device_refused` with the reason) before the host kernel sees
  the descriptor.

## Axis normalisation (vendor-neutral)

Module: `shared/input/src/pen_axes.rs`. The wire contract is pressure
`0.0..=1.0`, tilt `-90.0..=90.0` degrees, rotation `0.0..360.0` degrees. Every
conversion into or out of it is shared:

- Deck (`tablet/mapper.rs`): `clamp_pressure`, `tilt_unit_to_degrees` (AppKit
  normalized tilt × 90), `wrap_rotation_degrees`. Non-finite input still
  reaches `PenEvent::validate` and is rejected, never invented.
- Device ranges: `normalize_logical`/`scale_unit` over a `LogicalRange`
  (tested with 1023/2047/4095/8191/16383 maxima: the same physical force lands
  on the same host value within one host step), `tilt_logical_to_degrees`
  (physical degree extent when declared, else logical extremes are full
  deflection), `twist_logical_to_degrees`.
- Linux (`hosts/linux/src/input/pen.rs`): `ABS_PRESSURE` is
  `TYPED_PEN_PRESSURE_RANGE` (`0..=65535`, 16 bits — finer than any shipping
  pen, and no vendor's maximum); tilt via `whole_tilt_degrees`.
- Windows (`hosts/windows/src/input.rs`): pressure via
  `WINDOWS_INK_PRESSURE_RANGE` (`0..=1024`, the Windows Ink API ceiling),
  tilt/rotation via `whole_tilt_degrees`/`whole_rotation_degrees`.
- macOS Pier (`hosts/macos/src/input/pen.rs`): `clamp_pressure`,
  `tilt_degrees_to_unit`, `wrap_rotation_degrees`. Pressure is written to both
  `kCGMouseEventPressure` (what `-[NSEvent pressure]` reads, 256 levels) and
  `kCGTabletEventPointPressure` (full precision); proximity edges are
  `kCGEventTabletProximity` events with a capability mask. Its proximity events
  report vendor id `0xFFFF` (reserved, never assigned; Arcen's id for synthetic
  devices), not a tablet maker's. A generic HID pen digitizer
  (`shared/input/src/hid_digitizer.rs`, presented through `IOHIDUserDevice`)
  was measured as the alternative and rejected: macOS 26.7 delivers its
  proximity but no pressure, tilt or rotation to applications
  (`arcen-pier-macos probe-pen-hid` shows it).

In Native tablet (USB bridged) mode no conversion happens at all: the host
kernel reads the device's own report descriptor, so the pen's native pressure
resolution and every axis it declares reach the host driver unchanged.

## Wire negotiation (protocol v3, input v3)

Full field-level contract: [`shared/protocol/WIRE.md`](../../shared/protocol/WIRE.md)
("Negotiated typed pen (protocol v3, input v3)"); semantic contract:
[`shared/input/ARCHITECTURE.md`](../../shared/input/ARCHITECTURE.md).

- `input_protocol_version` moved from 2 to 3 (`wire::PROTOCOL_VERSION` stays
  3 — purely additive). Both hellos' `InputCapabilitiesMsg` gained six
  `#[serde(default)]` pen fields — `pen`, `pen_pressure`, `pen_tilt`,
  `pen_rotation`, `pen_eraser`, `pen_proximity` — each an
  `InputCapabilityAvailability` (`available` \| `unavailable` \| `unknown`,
  default `unknown`).
- **`unknown` never authorizes typed pen.** A product may activate local
  termination only when **both** peers advertise `input_protocol_version >= 3`
  **and** `pen = available`, plus whichever specific axis capability
  (`pen_pressure`/`pen_tilt`/`pen_rotation`/`pen_eraser`/`pen_proximity`) it
  depends on. An input-v2-or-older peer never advertises these fields, is
  never authorized to send or receive `PenEventMsg`, and keeps ordinary
  mouse/keyboard behavior unchanged — this is the automatic-activation
  precondition referenced throughout this document: **automatic local
  termination requires input v3 plus both peers' pen capability plus the
  client's own `tablet_input_enabled` setting; it is not automatic on older
  peers or with the setting disabled.**
- `PenToolMsg` (`tip` \| `eraser`) and `PenEventMsg`/`PEN_EVENT`
  (`"pen_event"`) carry normalized `x`/`y`, `-1`-sentinel `server_x`/`server_y`,
  `pressure`, `tilt_x_degrees`/`tilt_y_degrees`, `rotation_degrees`, `tool`,
  `in_proximity`/`touching`, a `buttons` bitset, and the shared
  `sequence`/`timestamp_ns`/`coalescable` metadata used by every other input
  message. `buttons` names what a barrel button **does**, not where it sits:
  bit 0 is the pen's right click (`PEN_BUTTON_RIGHT_CLICK`), bit 1 its middle
  click (`PEN_BUTTON_MIDDLE_CLICK`). See [Barrel buttons](#barrel-buttons).
  This is not AppKit's layout either: `-[NSEvent buttonMask]` keeps bit 0 for
  the tip and puts the lower/upper side switch on bits 1 and 2, and the macOS
  Pier builds that layout back from `touching` + `buttons` for
  `kCGTabletEventPointButtons` (`pen::tablet_button_mask`).
- **Validation is `PenEventMsg::validate()`, not a custom `Deserialize`.**
  `serde` alone accepts an untrusted peer's out-of-range finite value (e.g.
  `pressure: 2.0`); every product boundary calls `validate()` — checked
  ranges `x`/`y` `0.0..=1.0`, `pressure` `0.0..=1.0`, `tilt_x_degrees`/
  `tilt_y_degrees` `-90.0..=90.0`, `rotation_degrees` `0.0..=360.0` (both
  bounds are the same physical angle) — and rejects a failing message before
  conversion, sequence advancement, or injection.
- `PenEventMsg`/`PenToolMsg` live in `arcen-protocol`; the canonical semantic
  `arcen_input::PenEvent`/`PenTool` live in `arcen-input`. `arcen-input`
  depends on `arcen-protocol` only so the region-input encode/decode pair
  (`RegionInputWireMessage`) can be shared; `arcen-protocol` never depends on
  `arcen-input`. Outside the `Region*` family each product still performs the
  checked wire-to-semantic conversion at its own boundary.
- `sequence` participates in the single globally ordered input stream shared
  with keyboard, absolute/relative motion, and buttons/wheel; a rejected or
  out-of-order sequence never advances product state, and coalescing may only
  drop superseded hover/move samples — proximity, contact, tool, and button
  edges are never dropped.

## Barrel buttons

A barrel button means different things on each system: Windows Ink reports
it as Windows' right click (`PEN_FLAG_BARREL`), while `BTN_STYLUS` on Linux is
a **middle** click in X and every Linux desktop; and a tablet driver may
perform a side switch as a mouse click (Middle Click, Right Click) while the
pen hovers. Without one shared meaning, a Windows Deck's barrel arrives on a
Linux Pier as a middle click and a driver-performed click is lost.

**One meaning, shared** (`arcen_input::pen_buttons`):

- The wire carries actions: bit 0 right click, bit 1 middle click. A host
  that gives them that meaning says `pen_button_actions = available` in its
  hello. A Linux Pier that predates the field pressed `BTN_STYLUS` for bit 0;
  a Deck swaps the two bits for it (`HostPenButtons::LinuxLegacy`), so a new
  Deck right-clicks on an old Pier too. Older macOS and Windows Piers already
  right-clicked for bit 0.
- **The tablet driver's mapping is honoured as it arrives.** A Windows Ink
  barrel is the button the driver set to Right Click. A click the driver
  performs as a mouse click while the pen is in range is that click on the
  pen: the Windows Deck answers every pen `WM_POINTER` message, so Windows
  promotes none to mouse messages, and `deck_pen::route_mouse_while_pen`
  sends `WM_RBUTTON*`/`WM_MBUTTON*` as the pen's right/middle click (a release
  whose press the pen did not take stays the mouse's) and drops a left press
  (the tip is the left button) and mouse movement (the pen owns the
  pointer). The macOS Deck reads the same from right/other-mouse events,
  with tablet data or without (`driver_click_for_event`,
  `TabletMonitorEvent::DriverClick`); while the driver holds a click, the
  side switches' position bits are not read.
- **Settings** (Settings › Input › Pen, applied at once, `pen_barrel_button`,
  `pen_lower_button`, `pen_upper_button`): Right click, Middle click or Off for
  the buttons the operating system reports by position: the Windows Ink
  barrel (default Right click) on Windows; the lower (default Right click) and
  upper (default Middle click) side switch on a Mac. A Wacom pen's own
  defaults differ (upper Right Click, lower Pan/Scroll); where its driver
  performs the click, that click is sent.
- **Hosts.** Linux: right click `BTN_STYLUS2` (X button 3), middle
  `BTN_STYLUS` (button 2), on the tablet device, or `BTN_RIGHT`/`BTN_MIDDLE`
  on the absolute pointer when there is none; Wayland's emulated stylus the
  same codes. Windows: right click = the Windows Ink barrel; middle click =
  the mouse's middle button (`SendInput`, the Arcen injection marker) where
  the pen put the cursor, released before the pen leaves range (Windows Ink
  has no second barrel switch). macOS: right/other mouse events with the
  tablet annotations (`barrel_button`).
- Earned differences: `PD-035` in
  [`platform-differences.md`](platform-differences.md).

## Tablet mode contract (requested vs active)

The Deck carries an explicit per-connection tablet mode request in
`ClientHelloMsg.tablet_mode_requested` and both peers advertise
`tablet_mode_capabilities`. The host answers with `tablet_mode_result`, so the
client can show the effective mode and reason.

- **Tablet support** (`local_termination`) remains the default and the only
  WAN-recommended mode. It becomes active when the input-v3 pen path is
  available and the user left typed pen enabled; the Deck offers it whether
  or not a tablet is attached at connect time, because AppKit tablet events
  are the source and the hello is not renegotiated when a tablet appears.
- **Native tablet mode** (`TabletModeMsg::UsbTabletBridge`, wire token
  `wacom_usb_bridge` kept for 0.15 compatibility — a legacy name, the mode is
  vendor-neutral) is an explicit LAN/KVM choice and must not be conflated with
  generic HID/PT_PEN injection; bridge parity requires complete USB semantics
  plus the host's own driver for that tablet. It is offered for any device
  that classifies as a pen tablet, and asked for only when the user ticks the
  tablet in Settings › USB forwarding (`ClientSettings::usb_forward`; the
  mode follows from it, `hid_devices::ForwardChoice::tablet_mode`). A Deck
  whose Pier's hello offers no bridge (`usb_hard_v1` false), or whose
  component did not capture the tablet, asks for `local_termination` instead
  (`runtime::session::asked_tablet_mode`). A Pier that refuses the bridge
  after the hello still answers `disabled_mouse_compat`, the value every Deck
  accepts; the Deck then keeps the tablet and uses Tablet support whenever the
  host takes a typed pen (`arcen_input::deck_pen_mode`), since every Pier
  injects typed pen samples whatever mode it answered.
- **Mouse compatibility** (`disabled_mouse_compat`) is the automatic
  fallback for a host that takes no typed pen; it is no longer a user choice.
  Settings that held it migrate to Tablet support with a one-time notice
  (`config::migrate_client_settings`, settings version 3).

## macOS capture and Deck integration

Module: `clients/macos/src/tablet/` (`mod.rs`, `sample.rs`, `probe.rs`,
`monitor.rs`, `mapper.rs`, `runtime.rs`) and `clients/macos/src/ui/pen_input.rs`;
wired into
`clients/macos/src/ui/app.rs`, `clients/macos/src/ui/macos_menu.rs`, and the
pen-capability parts of `clients/macos/src/transport/websocket.rs`.

- `monitor.rs` is a main-thread-owned AppKit local `NSEvent` monitor RAII
  guard (`objc2`/`objc2-app-kit`/`block2`; no vendor SDK) that hands each
  `tabletPoint`/`tabletProximity` sample, with how long it waited for
  dispatch (`NSEvent.timestamp`), straight to `ui/pen_input.rs`. Only an event
  pen input cannot take at that moment (its state is borrowed, or an earlier
  event is still queued) goes to a bounded producer queue the next UI pass
  drains, in order.
  `runtime::TabletRuntime::install()` only ever succeeds on macOS, on the
  main thread; it degrades to an inert `None` everywhere else (off-macOS
  build, off-main-thread call, or AppKit refusing to install) and callers
  treat that as "no typed capture this run," not an error — the
  mouse-emulation fallback stays fully functional either way.
- `mapper.rs` (`TabletMapper`) is a pure, unit-tested adapter from one
  native sample plus the current `ViewSize`/`image_rect` mapping to the
  shared `AppKitPenPoint`/`AppKitPenProximity` reading and the shared
  `DeckPen`, which the Windows Deck uses too. `NSEvent.tilt()` reports normalized `-1.0..=1.0`
  axis components; the mapper's `tilt_to_degrees()` (`tilt * 90.0`, clamped)
  is original Arcen work matching the W3C PointerEvent `-90..=90` degree
  convention. `NSEvent.rotation()` is wrapped into `0.0..360.0` because Apple
  does not guarantee one sign convention across tablet drivers. Window
  points are mapped through Deck's current video `image_rect` and selected
  monitor, accounting for AppKit's bottom-left origin, backing scale,
  letterboxing, and fullscreen transitions.
- **Input never waits for the UI or presentation loop.** `ui/pen_input.rs`
  (`PenInput`) maps, classifies and sends a sample in the same AppKit
  callback that delivered it, stamped with the event's own time. The UI pass
  only publishes routing (video `image_rect`, multi-window targets, region
  viewports) and session state. Otherwise a Deck on a 30 Hz panel would
  forward pen samples only every 33 ms, because AppKit coalesces the
  digitizer's reports while the main thread waits for vsync and samples would
  leave only on the next UI pass. So:
  - AppKit mouse-event coalescing (`NSEvent.isMouseCoalescingEnabled`, which
    covers tablet events) is turned off while a session window is active and
    restored on deactivate and quit, so every digitizer report arrives;
  - the UI never asks for passes faster than the root display refreshes, and
    pen motion no longer wakes the UI (only edges do), so the main thread is
    free to dispatch events;
  - keys, modifiers, scrolling and mouse buttons still go through the UI pass,
    so the monitor marks them, and pen samples dispatched after one wait for
    that pass (bounded, fail-closed) to keep the person's order;
  - the session telemetry reports `input_dispatch_age_p50/p99/max_us`,
    `pen_forwarded`, `pen_forward_interval_p50_us` and
    `pen_held_for_ordering`.
- `arcen_input::PenForwardingDispatcher` (shared, `shared/input`, run by
  `arcen_deck_core::input::pen_path::PenOutlet` on both Decks) classifies
  edges: proximity, contact, tool and button transitions are marked not
  coalescable and never dropped; motion is marked coalescable but still
  forwarded, because pressure samples with the tip down are the ink.
  `release_event()` emits one final synthetic out-of-proximity release so a
  remote tool can never be left logically stuck down. Only real lane
  back-pressure folds pen motion (`InputLaneOutbox`): hovering samples fold
  into the previous hover of the same stroke state; tip-down samples are kept
  until more than `PEN_CONTACT_BACKLOG_CAP` (256) wait, and every fold beyond
  that is counted.
- `presence.rs`/`hid_inventory.rs` answer **tablet presence** without a
  vendor id: `tablet_presence()` is `Available` when any HID device in the
  I/O Registry publishes a report descriptor that declares a pen or a
  vendor-mirrored digitizer (USB or Bluetooth; read-only, no Input
  Monitoring), or when AppKit already delivered a pen/eraser sample this run;
  `Unavailable` when none does; `Unknown` if the registry cannot be read.
  Presence is informational. The hello's `pen`/`local_termination` follow
  `typed_pen_capability(tablet_input_enabled)` instead: `Available` on the
  macOS Deck whenever the setting is on, so a tablet connected late or not
  described by the registry still gets pressure without a reconnect. A 0.15
  host resolves this exactly as it did for a Deck with a tablet attached.
- `probe.rs` adds **empirically observed axis capability**
  (`TabletCapabilityProbe`: pressure/tilt/rotation/eraser/barrel-buttons each
  start `Unknown` and move to `Available` only once a delivered sample
  actually demonstrates that axis in use — never synthesized, never inferred
  from silence).
- `tablet_input_enabled` (default `true`, the Tablet support mode in
  Settings) gates client pen-capability
  advertisement; see [`clients/macos/SETTINGS.md`](../../clients/macos/SETTINGS.md).
  A settings file predating this key defaults it to `true` on load.
  Disabling it, losing window focus, leaving proximity, or session
  teardown/reconnect all restore ordinary mouse handling, releasing any
  mid-contact pen state with one final synthetic release. Mouse-emulation
  duplicates are suppressed while a real pen/eraser is in range, in every
  window (see "One pen path for every Deck" above).
- Local termination activates only when the negotiation in the previous
  section succeeds (input v3, both peers' pen capability, and this setting
  enabled); otherwise the pen is the pointer through the shared fallback
  (`pen_path`) and the Deck shows an honest pressure-unavailable downgrade —
  it never fabricates pressure.
- **View > Tablet Monitor** (`ui/app.rs::paint_tablet_monitor_panel`) is the
  local-only diagnostic panel (never logged or persisted): pen-tablet
  presence, whether the runtime installed, negotiated state, current
  tool/proximity/touching, live pressure/tilt/rotation, lifetime
  events-sent/overflow-reset counters, producer-drop and dispatcher
  edge/motion-forwarded/overflow counters, the empirical capability probe, and the
  last error string. It reports device/capability/liveness facts only —
  never coordinates, pressure samples, raw report bytes, or other input
  content.
- **Express keys and touch rings/strips are configured in the tablet
  vendor's control panel on the client**, not by Arcen, to emit ordinary keyboard or wheel input,
  which Deck already transports through its existing keyboard/mouse-wheel
  path. Arcen ships no ExpressKeys/ring-specific protocol or mapping UI.
- **Tablet multi-touch is not transported.** Only stylus/eraser samples
  travel through `PenEventMsg`; this remains an explicit, documented
  exclusion, not a gap to silently work around.
- Only one active tablet/tool per Deck session is supported.

## Linux backend (uinput tablet-tool device)

Module: `hosts/linux/src/input/pen.rs` (portable, `evdev`-free pure mapping
and idempotent tool/button state machine — kept dependency-free so it is
unit-testable off Linux) and `hosts/linux/src/input/uinput.rs`
(`build_tablet_device`, `InputController::pen_event`/`pen_available`).

- A **separate** virtual device, `"Arcen Virtual Tablet Pen"`, distinct from
  the existing absolute/relative mouse `uinput` device: `libinput`/Xorg
  classify a device by its complete capability set, and merging tablet
  `ABS_PRESSURE`/`BTN_TOOL_PEN` onto the plain pointer device would make the
  ordinary mouse device misclassify as a tablet everywhere.
- Advertises `ABS_X`/`ABS_Y` (same fixed device raster as the mouse device),
  `ABS_PRESSURE` (inclusive `0..=65535`, `pen::PRESSURE_MAX`, the shared
  vendor-neutral `arcen_input::pen_axes::TYPED_PEN_PRESSURE_RANGE`: the wire
  carries normalized pressure, so the virtual device adopts no tablet maker's
  range, and 16 bits is finer than any shipping pen; libinput normalizes by
  the declared extent), `ABS_TILT_X`/`ABS_TILT_Y` (whole-degree `-90..=90`,
  passed straight through from the wire's degree convention, with a
  resolution of `arcen_input::virtual_device::TILT_UNITS_PER_RADIAN` (57
  units per radian) — libinput reads a tilt axis without a resolution as a
  Wacom pen's ±64° spread over the range, which delivered a 45° tilt as 32°
  to Chrome on Xorg and to every Wayland client. On Xorg this is a deliberate
  trade-off: xf86-input-libinput exposes tilt as a ±64 valuator, as for a USB
  Wacom, and Firefox reads it through GDK as ±1 and multiplies by 90, so it
  reports tilt 90/64 larger than the degrees Chrome reports), tool/proximity
  via `BTN_TOOL_PEN`/`BTN_TOOL_RUBBER`, tip contact via `BTN_TOUCH`, and two
  barrel buttons via `BTN_STYLUS`/`BTN_STYLUS2`.
- **The tablet device is the pen; the mouse device is not used for it.**
  xf86-input-libinput puts the tablet device on the master keyboard and gives
  each tool in proximity its own slave pointer (`"… Pen (0)"` in
  `xinput list`), which moves the cursor and presses button 1 for the tip,
  button 3 for the right click (`BTN_STYLUS2`) and button 2 for the middle
  click (`BTN_STYLUS`), as with a USB tablet.
  The pen does not also drive the absolute mouse device: X clients would
  receive each sample twice from two source devices, a browser would begin
  every stroke with a `mouse` pointerdown and switch pointer type and id
  inside strokes, and pages that end a stroke on `pointerleave` would lose
  ink. Without a tablet device (creation failed, or Hard
  USB released it) the pen falls back to cursor and clicks on the absolute
  device, without pressure or tilt, with the same buttons (tip = left, right
  click = right, middle click = middle).
- **Contact comes from pressure.** libinput ignores `BTN_TOUCH` on a tablet
  with a pressure axis and puts the tool in contact when pressure reaches 5 %
  of the range, out of it at 1 % (`evdev-tablet.c`, libinput 1.19 to 1.31). A
  Deck contact can carry little or no pressure (a tap, the start of a light
  stroke, a pen without pressure: `touching` is the tip or any pressure), so
  `pen::PenAxes` reports `0` out of contact and at least the device's contact
  threshold in contact (`arcen_input::virtual_device::contact_pressure`). The
  Xorg tablet's quirk sets the thresholds to `AttrPressureRange=2:1`
  (`virtual_device::PRESSURE_CONTACT_UPPER`/`LOWER`), so the floor is 2 of
  65535 on an X server Arcen launched; a joined console's X server (ADR 0025)
  and a pen on a native Wayland seat are read by a libinput with the system
  quirks only, so their floor is libinput's default threshold plus one (3278,
  `libinput_default_contact_pressure`, `virtual_device::x_server_contact_floor`):
  the lightest contact reads about 4 %, and pressure above the floor passes
  through unchanged. A joined console's pen bound to the Wacom X driver keeps
  the same floor; that driver's own `Threshold` is lower, so contact still
  registers. Without readable system quirks the session keeps
  libinput's defaults (the launcher warns), and Xorg contacts lighter than
  5 % are lost.
- **Rotation is deliberately `Unavailable` on Linux.** `build_tablet_device`
  advertises no rotation axis, and `hosts/linux/src/session/handshake.rs`
  always sets `pen_rotation = Unavailable` regardless of whether the tablet
  device was created, because no target here has proven the kernel/libinput
  stack recognizes a chosen evdev axis as tablet rotation — an honest
  `Unavailable` is preferred over an unproven claim.
- `plan_pen_edges()` emits ordered, idempotent `EV_KEY` edges: entering
  proximity asserts the tool bit before touch/button edges; leaving
  proximity releases touch/buttons before the tool bit (matching physical
  tablet ordering); an out-of-proximity sample is always treated as fully
  released regardless of what a stale/malformed peer still carries in
  `touching`/`buttons`, so a tip or barrel button can never be left
  logically stuck once the tool has physically lifted. Every held code is
  released on reset/drop (`reset_pen_held`).
- The pen device is probed/created **before** `ServerHello` is built
  (`InputController::pen_available`), so Linux advertises `pen`/
  `pen_pressure`/`pen_tilt`/`pen_eraser`/`pen_proximity` as `Available` only
  when the runtime backend actually established the device — never an
  aspirational default. If pen-device creation alone fails, mouse and
  keyboard remain available (see `hosts/linux/ARCHITECTURE.md` for the full
  fail-open-for-mouse contract).
- **No tablet vendor driver runs on the Linux host.** `libinput`/Xorg see an
  ordinary kernel tablet-tool device; the Linux target is the dedicated
  Arcen Xorg session described in `hosts/linux/ARCHITECTURE.md`.
- **libinput does not smooth the virtual pen.** libinput (1.11 and later)
  averages a tablet tool's last four positions and tilts unless a quirk sets
  `AttrTabletSmoothing=0` (`evdev-tablet.c`, `tablet_init_smoothing`); the
  mouse is never smoothed. The samples the Deck sends were already filtered
  by its own tablet driver, so the average only delayed the pen by about one
  and a half samples: measured on the real screen, pen motion reached a
  browser in the session 12-15 ms later than the same motion from the mouse.
  The session launcher starts its Xorg with `LIBINPUT_QUIRKS_DIR` pointing at
  a session-private copy of the system quirks plus
  `arcen_input::virtual_device::libinput_quirks()` and the administrator's
  `local-overrides.quirks` last (`prepare_libinput_quirks`); no system file
  changes. Without readable system quirks it keeps libinput's defaults.
- **libinput keeps the pen in proximity while it hovers still.** libinput
  forces a tablet tool out of proximity after 50 ms without events until the
  device has once reported a genuine release of the tool
  (`FORCED_PROXOUT_TIMEOUT`, `evdev-tablet.c`; libinput 1.19, 1.30, 1.31). A
  pen held still above the Deck's tablet sends nothing, so a jump to a new
  point arrived only as a fresh proximity-in that applications did not see as
  motion (measured on a native Wayland seat: no host event for 16 pen
  jumps). The first time a tool enters proximity on a virtual tablet, the
  Pier injects one genuine pen-tool in/out before the real sample, even when
  the eraser approaches first (libinput disarms only on a `BTN_TOOL_PEN` release)
  (`arcen_input::virtual_device::ProximityTimeoutDisarm`; the uinput tablet
  here and a native-seat pen).
- Parse/validate every `PenEventMsg` through the existing globally sequenced
  input dispatcher before mapping or emitting.

## Linux Wayland sessions (emulated stylus)

A headless Wayland session cannot use the uinput tablet tool above: its
compositor opens no input devices, and the device would reach the
machine's physical seat. Pen goes only to an **emulated stylus** offered by
the compositor's EIS server: libei's `ei_stylus` interface, merged for
libei 1.7 (libinput/libei!400). The session agent probes for it at start.
The hello advertises each axis only from what the stylus bound
(`arcen_input::pen_emulation::PenCapabilityTruth`), so rotation can be
available there although the uinput tool never offers it. The
`pen_barrel_buttons` capability says whether barrel buttons reach the
desktop.

`arcen_input::pen_emulation::StylusEmulator` turns samples into
protocol-valid frames on top of the shared `plan_pen_edges`. It is tested
exhaustively against a model of the protocol, and was driven through
libei's `eis-demo-server` without a protocol error. No GNOME release offers an
EIS stylus yet. A Wayland session therefore refuses Tablet support
with the evidence (`stylus_not_offered`, or `no_emulated_input` on
GNOME 40), and it refuses Native tablet (Hard USB), which would reach
`seat0`. See
[`linux-wayland-provider.md`](linux-wayland-provider.md#pen-and-hard-usb-in-a-wayland-session).

## Windows backend (synthetic PT_PEN pointer)

Module: `hosts/windows/src/input.rs` (`PenInjector`, `PenPointerState`,
`pen_pressure_to_windows`/`pen_rotation_to_windows`/`pen_tilt_to_windows`,
`pen_tool_flags`).

- An RAII `PenInjector` wraps one Windows 10 1809+ synthetic `PT_PEN`
  pointer device created with the public
  `CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT)` /
  `InjectSyntheticPointerInput` / `DestroySyntheticPointerDevice` API — not
  `SendInput`, and not a Wintab driver. **Arcen does not support Wintab**
  ([ADR 0017](../adr/0017-forward-only-pen-input.md)); legacy Wintab-only
  creative applications get no pressure on a Windows host.
- Pressure maps to the **documented `0..=1024`** Windows Ink pointer-pressure
  range (`pen_pressure_to_windows`: the shared `scale_unit` over
  `WINDOWS_INK_PRESSURE_RANGE`) even
  when the source tablet reports more levels — this is a public Win32 API
  ceiling, not an Arcen-imposed limit, and this document does not claim 8192
  levels through that API.
- Rotation maps to `0..=359` (`pen_rotation_to_windows`), tilt to `-90..=90`
  (`pen_tilt_to_windows`), and eraser/barrel state maps to `PEN_FLAG_*` in
  `POINTER_PEN_INFO` as a real digitizer reports it (`pen_ink_flags`): the
  eraser end in range sets `PEN_FLAG_INVERTED`, and only an eraser end in
  contact adds `PEN_FLAG_ERASER` — Windows treats that flag as the eraser's
  tip switch, so setting it while hovering clicks. The right click (bit 0 of
  `PenEventMsg::buttons`) sets `PEN_FLAG_BARREL`, which Windows reports as the
  second pointer button; Windows Ink has one barrel switch and ignores an
  injected `POINTER_FLAG_SECONDBUTTON` for a pen, so the middle click (bit 1)
  is the mouse's middle button (`pen_middle_click`, `SendInput`). Before
  `pen_button_actions` bit 1 also set the barrel.
  `PenPointerState`/`PenPointerEdge` is a small,
  unit-tested proximity/hover/contact transition state machine
  (`Out -> Hovering -> Contact` and back) driving the exact
  `POINTER_FLAG_INRANGE`/`_DOWN`/`_UPDATE`/`_UP`/`_INCONTACT` combination
  Microsoft documents for each transition.
- `pen_pixel_location()` reuses the same validated selected-output geometry
  already used for mouse `POINTER_INFO.ptPixelLocation`; pen is never routed
  through mouse `SendInput`. `InjectSyntheticPointerInput` takes
  `ptPixelLocation` relative to the virtual screen's top-left, so the
  injector subtracts the virtual-screen origin (`pen_injection_point`);
  desktop coordinates are only correct while no display sits left of or
  above the primary.
- The handle and state live in the interactive user-session agent process,
  never the LocalSystem service, matching the existing Windows Host
  process-boundary rule (`hosts/windows/AGENTS.md`).
- Windows advertises `pen`/`pen_pressure`/`pen_tilt`/`pen_rotation`/
  `pen_eraser`/`pen_proximity` **together, all-or-nothing**
  (`hosts/windows/src/session.rs::build_server_hello`): the synthetic
  `PT_PEN` device either exists with every axis real from the same
  `POINTER_PEN_INFO` sample, or `CreateSyntheticPointerDevice` failed (older
  Windows, Windows Ink disabled, or a transient API failure) and every pen
  field advertises `Unavailable` — the attachment still proceeds mouse-only,
  never a silent partial/fake pen capability.
- Contact/proximity is released on disconnect, reconnect detach, focus
  reset, or injector drop.

## Capability coverage and improvement boundaries

Confirmed with one physical tablet (a Wacom Intuos5 touch L). Linux pressure
uses the vendor-neutral 65535 range; no tablet of another make has been
physically tested.

### Supported (end-to-end confirmed)

| Capability | Linux | Windows | Notes |
|---|---|---|---|
| Position X/Y | ✅ Full | ✅ Full | Normalised → screen pixels |
| Pressure | ✅ 65536 steps (16-bit) | ✅ 1024 levels (10-bit) | See ceiling note |
| Tilt X/Y | ✅ ±90° whole-degree | ✅ ±90° whole-degree | |
| Hover/proximity | ✅ `BTN_TOOL_PEN` | ✅ `POINTER_FLAG_INRANGE` | Enter/leave tracked |
| Tip contact | ✅ `BTN_TOUCH` | ✅ `POINTER_FLAG_INCONTACT` | |
| Eraser end | ✅ `BTN_TOOL_RUBBER` | ✅ `PEN_FLAG_INVERTED`, `+ PEN_FLAG_ERASER` in contact | |
| Right click (bit 0) | ✅ `BTN_STYLUS2` → button 3 | ✅ `PEN_FLAG_BARREL` | The Deck's settings or its tablet driver decide which physical button |
| Middle click (bit 1) | ✅ `BTN_STYLUS` → button 2 | ✅ mouse middle button (`SendInput`) | Windows Ink has one barrel switch |
| Rotation | ❌ Not injected | ✅ `PEN_MASK_ROTATION` | Protocol carries it; Linux omitted intentionally |

### Hard OS ceilings (not fixable in Arcen code)

**Windows pressure: 1024 levels.**
`InjectSyntheticPointerInput` documents `0..=1024` as the pressure range for
`PT_PEN` pointer data. A pen may report far more levels (8192 or 16384 are common); AppKit and the
protocol carry the full float normalised value; `pen_pressure_to_windows`
maps it faithfully to the 1024-step range. Only a future Windows API change
closes this gap: a Wintab driver and a Windows USB bridge are both ruled out
([ADR 0017](../adr/0017-forward-only-pen-input.md)).

**Wintab-only applications on Windows (not supported).**
Some older creative applications (Mari 4.7 and earlier) use only Wintab
rather than Windows Ink (`WM_POINTER`/`GetPointerPenInfo`). The
`InjectSyntheticPointerInput` / `PT_PEN` backend is Windows Ink only, and
Arcen neither ships a `wintab32.dll` nor emulates a tablet maker's device:
see [ADR 0017](../adr/0017-forward-only-pen-input.md) for why.

### Improvable in Arcen code (without USB redirect)

**Linux barrel rotation.**
The protocol wire carries `rotation_degrees`; the uinput tablet device
deliberately omits a rotation axis because no confirmed kernel/libinput
combination has been validated to recognise it. The candidate axis is
`ABS_Z` (or `ABS_WHEEL`). If a target kernel/libinput/application stack is
confirmed to expose rotation from a uinput device, adding it is a small
one-axis change to `hosts/linux/src/input/uinput.rs` and the `pen_available`
handshake.

### Where to draw the line — USB redirect

The following capabilities **cannot be provided by local termination** and
require the USB bridge (see
["Native tablet: where each piece lives"](#native-tablet-where-each-piece-lives)).
A Windows host takes Native tablet without attaching the device (it reads
the pen and injects Windows Ink, ADR 0023 amendment), so on Windows they stay
unavailable, as do more than 1,025 pressure steps and Wintab
([ADR 0017](../adr/0017-forward-only-pen-input.md)).

- **Tangential pressure / fingerwheel** (airbrush side-wheel) — a device
  feature not exposed by AppKit `NSEvent`; only accessible via raw HID.
- **Vendor-driver pressure curves and device-specific calibration** — the
  vendor's host driver must own the physical device; local termination
  intentionally lets the macOS driver run those curves before Arcen sees the
  event.
- **ExpressKey / touch-ring software mapping on the remote host** — buttons
  and touch-ring shortcuts already work as keyboard/scroll events through
  Deck's existing keyboard/wheel path (the macOS tablet driver handles the
  remapping); only host-side vendor control-panel configuration requires the driver
  present on the host.
- **4D Mouse / cursor tool** — `Cursor` tool type is explicitly rejected; USB
  redirect is the correct path.
- **Tablet multi-touch on the remote host** — stylus-path local termination
  intentionally excludes touch (see macOS capture section); multi-touch
  requires USB redirect or a dedicated touch protocol.

## Experimental raw-HID passthrough (quarantined)

Full wire detail: [`shared/protocol/WIRE.md`](../../shared/protocol/WIRE.md)
("Experimental raw-HID passthrough"). This is the pre-existing partial
IOHID/`/dev/uhid` path, not the typed-pen backend above, and it is **not**
the USB bridge (Native tablet) described below.

- **Default builds fully disable this path.** Admission requires **all** of:
  (1) the peer's own compile-time `experimental-raw-hid` Cargo feature
  (default off, in `clients/macos/Cargo.toml` and `hosts/linux/Cargo.toml`;
  Windows has no raw-HID receiver at all — `hosts/windows/src/session.rs`
  hard-codes `experimental_raw_hid: false`); (2) an explicit runtime opt-in
  (`ARCEN_EXPERIMENTAL_RAW_HID=1` in the process environment, checked by
  `crate::hid::experimental_raw_hid_client_opt_in()` on the client and
  `crate::input::experimental_raw_hid_runtime_enabled()` on the Linux host);
  and (3) both peers' independently negotiated `experimental_raw_hid` bool
  in `ClientHelloMsg`/`ServerHelloMsg` (`#[serde(default)] = false`,
  unrelated to and not gated by `input_protocol_version`/typed-pen
  negotiation).
  `clients/macos/src/transport/websocket.rs::should_start_experimental_raw_hid_capture`
  requires the client opt-in **and** the host's advertised capability
  together before starting any capture.
- `decode_hid_device_added`/`decode_hid_report` reject any claimed
  descriptor/report length above `MAX_HID_DESCRIPTOR_LEN`/
  `MAX_HID_REPORT_LEN` (4096 bytes each) unconditionally, independent of
  negotiation state, so a hostile or buggy peer can never hand an oversize
  payload to the host's kernel-facing `/dev/uhid` parser.
  `hosts/linux/src/net/server.rs` additionally bounds the admitted device
  count (`MAX_EXPERIMENTAL_RAW_HID_DEVICES = 8`) and admits a device only
  through `arcen_usb_bridge::RawHidAdmission`: a `/dev/uhid` device is created
  only for an interface whose descriptor declares a pen, of a device whose
  interfaces classify as a pen tablet. No vendor id is consulted.
- **This is not USB bridging.** It carries only raw IOHID *input* reports
  one direction (client to host); it has no control, feature, output, or USB
  transfer channel, and it cannot satisfy a vendor host driver's bidirectional
  protocol. Extending this quarantined path is explicitly out of scope;
  Native tablet (below) is a different design, not a graduation of this
  feature flag.
- A hostile/buggy old or unknown peer that never advertises
  `experimental_raw_hid` is never admitted, regardless of local
  feature/env-var state.

## Native tablet: where each piece lives

Native tablet (USB bridged) is the true USB bridge: the Deck's physical
tablet is attached to the host, and there is one path for where its pen
points (ADR 0023). Each piece has one home:

| Piece | Owning crate and module | What it is |
| --- | --- | --- |
| Pen sample | `arcen-input` `tablet_pointer::PenSample`, `PenTool`, `AxisRange` | What a platform adapter produces: tool in proximity, x/y in device units with ranges, read time |
| evdev decoding | `arcen-input` `tablet_pointer::EvdevPenFrames` | evdev frames to samples, with `SYN_DROPPED` resync |
| Lead and mapping | `arcen-input` `tablet_pointer::PenPointerLead`, `PenPointerHub`, `PenMapping`, `x11_wacom_mapping`, `map_to_output` | Whether the pen leads, whether the host remapped the tablet, and the X server's and Mutter's scaling |
| Host pointer reporting | `arcen-input` `host_pointer::HostPointerFeed`, `HostPointerReporter`, `HostPointerLayout` | Desktop to stream pixels, echo suppression, coalescing, 120 Hz limit |
| Deck authority and mark | `arcen-input` `host_pointer::DeckHostPointer`, `PointerAuthority`, `led_pointer_mark` | Who leads on the Deck, and what to draw (a bridged pen always gets the pen dot) |
| The wire record | `arcen-protocol` `cursor_position` (`CursorPosition`, frame `0x51`, `CursorPositionRelay`) | One position per record on the input/cursor lane; the relay renumbers for a split Pier |
| Admission | `arcen-usb-bridge` `tablet_claim`, `bridged_device_guard` | Vendor-neutral: a device is a tablet because its report descriptors declare a pen |
| Bridge engine | `arcen-usb-bridge` `exporter` (Deck side), `hid_host` (macOS Pier) | URB admission, cancellation, the interrupt hold, exactly-once release; a host-side HID driver over the bridge |
| Deck USB component status | `arcen-usb-bridge` `native_component` (`NativeUsbComponentState`, `NativeComponentFacts`) | Where the Deck's privileged component stands (macOS helper, Windows service) and the one wording both Decks show; Native tablet stays unavailable until `Ready` |
| Deck ↔ component boundary | `arcen-usb-bridge` `component_ipc` | Bounded length-prefixed frames, the hello (device + report descriptors) and info; URB payloads are `arcen-protocol` frames forwarded verbatim |
| Component lease | `arcen-usb-bridge` `component_lease` (`LeaseAuthority`, `SessionChange`, `Revocation`), `component_session::SessionRevocation` | The tablet is leased for the console session and user verified at accept; a console disconnect or switch, a remote takeover, a logoff, the authorising Deck's exit or a component stop revokes it (the Deck is told why, transfers are cancelled, the tablet's own driver comes back). A screen lock by the same user keeps the lease |
| Deck's component client | `arcen-deck-core` `runtime::usb_component::ComponentClient` | One client for both Decks over any local stream; the platform only opens it and proves the peer (macOS: a root peer on the helper socket; Windows: the `ArcenUsbComponent` service's own process on the named pipe, identification-level SQOS) |
| Settings row | `arcen-deck-core` `DeckServices::{native_usb_component_state, run_native_usb_component_action}` | The Native tablet option's state and its control's action (macOS: register / Login Items; Windows: installer, start service, prepare tablet with one UAC approval) |
| Desktop isolation (Linux) | `arcen-usb-bridge` `bridge_seat` | The per-port udev rule, the Xorg ignore and per-desktop classes, `PressureRecalibration` off |
| Pen readers (macOS and Windows Piers) | `arcen-usb-bridge` `generic_pen` (`GenericPenLayout`, `GenericPenReader`), `wacom_intuos_pen` (`IntuosPenReader`, `HOST_DECODED_INTUOS_MODELS`), `host_pen::host_pen_route` | Any tablet's pen by its own report descriptor; a dedicated reader only where it adds features (a vendor packet format) |
| Host-read attachment (macOS and Windows Piers) | `arcen-usb-bridge` `host_pen_bridge::HostPenBridge`; `arcen-input` `bridged_pen` (`authorize`, `tablet_result`, `NativeTabletAttachment`, `BridgedPenSession`, `host_pen_event`, `HostPenPointer`) | One attachment for a Pier that reads the pen itself: enumeration over the URB bridge, the pen interface polled for the Pier (published or not; `HidPublishPolicy::Nothing` publishes no device), the Intuos mode switch and its restore, the proximity release on the end, wire frames, the same `PenEventMsg` a Deck sends in Tablet support, and the host pointer the pen moves |
| Route on a joined desktop (Linux) | `arcen-usb-bridge` `joined_pen` (`native_tablet_route`, `JoinedPenRefusal`); `arcen-input` `joined_input` (`prove_joined_device_confinement`, `JoinedInputGuard`) and `bridged_pen` (`host_decoded_capabilities`, `host_decoded_notice`, `host_decoded_tablet_result`) | A desktop Arcen did not start (a joined console, ADR 0025) never takes the raw bridge; it takes the host-decoded route: the Pier reads the pen (`HidPublishPolicy::Nothing`) and posts it through its own typed pen device, only while that device is proved to reach the joined desktop's display server alone (its event node held by that server, no node held by another login session, another display server, another account's process or an input bridge, the session in front; system services such as `acpid` or `gpm` may read: `classify_reader`); the Deck is told exactly what is decoded and carried |
| Emulated tablet | `arcen-usb-bridge` `wacom_intuos5` | An emulated Intuos5 with scripted strokes, for tests |

Platform adapters only read devices and publish: the Linux Pier's
`hosts/linux/src/usb_bridge/tablet_pointer.rs` (the bridged pen's evdev node,
X11 and Wayland alike), the macOS Pier's `hosts/macos/src/bridged_tablet.rs`
(its device-owner child and console watch), the Windows Pier's
`negotiate_native_tablet` / `send_native_tablet_output` in
`hosts/windows/src/session.rs` (Windows Ink injection), the Linux Pier's
joined-console route `hosts/linux/src/net/joined_pen.rs` with its facts
reader `hosts/linux/src/input/joined_devices.rs`, and the Deck's `clients/macos/src/ui/sharp_cursor.rs`. **Extend the shared
modules above; do not add another pen-position, mapping or admission
mechanism.** A new Pier adds an adapter that produces `PenSample`s; a
tablet model on a macOS Pier needs nothing when its descriptor states its
pen, and a dedicated reader only for a vendor packet format.

## Requirements a USB bridge meets

Native tablet (ADRs 0019 to 0023) meets the boundary drawn before any bridge
existed: exclusive device ownership for the bridge's duration with user
consent; complete bidirectional USB semantics (control, feature,
interrupt/output reports and lifecycle errors), never `/dev/uhid`; a reviewed
USB virtualization backend on the host; a warning for lossy or high-latency
networks; and device admission, kernel attack-surface review and
Release/Security approval as a new kernel-facing trust boundary. A Windows
host does not take a virtual USB device
([ADR 0017](../adr/0017-forward-only-pen-input.md)); it takes Native tablet by
reading the pen itself (ADR 0023 amendment). Nothing in the typed-pen path or
the raw-HID quarantine is a step toward the bridge.

## Behavioral notes

The tablet behavior is grounded in established remote-input semantics: real-world
pen-vs-eraser, contact, and proximity handling plus an earlier Linux uinput tablet
shape. All Rust code, types, FFI usage, bounded-queue/state-machine design, and
unit conversions are original Arcen work — no external source line, string, or
structure was copied, ported, or transliterated. The Windows backend is wholly
original Arcen work.

## Operator validation

See [`../operations/pen-tablet-input.md`](../operations/pen-tablet-input.md)
for the concrete Tablet Monitor, macOS signed dev/release-mode, Linux
`libinput`/`evtest`/Krita, Windows Ink, old-peer fallback, teardown, and
logs/privacy checklist.

## Cross-references

- [`shared/protocol/WIRE.md`](../../shared/protocol/WIRE.md) — full wire
  field/validation/compatibility contract.
- [`shared/input/ARCHITECTURE.md`](../../shared/input/ARCHITECTURE.md) —
  semantic `PenEvent`/`PenTool`/capability contract.
- [`clients/macos/ARCHITECTURE.md`](../../clients/macos/ARCHITECTURE.md) —
  "Tablet / pen input (typed local termination)" and "Signing and
  distribution" (entitlements/TCC, unrelated to this feature's capture path).
- [`clients/macos/SETTINGS.md`](../../clients/macos/SETTINGS.md) —
  `tablet_input_enabled` persisted setting.
- [`hosts/linux/ARCHITECTURE.md`](../../hosts/linux/ARCHITECTURE.md) —
  "Typed pen/tablet input" host section.
- [`hosts/windows/ARCHITECTURE.md`](../../hosts/windows/ARCHITECTURE.md) —
  "Typed pen/tablet input" host section.
- [ADR 0012](../adr/0012-hard-usb-on-windows-hosts.md) — the route a true
  USB bridge for Windows hosts would take (not taken).
- [ADR 0017](../adr/0017-forward-only-pen-input.md) — no Wintab, and no
  virtual USB device on Windows hosts (Native tablet there reads the pen,
  [ADR 0023 amendment](../adr/0023-one-native-tablet-pen-position-path.md)).
- [ADR 0018](../adr/0018-unified-typed-devices.md) — proposed: typed pen
  as the first class of a capability-announced device model.
- [`legal/ORIGINS.md`](../../legal/ORIGINS.md) —
  provenance record.
