# Shared/Architecture Ownership

**Owner role:** Shared/Architecture

> **Earned differences.** The public release (`scripts/ci/public-baseline.toml`)
> is the baseline; review every change against it. A bug fix here is a Fix: at
> most 30 product-code lines in 3 files, no contract change (signature, return
> meaning, ordering, timeout, spawn, `Drop`), with evidence, a test and the
> platform build run. Anything larger stops until the maintainers agree. Rules:
> root `AGENTS.md`, "Earned differences"; check: `scripts/ci/check-fix-budget.py`.
> A user's report is handled as root `AGENTS.md`, "When a user reports a
> problem", says.

This role owns all shared APIs, dependency direction, protocol compatibility,
transport abstractions, identity boundaries, entitlement interfaces, session
models, and reusable test support under `shared/`.

**Current state.** `shared/protocol` (`arcen-protocol`),
`shared/input` (`arcen-input`), `shared/media` (`arcen-media`),
`shared/keel` (`arcen-keel`), `shared/telemetry` (`arcen-telemetry`),
`shared/observability` (`arcen-observability`), `shared/identity`
(`arcen-identity`), the default
`shared/session` (`arcen-session`) surface (the Piers' direct-resume
authority, `resume_registry`, is behind its opt-in `resume-registry`
feature), and
`shared/transport` (`arcen-transport`, dependency-light TLS core by default),
`shared/usb-bridge` (`arcen-usb-bridge`, safe Hard USB policy/state core),
and `shared/deck-core` (`arcen-deck-core`, the portable Deck, ADR 0024)
are live and in workspace `members`.
`arcen-observability` is the OS-free
tracing and bounded-I/O runtime, and holds the validated budget of a Pier's
native-event excerpt (`event_excerpt`); `arcen-telemetry` remains pure.
See `docs/adr/0004-platform-scope.md` and `docs/architecture/transport.md`.

Validate with `python3 -m unittest scripts/test_validate_observability.py`,
`cargo fmt --all --check`,
`cargo test --locked -p arcen-deck-core -p arcen-identity -p arcen-input -p arcen-media -p arcen-observability -p arcen-outputs -p arcen-protocol -p arcen-session -p arcen-telemetry -p arcen-transport -p arcen-usb-bridge -p arcen-cp-ipc -p arcen-keel`,
`cargo clippy --locked -p arcen-deck-core -p arcen-identity -p arcen-input -p arcen-media -p arcen-observability -p arcen-outputs -p arcen-protocol -p arcen-session -p arcen-telemetry -p arcen-transport -p arcen-usb-bridge -p arcen-cp-ipc -p arcen-keel -- -D warnings`,
the same test and strict-Clippy gates for `arcen-deck-core` with
`--features runtime,egui,wgpu-presenter`,
the `arcen-media/software-h264-source` test and strict-Clippy gates on Rust
1.89+ with C++ and NASM,
`cargo test --locked -p arcen-transport --features quic`, the test and
strict-Clippy gates for `arcen-transport --features issuer` (the shared
certificate issuer), and the CI
`cargo tree --locked -p arcen-transport -e normal` proof that the default graph
contains no `quinn`, `tokio`, `tokio-util`, or `bytes` package line.
CI likewise proves the default `arcen-media` graph excludes OpenH264 and its
native build dependencies.
The matching local `arcen-outputs` purity proof is:
```sh
product_package_pattern="$(
  cargo metadata --locked --no-deps --format-version 1 |
    python3 -c '
import json
import re
import sys

metadata = json.load(sys.stdin)
product_roots = {"hosts", "clients", "packaging"}
names = sorted(
    {
        package["name"]
        for package in metadata["packages"]
        if product_roots.intersection(
            package["manifest_path"].replace("\\", "/").split("/")[:-1]
        )
    }
)
print("|".join(re.escape(name) for name in names))
'
)"
forbidden_pattern='(^|[[:space:]])(tokio|tokio-util|quinn|bytes|futures|async-trait) v'
if [ -n "$product_package_pattern" ]; then
  forbidden_pattern="$forbidden_pattern|(^|[[:space:]])($product_package_pattern) v"
fi
if cargo tree --locked -p arcen-outputs -e all | grep -E "$forbidden_pattern"; then
  echo "arcen-outputs unexpectedly includes a runtime or product dependency" >&2
  exit 1
fi
```
The `arcen-deck-core` purity proof is the same script with
`-p arcen-deck-core` and a pattern that also forbids the UI and GPU stack:
`(tokio|tokio-util|quinn|quinn-proto|bytes|egui|egui-wgpu|epaint|eframe|wgpu|wgpu-core|wgpu-hal|winit)`.
There is no single-platform `--workspace` build. `arcen-protocol`,
`arcen-input`, and `arcen-transport` retain crate-level `unsafe_code = "forbid"`;
`arcen-media` is crate-wide `unsafe_code = "deny"` with a single reviewed
OpenH264 raw `SetOption`/`GetOption` exception in `software_h264.rs`;
`arcen-observability` is crate-wide `unsafe_code = "deny"` with a single
reviewed exception, the Windows support-bundle file-identity adapter
(`support_bundle/native_identity/windows.rs`: read-only `FileIdInfo`,
volume-flag, remote-protocol and final-path queries). Shared manifests must
not reference `hosts/`, `clients/`, or `packaging/`.

Shared code behaves the same on every OS. An OS-conditional `cfg` in shared
production code (`target_os`, `windows`, `unix`, `target_family`…) needs a
`cfg_sites` entry on a row of `scripts/ci/platform-differences.toml` naming
the OS API or behaviour that forces it (or the gap it is), with the reviewed
count per enclosing function; `scripts/check_shared_contracts.py` fails
otherwise. See [`docs/architecture/platform-differences.md`](../docs/architecture/platform-differences.md).

Escalate public API, wire compatibility, trust-boundary, cryptography, and new
third-party dependency changes to Release/Security. Consult the maintainers
of affected consumers before changing shared behavior.

## Applied layout proof: what lives here (reuse before adding)

Whether the operating system applied the layout a Pier committed to is
`arcen_outputs::applied_topology::compare_applied_topology` (a committed
plan against a fresh observation; ADR 0010, amendment 2026-12-06). What to do
about a difference stays the Pier's, and the Deck's own check of the hello
(`arcen_protocol::served_layout`) stays separate.

Three layers, each checked on its own: the Pier's read-back of the operating
system before the hello (this comparison), the applied layout it publishes in
the hello's `multi_monitor_v1` sidecar, and the Deck's verdict on that hello
and on each first decoded frame. A Pier adds only the reader for its OS; the
Linux Pier on Mutter keeps its own shared virtual-output check:

| Pier | Reads | Adapter |
| --- | --- | --- |
| Linux, dedicated Xorg | `xrandr --query`: RandR order as capture ordinals, the exact screen | `session::randr_verify` |
| Linux, joined console | The console's CRTCs inside a screen that may be larger | `session::console_layout` (`compare_console_crtcs`) |
| Linux, Mutter | Its own virtual outputs: count, virtual, current mode, refresh (not this comparison) | `arcen_session::wayland_session::verify_virtual_outputs` |
| Windows | Capture-capable outputs on the selected adapters and each path's CCD turn; every active output for drift | `arcen_outputs::windows_settle`, `windows_topology::topology_drift` |
| macOS | `CoreGraphics` for the displays its child owns: mode pixels, places in points | `multi_monitor::prove_owned_layout` |

The record is PD-054 in the differences ledger.

## Match My Layout: what lives here (reuse before adding)

| Need | Use | Crate |
| --- | --- | --- |
| Whether a Pier offers it, and for how many monitors | `admission::offer_max_monitors` | `arcen-outputs` |
| Admitting a request against the offer this connection sent | `admission::{admit_offered, negotiate_offered, OfferedRegionPolicy}`; `negotiate_regions` | `arcen-outputs`; `arcen-media` |
| Which monitors to serve when the whole layout cannot be | `closest_fit::{closest_fit, closest_fit_planned}` | `arcen-outputs` |
| Which Windows output each monitor goes on when a provider made one for it (NVIDIA headless) | `windows_topology::{MonitorOutputBinding, PhysicalOutputInventory::with_bindings}` | `arcen-outputs` |
| The applied per-region media plan in the hello | `video::ResolvedMediaPlan::applied_media_plan_msg` | `arcen-media` |
| What a Deck asks a smaller offer for, and its notice | `runtime::multi_monitor::{bound_to_offer, negotiate_multi_monitor_v1}`; `display_note`, `multi_window::layout_note` | `arcen-deck-core` |
| Whether the served layout is the one asked for | `served_layout::{LayoutRequest, served_layout}` | `arcen-protocol` |

The sequence is
[`docs/architecture/match-my-layout.md`](../docs/architecture/match-my-layout.md).

## A Deck's requested desktop and a failed sign-in: what lives here (reuse before adding)

| Need | Use | Crate |
| --- | --- | --- |
| Which desktop a Deck asked for (a size, or the host's choice), and whether a single display's size is acceptable | `requested_desktop::{RequestedDesktop, validate_size, SizeLimits, choose_display}`, with the methods `RequestedDesktop::from_legacy_ceiling` and `RequestedDesktop::fit_capture` | `arcen-outputs` |
| Where each Match My Layout monitor goes on a virtual desktop, numbered in which order | `virtual_topology::{place_virtual_roster, RosterOrder}`; `plan_virtual_topology` adds a backend's limits | `arcen-outputs` |
| A created display's refresh and panel | `virtual_topology::{arranged_hz, RefreshCadence, panel_facts, PanelInput}` | `arcen-outputs` |
| What a failed sign-in is called | `session_failure::{classify, CommonFailure, AuthMethod}`; `session_setup::SetupRefusal::common_failure` | `arcen-telemetry`; `arcen-session` |
| A connection that ended before its sign-in answer | `lifecycle_fields::{PreauthEnd, session_preauth_end}`; `quic::{preauth_end, control_lane_end, ControlLaneEnd}` in the process that owns the connection | `arcen-telemetry`; `arcen-transport` |

Planned geometry is what these return; proved output is the applied-layout
proof above. A classified event is the shared name; the native detail stays
in the Pier's own log line. The remaining software differences in reading a
request are GAP-080.

## Display facts and fallbacks: what lives here (reuse before adding)

The decisions are shared; reading a display, setting a mode, pausing between
tries and keeping a journal stay the Pier's.

| Need | Use | Crate |
| --- | --- | --- |
| Which listed size to try when the exact one cannot be set | `mode_fit::{ranked_alternatives, shape_then_fit, FitProfile}`: `Calibrated` for the one served display, `ShapeThenFit` for each display of a shown layout. The exact size is always tried first, by the Pier; eligibility (even width, encoder limits, padding that must not overlap a neighbour) is the caller's | `arcen-outputs` |
| Whether an in-session restore of a mode succeeded, and whether to try again | `display_lease::{RestoreAttempts, RestoreEvidence, RestoreAction, VerifiedWithdrawal, mode_offer}`: three attempts in all; a withdrawn original mode excused only with proved topology and driver state | `arcen-outputs` |
| A refresh rate in whole hertz from a rational or millihertz | `display_truth::{rounded_hz, MILLIHERTZ}`; a rate of 0 or 1 is unknown only where a Pier's source says so | `arcen-outputs` |
| Restarting one failed monitor pipeline | `video::{MonitorRestarts, MonitorBinding, MonitorPipelineEnded}`: the same output and backend binding, a generation and run fence, the set sharing one `CaptureRestartBudget`, recovery proven by the restarted lane's keyframe, an atomic end when the budget is spent (#685). The Linux and Windows Piers use it (the Windows restart awaits its lab check, GAP-085); the macOS Pier does not yet (GAP-086) | `arcen-media` |

## Native tablet: what lives here (reuse before adding)

| Need | Use | Crate |
| --- | --- | --- |
| A pen's position from its own reports | `tablet_pointer::{PenSample, EvdevPenFrames, PenPointerLead, PenPointerHub}` | `arcen-input` |
| Whether a host remapped the tablet, and the scaling | `tablet_pointer::{PenMapping, x11_wacom_mapping, map_to_output}` | `arcen-input` |
| Telling the Deck where the host pointer is | `host_pointer::{HostPointerFeed, HostPointerReporter, HostPointerLayout}` | `arcen-input` |
| The Deck's lead decision and the pen dot | `host_pointer::{DeckHostPointer, PointerAuthority, led_pointer_mark}` | `arcen-input` |
| The wire record and its relay | `cursor_position::{CursorPosition, CursorPositionRelay}` | `arcen-protocol` |
| Is this device a tablet; may it be bridged | `tablet_claim`, `bridged_device_guard` | `arcen-usb-bridge` |
| What any bridged device is (input path, tablet, admitted HID device, refused); the HID view that hides a composite device's other interfaces; the administrator's `usb.hid_devices` policy and each Pier's forwarding route (ADR 0030) | `hid_admission::{classify_captured_device, classify_claimed_device, HidForwardPolicy, ForwardRoute, admit_forwarded_device}`, `hid_view::HidView` | `arcen-usb-bridge` |
| What a host may publish of a bridged device (tablet: `PenAndVendorOnly`; forwarded on macOS: `GameAndVendorOnly`), and which drivers a host may let hold a published device | `publishable`, `HidPublishPolicy`, `bound_driver_verdict` | `arcen-usb-bridge` |
| One connection's forwarded devices on a Pier: handles, remembered refusals, input held until the host's check, which bridge a Deck's completion goes to | `device_lifecycle::{PierDevices, InputGate, completion_route}` | `arcen-usb-bridge` |
| The Deck's list of devices it may forward, and when it may offer one | `hid_devices::{device_list, toggle, may_offer}` | `arcen-deck-core` |
| Udev rule and Xorg classes for a bridged device | `bridge_seat` | `arcen-usb-bridge` |
| Reading any tablet's pen (macOS and Windows Piers): generic reader, dedicated readers, the choice | `generic_pen::{GenericPenLayout, GenericPenReader}`, `wacom_intuos_pen::{IntuosPenReader, HOST_DECODED_INTUOS_MODELS}`, `host_pen::host_pen_route` | `arcen-usb-bridge` |
| One attachment on a Pier that reads the pen itself: USB host driver, reader, Intuos mode switch and restore, proximity release (`HidPublishPolicy::Nothing` for a Pier that publishes no device) | `host_pen_bridge::HostPenBridge` | `arcen-usb-bridge` |
| The same as wire frames and pen events, authorization, the Deck's tablet-mode wording, the host pointer the pen moves | `bridged_pen::{authorize, tablet_result, NativeTabletAttachment, BridgedPenSession, host_pen_event, HostPenPointer}` | `arcen-input` |
| Which Native tablet route a session takes (host driver or host decoded) | `joined_pen::{native_tablet_route, JoinedPenRefusal}` | `arcen-usb-bridge` |
| The proof that a joined desktop's typed input devices (keyboard, pointers, pen) reach it alone, and what a session does when it lapses | `joined_input::{prove_joined_device_confinement, classify_reader, JoinedDeviceFacts, JoinedInputGuard}` | `arcen-input` |
| What a host-decoded pen claims (decoded within carried) and the Deck's wording | `bridged_pen::{host_decoded_capabilities, host_decoded_notice, host_decoded_tablet_result}` | `arcen-input` |
| A Pier's answer to a requested tablet mode from both endpoints' claims: acceptance, active mode, reconnect bit, and a refusal that names the endpoint that failed (the Pier supplies only its proven host detail) | `negotiation::{tablet_mode_result, TabletRefusalNotices}` | `arcen-input` |
| The bridge engine | `exporter` (Deck: `UsbExporter::new` for a tablet; `UsbExporter::forwarded`/`verify_forwarded_device` for any other admitted device, shown through its HID view), `hid_host` (macOS and Windows Piers) | `arcen-usb-bridge` |
| A TCP USB/IP client's URB phase, bridged to the Deck's URB frames (one answer per URB, cancels, Linux wire status) | `usbip_bridge::UsbipUrbBridge`, after `usbip_op::UsbipOpEndpoint` (`UsbipExportedDevice::from_claim`) | `arcen-usb-bridge` |
| The Windows Pier's usbip-win2 route: qualified install, `usbip.exe` command lines, `usbip port`, the loopback peer rule, the proof that Windows made only allowed device nodes | `windows_usbip::{UsbipWin2Facts, attach_args, stop_reattach_args, parse_imported_ports, admit_peer, prove_nodes, expected_collections}` | `arcen-usb-bridge` |
| Emulated devices that are not tablets, for lab runs (a HID game pad, a game pad with DualSense ids, the colour panel's composite device) and their scripted input | `EmulatedHidDevice`, `EmulatedHidKind` (through `SyntheticDevice`) | `arcen-usb-bridge` |
| The Deck's USB component status and its wording | `native_component::{NativeUsbComponentState, NativeComponentFacts}` | `arcen-usb-bridge` |
| Framing between a Deck and its USB component (macOS helper, Windows service) | `component_ipc` | `arcen-usb-bridge` |
| Serving one Deck connection from a component | `component_session::{serve_session, UrbCodec}` | `arcen-usb-bridge` |
| How long a Deck may hold the tablet (console session/user lease, revocation) | `component_lease::LeaseAuthority`, `component_session::SessionRevocation` | `arcen-usb-bridge` |
| The Windows component's WinUSB package, claim journal and release/recovery plans; its service/pipe names; which attached tablet is prepared | `winusb_package` (`TabletPreparation`) | `arcen-usb-bridge` |
| The Deck's client of its USB component (handshake, URB relay, cancel-safe completions) over any stream | `runtime::usb_component::ComponentClient` | `arcen-deck-core` |
| Settings › USB forwarding: the component's line and action, the device list (rows, ticks, this Deck's default for every host), the saved choice and what a connection captures | `DeckServices::{native_usb_component_state, run_native_usb_component_action, usb_devices, forwards_usb_devices}`, `hid_devices::{ForwardChoice, ForwardSession, device_list, forward_plan}`, `screens::settings::NativeTabletComponent::view` | `arcen-deck-core` |
| The session's Devices menu: its rows and lines, live moves, hotplug, notices, the Connecting line, the session's own ticks through reconnects, devices held while the Deck retries | `session_devices::{SessionDevices, DevicesMenu, DeviceNotice, connecting_line}`, `screens::devices_menu::DevicesDriver`, `screens::menu::{MenuEntry::Devices, render_devices_menu}`, `runtime::usb::{hold_or_release, release_held_devices}` | `arcen-deck-core` |
| The Deck's pen once the host answered (a refused forwarded tablet stays on Tablet support) | `negotiation::deck_pen_mode`, `settings::session_pen_mode` | `arcen-input`, `arcen-deck-core` |
| A Deck's own pen, from the OS reading to the wire, the same on every Deck (ED-0001): the readings (`WindowsInkSample`, `AppKitPenPoint`/`AppKitPenProximity`), the pen model and clock, the mouse rule while it is in range; the gate, edges, pointer fallback and wire; who owns the pointer in every window | `deck_pen::{DeckPenSample, DeckPen, PenClock, route_mouse_while_pen}`; `input::pen_path::{PenSendMode, PenOutlet, pen_wire}`; `DeckRegionRuntime::pen_holds_pointer` | `arcen-input`; `arcen-deck-core` |
| Logging a bridge's traffic the same way on every Deck and Pier: the frame record and counters, the hook a sans-I/O engine reports frames through, the vocabulary and levels, the bounded Level 3 writer, pen button edges, USB/IP server decisions | `forward_trace::{ForwardTracer, ForwardCounters, FrameObserver}`; `usb_forward` (vocabulary); `usb_forward::{UsbForwardLog, PenButtonLog, UsbipNotes, admission, relay_line}` | `arcen-usb-bridge`; `arcen-telemetry`; `arcen-observability` |

The full map, with the platform adapters, is in
[`docs/architecture/pen-tablet-input.md`](../docs/architecture/pen-tablet-input.md#native-tablet-where-each-piece-lives).

## Pier reports and requests: what lives here (reuse before adding)

| Need | Use | Crate |
| --- | --- | --- |
| A Pier's network-path events (`NETWORK_PATH_*`) and their fields; the Pier only reads its adapter facts (sysfs, IP Helper) into a snapshot | `network::{NetworkSnapshot, NetworkPathChange, classify_ip}` | `arcen-telemetry` |
| A `quality_settings` colour request against the Deck's `client_hello` decode flags, the operator's policy and ceiling | `video::policy::{QualityColourPreference, resolve_quality_colour}` | `arcen-media` |
| A colour-matrix probe report's outcome, notes and UTC time (capenc and the macOS Deck run their own trials) | `video::probe_report::{ProbeOutcome, ProbeRowCore, recorded_at}` | `arcen-media` |
| A Pier support bundle: archive name, limits, TLS exclusions, logs and config (the Pier lists its own files) | `support_bundle::pier::{pier_archive_name, write_pier_archive}`, `Collector::{new_pier, note_pier_tls_exclusions, collect_pier_logs, collect_pier_config}` (feature `support-bundle`) | `arcen-observability` |
| The native-event excerpt a support bundle reads | `event_excerpt::EventExcerptLimits` | `arcen-observability` |
| A Pier's TLS material and its reload events (no per-Pier wrapper) | `HostTlsMaterial`, `ReloadOutcome::emit_then_result` | `arcen-transport` |

## Brokers, pairing, the crypto provider and the clock: what lives here (reuse before adding)

| Need | Use | Crate |
| --- | --- | --- |
| A TLS 1.3 configuration or QUIC endpoint (post-quantum key exchange, 256-bit suites). Never name `ring` or `aws-lc-rs` in a Deck or Pier | `tls::{crypto_provider, client_config_builder, server_config_builder, install_default_provider}` (ADR 0032) | `arcen-transport` |
| Broker messages: sign-in, machine list, refusal, and the test that a hello is a broker's | `broker::{BrokerSignInMsg, BrokerMachinesMsg, BrokerMachine, BrokerMachineStatus, BrokerRefusedMsg, BrokerValidationError, server_hello_is_broker, broker_server_hello}` in `shared/protocol/src/broker.rs` (ADR 0034) | `arcen-protocol` |
| The Deck's broker runtime and screens: sign-in, list, refresh, open with SNI = the machine and its own pin, sign-out; the password is wiped on drop | `broker::{BrokerController, BrokerRoute, BrokerNews, BrokerPhase, BrokerSessions}`, `screens` (feature `runtime`) | `arcen-deck-core` |
| Paired status: the token book, issue and revoke, the file store, the `paired-peers` admin command, the answer | `paired_status::{PairedPeerBook, FileStore, PairingPlan, PairedPeerSummary, StatusAnswer, run_admin}` in `shared/session/src/paired_status.rs` (ADR 0033) | `arcen-session` |
| Whether a Pier is free or in use for a status answer, without claiming anything | `session_admission` `observe_use` (returns `PierUse`), passed to `PairedPeerBook::answer` | `arcen-session` |
| A Deck's pairing and status query | `runtime::paired_status::{pair, query_status}` (feature `runtime`) | `arcen-deck-core` |
| Pairing on first sign-in (#1051, open): `via_broker`, the proof, pending entries and the one-broker rule go in `shared/protocol` (+ `WIRE.md`), `paired_status` and the deck-core broker runtime. Extend these; a Pier adds only storage and wiring | the ADR for #1051 when it exists | `arcen-protocol`; `arcen-session`; `arcen-deck-core` |
| The optional NTP clock: SNTP query, never sets the OS clock, the watcher and the comparability rule | `clock::{query_server, ClockWatcher, ClockStatus, ClockClaim, compare, Comparability, start_process_watcher, process_status}` in `arcen-telemetry::clock` (ADR 0035, reusing ADR 0026) | `arcen-telemetry` |
| What a Pier says about its clock: in the hello and restated every health window | `ServerHelloMsg.clock`, `HealthStatsMsg.clock` (`ClockClaimMsg`) | `arcen-protocol` |
| The Deck's encoder-output-to-decode estimate and its "clock not shared" reason | `frame_clock::{start_clock_check, FrameClockFacts, current_pier_claim, comparability, share_key, frame_age_ms, frame_age_row}`; the Stream Statistics screen | `arcen-deck-core` |

## Native tablet: one path

`arcen_input::tablet_pointer` is the one pen-position path for every Pier
(ADR 0023): `PenSample` (what a platform adapter produces), `EvdevPenFrames`
(evdev → samples, `SYN_DROPPED` resync), `PenPointerLead`/`PenPointerHub`
(pen leads in proximity under a whole-area mapping, otherwise the
platform's pointer), `x11_wacom_mapping` (the remap check), and
`map_to_output` (the X server's and Mutter's scaling). It feeds
`host_pointer::HostPointerFeed`; the Deck's mark is
`host_pointer::led_pointer_mark` (a bridged pen always gets the pen dot).
Platform code only reads devices and publishes; never add mapping or lead
logic under `hosts/`.

## The Deck core (`arcen-deck-core`)

The portable half of every Deck (ADR 0024). A platform shell
implements three seams and nothing else crosses the boundary:
`DeckServices` (clipboard, decode capabilities, microphone, network facts,
typed pen capture, build identity, the OS release (`client_os`; what it
decides is the `client_os` module), config/log folders, displays and colour
facts, time zone), `decode::VideoDecoderBackend` + `VideoDecoderFactory`
(native picture as an associated type; HEVC RExt 4:4:4 10-bit, P010/Y410;
frame-exact pictures for Exact still image fences) and
`present::VideoPresenterSink` (eight-bit and ten-bit dedicated presenters,
the canvas executor `execute` with `CANVAS_EXECUTOR`, ADR 0028: a sink that
states none never makes its Deck advertise `canvas_v1`,
`RefineCompositor` obligations on `present::RefineFrameTag`).

- The default feature is std, serde/serde_json, zeroize, getrandom,
  tracing and shared crates (arcen-transport TLS only) and is enough for
  settings, saved connections, pins, the reconnect controller and the other
  pure Deck logic. `runtime` adds tokio and
  `arcen-transport/quic` (session engine, lanes, media worker); `egui` adds
  egui only (shared screens); `wgpu-presenter` adds egui-wgpu and wgpu at
  the versions eframe already resolves. CI proves the default graph pure.
- Changing a seam trait changes every Deck: describe the change in the
  trait's docs and tell the owners of `clients/macos` and `clients/windows`.
- Seams are traits only; never add an OS call or `cfg(target_os)` branch.
- Stream Statistics rows come from `screens::statistics::stream_stats_rows`
  (`PresentRates`: confirmed presents, else the submitted estimate). A Deck
  adds only its own rows; it keeps its frame accounting and rendering.

## Shared consumer register

Each shared crate's `consumers.json` lists every package that uses it (Cargo
normal/build/dev dependencies, compiled-in shared files, installers that
embed a consumer, and `indirect` products that reach the crate only through a
non-shared helper), the separate product paths each one serves, and the
validation IDs from `scripts/ci/validation-profiles.toml` that protect each
path. The readable view is the generated
[`docs/architecture/shared-consumers.md`](../docs/architecture/shared-consumers.md).

- **Adding a product path, or a new dependency on a shared crate:** register it
  in that crate's `consumers.json` (stable path ID, real entry points, build
  profiles, validation IDs, owner), then run
  `python3 scripts/check_shared_contracts.py --write-report`. The default check
  fails on an unregistered or stale consumer, wrong features/targets, unknown
  IDs, missing entry points, or a stale report.
- **Changing a shared crate:** run
  `python3 scripts/check_shared_contracts.py --impact --base main --commands`
  and run, or obtain revision-bound evidence for, every listed validation of
  every affected consumer path — not only this crate's own tests. `--gate`
  with `--evidence FILE` fails while a mandatory validation lacks a `passed`
  result for the head revision.
- Removing a register row or catalogue validation changes what a shared change
  must prove; it needs review by the affected path owner. A validation dropped
  from the catalogue or from a path record, or weakened in the catalogue,
  keeps `--gate` closed until the owner passes `--acknowledge-retired ID`,
  even when the change touches no shared source.

## Shared video contract

`arcen-media` owns the portable colour vocabulary, complete video
configuration, degradation taxonomy, conversion maths, and READY/plan truth.
Platform directories choose and operate native capture APIs; they must not
duplicate these decisions.

- Keep eight-bit BGRA, packed RGB10, FP16-scRGB-to-SDR, and
  FP16-scRGB-to-PQ conversions as explicit source-specific functions.
- Transfer and primaries are first-class axes. Bit depth alone never means
  HDR, and a host may retain PQ/HLG only when its native provider proves an HDR
  source.
- `PlanDegradation` must report changes to matrix, primaries, transfer, range,
  depth, chroma, codec, fps, geometry, and cursor authority rather than hiding
  them in a platform adapter.
- Shared code may describe capture capabilities and conversion contracts, but
  must not import D3D11/WGC, X11/XShm, CUDA/NVENC, VideoToolbox, or Metal.

## Deck microphone on a Pier

`arcen_media::audio::microphone_ingress::MicIngress` is the one Pier-side
receiver for Deck microphone frames: parse, decode, order, exact silence,
counters and the stop latch. A Pier keeps only its native sink (who may hear
the PCM, its queue, deadlines and teardown proof) and reports each write as a
`SinkWrite` or `SinkFault` with its own error alongside. A Pier that
forwards frames to a decoder it does not own checks them first with the
decode-free `MicrophonePreflight` (the Linux network service). Never add a host
`MicrophoneDecoder::new` to a migrated Pier (`local-microphone-decoder` in
`scripts/ci/shared-contracts.toml`); see
[`docs/architecture/audio-input.md`](../docs/architecture/audio-input.md).

## Clipboard: four layers

1. **Admission and relay** (`arcen_media::clipboard`): policy, negotiation,
   `relay::admit_size` before any read or buffer, `relay::ClipboardItem::checked`
   for completed content once per trust boundary (`relay::ReceivedHostItem`
   for what a Deck receives, which never leaves it), and
   `relay::ClipboardOutbox`/`SharedOutbox` with its writer wake-up, the one
   newest-wins writer. Every Pier and Deck uses them (#628). Never build a
   product-local clipboard item, negotiation, size rule or outbound writer.
   Three rules in `scripts/ci/shared-contracts.toml` refuse one:
   `local-clipboard-item-state` (a product's own item, negotiation, outbox or
   transfer type), `local-clipboard-writer` (a product holding a
   `ClipboardCursor`, calling `into_cursor` or building a `ClipboardTransfer`,
   which is how a local pending+active writer comes back; a one-item helper
   link says why in a `// shared-contract local-clipboard-writer:` comment)
   and `pier-received-host-item`.
2. **Wire** (`arcen_protocol::clipboard`): offer/chunk schema, cursor framing,
   reassembly, expiry and abandoning a particular transfer.
3. **Deck controller** (`arcen-deck-core`): consent, baseline, echo identity,
   polling and the host notice. Do not build another Deck clipboard
   controller.
4. **Native adapters** (`hosts/`, `clients/`): clipboard ownership, thread
   affinity, native formats, change notification, wake-ups, lane capacity
   and deadlines, and nothing else (PD-017 in
   `scripts/ci/platform-differences.toml`).
