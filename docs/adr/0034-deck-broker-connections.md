<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ADR 0034: Deck broker connections

**Status:** Accepted 2026-12-18 (issue #1039): a standalone feature, useful
without any other product.

## Context

A Deck saves one connection per machine. A user with many machines signs in
to each one, and cannot see which are free. An organisation that runs one
front door for its machines (an address that checks who the user is and
lists what the user may open) has no way to tell a Deck about it.

## Decision

1. **A saved connection has a second kind, `Broker`,** next to
   `DirectMachine` (`ConnectionKind`). It is saved with `"kind": "broker"`.
   Every other kind key, known or not, loads as a direct machine, so every
   config written before this one loads unchanged. In the UI the entry is
   the name the user saved; the form has one option, "This address lists
   machines after sign-in".
2. **The broker conversation is an ordinary Arcen QUIC connection** to the
   broker's address: UDP 18444, the same TLS 1.3, the broker's certificate
   checked and pinned on first use exactly as a Pier's (the same trust
   modes, the same certificate screens, the same remembered pins under
   `host:port`).
3. **Wire** (`arcen_protocol::broker`, `WIRE.md`, "Broker conversation"):
   - the broker's `server_hello` carries `device_capabilities.broker_v1 =
     true`; a hello without it is not a broker and the Deck sends nothing,
     so a password never goes to a Pier that was saved as a broker by
     mistake;
   - Deck to broker `broker_sign_in {username, password}`;
   - broker to Deck `broker_machines {machines: [{id, name, server_name,
     status}]}`, `status` being `ready`, `in_use` or `unreachable` (an
     unknown status reads as `unreachable`), sent after the sign-in and
     again whenever the set or a status changes, each list replacing the
     one before;
   - broker to Deck `broker_refused {reason}`, plain words, then close.
   Every field is bounded and validated (at most 256 machines; ids unique;
   `server_name` a DNS name).
4. **Opening a machine is not a message.** The Deck dials the broker's
   address with the TLS server name (SNI) set to the machine's
   `server_name`; the broker forwards that connection to the machine without
   decrypting it. `arcen-transport` already takes the address to dial and the
   server name separately (`DirectQuicDialParams`), so the transport does not
   change; `ConnectOptions.broker_route` (the address to dial, when it is not
   `host`) carries the difference. The Deck then pins and checks **the
   machine's** certificate under `server_name`, exactly as on a direct
   connection, and signs in to the machine with the **same username and
   password**. A Pier changes nothing and sees an ordinary Deck.
5. **Credentials.** They are held in memory only (`BrokerSessions`),
   zeroized when the user signs out of the broker, when a sign-in is refused
   or fails, and on drop; never written to disk and never printed. "Remember
   username" works as for a direct connection; the password is never
   remembered. The broker uses the password once to decide what to list; what
   it keeps is its own business and no part of this protocol.
6. **Placement.** The messages are in `shared/protocol`. The state
   (`BrokerSessions`), the controller (`runtime::broker::BrokerController`:
   one QUIC connection per signed-in broker, refreshed lists, reconnection)
   and the screens (`screens::broker`, the Home card) are in
   `shared/deck-core`, so the macOS and the Windows Deck get the feature
   together. A native Deck adds only the call that starts a sign-in, the call
   that polls the controller and the certificate question it already shows.
7. **Screens.** After sign-in the broker's card shows the machine list in
   place of the form: a dot (green ready, yellow in use, red unreachable)
   with the status in words, the machine's name and a Connect button, enabled
   for ready and in use. Ending a session returns to the list, until the Deck
   quits or the user signs out of the broker. While the connection to the
   broker is lost the list stays, greyed, with "Broker unreachable, retrying\u{2026}", and no
   machine can be opened.

## Alternatives considered

- **Sign in to the broker and receive a ticket the machine accepts.** It
  would change every Pier's sign-in path and give the broker a way into
  every machine. Rejected: the machine must see an ordinary Deck, and the
  user's own credentials, checked by the machine, remain the proof.
- **Relay the session through the broker.** It would put the broker in the
  media path and require it to re-encode or at least terminate TLS. Rejected:
  the broker forwards the connection unopened.
- **A new UDP port or ALPN for the broker.** Rejected: nothing but UDP 18444
  is open, and the capability in the hello is enough to tell a broker from a
  Pier.
- **A message to open a machine.** Rejected: the SNI of the TLS hello is
  already the routing key a forwarder can read without decrypting, and the
  machine's certificate is checked under the same name.
- **Single sign-on and MFA.** Out of scope; a password check cannot do MFA.

## Trust rules

- The broker's certificate and each machine's certificate are separate trust
  decisions, each pinned under its own `server_name:port`.
- A broker can name any `server_name`. It cannot make the Deck trust a
  machine: the machine's certificate must be the pinned one, or chain to the
  roots the Deck's Security mode accepts, or the Deck asks the user, as for
  any new Pier.
- A broker that is not signed in to, or is offline, opens nothing.
- The password goes to the broker only after its `server_hello` proved the
  capability, and to a machine only after that machine's certificate passed.

## Operational limits

- **Sign-in throttle by source address.** Every Pier throttles failed
  sign-ins per source address. A broker that forwards many users' connections
  presents one address to the Pier, so a few wrong passwords from one user can
  lock out every user of that broker on that Pier. This change does not alter
  any Pier's throttle. Two remedies exist: a broker that keeps the client's
  source address toward the Pier, or a future Pier throttle keyed per
  (source address, account) for paired brokers. Tracked in #1049.
- The Deck cannot wipe the one copy of the sign-in text that moves into the
  QUIC lane; it wipes every other copy of the password it holds.

## Consequences

- A Deck that saves a broker and later runs on an older Deck loads the entry
  as a direct machine; it does not work there but loses nothing.
- Pier code is untouched.
