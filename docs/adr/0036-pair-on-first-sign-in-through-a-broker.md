<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ADR 0036: A Pier and a broker pair on the first sign-in through that broker

**Status:** Accepted 2026-12-18 (owner instruction of the same day, issue
#1051). Earned-difference record:
[ED-0017](../earned-differences/ED-0017-pair-on-first-sign-in.md). Builds on
[ADR 0033](0033-paired-peer-status.md) (the status token) and
[ADR 0034](0034-deck-broker-connections.md) (the broker connection).

## Context

ADR 0033 pairs a peer with a Pier by a pairing-only sign-in: somebody gives
credentials to the peer. For a broker that is one more step per Pier. The
user has already signed in to the Pier through the broker, so the Pier can
learn which broker that was and let the broker prove it. A Deck can lie, so
what it says is never trusted by itself.

## Decision

1. **The Deck names the broker.** After a successful sign-in on a connection
   opened through a broker, once the session is set up, the Deck sends
   `via_broker { fingerprint }` inside the session (control lane). The
   fingerprint is the SHA-256 of the broker certificate's DER, taken from the
   connection the Deck's trust checks accepted at the broker's sign-in
   (`BrokerNews::Identified`, `BrokerRoute.fingerprint`). A direct session
   sends nothing new.
2. **The Pier holds it as pending** with the address the session came from
   (IP only) and the time. Nothing is trusted. A Pier records it only after a
   sign-in (each Pier reads it where it reads session control messages; the
   macOS service only after its agent's sign-in was accepted), and not at all
   while a broker is paired. At most 4 entries are kept, the oldest dropped
   first; an entry lives 10 minutes; the same fingerprint from the same
   address is one entry.
3. **The broker proves its key**, by a signed challenge, on a connection that
   states the `broker_pair` purpose in its control preface (below), as a
   status question states `status`: the broker sends `broker_pair_begin
   { fingerprint }`, at once and without waiting for a prompt. If an entry
   for that fingerprint from that source address is pending and no broker is
   paired, the Pier answers `broker_pair_challenge { nonce }` (32 fresh random
   bytes). The broker answers `broker_pair_proof { certificate, scheme,
   signature }`. The Pier accepts only if the certificate's SHA-256 is the
   pending fingerprint, and the signature verifies under that certificate's
   public key, over `"arcen-broker-pair-v1" 0 nonce 0 pier_identity`
   (`arcen_transport::key_proof`, on `crypto_provider()`; no caller names a
   crypto backend). `pier_identity` is the Pier's `spki-sha256:` identity of
   the key it serves, so a proof made for an impostor, or relayed to another
   Pier, fails. Then, under the file lock, the Pier checks again that no broker
   won meanwhile and that the entry is still pending, issues the ADR 0033
   status token in `broker_paired`, records the broker, and drops its pending
   entries. The broker pins the Pier by the certificate it saw on that
   connection, which the signature is bound to.
4. **Same source address.** The connection must come from the IP address
   the user's session came through. Anything else gets no challenge.
5. **One Pier, one broker.** The first broker to complete pairing wins and its
   fingerprint is **reserved**, separately from the validity of its token,
   until the administrator's `paired-peers revoke-all`. A second broker is
   refused, and no pending entry is even recorded for another fingerprint.
   Revoking the broker's token, or its expiry (90 days), does not free the
   Pier: only the same identity may re-pair, which renews (it proves the key
   again and is given one new token; the earlier one is retired). An expired
   or revoked token never authorizes a status question. `paired-peers list`
   shows the paired broker and the pending entries (fingerprint, address,
   times; never a token).
6. **Refusals say nothing.** An unknown fingerprint, another address, a bad
   proof, a paired Pier and an unreadable store get the same thing as an
   invalid status token: the connection closes with no message, after the
   same 250 ms floor.
7. **State** is the ADR 0033 file (`paired-peers.json`, additive `broker` and
   `pending` fields, same lock, same identity binding), so a Pier's service and
   its administrator command never disagree, and rotating the key clears both.
8. **A helper for tests and brokers' own code**:
   `arcen_deck_core::runtime::paired_status::prove_as_broker` answers the
   challenge. No broker product is in Arcen.

## The purpose is stated, not guessed

Status, manual pairing and broker pairing are three **purposes** of a
connection, stated by its opener in the `flags` byte of the control lane's
opening preface (lane protocol v1; `LanePurpose`: 0 session, 1 status,
2 pair, 3 broker_pair; any other value is refused, and any non-zero value on
a non-control lane). They are stated before any prompt, so a Pier never
guesses from timing. Every Pier serves a stated purpose's own message and
nothing else, before it attaches or starts anything for a session; a
`purpose: pair` sign-in on a session connection is refused. The macOS service
dispatches the purpose itself, before it attaches an agent; an ordinary Deck
states none (zero) and keeps the original direct flow with no read, no timer
and no delay. An earlier Pier refuses a non-zero flags byte, which a peer
reads as no answer. (This replaces the timed first-record peek the macOS
service had for ADR 0033, which charged every direct sign-in a wait and
missed a late message.)

## Wire

`shared/protocol/src/broker_pairing.rs` and `WIRE.md`. Additive; no version
bump. An older Pier ignores `via_broker` and closes a `broker_pair_begin` like
any message that is not a sign-in answer.

## Trust rules

- Only a proof of possession makes a pending entry trusted. The Deck's claim,
  the address and the fingerprint are never enough alone.
- A rogue broker reached by one tricked user can pair with a Pier that has
  none: that is the accepted cost of "no admin step". It cannot replace a
  paired broker; only the administrator can.
- A Deck can fill the 4 pending places with fingerprints that never prove, and
  so delay a pairing; it gains no trust. The broker's next sign-in through it
  records again.
- The proof is bound to the Pier's key and to a fresh challenge: no replay.
- A certificate is not validated (it may be self-signed); its worth is the
  fingerprint the Deck pinned under its own trust checks.

## Alternatives considered

- **A client certificate** from the broker: rejected, as in ADR 0033. Piers
  use `with_no_client_auth()` and this would change every listener.
- **A TLS exporter binding instead of a challenge**: needs the connection
  inside each Pier's session code; the challenge needs only the records each
  Pier already reads.
- **Trust the Deck's `via_broker`**: rejected; a Deck can lie.
- **Several brokers per Pier**: not asked for; the issue says one.

## Consequences

Each Pier adds the wiring: the `broker_pair_begin` exchange where it reads
`status_query`, and `ViaBrokerNote::offer` where it reads session control
messages. macOS answers `broker_pair_begin` in the service before any agent
is attached, like a status question (PD-060). The broker pair needs no
password, so it needs no `platform.service_checks_sign_in`.
