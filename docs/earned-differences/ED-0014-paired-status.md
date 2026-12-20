<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ED-0014: a Pier's ready / in-use status for paired peers

- Status: agreed (owner instruction 2026-12-18, issue #1037)
- Issue: #1037
- Baseline: `v0.24.2`. A Pier
  answers a connection with its sign-in prompt and reads one `auth_response`;
  any other message is refused. "Busy" is decided only after a sign-in
  authenticated (`shared/session/src/session_admission.rs`,
  `SlotClaim`/`ClaimRefusal::Busy`). `AuthResponse` and `AuthResult` carry no
  purpose and no status token.

## Evidence that the baseline path is the cause
This is a new capability, not a defect. A peer that shows a status for a
saved connection (a Deck) or lists machines (a broker) can learn "in use"
only by signing in, which can displace or disturb a live session. The owner
asked for it on 2026-12-17 and approved the feature on 2026-12-18.

## Minimal fixes tried
None fits a Fix or a Repair: the answer needs a message, a token's lifecycle
and a per-Pier file, in the shared crates and in three Piers. Reading the
state without a sign-in cannot reuse any existing message.

## The difference
Additive wire (`purpose`, `status_token_requested`, `status_token`,
`status_query`, `status`; `WIRE.md`); the token lifecycle in
`arcen_session::paired_status`; `SessionAdmissionRuntime::observe_use`, which
runs the existing claim decision on a copy of the gate; each Pier's file
location, query wiring, pairing-only sign-in and administrator command; and
two Deck-core helpers (`pair`, `query_status`), no UI.

Unchanged: the 8-bit fast path, every session's admission, the sign-in
prompt's timing, the resume protocol, and a direct session when nothing is
paired. Changed contracts: none. `AuthResult` gains a field, so each
struct-literal construction gained `status_token: None` (Linux, Windows and
macOS Piers, the macOS relay, deck-core tests).

## Baseline pinned first
The existing admission tests (`claim` decisions, yield and lock-refused) and
the shared protocol round-trips pass unchanged. New cases pin that reading
the gate changes nothing, that an invalid token of any shape gets one answer,
and that a pairing-only sign-in does not touch a signed-in holder.

## Lab plan
Any Pier lab: pair (a pairing-only sign-in), query `ready`; sign in with a
Deck, query `in_use`; sign out, query `ready`; revoke, query gets only a
closed connection; rotate the key, every token gone. The unit evidence is in
the shared tests; the exact steps are in the pull request.

## The way back
Nothing sends the new fields or messages unless a peer asks. Revert the
change; a Pier then ignores them and a peer's query is closed as any
message that is not a sign-in answer. A Pier that has paired peers returns
to the baseline by deleting its paired-peer file (or `revoke --all`).
