# ADR 0008: Virtual Display for Windows Hosts

**Status:** Superseded for product shipping (2026-08-11).
The source-only first-party experiment remains on disk, but Arcen does not
package, install, sign, service, or maintain a virtual-display driver.

[vdd]: https://github.com/VirtualDrivers/Virtual-Display-Driver

## Context

Pier-Windows serves a client by **mutating the physical display**: it changes
mode, and under `DisplayPolicy::ExactIsolated` makes the target the only active
output at (0,0). Because that is destructive, it writes a recovery journal
first, arms a watchdog, and restores on the way out.

That machinery (`display.rs`, `recovery.rs` and `nvapi.rs`) is the largest
part of the Windows Pier, and it is where the failures come from. A sign-out
once stranded a journal, and every later session was refused with an
instruction to run `arcen-pier restore-display`, a command that needs an
interactive desktop and so cannot run on a host reachable only through the
product that refused. Restoring automatically and setting an unapplicable
journal aside fixed that case, but the class of problem is structural: the
Pier breaks something global and promises to put it back.

An indirect display driver (IddCx) inverts that. The host presents a *virtual*
monitor at exactly the client's geometry and captures it. Nothing global is
mutated, so there is nothing to restore.

## Decision drivers

**A virtual display does not create sessions.** The one-interactive-desktop
limit on client SKUs is enforced by `termsrv.dll` as licensing policy; a display
driver creates monitors inside a session and cannot grant new ones. The session
takeover and the credential-provider scenario handling
remain necessary and unaffected. Multi-session means Windows Server with the RDS
role, or Azure Virtual Desktop.

**Comparable products have converged on IddCx.** Remote-workstation products
have moved from custom virtual display drivers to indirect display drivers, or
shipped one from the start; others ship no driver and ask headless users to
install one.

**Signing is the real cost, and Arcen already owes it.** An IddCx UMDF driver can be
*attestation* signed (EV certificate + Partner Center, 1–3 days) for Windows
10/11 desktop, but attestation is blocked on Windows Server, which needs WHQL.
`arcen-microphone` already needs that same pipeline and lists "protected
EV/Partner Center and WHCP/HLK signing" as remaining evidence. The pipeline is a
prerequisite either way and should be built once.

## Options

### 1. Fork VirtualDrivers/VDD and ship it

MIT licensed, no copyleft, already attestation-signed, headless-oriented.
Rejected as a *shipping* path for three reasons:

- **Provenance.** `arcen-microphone` is deliberately independently authored and
  states it does not derive from SysVAD, WDK samples, virtual cable projects or
  third-party drivers. Shipping a forked community driver would abandon the
  standard set for Arcen's only other driver, and would need clearance and an
  intake under `legal/ORIGINS.md`.
- **No dynamic control.** VDD reads its monitor count at startup and exposes no
  documented IOCTL for adding or removing a monitor at runtime. Arcen needs a
  monitor created per session at the client's geometry, which is exactly the
  capability VDD lacks.
- **RDP is its weak point and Arcen's main path.** VDD is a console-session IDD, not
  a remote-session driver (`IDDCX_ADAPTER_FLAGS_REMOTE_SESSION_DRIVER`), and
  session transitions are a reported instability trigger. Users arriving over
  RDP is the case this product must handle.

### 2. Write an original IddCx driver

Use only Microsoft's public WDK/IddCx headers and API documentation, with
original Arcen implementation. Do not copy Microsoft samples, community
drivers, proprietary SDK payloads, or another product's code. This gives a clean vendor
namespace, a bounded IOCTL interface designed for the LocalSystem broker, and
explicit render-adapter LUID selection.

### 3. Keep mutating the physical display

The status quo. Rejected as a destination, though it remains the shipping
behaviour until a driver exists.

## Superseding decision (2026-08-11)

Windows Pier consumes display targets owned by the installed Windows display
stack. Those targets may come from physical outputs, native NVIDIA
Quadro/datacenter/vGPU output slots, a hypervisor display device and its signed
guest driver, or an independently installed signed IddCx/indirect-display
driver. Arcen does not bundle, recommend, configure, update, or roll back an
external display driver.

For a supported NVIDIA adapter, Pier may provision an otherwise empty native
display ID by writing an Arcen EDID through NVAPI. This is not a new driver and
does not create a target from nothing: the NVIDIA driver must already enumerate
the display ID and one-bit output ID. Pier journals the complete pre-mutation
Windows topology and every original EDID, arms its out-of-process watchdog,
writes only the missing EDIDs, re-probes CCD/DXGI, and admits the request only
after the requested targets are active. The EDID changes then commit or roll
back with the physical output-provider transaction.

On a host with more than one adapter, one is selected as Arcen's sole
display/capture/NVENC adapter, and the transaction runs on that adapter.

### Native NVIDIA provisioning and its rollback

`platform.multi_monitor.nvidia_headless_enabled` unset lets startup enable
native NVIDIA provisioning for a GRID/Quadro-class adapter; `false` turns it
off and `true` forces it.

After a native display hotplug, CCD regenerates boot-local source,
clone-group and desktop-image identifiers, so generic topology recovery
alone can reject the regenerated topology or leave Arcen-written EDIDs
connected but inactive. The rollback therefore combines every Arcen-written
EDID with the physical topology journal and restores exact modes before it
removes the synthetic EDIDs. It removes the recovery journal only after it
has verified that:

- the original EDID and mode are back;
- every added display ID is disconnected with no EDID;
- the original active paths, geometry, rotation and primary output are back.

The Pier refuses three or more headless NVIDIA displays: applying that
topology can block `SetDisplayConfig` without a safe way to interrupt it.

The existing first-party IddCx source and provider contracts remain
non-product research evidence only. They are excluded from packages and do not
define the shipping architecture. Any future proposal to ship an Arcen display
driver requires a new ADR and explicit Release/Security approval.

This also means:

- Microsoft Basic Display Adapter cannot be used to invent an extra target; it
  can drive only paths exposed by the underlying hardware or hypervisor.
- RDP's Microsoft Remote Display Adapter belongs to an RDP session and is not a
  reusable display provider for Arcen's console/direct session.
- A headless Windows operator may separately use a reputable signed
  virtual-display driver, but its trust, Secure-Boot compatibility,
  servicing and recovery are outside Arcen.
- Native NVIDIA provisioning is default-off and requires exactly one explicit
  display/stream adapter. Capture and NVENC stay on that adapter; other GPUs
  remain outside Arcen's allowed set for application compute.

### Amendment (2026-12-05): serve the displays Windows set (#605, #606)

Field reports on a GeForce RTX 5090 Pier: two-display sessions failed on
two DisplayPort dummy plugs ("monitor 1 pipeline geometry differs from the
topology plan", one plug set to 1920x1079) and on two virtual displays of an
independently installed IddCx driver ("dry-run could not bind planned
physical output `\\.\DISPLAYnn`", a new name on every attempt). One display
worked on each. Both are the documented routes of this decision, so the
Pier serves whatever displays Windows owns, physical, dummy plug, IddCx
virtual or any mix, by one shared rule
(`arcen_outputs::windows_served_outputs`); the Windows adapter only reads
and applies.

1. **Identity is the display path.** A planned output is named by the
   adapter that owns its display path in Windows' display configuration
   (`DISPLAYCONFIG_PATH_TARGET_INFO::adapterId`) and its target id, plus the
   monitor's device path. An IddCx display is rendered on a GPU and DXGI
   lists it under that GPU, while its path belongs to the indirect display
   adapter; the plan carried the GPU's LUID, so no path matched (#606).
   `\\.\DISPLAYn` names, output ordinals and adapter descriptions are never
   identity: an IddCx adapter that restarts gets a new LUID and new names
   while its monitors keep their device paths, and a preflight rebinds the
   plan to them (`bind_plan_targets`) and takes their current names and
   DXGI ordinals from a fresh inventory (`with_current_selectors`), which
   Advanced Color, the window-layout record and capture read. A planned
   display that is gone is never applied.
2. **Plan, apply, read back.** What Windows set after the change is read
   back (`read_back`). Every planned display active and alone, at whatever
   size or place Windows set, is served as set: capture, encoders, input
   regions and the hello are built from that reading, and a display not set
   at the size the Deck asked for says so on its applied media plan
   (`served_as_windows_set`) and in the Deck's served-layout report.
   *2026-12-05, #620:* a display Windows keeps at its own timing while
   scaling a smaller desktop into it (a virtual display left at 1280x720 on
   its 1920x1080 timing: image surface 1920x1080, clip 1280x720) was planned
   at 1920x1080 with that scaled image kept, which `SetDisplayConfig`
   refused with 87 on every attempt, re-plan included. A planned path now
   keeps its timing and desktop image only when they show the planned source
   one to one; a fitting timing with a scaled image is given a one-to-one
   image (`windows_topology::retarget_path`).
3. **Plan again once.** A stale plan (preflight), a plan Windows refused
   (bind: a display path that went away while it was applied) or a reading
   that is not servable (verify) is planned again from the displays as
   Windows has them now; a plan with a synthesized NVIDIA timing that fails
   to bind is planned again at the modes the displays list. A second failure, a failed rollback, or
   less than `REPLAN_SETUP_RESERVE` (20 s: applying, verifying and starting
   capture again) of the agent's 25-s setup budget left
   refuses the session with its reason (`replan_after`). The recovery
   journal and the pre-change topology restore are unchanged: the rollback
   of the failed attempt replays them before the second plan reads anything.
   *2026-12-05, #609:* a re-plan repeats real work, so it claims the shared
   `SetupExtension::Replan` once (`arcen_session::setup_budget`): the agent
   and the broker both lengthen their limits by 15 s, the broker never past
   45 s, and the reserve is counted with it. On a GRID vGPU Pier a two-display
   setup took 23 s of the broker's 30 s before any re-plan, so a re-plan was
   refused after its 5th second or cut off by the broker. The same change
   starts every display's capture engine at once
   (`arcen_outputs::start_all_concurrently_or_rollback`, still all or none):
   each engine took 4.6 s to its first frame there, 3.5 s of it Desktop
   Duplication finding no image before Windows Graphics Capture.
   *2026-12-05, #613:* an IddCx adapter that restarted while the applied
   layout was verified left the pre-change topology under the old adapter
   LUID, so restoring it as recorded was refused (`SetDisplayConfig` 87), the
   rollback counted as failed and the session was refused without a
   re-plan, although the journal replay (which already rebinds by stable
   identity) later put the displays back. The rollback now binds the
   recorded topology to the paths Windows lists (`bind_restore_targets`):
   a path listed as recorded with its recorded monitor is kept, a
   re-enumerated one is found by its monitor's device path on exactly one
   active path, and the topology is rebound to them, applied and verified by
   stable identity. That rollback succeeded, so the failed verify is planned
   again once within the same reserve and extension. A recorded display
   that is gone, ambiguous or without a device path is never applied: the
   rollback fails, the journal stays armed and nothing is planned again.
4. **NVIDIA synthesizes timings only on its own connectors.** An indirect
   display rendered on a Quadro, RTX Pro or GRID GPU is planned at the modes
   its driver lists, and so is a virtual GPU's own head (NVAPI
   virtualization mode VGX, #609): `NvAPI_DISP_TryCustomDisplay` there fails
   with `NVAPI_ERROR`, or reports success while the head keeps its timing.
5. **Odd sizes are served one to one.** A display whose own mode is a line
   short (#499) is captured, encoded and decoded as its desktop padded to an
   even picture with one black line, in every multi-display path; encoder
   admission compared that padded stream with the odd desktop and refused
   it (#605). H.264 and HEVC 4:2:0 crop in units of two lines, so a stream
   cannot signal an odd height there; the hello publishes the stream and
   names the padding (`stream_padded_to_even`), and nothing is scaled.
6. **A session display changed while streaming** (another mode set in
   Windows or the GPU's control panel, a display turned on) is read back on
   every health tick and the session's layout applied once more
   (`drift_response`), and the colour state is proved again as at setup (an
   HDR session that lost HDR ends with the setup's reason, an SDR one goes
   on); a layout that does not hold ends the attachment with the reason instead of streaming a desktop the capture and input do not
   describe. Telling the Deck a new layout mid-session needs an applied
   topology update on the wire, which protocol v5 carries only in the hello.

The remainder of this ADR is retained as historical rationale and records the
implemented source experiment; its original shipping decision below is no
longer active.

## Original decision (superseded)

**Adopt IddCx as the intended architecture for Windows display, and maintain an
original first-party driver.** Do not fork or install VDD as part of this
implementation. This decision is superseded by the 2026-08-11 decision above.

The first tranche now provides:

1. `arcen-iddcx-provider`, a safe Rust contract/model crate for exact
   capabilities, adapter affinity, EDIDs, modes, and one-to-four monitor
   requests;
2. an original UMDF 2.33 / IddCx 1.4 provider with handle-owned atomic
   replacement, rollback, cleanup rollback, dynamic monitor lifecycle, exact
   display configuration, and swapchain render-LUID verification;
3. an inherited broker-to-agent control-handle seam and an
   `arcen_outputs::OutputProvider` implementation. `platform.iddcx.enabled` is
   false by default and the offer
   is withheld unless the full driver capability and affinity gates pass; and
4. source-only manifests, portable lifecycle tests, and an unsigned WDK build
   path that never signs, installs, or deploys.

Shipping remains sequenced behind Release/Security-owned EV certificate,
Partner Center attestation, and the Windows Server WHQL/HLK decision. Physical
display mutation remains the default fallback while the IddCx gate is off.

## Consequences

- The display recovery journal, its watchdog, and the topology restore paths
  become a fallback rather than the primary path. `nvapi.rs` mode and timing
  fixups exist to make a *physical* vGPU head accept a client geometry, and lose
  most of their reason to exist.
- Arcen takes on a second driver, with the servicing, HVCI, Driver Verifier and
  rollback obligations `arcen-microphone` already documents.
- The control device remains SYSTEM/Administrators-only. The broker opens one
  inheritable handle and grants the session agent only that handle; the device
  ACL is not weakened for interactive users. Closing the last handle removes
  the complete virtual topology.
- Attestation-only signing would restrict virtual display to Windows 10/11
  desktop; Windows Server hosts would keep the physical-display path until WHQL.
- Nothing here changes account switching. The session work stands on its own.

## Open questions

Recorded because they are unverified, not because they are unimportant:

- Whether an IddCx monitor binds correctly on NVIDIA vGPU profiles, including
  compute-only profiles with display outputs disabled.
- Whether a console-session IDD survives an RDP connect and disconnect cleanly,
  or needs `IDDCX_ADAPTER_FLAGS_REMOTE_SESSION_DRIVER` handling.
- Whether WHQL-signed IddCx drivers load on all supported Server SKUs.
- Runtime capture/NVENC behavior on the intended NVIDIA vGPU profiles. Source
  and unsigned compilation do not replace signed lab installation evidence.
- Driver Verifier, HVCI, suspend/resume, GPU reset, and RDP transition evidence.
- Release signing, servicing, rollback, and Server WHQL/HLK approval. These are
  external requirements, not source-completeness claims.
