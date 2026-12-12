# ED-0006: a lane attachment's end names how its QUIC connection ended

- Status: agreed (integration owner, 2026-12-11, pending owner confirmation)
- Issue: #971 (pull request #974)
- Baseline: `v0.24.0`. The lane dispatcher discards the
  `quinn::ConnectionError` and ends the attachment as `closed`
  (`shared/transport/src/quic/lane_runtime/connection.rs:657`); an open
  lane whose connection is lost reports `QUIC connection lost`
  (`shared/transport/src/quic/session_lanes.rs`, `LaneTerminal::ConnectionLost`).

## Evidence that the baseline path is the cause
A customer Windows Pier (0.23.2) logged "session lanes ended" with
`lane attachment ended: closed` for a Deck that dropped without a
`deck_left`. Triage could not tell a Deck crash (idle timeout), a clean
close, a reset or a local close apart.

## Minimal fixes tried
A Repair (91 lines) gave the dispatcher's end a typed cause. Review found
that an open lane's reader or writer still lost it, and that the Deck's
input and bulk workers had their own terminal conversion. Carrying the
cause to every lane terminal, through one shared conversion, takes the
change to 134 lines.

## The difference
- `lanes::ConnectionEnd` (default build) is the typed cause, with stable
  tokens `idle_timeout`, `peer_closed(code)`, `peer_transport_closed(code)`,
  `reset`, `local_close` and `transport_error`; `quic::connection_end` maps
  every `ConnectionError`.
- The dispatcher ends the attachment with `LaneEndReason::ConnectionEnded`.
- An open lane whose connection is lost, with no transport mismatch, ends
  with the same `LaneTerminal::Ended(ConnectionEnded(..))`, read from the
  connection's own close reason (`LaneConnection::close_cause`). A mismatch
  still reports `ConnectionLost(Some(..))`. `LaneExit` is unchanged: every
  consumer (Windows broker, Linux lane workers, relay, Decks) treats the two
  terminals alike, and changing `LaneExit` would touch the macOS and Linux
  Piers and `deck-core`.
- `quic::lane_terminal` is that conversion, public: the Pier's lane owners
  and the Deck's lane workers (`deck-core` `runtime/lanes.rs`, whose own
  copy is removed) use the same one.
- `LaneEndReason` displays its cause with the code; `token()` keeps its
  signature.
- Not covered: control-lane errors are formatted from the raw `LaneExit`
  by each adapter (#976).

## Baseline pinned first
The existing lane tests (`quic_lanes`, `quic_session_lanes`, the relay
tests) pass unchanged. New tests: `each_quic_close_is_its_own_lane_end_token`
`an_open_lane_names_how_its_connection_ended` and, in `deck-core`,
`a_deck_lane_names_how_its_connection_ended`.

## Lab plan
Windows and Linux Piers with a Mac Deck: kill the Deck (`idle_timeout`),
disconnect from the menu (`peer_closed(..)`), restart the Pier
(`local_close`); read the broker's "session lanes ended" line.

## The way back
Revert the pull request: the end reverts to `closed` and `QUIC connection
lost`.
