<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ADR 0033: A Pier tells paired peers whether it is ready or in use

**Status:** Accepted 2026-12-18 (owner instruction of the same day, issue
#1037, as narrowed by the owner's comments of 2026-12-17). Earned-difference
record: [ED-0014](../earned-differences/ED-0014-paired-status.md).

## Context

"In use" is known only inside a Pier, and today it is decided only after a
peer has signed in (`ClaimRefusal::Busy`,
`shared/session/src/session_admission.rs`). A peer that wants to show a status
dot for a saved connection, a Deck or a broker, can learn it only by signing
in, which may disturb a live session. Showing the status to anyone who asks
would tell strangers that someone is signed in. So a Pier answers only a peer
it already trusts: one that completed a successful, signed-in connection and
was given a token then.

## Decision

1. **Pairing.** A peer asks for a status token on a sign-in
   (`AuthResponse.status_token_requested`), honoured only when the sign-in
   succeeds, and receives it in the `auth_result`
   (`AuthResult.status_token`, a secret, 64 lowercase hexadecimal characters
   from 32 random bytes, and the seconds it is valid). A peer can also sign in
   with `purpose: pair`: the Pier checks the credentials with the same
   authentication as a session, issues a token and sends the `auth_result`;
   it **claims no session slot, opens no desktop and no displays, and
   displaces nobody**. `PairingPlan::of` is the one place that says so.
2. **Storage on the Pier.** Only the SHA-256 of a token (with a domain
   prefix) is kept, with its issue and expiry times, in one small file beside
   the Pier's certificate material. A token lasts 90 days and a Pier keeps at
   most 64 unexpired ones. At the cap it refuses to issue another; it never
   evicts a peer. The peer keeps the token next to the Pier's pinned
   certificate.
3. **The query.** On the normal Arcen QUIC connection (UDP 18444, the
   Pier's certificate pinned as always), opened with the `status` purpose in
   the control preface (item 11), a peer that holds a token sends
   `status_query { token }`; a Pier that prompts first has the prompt skipped. A valid, unexpired token gets
   `status { state: ready | in_use }`, and the connection closes. Nothing
   else is ever sent. The Pier reads "in use" for every query, and holds every
   query, valid or not, for the same floor time (250 ms) before it answers or
   closes.
4. **An invalid token gets nothing.** An unknown, expired, revoked or
   malformed token, a query without a token, and a file the Pier cannot read
   all get the same thing: the connection is closed, with no message, no
   reason and the same timing. The Pier compares a token against every stored
   hash in constant time, whatever the token looks like. A query is a
   pre-authentication connection and holds a place in the Pier's pre-sign-in
   admission like any other, so the existing per-source limits bound guessing
   (256 bits; guessing is not feasible).
5. **What is never sent.** Who is signed in, the session state beyond the two
   values, the desktop, the displays. Two values only.
6. **Where "in use" comes from.** `SessionAdmissionRuntime::observe_use`
   runs `claim`'s own decision, on a copy of the gate, for a claimant no
   holder can match. Busy and a held private desk are `in_use`; a free slot, a
   session ending and a desk that offers its slot are `ready`. Nothing is
   claimed, asked or changed. It is never a second copy of the rule.
7. **Revocation.** Every Pier has an administrator command that lists the
   paired peers (a short label of the stored hash, and the dates; never a
   token, never a name) and revokes one or all. The file is read on every
   query, so a revocation takes effect at the next question without a restart.
   The file records the identity of the Pier's key (`spki-sha256:…`, the
   identity every direct session already binds to): when the key is rotated the
   file is not the Pier's any more and holds nothing, so rotating the
   certificate's key revokes every token. A renewal over the same key keeps
   the identity, and so keeps the peers' pins valid, and the tokens with them.
   A peer can also forget its own token.
8. **Peer identity: the token alone** (accepted by the owner, 2026-12-18). The token is the shared secret the two sides swapped on the peer's first successful sign-in, and it is only ever sent inside TLS to the pinned Pier. Client certificates stay a recorded alternative. A Pier does not ask a connecting peer
   for a certificate (`with_no_client_auth()`), and this change does not
   start. The token is a 256-bit bearer secret, sent only inside TLS 1.3 to
   a Pier whose pinned certificate was verified first; the helper never writes
   it to a connection that did not present the pin. A proof of possession would
   need client certificates on the Pier's listener, a new trust boundary for
   every Pier and every Deck, to protect a value that reveals one bit. See the
   alternatives.
9. **One writer at a time, across processes.** The file is changed only
   under an advisory file lock (`paired-peers.json.lock`, taken around read,
   change and write), so a revocation by the administrator command is never
   undone by a Pier that issues a token at the same time. Each write uses a
   temporary name of its own and is renamed over the file.
10. **A pairing shows its disclaimer.** If a Pier sends a disclaimer, the
    pairing helper (`pair`) refuses, sends nothing and returns the text unless
    the caller passes the exact text a person was shown and accepted. It never
    acknowledges a disclaimer on anyone's behalf.
11. **A peer states its purpose; a status question never starts anything.**
    (Amended by #1051: this replaces a timed 20 ms peek of the first record on
    macOS, which charged every direct sign-in a wait and missed a late
    question.) A connection opened for a status question or a pairing-only
    sign-in says so in the `flags` byte of its control lane's opening preface
    (`LanePurpose`: `status`, `pair`; `broker_pair` is ADR 0036; zero is an
    ordinary session and what every earlier Deck wrote), before any prompt.
    A Pier accepts a peer purpose's own message and nothing else on such a
    connection, on every OS; a `purpose: pair` sign-in on a session
    connection is refused. The macOS service dispatches the purpose itself,
    before it attaches anything: a status question is answered from the
    shared book and the parked agents' own readings (they are only asked,
    never offered the connection; with none running the answer is `ready`),
    and a pairing is prompted, checked and answered by the service with no
    agent. An ordinary Deck keeps the original direct flow: no read, no timer,
    no added delay. Pairing on macOS needs `platform.service_checks_sign_in`
    (PD-059).
12. **Off or unreachable** is simply no answer; the peer's timeout is its red.
   An unknown token is also no answer, so a peer cannot tell "revoked" from
   "off" by design.

## Wire

`shared/protocol/src/paired_status.rs`, documented in
`shared/protocol/WIRE.md`. Additive: `AuthResponse.purpose` (omitted for
`session`), `AuthResponse.status_token_requested`, `AuthResult.status_token`,
and the messages `status_query` and `status`. No version bump. An older Pier
ignores the new fields and answers a `status_query` as it answers any message
that is not a sign-in answer; an older peer never sends them.

## Trust rules

- A token is a secret: never logged, redacted in `Debug`, never in a support
  bundle, never in a telemetry field. The protocol types hold it in storage
  that is wiped when dropped (`Zeroizing`, `ZeroizeOnDrop`), the helpers read
  a reply into such storage and parse it typed, with no JSON tree, and the
  pairing password is held only in the response that is wiped after it is
  sent. The copy that moves into the lane's queue is not wiped by this code
  (a gap the direct sign-in path shares).
- The Pier stores a hash only. The file is written whole (a sibling renamed
  over it) in the directory that holds the Pier's certificate material, which
  only the administrator may write; whoever can write it could add a token
  and already controls the Pier.
- A pairing-only sign-in goes through the Pier's own authentication, with its
  throttle and its disclaimer, exactly as a session's. It is not a cheaper
  way to check a password.
- The status answer is not authentication and grants nothing: the token opens
  no session, no resume and no other message.
- Direct Deck-to-Pier behaviour is unchanged while none of this is used.

## Alternatives considered

- **Answer anyone** (an unauthenticated status): rejected; it tells a stranger
  that someone is signed in.
- **Bind the token to a peer key with proof of possession**: rejected for
  now. A Pier would have to request client certificates, a change to every
  listener and trust store, for a one-bit answer. The decision is revisited if
  a status answer ever carries more.
- **A separate port or ALPN for the query**: rejected; it adds a second
  listener and a second firewall rule. The query rides the connection every
  Pier already serves.
- **Answer before the sign-in prompt**: rejected; it would delay every
  ordinary sign-in. The prompt is sent as always and the query replaces the
  answer to it.
- **Record the peer's certificate fingerprint on the Pier** (the owner's first
  proposal): needs client certificates, as above.
- **Evict the oldest peer at the cap**: rejected; an attacker with a valid
  sign-in could push a real peer out. The administrator decides.

## Consequences

Each Pier adds only its file's location, the wiring of the query and of the
issue at the points where it already reads the sign-in answer and answers it,
and its administrator command. A later Deck screen or broker uses
`arcen_deck_core::runtime::paired_status::{pair, query_status}`.
Directly connected sessions behave exactly as before when nothing is paired.
