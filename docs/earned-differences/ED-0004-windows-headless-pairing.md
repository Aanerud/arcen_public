# ED-0004: Windows NVIDIA headless screens are planned onto their own displays

- Status: agreed (owner, 2026-12-11): a Rewrite, extended the same day to
  finish three screens (setup budget, four-screen provisioning).
- Issue: #968
- Baseline: `v0.24.0`. Two steps of the Windows Pier pair Deck screens with
  NVIDIA headless displays, each by position, in different orders:
  - EDID provisioning: contracts primary first, then roster order
    (`hosts/windows/src/nvapi_headless.rs`, `prepare_provisioning`), zipped
    with display ids sorted by NVIDIA output id, descending
    (`desired_display_ids`).
  - Topology planning: the Windows inventory sorted by
    `(!primary, DXGI global index)` (`hosts/windows/src/gpu_probe.rs`,
    `inventory_outputs`), zipped with the monitors primary first, then
    roster order (`shared/outputs/src/windows_topology.rs`,
    `assignment_order`, `plan_topology`, `plan_current_monitors`).
  - Placement: a monitor with no touching path to the primary keeps its
    absolute logical offset (`plan_monitor_offsets` through
    `arcen_media::plan_edge_aware_offsets`), leaving a gap.

## Evidence that the baseline path is the cause

- Lab (Windows, NVIDIA GRID V100D-16Q, 2026-12-11, lab build with the
  two-screen cap raised): three screens with a 1692×3008 portrait one were
  refused at 13:49 and 13:55 UTC with `monitor "3" requests 1692x3008@60hz,
  which matches no supported mode on its assigned output`, after the EDIDs
  for all three displays were written and read back. The display written
  for the portrait screen was given to a landscape one.
- Lab, same day, 10:28 UTC: a two-screen session planned the portrait
  screen at x −4700 (the Deck's left-out 3008-wide middle screen still
  between it and the primary); Windows set it at −1692 and the Pier logged
  `Windows set the session displays differently from the plan`.

## Minimal fixes tried

- Sorting the Windows inventory by NVIDIA output id in `gpu_probe` (a Fix,
  about 10 lines) would make the two positional orders agree on this
  driver, but it pairs by position still, on an assumption (DXGI order and
  output id order) no API promises, and it changes the order every other
  Windows provider plans on. Not pursued.
- Pairing by identity alone, without the gap fix, is about 140 product
  lines; with the placement fix about 260, past the Repair limit of 100.

## The difference

- `shared/outputs` `windows_topology`: `MonitorOutputBinding` (client
  display id → adapter LUID and CCD target id) and
  `PhysicalOutputInventory::with_bindings`. The three planners give each
  bound monitor its own output, whatever the enumeration order; a bound
  monitor whose output is missing is refused (`UnboundMonitor`). An unbound
  inventory plans exactly as before.
- `shared/outputs` `windows_topology`: a monitor that touches nothing
  placed before it is moved flush against the placed monitors on its own
  side, keeping its other coordinate when that still meets one
  (`close_gaps`). The tests that pinned the old gap are changed to the
  flush placement Windows applies.
- Windows Pier: `prepare_provisioning` returns the display id written for
  each contract, in request order; `HeadlessPlanningLease::display_ids`
  carries it; the session maps each output's `\\.\DISPLAYn` to its NVIDIA
  display id (`NvAPI_DISP_GetDisplayIdByDisplayName`) and binds the
  inventory before admission, logging each pairing at info.
- Contracts changed: `provision_nvidia_headless_outputs` returns the
  display ids with the preparation (one caller,
  `DisplayManager::prepare_nvidia_headless_multi`). Nothing else.

### Second part: a setup budget the plan earns (owner, 2026-12-11)

With pairing fixed, three screens were planned and applied exactly but
refused on the fixed 30 s readiness wait: provisioning 12 s, enumeration
settle 6 s, apply and verify 12 s, then about 11 s to start capture. The
agent's apply step also ran past its own 25 s budget, so the Deck saw the
broker's timeout instead of a refusal. Each decision was taken top down
(domain constraints, then design, then mechanics):

| Layer | Decision | Why |
| --- | --- | --- |
| L3 constraint | Every setup ends ready or with a typed refusal the Deck shows; displays and EDIDs are always rolled back; one shared budget per session; longer only when measured and bounded; one and two screens keep 30 s exactly | A Pier never leaves a Deck hanging, and a budget that grows without evidence hides faults |
| L2 lifecycle | The budget is a per-session value, `SetupBudget::for_plan(SetupPlan { displays, monitors })`, decided once at setup start. The broker (`ReadinessWait::with_budget`) and the agent (`SetupDeadline::begin_with`) each decide it from the same start packet: configuration, Deck request, sent offer. Monitors count up to what the offer allows | No new IPC or wire message: both processes already hold those facts, and the agent's copy of the configuration round-trips through the start packet (tested) |
| L2 bounds | `BASE` 30 s; three NVIDIA headless displays 60 s (agent 55 s); four 90 s (agent 85 s); `AGENT_READY_HARD_CAP` 105 s including a re-plan's 15 s | Three measured 38 to 43 s; four measured 33 to 35 s (landscape) and 59 to 69 s (two portrait). Each bound keeps about a quarter of headroom over the slowest run measured |
| L2 error (m13) | `SetupStep` (provisioning, settle, apply, capture start) and `SetupOverrun`, refused through the existing `multi_monitor_refused` path: user-facing and permanent for this attempt, so no retry. A step still running at `SetupDeadline::abandon_at` (1 s before the broker's wait ends) is given up so the refusal reaches the broker first. One NVAPI status is transient on vGPU and retried, bounded (−174, three times 500 ms apart) | The Deck already shows `multi_monitor_refused` text; a new refusal kind would change every Deck and the shared failure vocabulary for no gain |
| L2 rollback (m12) | A step's own bounded waits end inside the budget and roll back in the agent (the provisioning settle wait now honours `AGENT_SETUP`). A step that cannot be interrupted (`SetDisplayConfig`) is abandoned: the agent refuses and exits, and the existing journal recovery restores the console as LocalSystem | The rollback paths are the existing ones, unchanged |
| L2 domain (m09/m05) | `NvidiaDisplayId` and `ProvisionedDisplay` carry the pairing; `provisioned_displays` refuses a count mismatch | A positional zip of bare `u32`s cannot come back unseen |
| L1 mechanics | Typed `SetupOverrun`, no `unwrap` in product code, `tokio::time::timeout_at` on the async side, no sleep past the deadline | — |

Four screens (third part, owner, 2026-12-11 night: "make four work or
prove why not"). The first conclusion, that the fourth head was somebody's
monitor, was wrong. This is a vGPU guest, and the V100D-16Q profile gives
it four virtual displays at 5120×2880 or lower (NVIDIA Virtual GPU Software
User Guide 17.0, A.1.21, "Q-Series Virtual GPU Types for Tesla V100 PCIe
32GB", <https://docs.nvidia.com/vgpu/17.0/grid-vgpu-user-guide/index.html>:
the vGPU type sets how many virtual display heads a guest gets). NVENC is not the limit either: Volta has three NVENC engines and
"Unrestricted" concurrent sessions on data-centre boards (NVIDIA Video
Encode and Decode GPU Support Matrix,
<https://developer.nvidia.com/video-encode-and-decode-gpu-support-matrix-new>),
and admission measured four streams at p95 encode 8–9 ms, `accept`.

The work went log → hypothesis → lab build → result, four times:

| Iteration | Evidence logged | Hypothesis and change | Result on the lab |
| --- | --- | --- | --- |
| 1 | Every head's NVAPI state per step: `0x80061083` connected, physically connected, no EDID (status −121), not in the NVAPI config | A vGPU guest's head without its own EDID is a spare even when the GRID driver says physically connected (`keeps_its_own_edid(display, vgpu_guest)`); a GPU with connectors keeps the safeguard | Four landscape **passed** (34.5 s). The four-screen rollback then waited 30 s for `0x80061083` to read disconnected and left its journal, so the next session lost 30 s |
| 2 | `NVIDIA headless EDID rollback did not settle within 30000ms (0x80061083 not settled)` | On a vGPU guest such a head is back at its baseline once inactive with no EDID (`restored_entry_matches`) | Rollback settles in 1.5–2.3 s. Four mixed now ran out in capture start (typed refusal): applied at 49–51 s, with about 11 s of capture start left |
| 3 | `SetDisplayConfig` rc and time (0.5 s), the settle wait (one 8.4 s inventory read), the NVIDIA activation (2.7 s) | Four NVIDIA headless displays need a longer budget (75 s) | Four mixed **passed** 3/3 (59.3, 61.5, 65.4 s); four landscape 2/3: once `NvAPI_DISP_SetDisplayConfig(extended)` returned −174 `NVAPI_INSUFFICIENT_BUFFER` ("input buffer is insufficient", NvAPI status table) right after the EDID writes. It rolled back cleanly |
| 4 | The −174 run: the same request had succeeded in every other run | A transient: retry `NVAPI_INSUFFICIENT_BUFFER` up to three times 500 ms apart (status code, not message text). 90 s for four, keeping three screens' share of headroom | **Every** four- and three-screen fixture passed three times (below). Two two-screen runs were refused at 27.5 s in capture start, a regression this change introduced, fixed by giving a step up only 1 s before the broker stops waiting (`REFUSAL_SEND_MARGIN`) |

Root cause, four screens: the GRID driver reports a vGPU guest's unused
virtual head as physically connected. Arcen read that flag as a desk
monitor twice over: selection would not take the head, and rollback would
not accept it back. Once those two were fixed, the remaining limits were
setup time (up to 69 s with two portrait screens) and one transient NVAPI
status.

### Review (gpt-6.2-astra, 2026-12-12): what changed

| Finding | Decision |
| --- | --- |
| H1: a GPU with connectors could overwrite a monitor's EDID | The baseline safeguard is back everywhere but a confirmed vGPU guest: every connected head Arcen did not write is left alone. On a vGPU guest a connected head is a spare only when NVAPI read it and found no EDID (`edid_known_empty`); a failed or missing read is unknown. A head whose fresh read finds an EDID Arcen did not write is refused before any write (`refuse_foreign_edid`) |
| H2: a given-up worker outlived its authority | The worker holds a guard of its own (`Transaction::guard`) and returns it with its result, so a lease nobody awaits rolls back before the authority goes; recovery and every other writer wait for it. The refusal still reaches the Deck on time |
| H3: an empty identity map fell back to positional pairing | `with_bindings` makes bindings required: a missing, duplicated, unknown or shared output is `UnboundMonitor` or `AmbiguousBinding`, an empty map included |
| M4: a granted re-plan timed out at the old deadline | `within_setup` reads the deadline again when its timer fires and keeps polling the same future |
| M5: pairing ignored the budget | A named step (`SetupStep::DisplayPairing`) inside the budget |
| M6: rollback rejected an accepted baseline | Each empty head's connection and activity are journalled (`empty_baseline`); rollback returns it to no more than that |
| M7: closing a gap could swap two screens | A cluster of touching screens beyond a gap moves as one, nearest first; tested in both roster orders |
| M8: −174 was retried twice | Three retries after the first call (`retry_insufficient_buffer`), tested with −174 ×3 then OK |

### Second review (gpt-6.2-astra, 2026-12-12): what changed

| Finding | Decision |
| --- | --- |
| H2: a timed-out wait for the authority went on | Nothing changes a display without the authority. Shared `ApplyBasis::may_go_on` now needs an ordered wait for a Deck's size too: a session whose wait runs out is refused before it reads, replays or changes a display, and the Deck is told an earlier session is still restoring. The service's journal replay is deferred, the journal left as it is |
| H1: a protected head could still be cleared | `keeps_its_own_edid` applies to the removal list too: on a GPU with connectors a connected head Arcen did not write is in neither write list |
| H1: the foreign-EDID check came before the journal | Every EDID write, the second clear after activation included, re-reads the head immediately before it, under the journal and watchdog, and refuses somebody's EDID. Rollback leaves a head that now carries an EDID neither Arcen's nor its original out, and rolls the others back |
| M6: a failed probe counted as empty | The removal settle and rollback settle need `edid_known_empty`: an unreadable EDID keeps them waiting |

### Third review (gpt-6.2-astra, 2026-12-12): what changed

| Finding | Decision |
| --- | --- |
| High: output-selection recovery replayed without the authority | The replay runs only under a held authority; without one the session is refused and the journal left to the writer holding it |
| High: rollback could write over a monitor plugged in meanwhile | A head whose EDID cannot be read is deferred: the journal is kept and the other heads are still rolled back. After a purge the original is written back only over nothing or Arcen's own EDID (`original_needs_writing`) |
| Medium: contention was an untyped failure | `ApplyPrologue::begin` returns `PrologueError::Contended(SetupRefusal)`, sent through `send_agent_refusal`, so the broker records a setup refusal |

## Baseline pinned first

The existing `windows_topology` tests (436 in `arcen-outputs`) pass
unchanged except the two that asserted a gap; the IddCx, physical-output
and current-topology planners keep their order when no binding is given.
The existing `setup_budget` tests pass unchanged: `ReadinessWait::new`
and `SetupDeadline::begin` keep the 30 s budget and 45 s ceiling, and
`SetupBudget::BASE` equals them (tested). Only the Windows Pier uses
`setup_budget`; the Linux and macOS Piers do not, so their behaviour cannot
change.

## Lab plan

Windows NVIDIA headless lab (V100D), from a macOS Deck with
`multi-monitor-smoke --monitor-fixture` and the fixtures in
`clients/macos/tests/data/` (`docs/testing/README.md`, "Multi-monitor
smoke"): two screens as a regression check, each three-screen fixture three
times, four screens once, with the cap raised in a lab-only build. Each run
records the pairing log, plan against applied geometry and setup time.

First result, 2026-12-11 (lab build of this change with the cap raised to 4,
debug logging): every screen of every two- and three-screen fixture was
paired with the display provisioned for it (the primary on `\\.\DISPLAY2`,
not position 1), Windows applied exactly the planned geometry (no
`differently from the plan`, portrait screens at x −1692) and
`SetDisplayConfig` never hung (apply 12 s for three screens, nine runs).
The two-screen fixtures pass end to end (25.8–28.2 s to authenticated).
Three screens miss the fixed 30 s agent budget: every step that ran
succeeded, but provisioning takes 12 s, Windows enumeration settle 7 s and
apply and verify 12 s, and capture start takes about 11 s more (two-screen
runs). Four screens are blocked earlier, in provisioning: a
head NVIDIA keeps connected with no EDID is kept but never written or
activated. Both were then taken up (second part, above).

Second result, 2026-12-11 evening, with the setup budget (lab build of
the setup-budget step of #969 with the cap raised to 4; published macOS Deck 0.24.0):

| Fixture | Runs | Result | Authenticated at | Budget |
| --- | --- | --- | --- | --- |
| 16x9-9x16, mixed-scale, rotated | 1 each | pass | 25.5–26.7 s | 30 s |
| 9x16-16x9-16x9 | 3 | **pass** 3/3 | 37.9–41.3 s | 60 s |
| 16x9-9x16-16x9 | 3 | **pass** 3/3 | 40.3–42.2 s | 60 s |
| 9x16-primary | 3 | **pass** 3/3 | 41.2–43.2 s | 60 s |
| 4-mixed | 3 | fail 3/3: the fourth head was kept but not written (fixed later in #969: now refused at once) | — | 60 s |

Three-screen steps: provisioning 11.6–11.9 s, settle 15.2–17.0 s, admitted
16.7–17.8 s, applied and verified 27.0–31.4 s, authenticated 37.9–43.2 s.
Every plan equalled what Windows applied, and no `SetDisplayConfig` block
occurred. A forced overrun (a lab-only build with a 30 s budget for three
heads) refused the session at 27.5 s with `multi_monitor_refused: applying
the display layout did not finish within this host's 25 s setup budget`,
shown by the Deck. The agent then rolled the displays and EDIDs back
itself and left no journal. The PR raises the offer to three
(#969).

Third result, 2026-12-11 night (four screens). The matrix ran on a lab
build of #969 before its four-screen offer, with the cap raised to 4; the
final checks ran on the #969 build that offers four. Times are seconds to authenticated.

| Fixture | Runs | Result | Times |
| --- | --- | --- | --- |
| 4-landscape | 3 | **pass 3/3** | 33.4, 33.1, 34.7 |
| 4-mixed (two portrait) | 3 | **pass 3/3** | 68.9, 68.6, 64.5 (90 s budget) |
| 9x16-16x9-16x9 | 3 | pass 3/3 | 41.4, 41.1, 41.1 |
| 16x9-9x16-16x9 | 3 | pass 3/3 | 43.3, 42.2, 42.7 |
| 9x16-primary | 3 | pass 3/3 | 39.4, 41.9, 41.9 |
| mixed-scale | 1 | pass | 26.8 |
| 16x9-9x16, rotated | 1 each | refused at 27.5 s in capture start; fixed later in #969 | — |
| final #969 build: 16x9-9x16 ×3, mixed-scale, rotated, 4-mixed, 4-landscape, 9x16-16x9-16x9 | 8 | pass | 28.3/28.0/28.2, 26.8, 28.0, 70.1, 32.6, 43.4 |

Every pairing was logged and every plan equalled what Windows applied.
No `SetDisplayConfig` block occurred, and every console was rolled back to
its baseline.

Two NVIDIA headless screens authenticate at 26.8 to 28.3 s against the
fixed 30 s. That headroom is the baseline's and is unchanged here; a
two-screen budget would need its own evidence and decision.

After the review, merged with `origin/main` after #974: the full lab
matrix on that build passed 18 of 18 runs. Times are seconds to
authenticated.

| Fixtures | Runs | Times |
| --- | --- | --- |
| 16x9-9x16, mixed-scale, rotated | 1 each | 28.6, 27.2, 27.6 |
| 4-landscape | ×3 | 34.0–34.7 |
| 4-mixed | ×3 | 65.0–70.3 |
| 9x16-16x9-16x9 | ×3 | 40.5–41.3 |
| 16x9-9x16-16x9 | ×3 | 40.9–42.4 |
| 9x16-primary | ×3 | 41.4–43.4 |

Every screen was paired, no run logged "differently from the plan", no
rollback failed to settle, and no journal was left.

After the second review: on .107 the Windows Pier passed 959
tests (10 ignored). A focused lab re-run passed 5 of 5. Times are seconds
to authenticated.

| Fixture | Runs | Times |
| --- | --- | --- |
| 4-landscape | ×2 | 33.4, 31.9 |
| 4-mixed | ×1 | 64.8 |
| 16x9-9x16-16x9 | ×1 | 39.5 |
| 16x9-9x16 | ×1 | 28.9 |

Every rollback settled. No head was left out, no replay was deferred, and
no journal was left.

After the third review: on .107 the Windows Pier passed 960
tests (10 ignored). A lab smoke run passed: 4-landscape authenticated at
34.0 s and 16x9-9x16 at 28.5 s. Both rollbacks settled, and no journal
was left.

## The way back

Revert the change. With no bindings the planners are the baseline's;
`SetupBudget::BASE` is the baseline's budget, so a revert of the second
part restores the fixed 30 s wait. Lowering `max_monitors` to 2 or 3 in
`pier.json` returns a host to two or three NVIDIA headless displays
without a new build. A field machine returns to the baseline by installing the previous
Pier.
