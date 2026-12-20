<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ED-0015: a Deck can sign in once to a broker and pick a machine

- Status: agreed (maintainers, 2026-12-18)
- Issue: #1039
- Baseline: `v0.24.2`. A saved connection is always one direct machine
  (`ConnectionKind` has one variant, `shared/deck-core/src/config.rs:30-32`;
  every kind key loads as it, `from_key`). `open_quic_socket` dials
  `options.host` and uses the same name as the TLS server name
  (`shared/deck-core/src/runtime/session.rs`, `lookup_host` and
  `DirectQuicDialParams.server_name`). Home has one card shape: the machine's
  own form (`detail_connection`).

## Evidence that the baseline path is the cause
This is a feature, not a bug fix: the baseline has no way for a user to sign
in once and choose among machines, and none to tell the Deck that an address
lists machines. Users with many machines type the same credentials per
machine and cannot see which are free (#1039).

## Minimal fixes tried
None fits a Fix or a Repair: it needs a new saved-connection kind, a wire
conversation, a controller that owns a connection, a Home card and a change
to the dial of a session (an address that is not the TLS name). Each piece
is small; together they are a feature (ADR 0034).

## The difference
- `shared/protocol/src/broker.rs`: `broker_sign_in`, `broker_machines`,
  `broker_refused`, the `broker_v1` hello capability, bounds and validation.
  `WIRE.md`. No version bump.
- `ConnectionKind::Broker` (`"broker"`); `from_key` otherwise as before.
  `HomeAction::SaveNew` and `SaveEdit` carry the kind;
  `HomeEffect::BrokerSignOut` is new.
- `ConnectOptions.broker_route` and `ConnectionDraft.via` (the broker's
  address to dial; `host` stays the TLS server name). One use:
  `open_quic_socket`'s `lookup_host`. With `None` (every direct connection)
  the code path is the baseline's.
- `shared/deck-core/src/broker.rs` (state, credentials, the machine's
  draft), `runtime/broker.rs` (the controller), `screens/broker.rs` and
  `detail_broker` in `screens/home.rs`.
- Native Decks: `HomeViewState.brokers`, one poll per Home frame, the sign-in
  branch at the top of `start_connection`, and the draft's route copied into
  `ConnectOptions`. No Pier, no transport, no `arcen-transport` change.

Callers of a changed contract: every `ConnectOptions { .. }` literal gets
`broker_route: None` (deck-core tests and examples, the macOS and Windows
Deck, their lab tools); every `HomeViewState { .. }` literal gets `brokers`;
`SaveNew`/`SaveEdit` constructors get `kind`.

## Baseline pinned first
The saved-connection golden fixtures (`tests/config_golden.rs`) and the Home
action tests (`tests/home_actions.rs`) pass unchanged except for the new
fields; a new case pins that every old fixture loads as direct machines.

## Lab plan
A fake broker with a loopback forwarder is in the tests (sign-in, list,
refresh, open with the SNI checked and the machine's certificate pinned
end to end, sign-out). Live: a broker that implements the conversation and
forwards by SNI, one Pier behind it, a macOS Deck and a Windows Deck: sign
in once, see the dots change as a session starts on the Pier, open the
machine, disconnect and land on the list, sign out. Run by the Deck owners
against a lab broker; the exact steps are in the pull request.

## The way back
Revert the change. A config that saved a broker loads, on the baseline, as a
direct machine at the same address, losing nothing else; nothing on a Pier
or on the wire of a direct connection changed.
