<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ED-0012: an exact-refinement readback is owned by a ticket

- Status: agreed (orchestrator, owner-delegated review batches, 2026-12-15, pending owner confirmation)
- Issue: local review R09; extended to macOS (N1)
- Baseline: `v0.24.0`. `DeckRefineHub::compose` records one pending
  `(generation, monitor, level, fence)` tuple and suppresses an identical
  compose (`shared/media/src/refine/hub.rs:326-370`). Only a matching
  successful `on_readback` clears it (`hub.rs:394-424`).

## Evidence that the baseline path is the cause
Read from code; the user-visible duration is not yet measured. The D3D11
compositor can skip the readback after a failed encode or completion
(`clients/windows/src/present/compose.rs:172-223,286-319`), and Metal can
skip it when it has no command buffer
(`clients/macos/src/ui/video_metal_layer.rs:1620-1680`). The pending tuple
then outlives its request, and every later identical compose is suppressed,
so verification for that fence never advances.

## Minimal fixes tried
Clearing pending state on any failure in the hub (Fix size) cannot tell the
abandoned request from a newer one with the same tuple. A late completion
would then verify the newer claim. Request identity has to travel with the
GPU work.

## The difference
- B4: `DeckRefineHub::compose_tracked` returns the active flag and,
  for the newly queued request only, a non-cloneable readback ticket keyed by
  issuance identity plus generation, monitor, level and fence. Completing
  the ticket feeds `on_readback`; dropping it abandons only that identity.
  `compose` keeps its signature and shares the same decision logic.
- C5 (D3D11) and C6 (Metal) carry the ticket with their in-flight readback
  and drop it on every path that produces none.
- No wire field, no retry loop, no lock held over GPU work.

## Baseline pinned first
`the_hub_and_a_compositor_reach_level_three` and the existing `refine`
tests pass unchanged; a new case pins the stuck-suppression behaviour.

## Lab plan
Windows Deck (WARP and GPU) and the macOS 10-bit Metal Deck: inject a
failed first readback, then a normal draw. The same fence must verify, a
late result must not advance a newer claim, and SDR, HDR and reconnect must
be unchanged.

## The way back
Revert C5/C6, then B4; the compositors return to `compose`.
