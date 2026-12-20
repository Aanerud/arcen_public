<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ED-0016: an optional NTP server and a shared frame clock

- Status: agreed (maintainers, 2026-12-18, issue #1041)
- Issue: #1041. Decision: [ADR 0035](../adr/0035-optional-ntp-server-and-a-shared-frame-clock.md)
- Baseline: `v0.24.2`. Every Pier
  stamps each frame with its wall clock (`VideoHeader.timestamp_ms`,
  `shared/protocol/src/wire.rs` `now_wire_timestamp_ms`, ADR 0026); the Deck
  estimates the clock offset from the health ping/pong
  (`shared/media/src/timeline.rs` `PierClockSync`) and logs a multi-monitor
  absolute-latency figure; Stream Statistics shows no latency of a frame.

## Evidence that the baseline path is the cause
Request in #1041. The baseline has no user-visible frame-latency
figure and no statement of whether two machines' clocks agree: the ping-based
estimate is per connection, assumes a symmetric path and is only logged, for
multi-monitor sessions. Nothing here is a defect in the baseline; it is a
standalone feature.

## Minimal fixes tried
Showing ADR 0026's estimate as a Stream Statistics row (a Fix-sized change) was
considered. It would present a guess, with an unstated error, in the same row
a measured figure belongs in, and gives no comparability across viewers. The
requested design is the agreed server.

## The difference
- `pier.json` `time.ntp_server` (shared `PierConfig::time`) and Deck
  `settings.json` `ntp_server`: optional, absent by default.
- `arcen-telemetry::clock`: SNTP client and the process's one-minute check
  thread; started only when a server is configured.
- `ServerHelloMsg.clock` and `HealthStatsMsg.clock` (additive, omitted when
  unused; the health stats are built in the one shared
  `SessionHealth::health_stats`, so no Pier adds a call). Callers of
  `ServerHelloMsg { .. }` literals: Linux `session/handshake.rs`, Windows
  `session.rs`, macOS `session.rs`. No other contract changes.
- `ClientTelemetry::record_capture_age` called from the two decode-complete
  points in `runtime/media_worker.rs`; `StreamStatsFacts.frame_clock` and one
  row in `stream_stats_rows`; both Decks pass their facts.
- Unchanged exactly: every video, canvas and audio frame byte, `VideoHeader`,
  the ping/pong and `PierClockSync`, the multi-monitor timeline, QUIC and TLS,
  every Pier's framing path. No capability is negotiated.

## Baseline pinned first
Existing `stream_stats_rows_are_the_base_rows_then_the_decks_own`,
`config_golden` (the default `settings.json` is byte-identical: `ntp_server` is
written only when set) and the Pier configuration reference check pass
unchanged; the new row is added after the base rows and before the Deck's own.

## Lab plan
One NTP server reachable by one Pier (Linux and Windows) and one Deck (macOS
and Windows): set `time.ntp_server` and `ntp_server` to it, connect, and read
Stream Statistics: an `Encoder output to decode` estimate with its offsets, and the Pier's
`server_hello.clock` in its log at debug. Then name different servers, stop the
server for four minutes, and connect an older Deck: `clock not shared` with the
right reason, no change to the stream. Compare the figure with a
high-speed-camera glass-to-glass reading; the difference is the encoder time
before the Pier's stamp and the presenter and scan-out after the Deck's decode. Not
run in this change: no lab pair was claimed; the live steps are in the PR.

## The way back
Remove `time.ntp_server` / `ntp_server` (the default) and nothing runs. To
remove the feature, revert the change: no wire field is persisted, and an older
Pier or Deck ignores `clock`.
