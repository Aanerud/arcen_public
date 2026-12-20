<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ED-0017: a Pier and a broker pair on the first sign-in through that broker

- Status: agreed (owner instruction 2026-12-18, issue #1051); amended after
  the Astra review: also covers the #1037 parts of the change
  ([ED-0014](ED-0014-paired-status.md))
- Issue: #1051
- Baseline: `v0.24.2` plus ADR 0033 and 0034 as merged. A Pier pairs only by
  a pairing-only sign-in (ADR 0033); a Deck signed in through a broker sends
  the Pier nothing about it.

## Evidence that the baseline path is the cause
This is a new capability, not a defect. Pairing each Pier by hand with
credentials is the step the owner asked to remove.

## Minimal fixes tried
None fits a Fix or a Repair: a new trust boundary needs wire messages, a
state machine with pending entries and a one-broker rule, a proof of key
possession, a Deck send and the wiring of three Piers.

## The difference
Additive wire (`via_broker`, `broker_pair_begin`, `broker_pair_challenge`,
`broker_pair_proof`, `broker_paired`; `WIRE.md`); the pending and paired state
in `arcen_session::paired_status` (same file, same lock); the proof in
`arcen_transport::key_proof`; the Deck's send and the test helper in
`arcen-deck-core`; each Pier's wiring and `paired-peers list`. A transport
`test-support` feature holds a reader of the SNI in a QUIC first flight, used
only by the end-to-end test.

Amendments after review (#1051 and the macOS part of #1037): a connection
states its purpose in the control preface's `flags` byte (`LanePurpose`), which
replaces the macOS service's timed 20 ms peek (ADR 0033 item 11, ADR 0036); the
token and the pairing password are held in wiped storage and parsed without a
JSON tree; the broker's fingerprint stays reserved until `revoke-all`,
whatever becomes of its token. Wire: `flags` was reserved and zero; a Pier
earlier than this change refuses a non-zero value.

Unchanged: the 8-bit fast path, every sign-in's admission, the prompt, the
status query, resume, and a direct session (it sends nothing new).
Changed contracts: none. `ViaBrokerOutcome` and the begin/finish results are
new types; macOS `status_before_attach` was replaced by `serve_peer_purpose`.

## Baseline pinned first
The ADR 0033 tests pass unchanged (status, pairing, admin output with no
broker). New cases pin that a direct session sends exactly `client_hello` and
`quality_settings`.

## Lab plan
For the bundled 0.25.0 test, see the pull request: pair through a loopback
forwarder, status query with the issued token, second broker refused,
`revoke-all`, re-pair.

## The way back
Nothing sends the new messages unless a Deck signed in through a broker.
Revert the change; Piers ignore `via_broker`. A Pier returns to the baseline by
`paired-peers revoke-all`, which clears the broker and the pending entries.
