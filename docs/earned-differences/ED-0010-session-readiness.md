# ED-0010: prove privacy, attachment lifetime and restoration

- Status: agreed (maintainer, 2026-12-14, Batch 4 scope)
- Baseline: `v0.24.0`; integration base: the tree after ED-0009. Preserve the product
  principle and ADR 0025.

## Evidence that the baseline path is the cause

- GAP-050 records that Windows console transitions may expose the physical
  desk before display isolation is established. GAP-051 distinguishes
  keyboard and mouse coverage from actual pen/touch coverage. The desktop
  proof and hooks in `hosts/windows/src/deskside.rs:1010,1698–1702` do not
  by themselves prove that every local pointer device is covered. Missing
  evidence must not be described as confirmed protection.
- `hosts/macos/src/session.rs:3623` issues no direct resume grant. A retry
  by the Deck is not proof of a native unlock. LoginWindow and a user's
  locked desktop are different contexts. Test deliberate Stop Sharing,
  hand-over, owner death and failure to establish the current console owner.
- `hosts/macos/src/timezone.rs:101,211,228` already has compare-and-restore
  protection. Check interrupted cleanup and repeat recovery without
  overwriting later user changes. GAP-060 records missing joined-Wayland
  pre/post display readings. Observing the user's displays is not permission
  to replace them. GAP-057 describes shutdown evidence across platforms;
  Linux already has a service-stop test in `hosts/linux/src/net/server.rs:23437`.

## Minimal fixes tried

An optimistic default status cannot prove a missing observation. Changing
a Deck label does not protect a desk during the transition. An unconditional
refusal of every ordinary session would discard working routes. The existing
shared policy already distinguishes required from best-effort protection;
extend only where actual evidence is lost. Linux and Windows already use
`arcen_session::resume_registry` at `hosts/linux/src/session/resume.rs:49`
and `hosts/windows/src/resume.rs:48` (#645, #648). Do not extract it again.
Keep earlier bounded shutdown, lock and recovery fixes; disprove stale
findings with tests instead of adding redundant code.

## The difference

Centralize missing decisions in `shared/session`, keeping platform adapters
responsible for actual observations and actions. Required privacy needs
proof before exposure or a safe refusal; best effort describes the
shortfall and subsequent changes honestly. Preserve same-account takeover
and identity/boot/epoch fences. End an attachment by locking the session,
not signing the user out. Keep the previous signed-in user's devices and
display lease bound to that user; release or restore only what is owned.

Distinguish network loss, deliberate sharing stop, user sign-out, host
shutdown and failed setup. Observe the shared shutdown budget and record
one end cause. Keep joined Wayland on the existing compositor, and keep
fresh authentication where the OS requires it. Do not invent Mac direct
resume or an unlock API. Check current shared operator policy before moving
settings or refusal wording; retain legitimate OS-specific differences and
the current defaults. No new privileges, drivers, credentials or CI/CD.

Exercise the changed contracts through existing active test crates and
fixtures. Carry the post-batch lab checklist separately from test results;
absence of a hardware run is never a pass. Do not activate dormant CI jobs.

## Baseline pinned first

Preserve `a_held_session_is_locked_before_it_is_watched`,
`a_locked_held_session_asks_a_returning_deck_to_sign_in_where_only_the_password_unlocks`,
`a_refusal_on_a_hung_display_stack_never_waits_for_the_rollback`,
`a_shutdown_drains_within_the_budget_and_a_requested_stop_keeps_its_limit`,
`the_tally_counts_every_attachment_and_ends_once`,
`restore_leaves_externally_changed_tz` and
`a_service_stop_emits_session_end_with_host_shutdown`. Pin negative cases
with explicit evidence and fake clocks. Do not trigger live lock or logout
from unit tests.

## Lab plan

The maintainer will exercise all six pairs on isolated machines after
integration, including Xorg and Mutter, and the Mac preview. Inspect both
ends and the physical desk: sign-in, required and best-effort protection,
display and input hot-plug, interrupted attach, reconnect, owner death,
account change, Stop Sharing, session sign-out and shutdown. Confirm the
same desktop and applications survive disconnect, the correct user is
locked, no held input remains, and original displays and settings return.
Keep unproved new routes disabled or preview; never promote a capability
based on a mocked observation.

## The way back

Revert this batch with all consumers together. Keep the existing lock,
restore and crash-recovery paths active. Never discard a live lease,
overwrite an unrelated user's changes or end a desktop as part of rollback.
