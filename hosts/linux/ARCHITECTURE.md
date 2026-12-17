# hosts/linux — `arcen-pier-linux` (Arcen Pier, Linux)

**Delivery:** Arcen Pier on Linux. Product surface. The single `arcen-pier`
binary dispatches capenc, audiocap, input-helper, session-launcher, and
session-agent subcommands.

## What this is

The native Rust control plane for a Linux workstation host: a QUIC/TLS 1.3 server, PAM/SSSD
authentication, per-user graphical session management, input injection (uinput), display
management, and supervision of the `arcen-capenc` capture+encode subprocess. No Python,
no ffmpeg in the app path.

## Design decisions

- Lessons encoded (the important ones):
  - **Dedicated Xorg per session on its own GPU head + logind seat activation** is the
    per-user model: the launcher starts a dedicated Xorg configuration with `OutputClass` +
    `ActivateSessionOnSeat`. A GNOME session on the shared root-owned `:0` does not work:
    the user's logind session is `Active=no`, Mutter fails
    `meta_later_add: assertion 'display' failed`, and GNOME crash-loops ("Oh no…").
  - **GPU head ↔ display ↔ capenc output-index rule:** up to four screens, each pinned to
    its own head (DVI-D-0..3); capenc `--monitor N` selects output index N-1.
    See `hosts/capenc/ARCHITECTURE.md`.
  - **Identity drop is ordered:** `setgroups → setgid → setuid`, then PDEATHSIG re-armed.
    Credentials travel over a private stdin pipe as `Zeroizing` bytes; PAM owned by the root
    session-launcher (`pam-client2`), validated via loginctl + `/proc/self/cgroup`.
  - **Resilient headless Xorg:** per-session config rendered into `/run`, never
    touches `/etc/X11/xorg.conf`. The template's NVIDIA `BusID` is a machine
    fact, so the packaged `/etc/arcen/xorg.conf` ships without one; the
    installer writes it from sysfs, and the Pier re-checks it in memory before
    every dedicated or probe X server (`display/gpu_pci.rs` →
    `arcen_outputs::xorg_gpu`). A stale `BusID` otherwise fails every session
    with `(EE) No devices detected`. The launcher reports the chosen GPU
    (`capture_gpu_pci` in its ready response); the Pier passes it to capenc as
    `ARCEN_CAPTURE_GPU_PCI`, and capenc opens CUDA with `cuDeviceGetByPCIBusId`
    so NvFBC, CUDA and NVENC share the X screen's GPU. The template trust rule
    (`display/xorg_template_trust.rs`: regular, root-owned, not group/other
    writable, opened `O_NOFOLLOW`) is shared by the launcher, the head probe,
    and the installer.
  - Reasoned WebSocket close frames (UTF-8-safe 120-byte truncation) for
    `persistent_session_busy` / `graphical_session_setup` instead of bare `Close(None)`.

## Rules — what it must be (invariants)

1. Depends on `arcen-capenc`, `arcen-input`, `arcen-media`, `arcen-protocol`,
   `arcen-session`, and `arcen-telemetry`; spawns `current_exe() capenc` as a
   subprocess. Never depends on the Windows Pier.
2. Linux-only deps (`pam-client2`, `evdev`, `nix`, `x11rb`) stay behind
   `cfg(target_os = "linux")` so protocol/transport unit tests still run on other operating systems.
3. `unsafe` is allowed (uinput, nvctrl, identity syscalls) but scoped.
4. Must not disturb other co-resident remote-desktop services on the box; own UDP port `18444`, own
   install prefix `/opt/arcen/bin/`, own systemd unit `arcen-pier.service`.
5. QUIC/TLS via Quinn and rustls. Tungstenite remains only as the bounded
   message-framing codec over the QUIC stream.
6. Capenc's stable `[capenc] enc_fps=...` pipeline line is INFO-visible; routine
   child diagnostics remain DEBUG and explicit child warnings remain WARN.
   The damage-gated loops (Xorg depth-30 XShm and the Wayland compositions)
   append why that second's rate was what it was, from the shared
   `arcen_media::video::classify_frame_rate`: `fps_limiter=at_contract|
   no_damage|rate_control|pipeline`, `rate_capped`, `contract_fps`,
   `target_fps`, `ticks_due`, `ticks_no_change`, `fresh_frames` and
   `busy_ms`. The ten-bit host staging also reports `avg_convert_ms`,
   `avg_upload_ms` and `avg_upload_kib`. The Pier logs
   `capenc frame-rate limiter changed` at INFO when the verdict changes.
7. `server_hello`, cursor authority, video headers, input geometry, and quality
   acknowledgement use one `ResolvedMediaPlan` parsed from capenc READY. Child launch alone is never
   treated as capture/encoder readiness.
8. Packaged logging has one authoritative sink:
   `/var/log/arcen/arcen-pier.log`. Logrotate renames/creates it and `SIGHUP`
   reopens the file, reloads the last-good filter, and runs shared age cleanup.
   `Xorg.log` remains outside this retention policy.
9. Mandatory direct QUIC on UDP `:18444` uses the operator-managed PEM. The
   process validates and reloads material but never
   issues, renews, rotates, fetches, or persists trust. There is no mTLS,
   0-RTT, OIDC, or commercial licensing dependency.
10. Linux `auto` resolves NVENC then source-built OpenH264 only after typed
    native unavailability. Software limits are selected before display mutation;
    malformed READY or runtime failure closes rather than switching codec.

## Interfaces / boundaries

- **Consumes:** `arcen-input`, `arcen-media`, `arcen-protocol`; `arcen-session` restore-lease primitives;
  embedded `arcen-capenc` through a Pier subprocess (Annex-B on stdout); PAM/logind; X server(s);
  uinput.
- **Exposes:** QUIC on UDP `:18444`.

## Module map

- `main.rs` / `lib.rs` / `cli.rs` — entry, crate root, CLI (host, port, display, flags).
- `logging/` — canonical `logging.level`/one-release legacy `logging.verbosity`
  resolution (`arcen-session::pier_config::LoggingConfig`), the shared
  `arcen-observability` runtime (canonical JSON Lines file, optional dev
  console, `ARCEN_LOG` refinement, bounded shutdown flush, `SIGHUP` reopen via
  `ObservabilityHandle`), and recognized-archive cleanup.
- `observability.rs` — `SessionHealth`: per-session host/client QoS
  hysteresis (`arcen-telemetry::QosTargets`), `HealthStatsMsg` construction.
- `netinfo.rs` — bounded `/sys/class/net` + `/proc/net/route` network probe
  (ethernet/wifi/vpn/loopback/other classification, link Mbps/MTU; no raw
  SSID).
- `eventlog.rs` — journald/syslog lifecycle sink (see "Native lifecycle events" below).
- `support_bundle.rs` — service-independent, bounded ZIP collection over strict
  log, systemd, runtime, command, and sanitized lifecycle-event allowlists.
- `net/` — `server.rs` (mandatory QUIC accept loop and reasoned closes; the
  endpoint comes from `arcen_transport::quic::pier_server_config`), `tls.rs`
  (the Linux `openat(O_NOFOLLOW)` file checks behind the shared
  `arcen_transport::host_material` loader, and SIGHUP reload), `mod.rs`.
- `session_admission.rs` — capacity-one physical session admission and the
  bounded direct-reconnect hold for the desktop/input/encoder plane.
- `session/` — `launcher.rs`, `agent.rs`, `lifecycle.rs`, `resume.rs`, `identity.rs` (uid/gid
  drop), `timezone.rs` (zoneinfo validation), `auth.rs` (PAM), `handshake.rs`,
  `client.rs`, `audio.rs`, `mod.rs`.
- `media/` — `capenc.rs` (bounded READY startup + supervision), `annexb.rs` (AU split),
  `audio.rs`, `multi_capenc.rs`, and `encoder_admission.rs`. Aggregate admission
  reuses the exact multi-capenc planner to build bounded hardware/software
  candidates, preserves full-color regions on NVENC, binds probes to the
  explicit Xorg `DISPLAY` plus committed `DFP-N`/dense-output tuple, and
  delegates measurement to an injectable adapter with explicit thresholds
  rather than assuming a vendor session count. The production adapter starts
  finite `admission-v1` children for every exact candidate binding
  concurrently, records aggregate/per-region latency, delivery, queue, and
  fairness telemetry, and applies only `selected_specs`; an all-candidate
  rejection occurs before any streaming supervisor starts.
- `input/` — `uinput.rs` (absolute/relative pointer device plus the separate
  `"Arcen Virtual Tablet Pen"` tablet-tool device), `pen.rs` (portable,
  `evdev`-free pure pen axis mapping and idempotent tool/button state
  machine), `region_adapter.rs` (a thin adapter over the shared
  `arcen_input::RegionInputPipeline`; it contributes only the final-boundary
  Xorg virtual-raster `RegionPointMapper`), `eis.rs`
  (capability-gated, pure libei/EIS region model and provider seam; no native
  adapter), `keymap.rs`, `mod.rs`. See "Region-scoped input" and "Typed
  pen/tablet input" below.
- `clipboard.rs` / `clipboard/native.rs` — trusted parent relay/supervision and
  the user-context x11rb XFixes/ICCCM selection agent.
- `display/` — `xorg_template_trust.rs` (std-only template trust rule, also
  compiled into the installer), `gpu_pci.rs` (std-only sysfs PCI reader feeding the shared
  `arcen_outputs::xorg_gpu` `BusID` decision; the Linux installer compiles the
  same file), `nvidia_discovery.rs` (head probe and the in-memory `BusID`
  backstop, `resolve_xorg_template_gpu`), `nvctrl.rs`, `topology.rs`, and `wayland.rs` (host-local
  `wl_output`/`xdg-output`/fractional-scale model and fail-closed provider
  detection; not selected by the launcher). `topology.rs` owns the Xorg/RandR
  head inventory, mode matching, and framebuffer ceiling; the rotation-aware
  footprint math, edge-aware mixed-scale placement, origin policy, and
  plan→region-set construction it uses live in the shared
  `arcen_media::topology_placement` module. This host passes
  `TransformConvention::NativeNeedsTransform` (RandR reports native
  pre-rotation mode extents) and `OriginPolicy::TranslateToNonNegative` (an
  Xorg screen has no negative space).
- `session/launcher.rs` and `session/agent.rs` — multicall subcommands of
  `arcen-pier`; the launcher owns PAM and dedicated Xorg.
- Fused helper modes: `arcen-pier audiocap` and `arcen-pier input-helper`.
- `session/wayland/` — the Wayland provider (`wayland-provider` feature) for a
  GNOME/Mutter desktop on a host without Xorg; the provider is chosen at start
  from facts. See
  [`../../docs/architecture/linux-wayland-provider.md`](../../docs/architecture/linux-wayland-provider.md).
- Audiocap monitor inactivity may mean PulseAudio suspended an idle
  `auto_null.monitor`. Pier preserves the in-flight 3,840-byte read and reports
  the idle period without killing the helper; only EOF/read/liveness failure
  enters bounded reap-and-restart. A resumed stream records an honest
  inter-chunk capture gap. Idleness starts only once the helper opened its
  record stream (`arcen_audiocap::READY_MARKER` on stderr, or audio): a
  helper still silent before that after `STARTUP_TIMEOUT` is hung connecting
  to the audio service and is restarted with the same backoff.
- PAM sessions validate the Deck's early `AuthResponse.session_log_id`; legacy
  no-auth remains server-first and uses a host fallback. The same diagnostic
  `sid` follows the Pier, persistent launcher/agent forwarding, capenc, and
  audiocap; reconnect logs `previous_sid` without restarting the desktop.
- PAM sessions validate `AuthResponse.displays_mode` before launching the
  desktop. Linux accepts legacy empty mode, `single_primary`, `windowed`, and
  single-monitor `match_layout`. `single_primary` and `match_layout` pin the
  stream to the negotiated client monitor size; only `windowed` advertises and
  accepts live `display_update` resize. Multi-monitor Match-My-Layout is
  degraded loudly to the primary client monitor until Linux grows more than one
  mirrored host display.
- `--disclaimer` prepares the selected
  `--disclaimer-dir`/`--disclaimer-locale` text file once before `net::serve`
  (defaults: `/etc/arcen/disclaimers` and `en_US`). It requires PAM mode and
  rejects missing, empty, invalid UTF-8, oversized, or unsafe locale input.
  The exact text is attached to `AuthRequest`; its lowercase SHA-256
  acknowledgment is checked before PAM validation, PAM semaphore acquisition,
  or privileged launcher entry.
- Acceptance evidence is emitted only after the launcher reports successful OS
  authentication and contains only locale, digest, host time, correlation ID,
  and success. It is standalone operational evidence, not a
  `SessionGrantClaims` v1 binding.

## Portable software capture and encoding

`encoder=software-h264` skips NVIDIA initialization. `arcen-capenc` connects as
the authenticated dedicated-Xorg user, selects the configured connected XRandR
output, validates little-endian 24-depth/32-bpp BGRX layout, and uses MIT-SHM
1.2 when available. XDamage drives activity; a bounded full GetImage/polling
mode is warned once when native extensions are unavailable. A modeset destroys
and recreates borrowed X11/SHM state and refuses hidden geometry change.

Every emitted software frame is a full checked BGRA capture converted directly
to I420 in shared safe Rust and encoded by the shared source-built OpenH264
wrapper. READY follows the first successful encoded access unit. The software
cap is even H.264/YUV420 local-cursor geometry through 1920x1080 at 30 fps.
Idle cadence remains one-second keepalive. Selective retained conversion is not
enabled. Resolution rules are in
[`../../docs/architecture/media-plan-resolution.md`](../../docs/architecture/media-plan-resolution.md).

## Relative input and cursor capture

The attachment dispatcher owns one shared `InputSequenceTracker` across
keyboard, absolute/relative motion, button, and wheel messages. The dedicated
session uinput device advertises `REL_X`/`REL_Y`; each relative motion is one
two-axis synchronized batch, and Relative button/wheel messages omit
`ABS_X`/`ABS_Y`.

Authenticated cursor preference is fixed before capenc starts and is part of the
resume topology binding. NvFBC receives `bWithCursor` in its capture-session
parameters and emits the resolved `cursor=local|host` in READY after the first
encoded frame. Depth-30 XShm captures root-window pixels and has no host-cursor
compositor, so the Pier moves a Host request to Local before both the native
preflight probe and the live child spawn. Eight-bit NvFBC keeps Host unchanged.
Pier rejects mismatched or missing READY metadata and sends the degraded cursor
result before media. No raster compositor is introduced. With a local cursor
and a Deck that declared `cursor_image_v1`, the Pier's X11 cursor watcher
(`cursor_watcher.rs`) reads the desktop's cursor images and names through
XFixes, hands them to the shared `arcen_input::cursor::HostCursor` and sends
`CursorUpdate` records on the input lane; an older Deck keeps named shapes.

## Region-scoped input

Committed Match My Layout attachments require input protocol v5 and mutual
`input_capabilities.region_input = available`. Linux advertises that capability
only when the attachment has successfully constructed its shared region
adapter and native input backend; a client lacking the same capability is
disconnected during `ClientHello`.

`RegionPointer*` and `RegionPenEvent` messages remain in region-local logical
coordinates through shared decoding and `RegionInputState` validation inside
`arcen_input::RegionInputPipeline`. Only `input/region_adapter.rs`'s
`RegionPointMapper`, immediately before uinput emission, turns the resulting
applied pixel index into the dedicated Xorg virtual raster axes. Legacy `mouse_move`, `mouse_button`,
`mouse_move_relative`, `mouse_scroll`, and `pen_event` DTOs are rejected
whenever that adapter is active; keyboard/reset messages remain separate.

## Scroll, buttons and the input revision

Every Deck must report the current input protocol revision in `ClientHello`
(`arcen_protocol::messages::require_current_input_protocol`); any other
revision is closed with the mismatch reason before input is accepted. The
shared `arcen_input::host_scroll::HostScrollTranslator` does the one
conversion for both wires (the single-display `mouse_scroll` and the region
wire), so equal canonical travel injects equal totals; `input/edges.rs::LinuxScroll`
adds only the native legacy detents. Line and wheel travel are 120 units per
notch. The hello's `pixel_scroll` is `Emulated`, stated only where an injector
exists: a continuous pixel takes the wheel fallback of one high-resolution
unit per pixel, fractions kept below a unit, and the application's scroll
distance stays the OS wheel policy's. This Pier never offers native pixels, and
a native-pixel result is refused rather than cast to wheel units. Fractions are
cleared when a gesture begins, ends or is cancelled, on a unit switch, a region
or monitor switch, topology replacement and reset; a rejected sample changes
nothing. A phase-only or sub-unit sample injects nothing and warps nothing,
on both providers and in absolute mode; a Wayland session sends `finish` only
for a continuous sequence it began, as a separate command after any travel of
the ending sample, and also when a new gesture begins, a region is crossed, or
input is reset or dropped while one is open. The hello offers input only
where the attachment has an injector (`session::handshake::offer_injected_input`):
then pointer and key facts, a pinch as an emulated
Control + wheel shortcut with the other gestures refused, back and
forward buttons (`BTN_SIDE`, `BTN_EXTRA`) on the same uinput device and Mutter
`NotifyPointerButton` path as the three standard buttons, and the pixel
fallback; pen support comes from the typed pen facts only.

## Typed pen/tablet input

Full design: [`../../docs/architecture/pen-tablet-input.md`](../../docs/architecture/pen-tablet-input.md).
Operator validation: [`../../docs/operations/pen-tablet-input.md`](../../docs/operations/pen-tablet-input.md).

`input/uinput.rs::build_tablet_device` creates a **separate** virtual
`"Arcen Virtual Tablet Pen"` device (not merged into the existing
absolute/relative mouse `uinput` device, so `libinput`/Xorg classify each by
its own complete capability set), advertising `ABS_X`/`ABS_Y` on the shared
fixed device raster, `ABS_PRESSURE` on the inclusive 16-bit `0..=65535`
range (`input/pen.rs::PRESSURE_MAX`, the shared vendor-neutral
`arcen_input::pen_axes::TYPED_PEN_PRESSURE_RANGE`; the wire carries
normalized pressure, so no tablet maker's range is assumed),
whole-degree `ABS_TILT_X`/`ABS_TILT_Y` (`-90..=90`, resolution
`arcen_input::virtual_device::TILT_UNITS_PER_RADIAN` so libinput reads
degrees), tool/proximity via
`BTN_TOOL_PEN`/`BTN_TOOL_RUBBER`, tip contact via `BTN_TOUCH`, and two
barrel buttons via `BTN_STYLUS`/`BTN_STYLUS2`. **No rotation axis is
advertised**: `pen_rotation` is always reported `Unavailable` because no
target here has proven the kernel/libinput stack recognizes a chosen evdev
axis as tablet rotation. The tablet device is the whole pen on Xorg: the
tool's slave pointer that xf86-input-libinput creates moves the cursor and
clicks; the absolute mouse device carries the pen only when no tablet device
exists.

`input/pen.rs::plan_pen_edges` emits ordered, idempotent `EV_KEY` edges
(tool bit before touch/buttons entering proximity, touch/buttons before the
tool bit leaving proximity) from one already-`PenEventMsg::validate()`d
sample, and treats any out-of-proximity sample as fully released regardless
of stale `touching`/`buttons` bits a peer still carries. Every held code is
released on reset/drop. The tablet-tool device is probed/created before
`ServerHello` is built (`InputController::pen_available`), so this host
advertises pen/pressure/tilt/eraser/proximity as `Available` only once the
runtime backend actually established the device; a pen-creation failure
alone still leaves mouse/keyboard available. No tablet vendor driver is installed or
required on this Linux host — `libinput`/Xorg see an ordinary kernel
tablet-tool device on the dedicated per-session Xorg target described above.
Tablet touch is not transported; only one active tool is supported.

In a headless Wayland session none of this applies: a uinput device would
reach the machine's seat, not the session. Pen goes only to an emulated
stylus on the compositor's EIS seat. `session/wayland/eis.rs` probes for
one at agent start with the pure-Rust `reis` client, and
`input/wayland.rs` sends `pen` commands only when the session's hello
reports a bound stylus, planned by the shared
`arcen_input::pen_emulation`. No GNOME release offers one yet, so the hello
says why. Hard USB and raw HID are refused for every Wayland session
(`usb_bridge::session_admission`). See
[`../../docs/architecture/linux-wayland-provider.md`](../../docs/architecture/linux-wayland-provider.md#pen-and-hard-usb-in-a-wayland-session).

## Session-confined virtual input (X11)

Input reaches a dedicated Xorg desktop through three kernel uinput devices
created per attachment by `input/uinput.rs`: the keyboard plus absolute pointer
(`a2ce:0001`), the relative pointer (`a2ce:0002`) and the tablet pen
(`a2ce:0003`). The kernel and udev offer every input device to every X server
on the seat, and the dedicated Xorg hot-adds devices, so without isolation it
would also take the console's own keyboard and mice and any other dedicated
Xorg's Arcen devices.

`arcen_input::virtual_device::SessionInputIdentity` names the devices for the
session's display: `Arcen Virtual Tablet Pen (session :58)`.
`session/launcher.rs::with_session_input_isolation` appends two
input classes to every rendered configuration, single-head and multi-head:
`arcen-ignore-foreign-input` ignores every device, then
`arcen-session-input` re-admits devices whose USB id is `a2ce:*` and whose
name carries `(session :58)`. Xorg applies the last matching class that sets
`Ignore`. The Pier refuses uinput for an attachment whose display is not a
dedicated `:1`..`:99`.

The match is on attributes a device declares itself, so it filters ordinary
console devices but does not authenticate: a crafted USB device or a local
user with `/dev/uinput` access can claim vendor `a2ce` and the session token.
The devices are also still seat0 devices: a greeter or console session that
is active on seat0 while an attachment exists can still open them. A planned
udev rule closes both: it tags only virtual-bus
devices (`id/bustype` `0006`, `/devices/virtual/input`) with vendor `a2ce`
through `ENV{ID_INPUT.tags}`, which `arcen-session-input` then requires with
`MatchTag`, and gives them a seat of their own (`ID_SEAT` keyed on a
per-session phys, set with a correctly sized `UI_SET_PHYS`) so the dedicated
Xorg opens them directly (`docs/security/trust-boundaries.md`, *Linux X11
virtual input boundary*).

The keyboard is also an ordinary kernel keyboard, so the kernel's SysRq filter
reads it whatever owns the screen. PrintScreen is therefore sent as
`KEY_PRINT` (210, X keycode 218, keysym `Print`) and never as `KEY_SYSRQ`
(`input/keymap.rs::kernel_safe_key`); the committed-text path never types
on or holds keycode 107 either, whatever an X client maps there. The dedicated Xorg keeps `vt1` in
keyboard-off mode with `DontVTSwitch`/`-novtswitch`, so while it owns the
screen the kernel acts on no other combination (no Ctrl+Alt+Del, no
Alt+F*n* or Ctrl+Alt+F*n* console switch) except a secure-attention key if the
console keymap binds one.

That holds only while a display server owns the foreground virtual
terminal. The kernel's console keyboard handler hands every keyboard's keys
to the foreground terminal, so with a text console in front (someone at the
desk switched to one, or the joined console's X server is not in front) a
Deck's Ctrl+Alt+Del would be the console keymap's `Boot` (systemd's
`ctrl-alt-del.target`, a reboot), Alt+F*n* would switch consoles, and typing
would reach that console's login prompt. `input/console_guard.rs` reads the
foreground terminal's keyboard mode (`KDGKBMODE` on `/dev/tty0`) before every
key message and committed text (a release too: it carries the modifier and
lock state the Pier presses from). Key input goes through only in
keyboard-off mode (`K_OFF`, which Xorg and logind set for a display server) or on a host
without virtual terminals; otherwise it is refused, the held keys are let
go once, and the Pier logs the change both ways.

Every X server the Pier starts has `Option "DontZap" "true"` in its
`ServerFlags` (`session/launcher.rs::with_dont_zap`, replacing any value the
template sets), so Ctrl+Alt+Backspace cannot end the desktop even under a
layout with `terminate:ctrl_alt_bksp`. A joined console's X server is the
user's own and keeps its own setting.

### Keys outside the main block

Insert, Print Screen, Scroll Lock, Pause, Menu and F13–F24 come from the
shared table `arcen_input::keyboard::host_keys` (`input/keymap.rs`): Menu is
`KEY_COMPOSE` (127, keysym `Menu`) and F13–F24 are `KEY_F13`…`KEY_F24`
(183–194), on Xorg and Wayland alike, and the hello advertises them
(`pc_keys`). Stock keymaps give F13–F24 other keysyms (`XF86Tools`,
`XF86Launch5`…`9`, `XF86AudioMicMute`, `XF86Touchpad*`, or none), so on an
Xorg session the committed-text connection gives keycodes 191–202 their own
keysyms (`F13` … `F24`) at attach, again after the session reloads its
layout and before each press, and gives them their symbols back when the
attachment ends (`input/x11_text.rs::pin_function_keys`). It is done ahead
of the first press because a desktop grabs keys by keycode and moves its
grabs only once it has read the new mapping: changed at its own press, F13
reached GNOME's `XF86Tools` grab and F20 its mic-mute grab (measured on
GNOME 40). On a joined console the desk's own F13–F24 type F13–F24
too while a Deck is attached. A Wayland session uses the
compositor's keymap; xkeyboard-config 2.43 and later offer
`fkeys:basic_13-24` for F13–F24 keysyms there.

## Committed text on Xorg

The Pier advertises `text_commit` for an Xorg session, so the Deck's input
method, its Characters mode and Paste as Keystrokes reach it as characters
(`TextCommitMsg` on the input/cursor lane). `input/x11_text.rs` types each
character through the session's uinput keyboard by the shared
`arcen_input::text::route_char` rule, against the X server's own keymap and
active group:

- **By key** when the active group has the character at the base, Shift,
  `AltGr` or Shift+`AltGr` level (the last two only with an
  `ISO_Level3_Shift` key) and no key is held.
- **By a borrowed key** otherwise: one of the Japanese, Korean or Yen keys
  or a few rare keys the stock keymap leaves empty (`KEY_MACRO`,
  `KEY_SETUP`, `KEY_EDIT`…), never F13–F24 or Menu, only while the server
  maps nothing to them, is mapped to the character's
  keysym at both levels for as long as it is needed and given back after two
  idle seconds. Keys the kernel or logind act on (power, sleep, `SysRq`) are
  never borrowed.

Caps Lock is turned off around a commit with cased characters and back on
after. A key event's lock states (`caps_lock_on`, `num_lock_on`,
`scroll_lock_on`) are set before its key by pressing the lock key; the Pier
tracks the X server's Caps Lock from the committed-text watcher, which reads
the Lock and whether the Caps Lock key types `Caps_Lock` every half second
(off the input path: a key event never waits for the X server, except a press
of F13–F24, which first makes sure the key types its own keysym); a reading
taken within 300 ms of a Caps Lock press or release of its own, or while
its Caps Lock key is held (Caps Lock turns off on the release), is not
trusted over that press. One settled reading that contradicts its press is
taken as the X server's state (the desk may have pressed Caps Lock); two in a
row stop it setting Caps Lock for that connection. It never sets a lock before that lock's own key (the Deck states the
state after that key's toggle). The hello advertises
`input_capabilities.lock_states` only while the session's Caps Lock key types
`Caps_Lock`, so a Windows Deck states Caps Lock and a letter typed under Caps
Lock arrives as its key with the Lock modifier, as from a desk keyboard, not
as committed text. Where a layout remaps that key (`caps:escape`,
`ctrl:nocaps`, Colemak) the Deck keeps committed text, and should the key stop
setting the Lock mid-connection (a reloaded layout, presses that left the
Lock unchanged) the Pier stops setting Caps Lock for that connection and logs it
once, so it never presses a key that types Escape, Control or Backspace. The text is never logged, only counts. A Wayland session types
committed text through its own route ("Committed text in a Wayland session",
below).

## Clipboard redirection

No-auth/shared-display sessions, and a console another remote-desktop product
owns (ADR 0025 §8), advertise Disabled. An authenticated X11 `SessionLease`
on the dedicated Xorg display, or on the account's own joined console session
(ADR 0025: a GDM session or Arcen's login session, on the display and
authority file its own processes name), can negotiate exact clipboard v1.
After ClientHello, Pier launches `arcen-pier session-agent --clipboard-agent`
as the session's user (never root) through the lease's validated
identity/environment with stdin/stdout pipes,
stderr-only logs, parent-death/process-group teardown, and bounded raw WebSocket
framing. READY binds pid/uid/username/DISPLAY and XFixes 5+. A child that
cannot start, or whose bridge is lost mid-attachment, ends the attachment on
a dedicated display; on a joined console (the desktop the user already had)
it turns the clipboard off for that attachment (`clipboard_bridge_unavailable`
at start, `clipboard_bridge_lost` later, the child stopped and reaped at the
end), as on Wayland.

Root Pier owns policy, Deck framing, and validation. The user child owns one
hidden X11 window, CLIPBOARD/TARGETS/TIMESTAMP/text/image/INCR atoms, XFixes
owner notifications, and one latest remote selection. It prefers UTF-8 text
targets, supports Latin-1 STRING conversion, serves text aliases or image/png,
and returns NONE for unsupported targets. ICCCM INCR send/receive uses at most
1 MiB properties, one transfer in each direction, delete handshakes, checked
declared sizes, and five-second progress deadlines.

The child exits and releases a remotely owned selection on every Deck
disconnect, including resumable detach; the persistent desktop and its restore
leases may remain. A resumed attachment re-negotiates and starts fresh bounded
clipboard state without altering display/timezone/media ownership.

Rules shared with every Linux bridge:
- Eligibility comes from the shared `ClipboardHostFacts` (`ClipboardDesktop`:
  dedicated, the account's joined console, another product's console, or
  unproven). An ineligible session logs `clipboard_not_eligible` with the
  shared reason at attach.
- Negotiation uses the shared `ClipboardNegotiation`. Bridges receive the
  negotiated directions in the policy message.
- Target choice, latin-1 conversion and validation come from
  `arcen_media::clipboard::formats`.
- A host copy above the policy, or one offered oddly (bad INCR, type
  mismatch), is refused and logged (`clipboard_host_item_refused`). It never
  ends the attachment.
- The bulk writer abandons a clipboard transfer the bulk lane cannot take and
  sends `clipboard_transfer_failed` (`bulk_lane_full` or
  `bulk_lane_unavailable`).
- Every bridge reads while it writes. The Pier's `ClipboardBridgeLink` gives
  client items to a writer task with a 5-second per-message timeout, so the
  attachment loop never waits on a helper. A stalled Xorg child has the item
  abandoned (`clipboard_transfer_abandoned`), and a closed one still ends the
  attachment. The Xorg child and the Wayland agent read and write in separate
  futures.
- Each X11 conversion lands on its own property, from a ring of 32
  (`_ARCEN_CLIPBOARD_<n>`). Answers on any other property are deleted
  unread. A refused, superseded or timed-out INCR is drained: every chunk is
  deleted unread until the zero-length end, so a stale owner's chunk can
  never become part of the next copy. When every ring property is still
  draining, the new copy is refused as `busy`; the child keeps running.

A headless Wayland desktop has no child. Its session agent proves Mutter's
`RemoteDesktop` clipboard at start, on a session of its own, and serves
`arcen-clipboard.sock` (`session/wayland/clipboard.rs`). The Pier proves the
socket (`session/wayland/socket_proof.rs`), then speaks the same bridge
protocol on it (`ClipboardAgentIo::Session`). A missing or lost Wayland
bridge turns the clipboard off for that attachment instead of ending it. See
`docs/architecture/linux-wayland-provider.md` § Clipboard.
- **Time-zone redirection is opt-in and disabled by default.**
  `--timezone-redirection` enables it for PAM-authenticated desktops;
  `--no-timezone-redirection` disables it with last-option-wins semantics, and
  `--zoneinfo-root` selects the trusted database (default
  `/usr/share/zoneinfo`). The host accepts only validated IANA identifiers whose
  canonical zoneinfo target is a regular file contained by that root; the
  `posix` and `right` alternate trees are rejected. No-auth mode is inert.
- The validated `TZ` belongs to the dedicated authenticated desktop's user
  process tree (PAM environment, session agent, desktop, capture, and per-user
  activation environment). It persists with that `DesktopSession` across
  disconnect/reconnect; a reconnect mismatch is warning-only and retains the
  running desktop's value. Process teardown completes the in-memory restore
  lease; Linux intentionally writes no durable time-zone journal.
- Redirection never changes `/etc/localtime`, invokes `timedatectl`, or sets a
  machine-wide systemd environment. The agent forwards `TZ` only through
  `dbus-update-activation-environment --systemd` for the authenticated user's
  D-Bus activation environment and user manager. The dedicated PAM desktop owns
  that per-user activation state; PAM/logind teardown and the user-manager
  lifecycle are its restoration boundary. The D-Bus update API cannot restore
  an exactly absent variable, so Arcen does not fake restoration with an empty
  `TZ`. A lingering user manager or application can retain/cache the value after
  desktop teardown and requires an operator-managed user-manager or application
  restart. This mechanism makes no universal-application or certification
  claim.

## Direct SessionAutoReconnect

Linux Pier supports explicit, credential-free resume over direct QUIC. The configured
`--reconnect-window-secs` defaults to 1200 and is validated in the inclusive
shared range `0..=7200`; zero disables advertisement, grant issuance, and the
detached grace period, so attachment/media cleanup and display restoration
begin immediately. The existing PAM-authenticated persistent-desktop cache is
separate and still requires full authentication. PAM is always used for the
initial connection. A grant is issued only when the Deck
opts in with a valid holder nonce and PAM, disclaimer evidence, the dedicated
Xorg launcher/agent, active same-uid logind session, stable TLS SPKI identity,
client topology, display ownership, and timezone lease are all fixed. Legacy
Decks receive no grant and keep the previous non-resume behavior.

`SessionRegistry` owns one process-local resume authority and one current
session slot. Startup creates a fresh system-RNG 256-bit ring HMAC-SHA-256 key;
the key is never derived, persisted, formatted, or logged and is zeroized on
drop. Claims use `arcen-identity` canonical domain-separated bytes and bind the
TLS SPKI host identity, Linux uid + logind session, active host session,
Deck-holder nonce, grant generation/nonce, disclaimer evidence, and expiry.
The registry verifies all bindings and atomically compare-and-rotates the
shared `DirectResumeSlot`; malformed, expired, replayed, or mismatched
`method=resume` requests never enter PAM. Each attempt has a new Session Log ID
and resume logs link only the bounded `previous_sid`.

While an opted-in attachment is streaming, its one sender loop refreshes the
single slot every `W/2` and sends the `2W` successor as an ordered in-band
`AuthResult` before more media. Rotation precedes send and has no acknowledgment:
lost delivery makes Deck's old grant a replay after loss. A known successor
send failure enters terminal drain immediately; otherwise an authenticated,
unexpired exact predecessor on the detached slot is rejected as `replayed` and triggers that same
drain. Neither path reopens the predecessor or discloses the successor. Final
cleanup restores/releases the retained display resource once, after which
normal visible authentication can proceed. Generation/signing failure also
enters terminal drain. Legacy attachments never own this interval.

Unexpected EOF, reset, liveness timeout, or transport write failure stops capenc and
audiocap, closes the attachment's media queues, and resets uinput. Only after
that attachment cleanup does ownership of the existing
`HeldDisplayResources` (`MetaModeGuard` plus single-session permit) transfer to
`SessionRegistry`. The
registry retains the launcher, user agent, dedicated Xorg, desktop/apps,
display mode, and timezone restore lease while one monotonic
generation-tagged deadline, anchored at unexpected loss, is authoritative;
failed resume transports preserve it. Resume rechecks launcher/agent
liveness and active same-uid logind ownership, takes the same held display
resources, sends the already-rotated successor grant, respawns media on the
same display, and explicitly requests a fresh IDR before frames are accepted.
All logind observations are kill-on-drop subprocesses with an explicit short
timeout, and active opted-in writer sends are bounded to
`min(existing timeout, W/2)` (at least one millisecond). It does not reapply
display or timezone state.

Explicit WebSocket Close, deadline expiry, terminal TLS/topology/native
identity mismatch, launcher/agent death, Pier shutdown, successor delivery
failure, or authenticated exact-predecessor replay on a detached slot enters one idempotent drain.
Resume is revoked first; the owner stops input/media,
restores/releases display ownership once, then shuts down the
launcher/agent/Xorg so the timezone lease can complete, and removes the
registry entry only after cleanup. `SessionRegistry::shutdown` is the fallback
owner if a task is aborted: terminal desktop cleanup runs in a registry-owned
task, and shutdown joins every outstanding task before completing. A Pier
crash remains non-resumable and relies on
the existing PDEATHSIG/drop-recovery boundaries; no resume key or slot is
durable.

This surface adds no OIDC, entitlement, licensing, mTLS, 0-RTT,
host-address binding, persistence, network fetch, or protocol-version bump. The
owning contract and complete ordering are in
[`../../docs/architecture/session-auto-reconnect.md`](../../docs/architecture/session-auto-reconnect.md).

## Deskside physical-console privacy

Deskside is disabled by default and is accepted only with PAM, the root session
launcher, uinput, an explicit physical console DISPLAY/Xauthority, unique
`/dev/input/by-id` keyboard/pointer pins, and unique console output DRM/EDID
hashes. Configuration also pins the expected local console UID and a normalized
positive DMI system/chassis hash; CPUID must report no hypervisor. Configuration
must prove the console display and output names are
distinct from the dedicated capture `DISPLAY=:N` and `session_gpu_head`.

After PAM/logind creation and dedicated-Xorg startup, but before the user agent,
capture, input, or capability exchange, the root launcher proves the streaming
session is the expected `Remote=yes` PAM session, independently enumerates
exactly one active local `Remote=no` seat0 session matching the configured UID
and console DISPLAY, verifies that UID owns the mode-0600 console Xauthority,
validates positive DMI/chassis evidence, and resolves every input
pin to a unique evdev event node, positively classifies a physical bus and
keyboard/pointer capabilities, rejects Arcen's BUS_VIRTUAL uinput device, and
refuses any other relevant physical evdev device that is not pinned. It then
grabs every device with `EVIOCGRAB`; any failure ungrabs every acquired device.
The launcher re-enumerates the complete relevant evdev inventory every 250 ms;
a new, replaced, virtual, or unpinned device terminally drains the session
instead of continuing with an incomplete grab set. Every key/button or relative
axis device is relevant; absolute-axis classes are unsupported and refuse.

The launcher separately matches every connected physical DRM connector and EDID
hash to the configured console outputs, snapshots bounded xrandr geometry and
DPMS state, writes `/run/arcen/deskside-recovery.json` as a root-owned mode-0600
non-symlink file under a mode-0700 directory, and runs bounded console-only
xrandr/DPMS plans. No command targets the dedicated capture DISPLAY. The root
guard, evdev descriptors, dedicated Xorg, NvControl mode guard, desktop, and
launcher remain alive through direct reconnect.
The same supervisor continuously rehashes every DRM/EDID pin, rejects connector
add/remove/replacement, reparses the complete console xrandr inventory, requires
every output to remain mode-off, and requires DPMS to remain off.
Every xrandr, xset, and loginctl child has a bounded timeout; timeout kills and
reaps the child while retaining recovery state.

Broker pipe EOF, explicit drain, reconnect expiry, and normal shutdown stop the
session agent first, restore console outputs/DPMS, release every evdev grab, and
only then tear down dedicated Xorg/PAM. Launcher death closes descriptors in the
kernel; service startup replays a retained display journal before listening.
Restore failure retains the journal and still releases input for operator
recovery.
Journal-stage I/O errors never short-circuit physical restore. Live guard drop
schedules display-first asynchronous cleanup before releasing evdev ownership;
startup recovery remains the process-death fallback.

Unknown buses/connectors, missing EDID, unpinned hot-plug devices, overlap, and
journal permission/corruption all fail closed. Pen/tablet classes are unsupported
and cannot be requested.

## Log rotation and runtime verbosity

The complete shared/common and Linux platform schema is documented in
[`../../docs/operations/pier-configuration.md`](../../docs/operations/pier-configuration.md).

Packaged service mode loads the unified `/etc/arcen/pier.json`; its Linux
platform section supplies the fixed `/var/log/arcen/arcen-pier.log` path. The
common logging section's canonical field is `logging.level`
(`OperationalProfile` discriminant 0–3); the packaged/production default is
`Level0` (`Critical`, i.e. lifecycle/critical-only). The legacy numeric
`logging.verbosity` (`0..=3`) is accepted as a one-release migration
(`arcen-session::pier_config::LoggingConfig::resolved_profile`) and is
mutually exclusive with `logging.level` — configuring both is rejected. A
deployment may raise this (for example to `Level2`, `Info`) for live
verification; that override is **not** baked into the
packaged default and must be set explicitly per-deployment. Retention days is
unchanged and still normalized to 7–100 days; the Pier rotates the managed
log at `logging.rotate_mb` (32 MiB by default) and the packaged logrotate
policy adds the daily rotation. The canonical file is JSON
Lines (one `ValidatedLifecycleEvent`-or-log-record JSON object per line).
`ARCEN_LOG` remains the highest-priority fine-grained filter.

On `SIGHUP`, one coordinator independently attempts logging reopen/Pier-config
reload (through `ObservabilityHandle`) and TLS PEM validation/reload. Either
operation can succeed when the other fails; bounded deduplicated reporting
retains each subsystem's last-good state. A valid replacement atomically swaps
the rustls resolver, so established sessions continue. Standalone mode
preserves the previous daily rolling file plus stderr behavior and
`ARCEN_LOG_DIR`. Every successful reload re-emits `EFFECTIVE_PROFILE` (1805)
so the active profile and how it was resolved (`cli_override` /
`config_level` / `config_legacy_verbosity` / `production_default`) is always
observable without inferring it from output verbosity.

## TLS lifecycle

Before `TcpListener::bind`, readiness logging, or `SERVICE_START`, Pier opens
each PEM component relative to held directory descriptors with `openat` and
`O_NOFOLLOW`, then reads only the opened descriptor. It rejects traversal,
symlinks, non-regular files, changed-during-read snapshots, untrusted owners,
oversized material (1 MiB certificate, 128 KiB key), and insecure modes. The
key must be exactly `0600`; the certificate must be `0644` or stricter. Temporary
key-file bytes are zeroized.

The shared `arcen-transport` contract requires exactly one PKCS#8, PKCS#1, or
SEC1 key, certificate/key agreement, current validity, SAN presence, compatible
serverAuth EKU and digitalSignature usage, and admitted RSA/P-256/P-384/Ed25519
strength. Repeatable expected DNS/IP SANs are exact additional requirements.
The shipped product requires TLS 1.3, exposes the three rustls/ring TLS 1.3
suites, and uses a 30-day expiry warning.
CN-only legacy certificates therefore fail closed.

The reloadable resolver keeps active sessions on their negotiated key while new
handshakes use the validated replacement. A failed reload retains the last good
key. Once that key expires, the resolver refuses new handshakes and emits one
deduplicated `TLS_CERTIFICATE_EXPIRED` record. IDs 1400–1404 report only bounded
certificate/SPKI hashes, key class/size, expiry, source/component, warning days,
or a closed reason class—never paths, SANs, subject/issuer, raw errors, or key
metadata. Support Bundle continues to record logical TLS omissions and never
opens, stats, or hashes PEM.

Packaging installs `arcen-new-host-cert` for SMB generate-if-missing and explicit
operator renewal. Enterprise administrators may install their own pair.
Same-key renewal is:

```sh
sudo /opt/arcen/bin/arcen-new-host-cert --renew --directory /root/arcen/tls
sudo systemctl reload arcen-pier
```

`--new-key` is an explicit trust-changing reissue. The running service never
invokes OpenSSL or the helper.

## Native lifecycle events

Alongside the file/stderr `tracing` streams above, `arcen-pier` emits the
shared `arcen-telemetry` v1 lifecycle vocabulary (`ValidatedLifecycleEvent`,
IDs 1000–1806, see `shared/telemetry/src/lifecycle.rs`) as additive,
best-effort native records through `eventlog.rs`'s `LifecycleEmitter`, routed
through the shared lifecycle bridge's top-level `sid`/`user`/`host`/
`peer_addr` context (never nested inside the event's field payload).
`LifecycleEmitter::emit` always sets `user: None` and `peer_addr: None` —
Linux's native records never carry the authenticated username, uid, or peer
address, by design (a stricter posture than the bridge's contract permits,
not a gap). Emission never blocks or changes an auth/session/display outcome:
every adapter accepts only `ValidatedLifecycleEvent`, so schema/category/
outcome are already proven before any socket write. No username, uid, peer
address, raw PAM/child error, or credential material ever reaches a native
record — only the existing `session_log_id` correlation and schema-approved
safe fields (`stage`, `reason_class`, counts, health/network facts, etc.).

- **Delivery order:** a cached nonblocking Unix datagram to the systemd
  native journal protocol socket (`/run/systemd/journal/socket`), then a
  cached nonblocking Unix datagram to `/dev/log` (RFC 3164-style,
  `SYSLOG_IDENTIFIER`/tag `arcen-pier`), then exactly one structured
  `tracing` fallback report if both are unavailable or would block. No
  `libsystemd`/`sd-journal` linkage and no new logging dependency: delivery
  uses only `std::os::unix::net::UnixDatagram`, bridged behind the shared
  `arcen-observability` `BoundedSink`/runtime sink trait so counted delivery
  loss surfaces without recursive logging, and the bounded
  `query_recent_events` seam consumed by Support Bundle shells out only to the
  `journalctl` binary already present on a systemd host, or
  scans the approved conventional syslog files as a fallback.
- **Wired events:** `SERVICE_START`/`STOP`/`FAILED` around `net::serve`'s
  bind/shutdown; `SESSION_AUTH_OK`/`FAIL` around the broker's PAM/logind
  readiness boundary in `net::server::authenticate_if_required` and
  `run_ws`; `SESSION_STREAM_START` once capenc/display/input/audio setup and
  `server_hello` all succeed; a typed `SessionEndReason` classifies the
  frame-relay teardown into `SESSION_END` (clean client close) or
  `SESSION_INTERRUPTED` (liveness/transport/media/writer failure) instead of
  discarding which task ended first; `DISPLAY_ARMED`/`RESTORED`/
  `RESTORE_FAILED`/`WATCHDOG_RESTORE` are emitted from `MetaModeGuard` itself
  (`display/nvctrl.rs`), which now carries its own `LifecycleEmitter` and
  `CorrelationId` across the explicit-restore and `Drop`-triggered fallback
  paths — the `Drop` fallback is this crate's substitute for a separate
  watchdog process, since Linux has no persistent recovery journal file.
- Existing text logs, `SIGHUP` reload, and rotation/retention behavior are
  unchanged; native lifecycle records are additive.

## Health telemetry

`net::server.rs` runs a per-session `observability::SessionHealth` engine
(hysteresis against `arcen-session::pier_config::LoggingConfig::qos_targets`,
`arcen-telemetry::QosTargets`) alongside the existing per-session health tick:

- **Host-delivery health** is observed from real counters —
  `FrameQueue::frames_sent`/`frames_dropped`/`bytes_sent` and summed
  `InputStats` — never a fabricated value.
  `HealthStatsMsg` (real `HostCounters`) is broadcast to the client every
  tick; the host in turn consumes `HealthPingMsg::client_telemetry`
  (`ClientTelemetrySnapshotMsg`/`ClientQosSampleMsg`) so
  **client-experience health** reflects what the client actually observed,
  not just what the host sent. An old/legacy client that never reports
  telemetry leaves `SessionHealth::client()` as absent — treated as
  **unavailable**, never a stand-in healthy zero.
  `last_input_sequence`/`last_input_type` are not currently tracked by
  `InputStats` and are reported as `0`/empty placeholders in `HostCounters`
  pending an `InputStats` extension (a documented, scoped gap, not a
  fabricated fact).
- **Overall health** combines host and client state via the shared
  `QosTargets`/hysteresis rules and emits `HEALTH_OK`/`HEALTH_DEGRADED`/
  `HEALTH_CRITICAL` (1800–1802) transitions plus a per-session
  `HEALTH_SNAPSHOT` (1806) at most every 60 seconds. At `Level3`
  (`Debug`), the host additionally traces a debug-only line showing both
  host and client health facts together — this is a host-side observability
  trace and never changes the client's own logging profile.
- A shared, lock-free `Arc<AtomicU8>` aggregate (`service_health`,
  `fetch_max`-updated by every session, read-and-reset every 60 seconds by
  `serve()`'s existing TLS-health tick) drives one **service-level**
  `HEALTH_SNAPSHOT` reporting the worst state observed since the previous
  window, or `"unavailable"` — never a fabricated `"ok"` — if no session
  reported anything.
- `EFFECTIVE_PROFILE` (1805, always delivered regardless of active profile)
  reports the resolved `OperationalProfile` and its source once at startup
  and again after every successful `SIGHUP` reload.
- `netinfo.rs` probes `/sys/class/net` and `/proc/net/route` once per
  session (bounded reads) and emits one `NETWORK_PATH_ACTIVE` (1700) with the
  classified interface (`ethernet`/`wifi`/`vpn`/`loopback`/`other`), link
  speed (Mbps), and MTU. No raw SSID is disclosed (omitted by default,
  pending a future explicit policy). Per-tick `NETWORK_PATH_CHANGED`/`LOST`/
  `RESTORED` (1701–1703) monitoring is not yet wired into the live session
  loop — only the one-time session-start snapshot is emitted today (a
  documented, scoped gap; the `netinfo` builders for those transitions exist
  and are unit-tested but currently unused).

## Support bundles


`arcen-pier support-bundle [--out <DIR>]` dispatches before help parsing,
logging, TLS, or server startup. The default output is
`/var/lib/arcen/support`, mode `0700`; failure to create or write it is explicit
and requires `--out`.

The collector uses read-only log-root derivation and the existing recognized-log
inventory, preserving standalone `ARCEN_LOG_DIR` behavior without calling the
probing `logging::log_dir()`. It excludes `Xorg.log` and never traverses
`/run/arcen/sessions`, which contains Xauthority. Approved bounded diagnostics
include effective systemd configuration, service/runtime facts, command output,
and lifecycle excerpts whose journal fields or syslog hostname prefixes are
sanitized. Fixed 64 KiB streaming, 200 MiB included-log and 256 MiB total caps,
regular-file checks, same-directory partial publication, JSON redaction, and
typed source notices match the Windows adapter. Neither configured TLS
certificate/private-key path nor file is inspected, opened, hashed, or
recorded; bounded TLS lifecycle metadata can appear only through
already-sanitized logs/events. Neither archive names nor manifests contain the
hostname.

## Design behind the Linux Pier's rules

[`AGENTS.md`](AGENTS.md) lists the rules a change here must keep. This
section explains them: what each mechanism does, and why.

### Grading's transfer

Grading passes the depth-30 desktop's sRGB codes to the matrix untouched
(`Rgb10Signal::Direct`); `Config::apply_initial_video_request` states them
`srgb` for a Deck that claims `srgb_transfer` through the shared
`DesktopPlan::serving_sdr_desktop` (a declared PQ desktop then converts on
the sRGB curve). A Wayland Grading epoch gets the same `transfer=srgb`;
capenc passes it to the shared admission (`AdmissionRequest::sdr_transfer`),
which converts the compositor's PQ with the inverse of Mutter's 2.2-power
SDR decode (`SourceColour::sdr_content`) and states `srgb`. A compositor's
SDR content is measured, never assumed to follow the piecewise sRGB curve.

### capenc READY line and stdout framing

capenc emits `[capenc] READY version=1 backend=... codec=... cursor=local|host ...`
on stderr. The Pier's `parse_ready_line` requires the `cursor=` field. The
`cursor=` value echoes the `cursor=local|host` argv the Pier passes. A capenc
that does not emit the field fails with
`capenc READY protocol error: missing cursor`.

stdout is framed-v1 (`u32_be length || access unit`) unless the Pier passes
`framed-v2` (a Wayland metadata-cursor capture): then every record is
`u32_be length || u8 kind || body`, kind 1 an access unit and kind 2 a
cursor event (`arcen_media::capenc_stream`, bounded before allocation).

### A Native tablet on an Xorg desktop

`usb.passthrough` is the only switch: enabled by default, and
`"disabled"` turns off Native tablet and device forwarding together; no lab
feature or environment variable turns Native tablet on.

A Native tablet (ADR 0021) is the one device a dedicated Xorg admits beside
its own session's uinput devices. It stays on `seat0`, its nodes tagged for
Xorg by the helper's per-port rule before the port connects
(`ID_INPUT.tags=arcen_bridge,arcen_bridge_<display>`,
`LIBINPUT_IGNORE_DEVICE=1`, no `uaccess`, no logind `seat` tag); the
installed `/etc/X11/xorg.conf.d/90-arcen-bridged-usb.conf` makes every X
server ignore `arcen_bridge`, and the launcher appends, last and after the
isolation classes, a class ignoring every `arcen_bridge` again (the session
class admits by name and VID, which a bridged device can imitate) and the
one class that re-admits this display's own tag
(`arcen_usb_bridge::bridge_seat::xorg_session_bridge_class`).

`xf86-input-wacom` averages raw samples ("Wacom Sample and Suppress" 2, 4
by default); with one report per network round trip that made the X
pointer and application ink trail the bridged pen by about one and a half
reports. The desktop's bridge class therefore sets `RawSample` 1
(`bridge_seat::XORG_BRIDGE_RAW_SAMPLE`) and leaves `Suppress` at the
driver's default.

### Input on a joined console

A joined console's X server (ADR 0025) is not one Arcen configures, and
every X server on `seat0` would add the session's uinput devices. On a
joined console each device is admitted only while the shared proof
(`arcen_input::joined_input`) holds over the facts `input/joined_devices.rs`
reads, through the gate every injection passes (`uinput.rs` `GatedDevice`);
`net/joined_input.rs` proves them before the hello (an unproved keyboard or
pointer refuses the attachment, an unproved pen is released), again as soon
as the watch starts and then every two seconds, and the session's place in
front every 250 ms; every injection also checks that the session's own
terminal is in front, and a Deck's Ctrl+Alt+F-key (an X server's terminal
switch) is not passed on. A lapse shuts the gate at once (nothing is
written, not even releases; key state changes only once written); the
shared `JoinedInputGuard` decides when held input is released and input
resumes, or the attachment ends. The pen gets the same grace: unproved
past it, its device is destroyed (the Deck is told the pen works as a
mouse) and made anew at once behind the shut gate, at most three times an
attachment; when the new device is proved the pen is admitted again and the
Deck is told Tablet support resumed (#949).

Who may read a device is the shared `classify_reader`; Linux reads only the
facts (each reader's uid, its login from the root-owned `user-<uid>.slice`
and `session-<id>.scope` levels of its cgroup, its namespaces, whether its
descriptors were readable). A reader is matched by the device number
(`st_rdev`, `statx` with `AT_STATX_DONT_SYNC` through
`/proc/<pid>/fd/<n>`) of what it holds, never by path: a bind-mounted,
hard-linked or second `mknod` node is the same device, and path text
alone (a `/dev/input/…` file in a user's own namespace) never counts. A
descriptor is a reader only when its `fdinfo` (read first) and the
`statx` describe the same open file (inode and mount) and it is not
`O_PATH`; one that disagrees in three reads is an unstable handle (an
`O_PATH` handle, which needs no read permission, swapped in a loop),
not a reader, so an account that cannot read the node cannot stop the
session with it. Below kernel 5.14 (no `ino` in `fdinfo`) such a handle
could still stop it (fail closed). Root, the `input` group and `uaccess` ACL
holders can still read the devices unseen (`SCM_RIGHTS` in flight,
io_uring fixed files, a thread's own descriptor table) and can stop a
joined session by holding a node; the proof is against other sessions
and display servers, not the host's administrators. System services (`acpid`, `thd`, `gpm`,
`brltty`) and the joined session's own processes are allowed and logged
once per attachment; another session, a login screen, another display
server, another account and a known input bridge are not.

A joined console takes a bridged pen by the host-decoded route
(`net/joined_pen.rs`): the Pier reads the pen with the shared reader
(`HidPublishPolicy::Nothing`) and posts it through the session's typed
uinput pen, which is kept, not released. The route is offered only while
the shared `joined_pen` proof holds over the facts
`input/joined_devices.rs` reads (the joined X server, found by its
listening `/tmp/.X11-unix` socket, has the event node open; no node is
open in another session, display server, account or input bridge, as
`classify_reader` judges it; the session is logind's active one), and the
proof is repeated every two seconds; a gap ends Native tablet without
another event.

### The session's layout reaches the Deck

The Xorg session's layout reaches a Deck that types committed text as a
`host_keymap` notice (source `x11_core_keymap`), as on Wayland: the
committed-text connection (`input/x11_text.rs`) reads the core keyboard
mapping, the active group and `_XKB_RULES_NAMES`, at attach and every
second, and sends a notice only when what the layout types changed. Both
providers build it with `input/keymap.rs::host_keymap_msg`, a thin
evdev wrapper over the shared `arcen_input::text::host_layout` builder
every Pier uses (positions, validation, `HostKeymapNotices`); main-block
evdev codes come from the shared `set1_position` table.

### Headless Wayland session

- **Audio.** The session's audio is its own graph
  (`session/wayland/audio.rs`): a session sink from an `XDG_CONFIG_HOME`
  drop-in plus a private `pipewire-pulse`, or, on a PulseAudio host, pulse
  tunnels into the user's server; the choice is
  `arcen_session::local_playback::resolve_wayland_audio` from host facts.
- **The GNOME login.** The agent serves `org.gnome.SessionManager` on the
  private bus with `SessionIsActive=false`, `CanShutdown=false` and no
  logind `IdleHint`, unlocks the keyring with the login password handed
  through the agent's stdin, and runs the settings daemons and XDG
  autostart as optional members. `gnome-session` is not started: GNOME 49
  runs it only under the user's systemd manager, outside the scope and
  private bus.
- **Idle.** The `DeckAttachedInhibit` idle inhibitor means an attached Deck
  without input never reaches the idle lock.
- **The first key.** The input probe creates the session's keyboard
  (`MutterSessions::prime_keyboard`, a `KEY_RESERVED` press Mutter turns
  into no event): Mutter 42+ creates a `RemoteDesktop` keyboard only at its
  first key press, and a headless or native seat has no other, so without
  it every session's first key reached applications as a lone release.
- **Pen.** The agent probes the compositor's EIS seat for an emulated
  stylus at start (`session::wayland::eis`, pure-Rust `reis`) and reports
  it in the input `hello` as `StylusFacts`. The seat pen
  (`wayland.lab_seat_pen`) is for a compositor built with the
  headless-input patch, and is owned by the desktop.
- **Seat pen pressure.** The compositor's libinput normalises from its 1 %
  lower threshold and Mutter 46+ multiplies its curve by the pressure
  (squares it with GNOME's default curve, GNOME/mutter#5077).
  `SeatPenPressure` inverts both. A prefix whose Mutter carries the fix
  (`patch-pressure-curve-51.py`) says so in
  `share/arcen/mutter-pressure-curve`, bound to the library's SHA-256;
  `input::pressure_curve::SeatPenPressurePlan::resolve` reads it each time a
  seat pen is built and then inverts libinput's threshold only.
- **Committed text in a Wayland session.** The agent reads its compositor's
  keymap as a Wayland client (requesting `wl_keyboard` before the seat
  advertises the keyboard capability crashes headless Mutter 49.4),
  indexes it with libxkbcommon loaded at run time, and types by proven
  keycode strokes (Shift and AltGr held by their own keys, every stroke
  replayed on the compositor's keymap first) only what the keymap proves;
  with several differing groups, only strokes every group agrees on unless
  the live group is known. The text connection
  (`session/wayland/eis_text.rs`) is long-lived; the stylus probe
  (`session/wayland/eis.rs`) is short-lived.
- **DMA-BUF.** The verified `gpu-convert` route is EGL image → GL blit into
  a CUDA-registered texture → CUDA copy; same GPU only; `PipeWire` explicit
  sync honoured.
- **Speed's refresh.** A session created for Speed runs its virtual output
  at the display's own refresh on Mutter 49's virtual outputs, and at the
  shared `paced_output_refresh_hz` only where that alone holds.
- **Cursor mode.** `metadata` for a Deck that wants a local cursor and
  declared `cursor_image_v1` on a host whose record proves
  `cursor_metadata`, `hidden` (`cursor=local`, the Deck's own pointer) for
  any other Deck that wants a local cursor, `embedded` (`cursor=host`) only
  for a host-cursor request. A metadata desktop's capenc writes framed-v2
  cursor events; the Pier keeps the desktop's cursor
  (`media::wayland_cursor`, outliving attachments because Mutter sends a
  sprite only when it changes) and sends `CursorUpdate` images on the input
  lane. On an Xorg desktop the cursor watcher (`cursor_watcher.rs`) feeds
  the shared `HostCursor` with XFixes images and names, through the same
  `CursorFeed`.
- **Software encoding.** `encoder=software-h264` runs capenc's separate
  `linux-wayland-software` composition (shared memory only, the shared
  software loop `arcen_media::canvas::CanvasEncodeLoop` with `PipeWire`'s
  damage regions, no CUDA). The qualification probes the native encoder
  and records `facts.encoder.native`, and a host without one sizes each
  session's output to OpenH264's limits before it exists and asks for
  software directly; on such a host a `display_update` is fitted too, and
  an attach fits an oversize resizable output before capture.
- **Outputs.** Mutter 49+ uses `RecordVirtual` monitors created by
  negotiating their exact size (`arcen_capenc::materialise_virtual_output`)
  and placed with `ApplyMonitorsConfig`. A resized epoch keeps the new
  size's capture-rate evidence (Auto needs it as much as Speed; an Auto
  epoch is asked for Auto at no more than its served rate, shared
  `resized_epoch_request`), and one that cannot take over restores the
  previous size and streams on (`resize_recovery`). Older compositors keep
  fixed `--virtual-monitor` outputs. An output count change adds streams
  to the running ScreenCast session (`ScreenCast.Stream.Start`) or stops
  them; each output is placed at the UI scale
  `arcen_outputs::choose_output_scale` picks from the client display's
  density.
- **Multi-monitor.** Each output gets its own capenc and stream hand-off
  (`MonitorCaptureBinding`), region input lands on the output that shows
  the region, and a reattach with another layout moves the outputs in
  place before the first capture epoch.

### Session admission and the seat

A Pier drives **one physical desktop session at a time**. That is a hardware
constraint, not a policy one: a second concurrent session would fight the first
over the same display, input devices, and encoder. The Pier therefore holds a
capacity-one session admission gate, and keeps the slot reserved for a bounded
reconnect window so a dropped Deck can resume rather than lose the session.

The host's X11 seat is a second, host-wide limit: one X11 desktop per host.
A dedicated Xorg desktop is a logind session on `seat0` at VT 1, and logind
refuses a second one ("already occupied", which `pam_systemd` turns into a
PAM success without `XDG_SESSION_ID`).

A host without a display manager gets the account's real login session,
not a per-connection desktop: systemd runs `arcen-pier login-session` as its
own unit, which opens PAM `arcen-login` on `seat0` at a free VT, starts a
console-seat X server (`XorgSeat::Console`) and the user's X session entry
through `Xsession`, and lives until the user logs out. The console path
joins it like any console session.

To join the account's own GNOME Wayland console session, the console
agent's `--wayland-join` mode runs as the account on the session's own user
bus and re-checks the proven compositor before it uses the bus.

A seated desktop is local to polkit (it never reads logind's `Remote`), so
Arcen's rule `05-arcen-remote-session.rules` gives remote seated sessions
polkit's `allow_any` answers, keyed on `REMOTE=1`, `TTY=arcen` and
`seat-arcen-pen-…`.

## Multi-monitor

Multi-monitor (up to 4 NVIDIA heads) is wired end-to-end. By default the
Pier discovers the driver's `DFP-N` roster from a short startup Xorg probe,
ranks heads by maximum pixel clock, and advertises only when discovery
succeeds. `platform.multi_monitor.heads` remains an ordered override;
`multi_monitor.enabled: false` (or the earlier
`platform.multi_monitor.advertise_enabled: false`) is the off switch, and
`multi_monitor.max_monitors` caps the offer.

## Deferred / roadmap

- Per-head rotation discovery. Every configured NVIDIA head is treated as
  rotation-capable (`HeadCapability::new`) until per-head discovery is built
  and validated on NVIDIA hardware.
- Fine-grained NvFBC damage. Shared-CUDA ToCuda exposes only frame-level
  `bIsNewFrame`; public NvFBC 1.7/1.9 diff maps are ToSys/ToGL-only. A future
  producer must preserve zero-copy through an approved design or use an original
  CUDA comparison kernel.

## Capture colour depth and the two native paths

NvFBC's Linux capture ceiling is 8 bits per component. The Linux Pier therefore
has two separate capture paths rather than widening the existing one.

| Resolved contract | Capture pipeline | Session truth |
| --- | --- | --- |
| Auto / Speed, 4:2:0 8-bit | NvFBC → CUDA → NVENC | `capture=nvfbc capture_zero_copy=true` |
| Developer Full Colour, 4:4:4 8-bit | NvFBC YUV444P → CUDA → NVENC | Same device-to-device path |
| Grading, 4:4:4 10-bit BT.709 | Depth-30 Xorg → XShm RGB10 → shared P16 conversion → CUDA upload → NVENC | `capture=xshm capture_zero_copy=false` |
| HDR requested from Xorg | Resolve to the Grading pipeline before capenc starts | Matrix, primaries, and transfer degradation reported; Deck remains SDR |

These are parallel implementations, not stages in one adaptive loop. Changes
to XShm admission, conversion, cursor handling, or performance must not alter
the NvFBC path taken by every eight-bit session.

**The desktop's depth.** XShm can only read ten bits from a depth-30 server,
and X11 has one depth per server for its whole life. At depth 30 Firefox
(whose GPU test refuses EGL at any depth but 24, then fails its GLX fallback
under libglvnd with `BadAccess` on `X_GLXMakeCurrent`) and Chromium/Electron
(no 8-bit-alpha EGL/GLX config: depth-30 visuals carry two alpha bits)
render in software; GNOME Shell, `glxgears` and GTK GL views do not care.
So the depth is a per-desktop decision made at creation:

1. Before `SessionRegistry::acquire`, `net/server.rs` asks
   `Config::new_x11_desktop_depth` (the shared `choose_desktop_depth` over
   `video.x11_desktop_depth`, the resolved session bit depth and
   `video.desktop_encoding`) and hands the depth to the launcher as an
   enumerated fact (`OpenRequest::x11_desktop_depth`, only 24 or 30).
2. The root launcher rewrites the template's single `DefaultDepth` and
   Display `Depth` lines, and raises (never lowers) a single head's `Virtual`
   per axis to the served size
   (`arcen_outputs::with_session_screen`); a template of another shape keeps
   its own depth. After start it reads the root depth with `xdpyinfo` and
   returns it (`LauncherResponse::x11_root_depth`); an unknown depth counts
   as eight-bit. `SessionMetadata::x11_desktop_depth` carries it for the
   desktop's life.
3. After `acquire`, a sign-in whose plan is deeper than the attached desktop
   is resolved again with `Config::attached_desktop_depth` set: the shared
   `serve_on_fixed_depth` serves it as Auto (`eight_bit_source`), the first
   `served_pipeline` message carries `EIGHT_BIT_DESKTOP_DETAIL`, and the
   later `quality_settings` respawn keeps the Auto plan. The desktop is never
   replaced for its depth.

The public NvFBC headers, through API v1.9, define exactly six buffer formats:
`ARGB` (0), `RGB` (1), `NV12` (2), `YUV444P` (3), `RGBA` (4) and `BGRA` (5).
All are 8-bit-class. There is no `P010`, `Y410`, `RGB10A2` or FP16 member to
request. Two independently mirrored copies of the header agree, and the local
constants `BUFFER_FORMAT_YUV444P = 3` and `BUFFER_FORMAT_BGRA = 5` are not two
formats chosen from many — they are two of only six that exist.

For an eight-bit contract, `nvfbc_capture_is_yuv444` may ask NvFBC for its
existing YUV444P output and `nvenc_cuda::Encoder::stage` performs only a
device-to-device copy into the rotating NVENC input slot. This remains the
default fast path and reports `capture=nvfbc capture_zero_copy=true`.

For every depth above eight, `linux_capture_backend` selects XShm before NvFBC
is opened. `linux_x11` reads the authenticated dedicated Xorg root through
MIT-SHM 1.2, requires depth 30/32 bpp/TrueColor, derives component shifts from
the actual visual masks, and passes those packed RGB10 words to the CUDA NVENC
encoder. An NVIDIA GRID depth-30 visual is `XBGR2101010`
(`R=0x000003ff/G=0x000ffc00/B=0x3ff00000`), demonstrating why a fixed
`A2R10G10B10` assumption is unsafe.

The wide path converts directly from the host XShm mapping into MSB-aligned
YUV444 P16 or P010 storage, then performs one host-to-device upload. It reports
`capture=xshm capture_zero_copy=false`. Because every frame is copied and
converted on the CPU, the path is budgeted in pixels — one 3840×2160 frame,
edges up to 8192 (`arcen_media::video::host_converted_capture_fits`) — not a
3840 by 2160 box, which refused a 3600×2262 Retina desktop. The Pier fits a
ten-bit session's geometry to that budget before it arms the display, on
connect and on a live resize (`fit_to_capture_limits`, `resize_target`), and
capenc's no-frame native probe, which runs before that modeset, probes a
budget-sized part of a desktop that is still larger.

Xorg does not define an HDR composition space, and Resolve's Linux viewer does
not provide one. The Xorg provider therefore fails closed on PQ/HLG at capenc
and the Pier resolves an HDR request to HEVC 4:4:4 10-bit full-range BT.709.
The Deck reports matrix/primaries/transfer degradation and stays in SDR. An
operator-declared Rec.2100 PQ desktop (`video.desktop_encoding`) is the one
Xorg exception. Linux desktop HDR is otherwise served by the Wayland provider
on Mutter 50 or newer.
