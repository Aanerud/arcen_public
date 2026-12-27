# macOS Pier Ownership

**Owner role:** macOS Pier (packaging co-owned with Release/Security)

> **Earned differences.** The public release (`scripts/ci/public-baseline.toml`)
> is the baseline; review every change against it. A bug fix here is a Fix: at
> most 30 product-code lines in 3 files, no contract change (signature, return
> meaning, ordering, timeout, spawn, `Drop`), with evidence, a test and the
> platform build run. Anything larger stops until the maintainers agree. Rules:
> root `AGENTS.md`, "Earned differences"; check: `scripts/ci/check-fix-budget.py`.
> A user's report is handled as root `AGENTS.md`, "When a user reports a
> problem", says.

Own only irreducible macOS host integration here: LoginWindow/Aqua session
activation, ScreenCaptureKit/VideoToolbox, CoreGraphics/AppKit input, native
pasteboard access, AudioServerPlugIn, USB host-controller integration, and
ServiceManagement/package adapters.

The Pier bundle's minimum macOS version is 14.2 because Core Audio process taps
are strongly imported by the audio lease path; do not lower packaging metadata
unless the tap symbols are weak-linked and availability-gated in code.

Keep negotiation, policy, validation, lifecycle, logging vocabulary, EDID
construction, media contracts, input state, clipboard limits, and USB bridge
state in `shared/`. Native adapters must fail closed until they provide
verified evidence. Never run the network or media stack as root.

Validate on macOS with:

```sh
cargo test --locked -p arcen-pier-macos
cargo build --locked --release -p arcen-pier-macos
```

## What each preset encodes

What the installed Pier sends, read from the SPS at both ends:

| Preset | Encoded (read from the SPS at both ends) | Deck decoded |
| --- | --- | --- |
| Auto / Speed | HEVC Main 4:2:0 8-bit, `420v` capture | `420v` → `Yuv420` |
| Grading | HEVC RExt 4:4:4 10-bit, BT.709 (transfer `srgb`, H.273 13, for a Deck that claims `srgb_transfer`; the SCK surface is sRGB either way), full range, `xf44` capture | `xf44` → `Yuv444` 10-bit |
| HDR (proven headroom) | HEVC RExt 4:4:4 10-bit, PQ/BT.2020/BT.2020, full range | `xf44`, Deck presents HDR10 (EDR) |

Verify the encoded SPS at both ends: read the `encoded stream truth` and
`received stream truth` lines, not the hello. A requested format is a plan,
not the stream: without an explicit profile, a session asked for 4:4:4
10-bit is encoded as Main 4:2:0 8-bit.

Grading is precision and chroma resolution, not a wider gamut. HDR is a
different transfer, and is claimed only when the captured display reports
headroom above SDR white. See `STREAMING.md`, "Four pipelines".

## The session's agent starts when a Deck needs it

launchd holds a new login session's `RunAtLoad`/`KeepAlive` agents while that
session's `gui/<uid>` domain is in on-demand-only mode, about 60 s after
login (`pending spawn, domain in on-demand-only mode: pier.arcen.tech.agent`,
then `exiting ondemand mode`; measured on a lab Mac, #965). An event still starts
one: the agent's `LaunchEvents` match `AGENT_WAKE_NOTIFICATION`, and the
service posts it (`service::wake_agents`) whenever a Deck waits for the
console session's agent, and while it follows a streamed sign-in. Keep both
sides; without them a remote-first sign-in waits a minute for its desktop.

## Structured logging is how latency is proven

The Pier emits the same schema-validated lifecycle records the Linux host does,
through `arcen-observability` and `arcen-telemetry`, so one reader works on
either host. Records land in `/Library/Logs/Arcen/Pier/arcen-pier-macos.jsonl`,
or `~/Library/Logs/Arcen/Pier` when the agent cannot write the system path.
`ARCEN_LOG_DIR` overrides both.

`SERVICE_START`, `SESSION_AUTH_OK`, `SESSION_AUTH_FAIL`, `SESSION_STREAM_START`,
`SESSION_END` and `HEALTH_SNAPSHOT` are canonical. Per-stage timings and input
counters ride the diagnostic channel, because the canonical schema declares no
field for them and it is shared and append-only — extending it is a
Shared/Architecture change, not something to do in passing.

```
fps_actual, frames_captured, frames_encoded, frames_sent, bytes_sent,
mean_capture_wait_ms, mean_encode_ms, mean_send_ms, max_frame_ms,
input_applied, input_out_of_order,
pen_samples, pen_proximity_edges, pen_rejected
```

Report the stages separately. A slow encoder and a slow network both present as
a low frame rate, and only the split says which; capture-wait separates a host
that cannot get frames from one that cannot ship them.

Two fields exist because their absence was mistaken for success:
`SESSION_END.frames_sent` separates "a client connected" from "a desktop
arrived", and `audio_observed` separates a tap that was created from audio that
was heard. A session can authenticate, bind the right desktop, negotiate
1920x1080 HEVC, end cleanly, and have carried no picture at all.

## Test the binary you built, not the one that was lying around

`packaging/macos/build-pier-app.sh` builds the executable it packages; a
script that only checked that `target/release/arcen-pier-macos` existed would
package whatever it found. A signature that verifies, an installer that
succeeds and launchd restarting the agent on the new file say nothing about
whether that file contains the change.

When something you just fixed still misbehaves on a Pier, confirm the
artefact before you re-read the code:

```sh
strings "Arcen Pier.app/Contents/MacOS/arcen-pier-macos" | grep -c <a-new-string>
```

A zero there means you are debugging a binary that does not contain your
change.

## A display share is the service's, not the agent's (ADR 0037)

The offer, the tap, the share connection and the end of a share are the shared
driver (`arcen_session::share_driver`); `share.rs` and `relay.rs` keep only
what the OS and the sockets force. It lives in the network service, which
already holds the paired-broker book, the Deck's connection and the operator's
lanes (the driver's tap sits in their writers, after the final enqueue), so the
agent, capture and encoder are untouched and nothing is captured, converted or
encoded for a share.

- **Nothing on the relay reads a file.** The `sharing` key and the paired
  broker are read by the snapshot refresher's own thread
  (`share::snapshot_reader`; an unreadable key keeps the last good one). Share
  text for the Deck is `ShareSession::deliver`, offered each tick and on the
  session's wake with a non-waiting write (`send_best_effort`): a refused text
  stays queued in the driver, and a write failure is never an operator
  failure. The session owner closes the session when dropped, so an aborted
  relay needs no cleanup call. The hub's event sink writes the log
  (`share::log_event`: reason tokens and `log_token()` only).
- **Key frames** are asked of the agent the way the Deck asks, with
  `request_full_frame`, when `key_frame_due` says a share needs one; the
  agent's coalescer merges it with the operator's requests. The relay's tick
  for it runs for the whole session: a `select!` guard is read once per
  wake-up, and an idle desktop wakes nothing.
- **Served monitors** come from the `server_hello` the relay passes on
  (`arcen_protocol::share::served_monitors_of_hello_text`; no
  `multi_monitor_v1` is a single stream, session monitor 1).
- **Lock** is the agent's own observation (`screen_lock::LockWatch`, the
  session's `CGSessionCopyCurrentDictionary`, which the service cannot read),
  sent as the shared `NativeStateReport`: one `initial` report as the stream
  starts (the service calls `require_native_state` when it opens the session,
  so no share starts before it) and one per health tick; every lock raises
  `lock_epoch`, so a lock undone between two reports still ends the shares
  (`locked`). The service consumes the report; it never reaches the Deck.
- **Sign-out** is read by the service from the account's own console record
  (`share::watch_sign_out`, only while a share is live) and applied as a
  `NativeStateReport` with `signed_out`, independently of the agent's
  connection: the shares end with `signed_out` while the agent is still
  running. The agent ending ends them with `session_ended`.
- **Close.** The agent's own Close is deferred until the shares have ended and
  their `share_ended` texts are handed to the still-open control lane
  (`share::finish_shares`); a Deck already gone is not waited for.
- **Key frames for a share** are asked per display, re-evaluated each poll (no stored need), written to the
  agent only when its socket takes it now (`try_send_nowait`); a slow agent
  costs the share a retry, a failed write is the share's.
- **Places.** A share connection holds a pre-sign-in place only until it is
  attached (`serve_share_admitted`); a Deck and its second display do not
  compete for the source's places.

## Audio, end to end

With sound playing on the host, `media-smoke` must report non-zero samples
and a non-zero peak, for example:

```
media-smoke complete
audio_packets=6 audio_nonzero_samples=8903 audio_peak=1610
```

That is sound that was playing on the host arriving at the client, not a
channel that merely opened. A silent host sends **no** audio packets: a Core
Audio process tap delivers nothing while nothing plays to the output
(`audio::output_is_running`), so `media-smoke` waits for audio and times out
with "the host's audio source is probably silent", cold boot or not
(measured on the lab Mac, #455). Play something in the served account's
session while the smoke runs, for example `launchctl asuser <uid> sudo -u
<user> say …` from an administrator's shell. A multi-monitor smoke does not
wait for audio, so its `audio_packets=0` on a quiet Mac proves nothing. The
agent log says which it is for every session: `host audio: on`, `host
audio: on; nothing is playing on this Mac…`, or why it is unavailable, and
the `streamed …` line counts the audio packets sent.

Two permissions gate this, and they are **different lists**:

| Pane | Service | Gates |
| --- | --- | --- |
| Screen & System Audio Recording | `kTCCServiceScreenCapture` | ScreenCaptureKit — video |
| System Audio Recording | `kTCCServiceAudioCaptureOnly` | Core Audio process taps — host sound |

A host holding only the first streams video and captures silence. No public
call reports the second, so the session attempts the tap and degrades rather
than preflighting.

Four conditions must hold together, and each can hide the next: audio is
advertised; the tap starts without blocking the desktop (`AudioDeviceStart`
can wait sixty seconds on a consent prompt); the tap delivers (starting is
not delivering: wait for the first callback); and the capture reaches the
streamer (`serve_desktop` gets the capture, never `None`). Check all four
before you trust a packet count.

## Nothing can grant a permission that was never asked for

macOS lists a subject under Privacy & Security only once it has asked, and for
system audio the only thing that asks is creating a Core Audio process tap.
There is no preflight call. A host that never creates one produces no prompt
and no entry in the pane, so the grant cannot be given — which reads exactly
like a refused permission and is not one.

```sh
arcen-pier-macos register-audio-consent   # creates a tap, drops it, lists the app
```

Run it once, from the account that will serve, then switch the app on under
**System Audio Recording**. That is not the same list as **Screen & System
Audio Recording**: the first is `kTCCServiceAudioCaptureOnly` and gates Core
Audio process taps, the second is `kTCCServiceScreenCapture` and gates
ScreenCaptureKit. A host that holds only the screen grant streams video and
captures silence, and no public call reports the audio one — which is why the
session attempts the tap and degrades rather than preflighting.

Listing is not granting; a session will keep reporting `CaptureUnavailable`
until someone approves it.

It is deliberately not part of `serve`. Creating a tap holds the output device
briefly, and doing that on every launch contends with the first session's own
tap.

## Probes cannot be run over SSH

TCC attributes a request to the process that asks. Over SSH that is `sshd`,
not the bundle, so `probe-audio` run from a remote shell reports a tap that
creates, formats correctly, honours mute — and delivers zero callbacks,
exactly as if consent had been refused. That result says nothing about the
machine. Anything that depends on a privacy grant has to run from the Aqua
session, or be measured through a real session served by the installed agent.

## Proving native behaviour

Unit tests cannot prove that a system framework does what its documentation
says. Every native capability has a probe that runs on real hardware and
reports what the machine produced, and a probe must exit non-zero when it
proves nothing usable:

```sh
arcen-pier-macos inventory          # displays WindowServer reports
arcen-pier-macos permissions        # capture / pointer / keyboard capability
arcen-pier-macos probe-media        # ScreenCaptureKit -> VideoToolbox
arcen-pier-macos probe-input        # pointer placement, read back and restored
arcen-pier-macos probe-keyboard     # key delivery via HID system key state
arcen-pier-macos probe-clipboard    # pasteboard round-trip and change tracking
arcen-pier-macos probe-audio        # tap, format, mute evidence, samples heard
arcen-pier-macos probe-microphone   # Arcen Microphone read back: the Deck smoke's tone heard?
arcen-pier-macos probe-virtual-hid  # may this signature create a HID device
arcen-pier-macos probe-pen          # lab builds only: Tablet support pen, read back from AppKit (hovers unless --strokes)
arcen-pier-macos probe-pen-hid      # what a virtual pen digitizer delivers (hovers only)
arcen-pier-macos probe-bridged-hid  # lab builds only (lab-bridged-hid-probe): bridged tablet devices as the HID system sees them
arcen-pier-macos new-host-cert      # certificate material, shared policy
```

`probe-media` takes `--frames`, `--codec hevc|h264`,
`--format bgra8|nv12|nv12-10|444-10` and `--dynamic-range sdr|hdr-local|hdr-canonical`.
Run capture probes one at a time: ScreenCaptureKit serves a single stream, and
concurrent runs fail with timeouts that look like permission faults.

`new-host-cert` takes the same flags as the Linux host — `--directory`,
`--dns`, `--renew`, `--new-key`, `--adopt-legacy` — because the decision it
makes comes from `arcen_transport::cert_provisioning` and must not differ by
platform. The adapter only reports what is on disk and carries out the plan:
what to issue (profile, kept names, kept SEC1 or PKCS #8 key) is
`arcen_transport::cert_issuance`, and the publish order and its journal are
`cert_transaction::PublicationPlan`; never add certificate parameters or a
transaction order here. A running service or `serve` reloads its material on
`SIGHUP` (`tls_material::spawn_watch`) through the shared
`HostTlsMaterial::reload`, and emits the shared certificate events.

Probes catch what unit tests cannot: H.264 and HEVC NAL headers alias, the
HID tap applies pointer acceleration to absolute placement, and keyboard
injection needs Accessibility while pointer injection does not.

Requesting HDR is not proof of HDR. A ten-bit surface only shows bit depth. The
Pier creates an HDR virtual panel for an HDR request, and claims HDR only when
the display it captures reports potential headroom above 1.0. It then reads
the captured surfaces' tags back (`captured surface colour`). With
`ARCEN_HDR_PANEL=sdr` the same request degrades to Grading, and the Deck
reports it.

Native login, display, entitlement, signing, package, and release changes
require Release/Security review.

## Streaming evidence lives in STREAMING.md

What the pipeline measures at, and what the measurements rule out, are in
[`STREAMING.md`](STREAMING.md). The short version, because each of these is
a plausible belief that is false:

- VideoToolbox **already uses hardware**, measured by read-back at every size
  and both codecs. Not requesting hardware proves nothing; hardware has been
  the default since macOS 10.15.
- A low frame rate with `dropped_frames=0` is **not** evidence that nothing
  was lost. Starving the ScreenCaptureKit pool stops delivery upstream of that
  counter, measured.
- The local suite **cannot** reproduce a slow writer: loopback sending costs
  0.05 ms per frame against 25.84 ms recorded on a real link.
- A development machine has **no idle desktop**. The terminal running the
  tests is what is animating the screen.

## Keep install targets clean

Installer qualification asks whether the shipped package installs, runs and
uninstalls on a Mac that never built it. Run no developer tool there: no
`xcrun`, `cargo`, `clang` or `python3`, no toolchain install, no scratch
probe compiled in `/tmp`. Each can raise the Command Line Tools installer on
the console and leaves the Mac no longer clean. Build and compile on a
development Mac, copy the finished artefact across, and use `grep`, `sed`
and `awk` on the target. If something can only be measured by compiling on
the target, say so.

## Packaging and install traps live in PACKAGING.md

Building a signed and notarized `.pkg`, and the install-time traps that
make "it installed fine and the client times out", are written up in
[`PACKAGING.md`](PACKAGING.md). The short version:

- Signing the installer needs a **different certificate** from signing the
  apps inside it.
- `launchctl disable` is permanent. It outlives the uninstall and makes every
  later install fail with `Bootstrap failed: 5`. Use `bootout`.
- Never `2>/dev/null || true` the command that starts the product.
- The installer must write `pier.json`; without it the host falls back to
  loopback-only and is unreachable.
- Verify an uninstall by **path**, and finish with a `find` sweep —
  `/etc/pam.d/arcen` is the one every hand-written list misses.
- Two processes: `daemon` (LaunchDaemon, `_arcen`, UDP 18444, key, admission)
  and `agent` (LaunchAgent in every Aqua session, desktop only), joined by
  `arcen_session::agent_relay` over a local socket. Never give a file to the
  person who ran the installer; `serve` remains the single-process mode for
  tests and hand runs.
- The network side runs every session on isolated QUIC lanes (ADR 0014,
  protocol v5). `relay::relay_lanes` is the only code that touches them, for
  the daemon and for `serve` alike: it grants the attachment after a
  successful `auth_result` (or before `server_hello`) and hands everything
  else to the shared `arcen_transport::quic::PierLaneRelay`. The session code
  still speaks one local WebSocket; the agent's audio goes to the daemon on
  its own side channel and from there onto the audio lane. Do not route media
  onto the control lane or reintroduce a single Deck stream.

## Virtual HID, and what it gates

`IOHIDUserDevice` is how a macOS host presents an input device it did not
receive from hardware. It is public SDK API, in IOKit's public module map, with
symbols in `IOKit.tbd`, available since macOS 10.15 and carrying no deprecation
in the current SDK. It needs no DriverKit extension, no system extension, no
user approval dialog and no reboot.

It needs `com.apple.developer.hid.virtual.device`. Without it, creation fails
silently (macOS 26.5.2, a probe carrying no entitlement):

| Run | `IOHIDUserDeviceCreateWithProperties` | `errno` |
| --- | --- | --- |
| ordinary user | `NULL` | 0 |
| under `sudo` | `NULL` | 0 |

Three things follow, and each changes a plan someone would otherwise make.

**Root is not a substitute.** The obvious workaround does not work. The
entitlement is now granted for `pier.arcen.tech`, so only the Pier's signature
can create devices. The app *responsible* for the creating process must also
hold Accessibility, which is why the Agent Helper starts the Pier binary as its
`hid-injector` child.

**AMFI does not kill the process.** Creation simply returns `NULL`. That is the
useful half: the importer can be written, signed, shipped and exercised now, and
it will fail closed with a precise reason until the entitlement arrives, rather
than terminating before `main` the way an unauthorized entitlement request does.
A host that refuses Native Tablet with "virtual HID unavailable" is correct
behaviour, not a stub.

**Arcen's three DriverKit HID entitlements do not apply.** `driverkit.transport.hid`
is permission to interact with *hardware*; Arcen's pen samples arrive over a
network. They are the wrong axis entirely.

`IOUSBHostControllerInterface` is the alternative and is the worse one: it
needs its own managed entitlement, a user-mode host controller, and none of
it is required to present a HID device. The virtual HID entitlement, by
contrast, is granted to Developer ID applications, so it is obtainable
outside the Mac App Store (the Pier's own profile carries it).

## A virtual pen digitizer, measured

The obvious design for a pen on a macOS host is a virtual HID digitizer: a
generic pen (`arcen_input::hid_digitizer::PEN_DESCRIPTOR`, Digitizers page,
tip/barrel/invert/eraser/in-range, 16-bit X/Y, 8192 pressure levels, tilt and
twist) published through `IOHIDUserDevice` with the entitlement, so macOS's own
HID stack would produce tablet events for every application. With the
tablet maker's driver installed on the host, that driver is what turns the
reports into pressure.

Without a vendor driver it does not work, and that is measured, not read. On
macOS 26.7.2, entitled, with an AppKit window and a listen-only event tap
reading back what the window server posted:

| | Generic HID digitizer | CoreGraphics tablet events (what the Pier posts) |
| --- | --- | --- |
| Tablet proximity event, pen/eraser type | yes, capability mask `0x2587` | yes, mask `0x25c7` |
| Pointer events with the tablet subtype | yes | yes |
| `NSEvent` pressure / tilt / rotation | **0 / 0 / 0, always** | the values sent |
| Separate tablet-point events | posted, tilt mis-scaled (raw / 32767), rotation raw / 64, pressure 0; **an AppKit window received none** | not needed |
| When the tip goes down | at 75 % pressure (`kIOHIDDigitizerTipThresholdKey`), not the Tip Switch | at the Deck's touch edge |
| Where it lands | the display under the pointer, whichever that is | the exact point asked for |

So Tablet support on a macOS Pier stays on CoreGraphics. Nothing about it needs
the entitlement or root; pointer injection does not even need Accessibility.
`arcen-pier-macos probe-pen-hid` re-asks the question on whatever macOS it runs
on — it creates the digitizer, puts the pointer on the main display, hovers the
pen with tilt and rotation, never presses, and prints what arrived — so the
decision can be revisited when Apple's answer changes. It needs the same
signature and Accessibility as the injector, plus permission to observe events.

Two facts from that work are worth having before anyone touches the login
window's pointer: macOS maps an absolute HID pointer or digitizer onto **the
display the pointer is on** at each report (warp first, then report), and a
device created with tip pressure decides contact from the pressure threshold
whatever its Tip Switch says.

## Native tablet: one path

One Native tablet way on this host: the Pier reads the pen itself, and any
tablet works by default (ADR 0023 amendment 2026-11-15). A known model
keeps its dedicated reader (`arcen_usb_bridge::IntuosPenReader`, with the
Wacom mode switch); any other tablet is read by its pen interface's own
report descriptor (`arcen_usb_bridge::generic_pen`, chosen by
`host_pen_route` in `bridged_tablet::authorize`). Only a pen in a vendor
format no reader knows is refused, with its ids. A pen interface that also
declares a keyboard or mouse is read by the Pier alone
(`HidHostAdapter::with_host_read_interface`) and never published; with
nothing publishable no `hid-injector` child starts.
There is no proximity-only fallback and no vendor-driver detection. Where the
pen points is the shared path of
[ADR 0023](../../docs/adr/0023-one-native-tablet-pen-position-path.md):
`bridged_tablet::host_pen_sample` is the adapter (device units →
`arcen_input::tablet_pointer::PenSample`), `HostPenPointer` is glue over the
shared `PenPointerLead` and `HostPointerFeed`. Never map pen fractions to
pixels here; the injected event and the reported position use the same
scaling. The Deck draws the same pen dot as for a Linux Pier. Proofs: unit
tests here, and a real tablet in Chrome (Safari reports every pen as a
mouse).

## Native tablet: the Pier as USB host driver

[ADR 0022](../../docs/adr/0022-macos-pier-native-tablet-hid-adapter.md)
(Proposed). With the default feature `native-tablet` the session runs the shared USB
host driver (`arcen_usb_bridge::HidHostAdapter`) over the Deck's bridged
tablet and the existing `hid-injector` child, started as
`hid-injector --bridged-usb`, presents one `IOHIDUserDevice` per HID
interface. `bridged_tablet.rs` is the session side, `input/bridged_hid.rs`
the child. Release Piers carry it and offer it when signed
`--with-virtual-hid` (the entitlement is the gate). Every tablet's pen is
read by the Pier and posted as CoreGraphics tablet events with pressure: a
known model (Intuos5 touch L) by its dedicated reader (ADR 0022 §14.1), any
other by the generic reader (ADR 0023 amendment 2026-11-15).
`probe-bridged-hid` writes the Wacom mode switch, so it is built
only with `--features lab-bridged-hid-probe`.

- **First connection.** Devices hot-plug into the running Aqua session, the
  Deck names its tablet in the same connection's client hello, and the hello
  waits (≤ 3 s) for a capability probe still running instead of refusing.
  Keep all three: a hello that says "still checking" is a lost first
  connection.
- **Creation needs the responsible app's Accessibility**: the
  same signed binary creates devices when started from a terminal that holds
  it, and is refused as its own launchd job on a Mac where the app has no
  grant. In the product the responsible app is the Agent Helper.
- **Published devices are system-wide.** There is no seat to confine an
  `IOHIDUserDevice` to, so only pen digitizer and vendor interfaces are
  published (`bridged_tablet::PUBLISH_POLICY`, shared `publishable`), never a
  keyboard, keypad or mouse, nor anything on Apple's own vendor pages
  (`APPLE_EVENT_PAGES`: vendor keyboard `0xFF01` is Spotlight, Launchpad, Fn
  and brightness), and `SessionTablet` kills the device owner the
  moment the console leaves this agent's account (`ConsoleWatch`, re-read
  every 100 ms and before forwarding USB traffic). Keep both: without them a
  Fast User Switch hands the next account a live keyboard.
- **macOS rewrites `Transport` to `"Virtual"`** for an unprivileged creator,
  and the tablet maker's driver (Wacom Tablet 6.4.9) does not open the
  bridged devices, so pressure comes only from the Pier's own reader below.
- **Pressure: the Pier reads a known pen itself (ADR 0022 §14).** Part of Native tablet, no extra feature. For a
  model the shared reader knows (`arcen_usb_bridge::IntuosPenReader`,
  `HOST_DECODED_INTUOS_MODELS`, today the Intuos5 touch L only) the session
  reads the pen's Wacom mode (`GET_REPORT(Feature 2)`), switches it
  (`[2,2]`), reads the pen interface's packets instead of handing them to
  the published device, and posts CoreGraphics tablet events through
  `InputSession::apply_host_pen` — the route Wacom's own driver uses (its
  `com.wacom.IOManager` imports `CGEventPost`). When the attachment ends with
  the Deck still connected it puts back the mode it read (the request is
  left to finish, not cancelled); the Deck's hand-back reset restores the
  power-on mode in any case. Any other model keeps the published HID device
  and the no-pressure notices. The Deck is told `HOST_PEN_NOTICE`.
- **The cursor follows the pen on the Deck.** A bridged tablet moves only
  this host's pointer, so for a Deck that declared `cursor_position_v1` with
  a local cursor the single-display stream reports where each posted pen
  sample put the pointer (`bridged_tablet::HostPenPointer`, shared
  `HostPointerReporter`: first rest position never sent, ≤ 120 Hz, newest
  wins) as `CursorPosition` records; the Deck draws its cursor there until
  its own mouse moves. `cursor_mode_result.cursor_positions` says so.
  The daemon relays them through the shared `CursorPositionRelay`
  (`PierLaneRelay`). Multi-display sessions report none yet (ADR 0022
  §14.1).
- The ignored end-to-end tests drive the emulated Intuos5: with the host pen
  reader they **post pen events with pressure on the Mac that runs them**.
  Never run them on a Mac someone is using; `probe-pen --intuos5` presses
  too — run it only with a window you own proven topmost under the middle
  half of the main display.
- Prove it with the ignored end-to-end test
  `a_bridged_tablet_is_published_as_hid_devices_fed_and_torn_down`
  (`ARCEN_E2E_PIER_PROGRAM=<signed Pier binary>`, run from a terminal
  with Accessibility; `ARCEN_E2E_TABLET_HOLD=1` holds the devices for 60 s;
  `ARCEN_E2E_TABLET_CONSOLE=login-window|other-user` then hands the console
  away in-process and asserts the devices go)
  and look from outside with `ioreg -r -c IOHIDUserDevice -l`, `hidutil
  list` and `arcen-pier-macos probe-bridged-hid [--mode-switch] [--count S]`
  (a Pier built with `--features lab-bridged-hid-probe`).
  The test hovers the emulated pen and never clicks.

## Forwarded HID devices (ADR 0030 decision 6)

A Deck's admitted game controllers and vendor devices are published like a
tablet's interfaces, each device by its own `hid-injector --bridged-usb
--forwarded` child (`device_owner.rs`). `forwarded_devices.rs` is the I/O:
the `usb_hard_devices_v1` records (`usb_device_attach`, `usb_device_detach`,
`usb_device_result` ahead of the first URB), routing completions by
generation (shared `completion_route`), and Level 2 records for every
decision. `bridged_tablet::SessionTablet` carries both, under one console
watch: when the console leaves the account, every child is killed.

- The decisions are shared: `admit_forwarded_device` on
  `ForwardRoute::MacosHidUserDevice` (publish policy `GameAndVendorOnly`),
  `PierDevices`, `arcen_input::forwarded_hid::ForwardedHidSession`, and
  `bound_driver_verdict`. Do not add policy here.
- **The driver check is in the child** (`input/bridged_hid.rs`,
  `DriverCheck::BoundDrivers`), on the shared `DriverGate`: it reads the
  classes under each device's `IOHIDInterface` (`IOUserClass` for a driver
  extension) every 250 ms, with `IOServiceWaitQuiet` saying whether macOS
  is still matching, and answers `Ready` only once every gate keeps its
  device (inert reads, quiet, for `DRIVER_SETTLE`: a driver may defer its
  matching); then rereads every second. Every report passes the gate. The
  session starts interrupt transfers only after `Ready`. A tablet's child
  (`DriverCheck::Off`) is unchanged.
- Prove it with a signed build (the entitlement is the gate) from a
  terminal with Accessibility: `ioreg -r -c IOHIDUserDevice -l` shows what
  bound. Never run unfiltered Pier tests on a Mac someone uses.

## The login window: what is measured, and what is not claimed

The login window is a different GUI session, not a logged-in one. Reaching it
takes four things together:

1. **The agent in both sessions.** A LaunchAgent with
   `LimitLoadToSessionType = [Aqua, LoginWindow]`; Apple's own
   `com.apple.screensharing.agent` does the same. launchd starts the
   LoginWindow instance as root. Its first window-server connection can fail
   when it starts in the same second as `loginwindow`, and that failure sticks
   for the life of the process. So the agent exits with 75 and launchd starts a
   fresh one.
2. **The privileged daemon** it attaches to over the agent socket
   (`agent_relay`).
3. **Virtual HID for all input: keyboard and pointer, never `CGEvent`.** This
   was measured. The first `CGEventCreateMouseEvent` the root agent
   made there never returned: a stack sample showed `SLEventCreate →
   CGSEventSourceForID → CGSEventSourceShutdown` waiting on a mutex no other
   thread held. It froze the whole session, not only input. The login window's
   backend is therefore `InputBackend::VirtualHidOnly`, whatever
   `input_backend` says. The `hid-injector` child owns a boot keyboard and an
   absolute pointer, both described in `arcen_input::hid_reports`. The absolute
   pointer measured exact, with no acceleration. A signed-in desktop's
   agent uses its configured `input_backend` again.
4. **An authorization plug-in**, in `/Library/Security/SecurityAgentPlugins`,
   for single sign-on into the login exchange. This one is *not* built.
   Signing in means typing the password into the streamed login window, which
   works.

**The agent registers before it touches Core Audio or VideoToolbox**
(#597). `VTCompressionSessionCreate` reaches Core Audio: on macOS 26 it
creates a reactions observer that enumerates capture devices, and the
process's first Core Audio call connects it to `coreaudiod`
(`HALC_ProxySystem`). A wedged `coreaudiod` holds that call for as long as
it is wedged; when the agent made it on its main thread before registering,
no Deck reached the login window. Now `warmup::start` makes the first Core
Audio call and the encoder probe on a thread of its own, `serve_one` waits
for them at most `DECK_WAIT` before anything of the session touches Core
Audio or VideoToolbox and refuses the Deck with a reason, and the watchdog
`_exit(75)`s an agent whose warm-up runs past `REPLACE_AFTER` or whose
executor stops after Core Audio restarted under it (shared
`arcen_session::native_warmup`). Only the agent starts the watchdog,
because launchd starts it again, and an agent whose watchdog thread cannot
start exits 75 before it admits a Deck (`warmup::replace_without_watchdog`); `serve` has nothing to restart it, so its
refusal asks for a restart (`Recovery::Manual`) instead of promising one.
Never add a Core Audio or VideoToolbox
call before that gate. Reproduce on a lab Mac with `kill -STOP` on
`coreaudiod` and a restarted login-window agent, and always `kill -CONT` it
afterwards.

**Signing in is a hand-over, not a disconnect.** The login-window session ends
when someone signs in, so its hello sets `login_window: true`
(`AdvertisedCapabilities::login_window`, taken from `SessionPolicy`). A Deck
that sees that session close holds its last frame and reconnects. The daemon
then attaches it to the signed-in user's agent, which registers within about
two seconds. Keep the flag truthful: a signed-in desktop that claimed it would
make the Deck keep credentials it should have dropped.

**A sign-in nobody follows is locked.** The login window's agent dies with
the sign-in, so it cannot guard what it signed in. The service does: when a
Deck's granted attachment to the login window ends and the console moves to
an account within the shared attribution window
(`console_session::streamed_sign_in`), `AgentRegistry::follow_streamed_sign_in`
hands the first parked agent of that account `ServiceMessage::HoldSignIn`
with what is left of `HANDOVER_GUARD`. The agent holds it as a lock-screen
hand-over (`hold_streamed_sign_in`, its lock guard armed): a Deck of the
account takes it over, and none locks the session. Only an attachment that
already streams (`StreamingSession`, counted from `HandoverTakeover::commit`)
declines it; one still being set up can end without a lock, so it takes the
hold over in its commit instead. Both guards then write the account's one
attachment record, and only the last of them removes it (shared
`owner_death::RecordHolders`), so neither leaves the other's Deck without a
record. A first sign-in starts
the account's agent late (about 90 s measured), so the service keeps asking
for `HOLD_DELIVERY`; it runs as `_arcen` and can never lock the session
itself.

**Consent is not headless.** Screen capture at the login window raises a
consent prompt in the root context. Until someone at the machine answers it,
ScreenCaptureKit delivers a few frames and then stalls. TCC consent is per user,
and the login window has none. Consent prompts must therefore be raised and
answered while somebody is logged in.

## Joining the user's session (ADR 0025)

* **Disconnect locks.** When a signed-in user's Deck session ends, the agent
  locks the session (`screen_lock`: the system's Lock Screen,
  `SACLockScreenImmediate` found with `dlsym`, proved from
  `CGSessionCopyCurrentDictionary`'s `CGSSessionScreenIsLocked`), then drops
  the virtual displays, then releases the sound (`DETACH_STEPS`). Not the
  login window, not `serve` (it would lock the developer's own screen), and
  not a console another account took over (`Departure::SessionChanged`).
  There is no public unlock after a password check: a returning Deck signs
  in at the streamed lock screen. A lock that is refused is asked again
  every 5 s for at most `UNLOCKED_GRACE`, desk privacy or not (shared
  `console_session::lock_wait`), and an ending that leaves the desk
  unlocked is logged as an error. Under `privacy.desk = "required"` a
  private desk is never given back unlocked (`WaitingDesk::Required`):
  past the grace it stays dark with its input blocked, the refusal is
  logged once as an error (later refusals are debug lines), the slot is marked (`set_lock_refused`) so a
  Deck that signs in is refused `HostLockRefused` (worded as busy), and
  the lock is asked for every `HELD_LOCK_RETRY` (30 s) until it comes or
  the console leaves the account. A private desk holds the session slot
  for that wait; a desk that was not private shows the session
  anyway, so it offers the slot (`SessionAdmissionRuntime::offer_yield`)
  and an authenticated Deck that finds it taken asks for it
  (`request_yield`), waits up to `YIELD_WAIT`, and is served, ending the
  wait. Which of these a Deck that finds the slot taken gets is the shared
  claim's (`session_admission::SlotClaim`, `claim_slot` in `session.rs`):
  the holder reports its account and relay id (`record_holder`) and,
  once its stream ends however it ended, that its Deck has left
  (`AdmissionGuard::departed`); a newcomer waits up to `DEPARTURE_WAIT`
  for that teardown, and asks the service (`incumbent_check`, answered by
  `AgentRegistry::prove_incumbent`) whether a same-account Deck that still
  holds the slot is alive or silent. Never refuse a newcomer as busy
  because a Deck that has left still holds the slot (#528). Whether the console is still this account's is read fail-closed
  (`console::console_is_ours`, shared `console_still_ours`: the console
  user, or this session's own `kCGSessionOnConsoleKey`), so a failed read
  never skips the lock.
* **A Deck that leaves before its hello has left** (#589, as the Windows
  Pier's #578). Its lanes are granted at `auth_result`, so the network
  service's lane relay can reach the agent before the Deck's
  `client_hello`: an input lane that ends is followed by the relay's own
  `key_reset_modifiers`. The handshake (`session::receive_client_hello`)
  passes over what is moot before streaming (shared
  `arcen_transport::quic::moot_before_streaming`), and a close before the
  hello is `HandshakeError::LeftBeforeHello`, never a failed sign-in. That
  includes a Deck gone before the agent greets it: the relay closes at once
  on a clean quit, the `server_hello` send fails, and `exchange_hellos`
  reads the close back (anything else stays a transport error):
  `end_before_hello` locks first through the shared hand-back
  (`StreamEnd::TransportLost`, `Departure::DeckLeft`), or abandons a taken
  lock-screen hand-over, and the agent parks for the next Deck. Never let
  a relay record fail the handshake.
* **A locked session is a sign-in surface** (ADR 0025 §15, PD-045, shared
  `lock_screen_sign_in`). A `CGVirtualDisplay` made while the session is
  locked cannot be removed until that lock ends (the window server answers
  "not found"; the display outlives its process). So a Deck that attaches
  to a locked session, or to one whose lock state could not be read in
  `LOCK_READING_ATTEMPTS` tries (#712 R5-23), gets the existing display, no
  virtual display (a
  Match My Layout request gets its primary monitor there, the rest omitted:
  `multi_monitor::admit_on_existing_display`), and a hello that says
  `login_window`; the unlock (read twice, on the console)
  ends the attachment as `Departure::SignedInAtLockScreen`, which does not
  lock, and the Deck follows it into the desktop. The desk stays private and
  the lock guard armed through the hand-over (`hold_handover`); no Deck of
  the account back within `HANDOVER_GUARD` locks the session. A Deck that
  comes back takes it (`HandoverTakeover`) and commits only once it streams;
  any earlier end locks first (`abandon`, or the drop).
* **Stop Sharing ends the attachment, never the session.** Since macOS 14
  every `ScreenCaptureKit` stream shows the system's "Currently Sharing"
  menu-bar item with **Stop Sharing**, which anyone at the desk or on the
  stream can press. `stream:didStopWithError:` keeps the error's domain
  and code (`StreamStop`), and only `SCStreamErrorDomain` -3817 (a person
  pressed Stop Sharing; shared `stream_end::capture_stop_cause`) ends the
  stream as `CaptureStopped`: the Deck gets the close reason
  `DECK_REASON_SHARING_STOPPED` and does not reconnect, `SESSION_END` says
  `capture_stopped`, and the ordinary hand-back locks for
  `Departure::CaptureStopped` and releases the guard (`end_attachment`).
  Never restart the capture: someone stopped sharing on purpose. Every
  other stop (the system's own, -3821; a lost window-server connection,
  -3805; a display gone) is a capture failure: no close reason,
  the Deck may reconnect, the session is locked.
* **The Pier's displays are never a mirror** (#842, PD-056, shared
  `arcen_outputs::display_mirror`). macOS saves a person's Mirror choice
  against the identity every display this Pier creates shares and applies
  it about 10 ms after creation; a mirror's slave is not listed by
  `ScreenCaptureKit`. `display_mirror::keep_extended` takes a created
  display out of the set (`CGConfigureDisplayMirrorOfDisplay` to
  `kCGNullDirectDisplay`, completed `kCGConfigurePermanently` so the saved
  set is rewritten) before capture, in the agent and the display child, and
  `MirrorWatch` does the same every 500 ms during a session. A set-up that
  cannot is refused with `display_mirrored` before anything is armed or
  shown (`HandshakeError::DisplayMirrored`; a Match My Layout set-up, which
  is admitted with the sign-in, is refused as `multi_monitor_refused` whose
  reason is `display_mirrored`, `MacOsMultiMonitorError::DisplayMirrored`,
  after a second check once the displays settled); a capture start that finds the
  display mirrored ends `StreamEnd::DisplayMirrored`, with the same close
  reason, and locks as every departure does. Only the Pier's own displays
  are touched.
* **The Deck's primary is the main display** (#843, PD-057, ADR 0025 §6,
  shared `console_session::attached_desk`). `attached_desk::DeskArrangement`
  places the Deck's primary at the origin and makes every non-Pier display
  a lit mirror of it when the desk is shown, in one transaction
  completed `kCGConfigureForSession` (never `Permanently`: nothing is saved
  against the panel identity), and reads it back. A private desk is never
  mirrored (F-01): `lead_private_desk` moves it beside the Deck's displays in
  the handshake (#1106), before `desk_privacy` darkens it. Keep that order: a
  display transaction resets the transfer tables and lights a dark desk
  (measured). A Deck whose display is not main is told
  (`HostNotice::HostDisplayMain`, ED-0020).
  `DeskArrangement::arrange_and_place` keeps the desk while its give-back is
  owed and reads the places again after a failure. When it is owed and that
  reading fails too, no stream and so no input starts: the Deck is told
  `capture_start_failed` and the hand-back locks and gives the desk to the
  guard's recovery (#1107). The handshake only plans it (`DeskArrangement::apply`, held in
  `Handshake::desk_arrangement` or Match My Layout's `MacOsVirtualDisplays`)
  and changes nothing at the desk; it is applied once the lock guard is
  armed and the attachment recorded (`DeskArrangement::arrange`, shared `ATTACH_STEPS`,
  `mirrors_desk`, A1-03), so an agent that dies before then leaves a
  person's mirror sets untouched, and only after the last refusal before
  the stream (`serve_one`, A3-05), so no refusal lets the guard and its
  record go while the desk is arranged. `arrange` reads the desk again then,
  so what is given back is the desk as it was when it changed (A3-08), and
  keeps those mirror sets beside the record, staged and renamed whole,
  before the transaction; when they cannot be kept the desk is left as it
  is (A3-06). Match My Layout's displays then take
  their new places for input, all of them or none: a place that does not
  read back gives the desk back to the places the handshake proved
  (`take_arranged_origins`, A3-09). Arranged, it is held in
  `Handshake::desk_arrangement`, declared before the displays so it is
  given back first (mirror sets and the Pier displays' places, one
  transaction, read back and made again up to three times; the kept mirror
  sets go only once it is). A give-back that still fails hands the desk to
  the lock guard before the admission goes (`LockGuard::hand_to_recovery`,
  A3-07), which gives it back from the kept mirror sets as after an agent
  that died, including a desk display the Pier's departed display left
  mirroring nothing; the lock guard and a restarted agent call
  `release_left_behind` after `lock_after_owner`, whatever the desk's
  privacy or the lock's outcome. Never arranged at the lock screen, the login
  window or in `serve`. The direction is always desk-mirrors-Pier; the
  reverse is #842.
* **An agent that dies locks too** (`lock_guard`, shared
  `console_session::owner_death`). A session is served only when the
  shared `OwnerDeathCover` admits what was armed (the guard, the record, or
  both); with neither it is refused with `DECK_REASON_UNCOVERED` before the
  desk is touched, as on the Windows Pier (#712 R5-10). For each Deck attached
  to a signed-in session, the agent starts `lock-guard`: the same binary, in
  its own process group. launchd sends `SIGTERM` to a dead agent's process
  group and only that group; this was measured with a `KeepAlive` agent
  killed by `SIGKILL`. If the guard's pipe closes without a release, it
  darkens the desk (when the desk was private), locks, proves the lock and
  gives the displays back, writing nothing to its stderr (the dead
  agent's) until the lock is decided. The guard and a restarted agent wait
  as the live hand-back does (shared `lock_after_owner` over `LockWait`):
  under `privacy.desk = "required"` (`lock-guard --required`) a desk whose
  session refuses to lock stays dark past the grace until it locks or the
  console leaves the account. The agent also writes
  `~/Library/Application Support/Arcen/Pier/deck-attachment`, naming the
  security session (public `SessionGetInfo(callerSecuritySession)`: the
  audit session every process of the login session shares, and the `asid`
  of launchd's `gui/<uid>` domain a restarted agent starts in),
  `kern.bootsessionuuid` and the uid. A restarted agent that finds its own
  session's record locks before it serves anything (shared
  `startup_recovery_in`). It fails closed: only a missing record is no
  record (any other read error locks), the record is removed only once the
  session is locked, and a record of another login session of this boot
  and account (an agent started over SSH) is left alone; only a new boot or
  account makes it stale. Never read the session from
  `CGSessionCopyCurrentDictionary`'s `kCGSSessionIDKey`: that dictionary
  does not carry it (macOS 26), and no record would be written. Between the death and the lock screen the desk's input
  is not filtered, because the tap's Accessibility grant is the agent's.
* **A change of account goes through the service** (`handover.rs`, shared
  `session_handover`, ADR 0025 §13). An agent serves only its own account,
  and a person's agent is never handed another account's password: the
  service refuses that sign-in before forwarding it (`SignInGate`, shared
  `credential_route`, #712 R5-03), with the "someone else is signed in"
  words. An `auth_response` whose account the gate cannot read is refused
  too, never forwarded with its credential. So a person's agent no longer proves another account, and no
  `AgentMessage::SwitchCandidate` comes from one; the graceful logout is off
  anyway (below). With `platform.service_checks_sign_in` (R5-03's second
  step, off until #708 L26) the service checks passwords itself, builds the
  candidate from its own check, and gives a signed-in account's agent a
  grant answering the agent's own challenge instead of the credential
  (`crate::sign_in_grant`, shared `credential_route::GrantChallenges`).
  That agent's successful `auth_result` counts (the ledger's admission, the
  lanes) only after the service issued the grant for this attachment, and
  its own `SwitchCandidate` is refused (shared
  `agent_relay::ConnectionSignIn`). The relay decides on an agent's
  message by its decoded type and fields, as the Deck reads them, never by
  raw text, and refuses one that is not a plain object before the
  attachment (`agent_sign_in_claim`), and an `auth_result` the Deck cannot
  read (shared `read_auth_result`, which the Deck reads with too). On every
  path an agent's success or `SwitchCandidate` counts only after the Deck
  answered on that connection, and a `lane_attachment` (or anything a Deck
  could read as one) from the agent ends the relay, before or after the
  attachment: only the relay's transport grants lanes. The
  agent's code that answers `SwitchCandidate` instead of `auth_result` for
  a Deck that sent `account_switch_v1`, and shows that account nothing,
  stays for the default path. The service (`_arcen`, never root) keeps the one
  `SwitchLedger` and decides from the facts: the console user record
  `State:/Users/ConsoleUser` through `scutil` (account, window-server
  session, audit session, unique session id), `kern.bootsessionuuid`,
  Arcen's attached Decks, and from `netstat` established connections to
  Screen Sharing, Remote Management and VNC servers (TCP 5900-5909), the
  remote workstation protocol (TCP/UDP 4172) and third-party relay ports
  (5938, 7070, 21115-21119); a product on another port is not seen.
  Every sign-in an agent accepts is checked against the ledger before its
  lanes are granted, and every grant and every end of an attached relay
  moves the attachment epoch.
* **The graceful logout is not offered yet** (`GRACEFUL_LOGOUT_ROUTE` is
  off): another account is refused with the shared `PierCannotSignOut`
  (`console_other_user`). The route is built — `ServiceMessage::SignOut`
  to a *parked* agent of the target account, `kAEReallyLogOut` to its own
  `loginwindow` addressed by pid (by bundle id the Apple Event daemon
  answers `procNotFound`), the exact session's absence from the console
  user record as proof, then the same Deck at the login window's agent
  with the `auth_response` it sent (a Deck answers once per connection,
  before its attachment: any later `auth_response`, and any after the
  attachment, ends the relay unforwarded, `ConnectionSignIn::deck_answer`) — but on macOS 26.5.2 it has not yet
  logged a session out. Without `com.apple.security.automation.apple-events`
  on the helper, tccd refuses its Apple events and `loginwindow` ignores
  them. With it (lab build only), `loginwindow` received
  `kAEReallyLogOut` and a new account's first-login session (Setup
  Assistant and system dialogs open) was still there after two minutes,
  reported as `logout_vetoed`; its owner's Deck was refused meanwhile with
  `console_session_changed`. `osascript` got `errAEEventNotHandled`
  (-1708) from `loginwindow` for `kAEReallyLogOut` and `kAELogOut` against
  a locked session. Turning the route on needs that entitlement (a
  Release/Security change) and a lab proof on an ordinary session. `AEDesc` is
  two-byte packed (`AEDataModel.h`): a naturally aligned copy killed the
  agent on its first request. Never `bootout gui/`, never kill a process,
  never force.
* **Awake while serving.** Every connection declares user activity first (a
  sleeping display is not an active one, and the inventory would be empty),
  and a session holds a `PreventUserIdleSystemSleep` assertion (`power`).
* **One sign-in throttle per Mac.** Each agent is its own process, so the
  network service applies the shared throttle to the `auth_response` it
  relays and learns the outcome from the agent's `auth_result`
  (`relay::SignInGate`). The agent keeps its own for `serve`.
* **Desk privacy** (`desk_privacy.rs`, opt-in
  `platform.desktop.deskside.enabled`, as Windows): armed after the session
  is admitted and before anything is shown, for a signed-in user's agent
  only. Input: an active `CGEventTap` at `kCGHIDEventTap` passes only events
  the window server attributes to this process
  (`kCGEventSourceUnixProcessID`; hardware and virtual HID read `0`), so it
  needs the Accessibility grant keyboard input has and refuses
  `input_backend: virtual_hid`. Displays: an all-zero
  `CGSetDisplayTransferByTable` on every display but the Pier's own virtual
  ones (vendor `0x3456`), read back, re-asserted every 100 ms; a display
  lit for 2 s ends the session (shared `PrivacyWatch`). A tap the window
  server disabled is re-enabled and read back on the same check; one that
  stays disabled is the input's own verdict (`watched_part`, never hidden
  by dark screens) and ends a `required` session. A filter start that
  timed out is never joined and holds the one start permit until its
  thread returns; the next start is refused meanwhile. Hand-back: lock
  (retried every 5 s, at most `UNLOCKED_GRACE`; under `required`, until
  it locks), displays, sound, input (the privacy joins on their own thread,
  awaited in order, off the agent's shared executor); kept transfer tables
  are forgotten only for a display that reads back lit or is gone; a
  console that leaves the account for three readings gets the desk back and
  ends the session with what the shared `WatchVerdict::deck_refusal` says
  (read fail-closed, `console::console_is_ours`, as the lock reads it):
  `console_other_user` (naming the account) when another account holds it,
  `console_session_changed` when the login window does, never
  `console_privacy_unavailable`, which is only for a display that stayed
  lit; a panic locks first. Both die with the process; the
  lock guard below locks the session after them. Not covered: Secure Event Input hides keystrokes
  from taps; Siri, Voice Control and dictation act through accessibility;
  DisplayLink/Sidecar/AirPlay displays are fed by capture. `probe-desk-privacy [--listen S] [--blank S
  --capture]` measures it from the Aqua session: hardware events read pid
  0, the probe's own posts read its pid, and `--capture` shows whether
  `ScreenCaptureKit` reads before the table.

**Apple publishes no contract that third-party code may capture the login
window.** Every piece above is documented on its own, but the combination is
observed practice. Cold-boot operation after a reboot, across macOS versions,
remains unqualified. It is a Release/Security decision before it is a supported
claim.

## Pairing and status (ADR 0033, #1051)

The Pier adds only storage and wiring for pairing and the `paired-peers` admin
command (`main.rs` calls the shared `run_admin`). Ordering matters on macOS: the
service serves a connection that states a peer purpose in its opening
preface (status, pair, broker_pair; `LanePurpose`) **before any agent is
attached** (`serve_peer_purpose` in `relay.rs`), so none of them starts,
attaches or wakes the console user's agent. There is no timed peek: an
ordinary Deck states no purpose and pays no wait. A pairing-only sign-in needs `platform.service_checks_sign_in` (PD-059).
Pairing on first sign-in (#1051) is one Pier, one broker; changing brokers
needs `paired-peers revoke-all`.
