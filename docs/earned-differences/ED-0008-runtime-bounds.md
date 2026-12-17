# ED-0008: bound Deck input and isolate optional work from session control

- Status: agreed (maintainer, 2026-12-14)
- Baseline: `v0.24.0` (`scripts/ci/public-baseline.toml`), compared with
  the tree after ED-0007. Preserve the input revision 5 agreement on main.

## Evidence that the baseline path is the cause

These are source-level counterexamples, not measurements of live incidents.
No failure frequency, memory growth rate or audio dropout is claimed.

- **Input (H7).** On the public tag `shared/input/src/lane_outbox.rs:94–102,
  248–286` already caps the writer backlog by count and age. But
  `shared/deck-core/src/runtime/session.rs:1368,1961` accepts input into an
  unbounded queue before that outbox. `runtime/lanes.rs:700` waits for the
  input lane to open before draining it. During this wait the outbox cannot
  see those records, charge their bytes or account for their age. The same
  gap exists during lane replacement. A delayed release or old action must
  not be replayed after a long stall.
- **Optional devices (H6).** `runtime/lanes.rs:77` limits the outgoing bulk
  channel to 64 messages. `runtime/session.rs:116,1247–1266,2941–2969` awaits
  capacity in the session loop. Even the path intended to stop just one
  optional device propagates the write timeout before responder cleanup.
  Control can wait behind unrelated work or exit despite a usable connection.
- **Clipboard (M5).** `runtime/session.rs:3461–3481,5679` samples queue
  capacity. If no slot was available when the branch was constructed, that
  future waits forever. Draining a slot does not wake it. An unrelated event
  or timer can mask this. A pending copy must progress when capacity returns.
- **Transport (L3).** The shared selector in `shared/protocol/src/lib.rs:90–140`
  accepts only QUIC. Linux `hosts/linux/src/session/handshake.rs:303` and
  Windows `hosts/windows/src/session.rs:26137` wrap it separately; Windows
  also has an earlier direct-transport check. The macOS hello states QUIC
  (`hosts/macos/src/session.rs:1479`) and its client-hello path needs the
  same offer check. Linux and Windows already reach the same decision. On
  macOS a valid input revision and an empty or unknown transport offer could
  pass the hello. This is not evidence of a non-QUIC connection.
- **Audio (M6).** The earlier review's blocking callback and scratch growth
  are already addressed on the public tag (`runtime/audio_output.rs:591,
  792–860`, `audio_output/tests.rs:472,490`). Keep `try_lock`, bounded scratch
  chunks, silence and generation fencing. Tests with the producer holding
  the queue and a long 44.1 kHz conversion confirm the existing behaviour;
  no production audio change is warranted.

## Minimal fixes tried

The existing outbox cap and stale-backlog reset (already merged in #750)
protect the downstream queue only. A second count-only channel limit would
still permit large retained payloads and would not carry the original enqueue
time. Dropping a failed `try_send` would lose a release. Removing the bulk
timeout would leave the control loop waiting indefinitely; making it shorter
would still fail the whole session. Polling clipboard capacity more often
would trade latency for wakeups without registering for the actual event.
These are rejected alternatives, not claims of additional deployed patches.
The change crosses sender, worker and failure contracts and cannot fit one
local Fix. Reuse the successful audio change in #813.

## The difference

1. `arcen-input`: extend the existing ordered outbox and its tests. Bound
   bytes, records and age from admission; preserve valid coalescing, ordering
   and accounting on replacement, dequeue, rejection and reset. Derive limits
   from existing record sizes and budgets. Do not silently accept lost edges.
2. `arcen-deck-core`: both Decks' `SessionCommandSender`, session startup,
   input worker, reopen, flush, cancellation and teardown must use the same
   bounded contract. Keep UI and native callbacks nonblocking. Preserve
   existing QUIC writer bounds and lane isolation. On unrecoverable input
   overload, visibly release/reset or end the attachment through the existing
   cleanup path. Never sign the user out.
3. Decouple bulk admission from the control loop. Check every `send_bulk`
   caller, including JSON/binary commands, captures, completions, failed
   devices, disconnect replies, raw HID and clipboard. Keep per-device order
   and generation boundaries, explicit cancellation, and mandatory-device
   failure semantics. Stop the affected optional device or lane on overload;
   do not replace it with an unbounded queue or a task per record. Reserve
   capacity before advancing the current clipboard transfer. A newer copy,
   policy withdrawal or close must cancel pending work safely.
4. Use a shared active-socket/offer decision for all three Pier handshake
   paths where differing behaviour is demonstrated. Keep the Deck's existing
   server confirmation, QUIC-only transport, TLS policy, and authenticated
   departure/hand-back guarantees. No new wire revision, pipeline, CI job,
   privilege or user tuning switch. Treat proven existing behaviour as
   protected, not as a reason to reimplement it.

## Baseline pinned first

Existing tests on the public tag include
`a_stalled_lane_never_holds_more_than_the_cap_and_releases_what_it_dropped`,
`an_obsolete_backlog_is_released_not_replayed`,
`a_short_stall_keeps_every_edge_in_order`,
`audio_and_input_flow_while_the_video_consumer_is_stalled`,
`a_disabled_bulk_lane_turns_bulk_off_without_failing_its_senders`,
`a_late_clipboard_failure_notice_leaves_a_newer_transfer_alone`,
`a_converting_callback_renders_without_growing_its_scratch`,
`an_old_stream_callback_after_replacement_plays_nothing_and_takes_nothing`
and `server_transport_requires_explicit_quic_negotiation`.
On the unmodified merged base after ED-0007, 35 selected tests passed on macOS:
18 Deck Core, 15 input outbox and two protocol tests. These include the
scenarios above, not a live hardware run. Add deterministic tests for the uncovered
producer, full-queue and cancellation cases, using controlled time and
capacity rather than sleeps. A test that never fills the queue is not proof.

## Lab plan

Shared/Architecture owns queue and selector fixtures. The maintainer will
exercise both Decks and all Piers together on isolated systems after the
planned batches are integrated. This is separate from local validation and
does not turn an unrun hardware check into a pass. Stall the input
reader during typing, dragging, scrolling and pen use, then restore or replace
the lane. Verify bounded retained bytes/age, no stuck state and no replay.
Stall optional USB alongside clipboard replacement and drain it with no
other session traffic. Verify control, disconnect, media and the unaffected
devices continue, and every accepted request completes or is cancelled once.
Check default audio device replacement, deliberate contention and recovery.
Exercise empty, unknown, mismatched and valid offers, preserving the user's
session on refusals. Record only counts, observed outcomes and build identity.

## The way back

Revert this PR as a unit on top of the merged input-v5 baseline, rebuild the
affected Decks and Piers and reconnect. No settings migration, device driver,
stored credential change or release workflow is required. Recheck held-state
cleanup and device release before returning a test machine to use.
