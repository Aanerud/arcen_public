<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ED-0019: share a display through a paired broker

- Status: agreed 2026-12-19 (ADR 0037 accepted)
- Issues: #1062 (shared), #1063 (Deck), #1064 (Linux Pier), #1065 (Windows
  Pier), #1066 (macOS Pier)
- Baseline: `v0.24.2` plus ADR 0032–0036 as merged for 0.25.0. Nothing but
  the signed-in Deck receives a session's video, and a Pier serves a broker
  only the status and pairing purposes.

## Evidence that the baseline path is the cause
This is a new capability, not a defect. The baseline has no way for anyone
but the operator to see a display.

## Minimal fixes tried
None fits a Fix or a Repair: a new receiver of pixels is a trust-boundary
change and needs wire messages, a connection purpose, a registry with end
conditions, a fan-out policy, Deck UI and the wiring of three Piers.

## The difference
Additive wire (`LanePurpose::Share` = 4; the `share_*` session and share
messages; the broker-conversation share messages; `WIRE.md`). New
`arcen_session` share registry, new `arcen_media` fan-out policy, Deck share
UI in `arcen-deck-core`, and in each Pier a tap on one monitor's encoded
output plus the share connection.

Unchanged: the operator's stream, its encoder, rate control and key-frame
cadence (beyond the limited forced key frame at a join); admission; the
session slot; status and pairing; a session with no paired broker (no
button, no new message after `share_available { false }`).
Changed contracts: none planned. If a Pier's encoded-output path must change
to offer a tap, that change is listed with every caller in its issue.

## Baseline pinned first
Before any share code: tests that pin the operator's per-monitor output
(access units, canvas operations, refinement, headers) for a fixed input, so
the same tests prove a share leaves it bit-identical, and that a stalled
share never delays it.

## Lab plan
A loopback broker double: pair (ADR 0036), receive `broker_share_offer`, attach with
`share`, record the share and compare it byte for byte with the operator's
Deck capture of the same monitor, then stall the double and confirm the
operator's frame rate and latency are unchanged. Each Pier: eight-bit,
Grading and HDR where that Pier serves them. Refusals: wrong token, wrong
address, stopped share, second attach, `flags` = 4 on a 0.25.0 Pier.

## The way back
Nothing changes until a Deck user presses Share on a session through a
paired broker. Setting `sharing = "blocked"` on a Pier turns it off there.
Reverting the change removes the purpose; older Piers already refuse it.
