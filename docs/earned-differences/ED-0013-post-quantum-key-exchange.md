<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ED-0013: the TLS provider and key exchange of every connection

- Status: agreed (owner instruction 2026-12-18, #1042)
- Baseline: v0.24.2. Every Deck
  and Pier builds rustls with the `ring` provider
  (`shared/transport/src/tls.rs:195`, `shared/transport/src/quic/pier.rs:53`,
  about 36 call sites in `shared/`, `hosts/` and `clients/`). The key exchange
  is X25519 (or P-256/P-384); the suites are `TLS13_AES_256_GCM_SHA384`,
  `TLS13_AES_128_GCM_SHA256` and `TLS13_CHACHA20_POLY1305_SHA256`
  (`TlsCipherSuite::ALL`, `tls.rs:66-92`).

## Evidence that the baseline path is the cause
Not a bug report: a property. The baseline key exchange is classical, so
recorded traffic can be decrypted later by a quantum computer ("harvest now,
decrypt later"). Sessions carry unreleased studio material. In rustls 0.23.46
the hybrid X25519MLKEM768 exists only in the `aws-lc-rs` provider
(`rustls/src/crypto/aws_lc_rs/pq/`), so no setting or option of the `ring`
provider can fix it.

## Minimal fixes tried
- **Enable the group on `ring`:** not possible; `ring` has no ML-KEM and
  rustls's `ring` provider lists no post-quantum group.
- **Add the group beside the provider** (the `rustls-post-quantum` crate): it
  is the aws-lc provider with a reordered group list, so it needs the same
  backend change and adds a crate.
- **Change only `shared/transport`:** the provider is chosen in about 36 places
  and Quinn's `rustls-ring` feature picks its own for client defaults; a partial
  change leaves some paths classical. Moving the choice into one constructor
  is the smallest change that cannot leave a path behind. That is a rewrite of
  the provider path, not a fix.

## The difference
Changes:
- `arcen_transport::tls::crypto_provider()` builds the only provider (aws-lc,
  X25519MLKEM768 only, the two 256-bit TLS 1.3 suites); the TLS posture, the
  Deck's trust configurations, the Pier's host material and every test use it.
- `arcen_transport::quic::{client_crypto, server_crypto}` give Quinn the
  Initial suite separately, because RFC 9001 needs AES-128-GCM for Initial
  packets and the provider no longer lists it.
- `TlsCipherSuite::ALL` has two suites; `RingCipherSuite` is renamed
  `TlsCipherSuite` (it no longer names a backend); the AES-128 name still
  parses in `tls.disabled_cipher_suites`.
- `rustls` and `quinn` features move from `ring` to `aws-lc-rs`.
- The Deck maps a key-exchange refusal to a plain message; both sides log the
  negotiated group; Stream Statistics shows it.
- `legal/THIRD_PARTY_NOTICES.md` gains `aws-lc-rs`, `aws-lc-sys` and `dunce`.

Stays exactly as in the baseline: certificates, pinning, ALPN, TLS 1.3 only,
no client authentication, no 0-RTT, the lane and framing protocols, `rcgen`
over `ring` for certificate creation, the resume registry's HMAC and the
credential provider's sealed envelope.

Contract changes and callers:
- `RingCipherSuite` -> `TlsCipherSuite` (callers: `hosts/linux/src/cli.rs`,
  `shared/transport/src/host_material/tests.rs`).
- `TlsCipherSuite::ALL` shrinks from 3 to 2 (callers: `hosts/linux/src/cli.rs`
  and the Pier's `tls.enabled_suites` reporting).
- A connection to a 0.24.x or earlier peer fails (deliberate; pre-1.0).
- `quinn::crypto::rustls::Quic{Client,Server}Config::try_from` is no longer
  used; every call site goes through `arcen_transport::quic`.
- Every `rustls::crypto::ring::default_provider()` call site in shared, hosts
  and clients.

## Baseline pinned first
The baseline behaviour that must still hold is pinned by the existing suites,
which pass unchanged in meaning: the `arcen-transport` TLS posture and host
material tests, all QUIC loopback tests (lanes, liveness, relay, session
lanes, linger), `arcen-deck-core` runtime tests, and the macOS Pier's
`end_to_end` tests. New tests pin the change: X25519MLKEM768 and a 256-bit
suite are negotiated; a classical-only client is refused in memory and over
QUIC, with the cause recognised on both sides; the ClientHello offers exactly
the two suites and one group.

## Lab plan
- Builds with the C/assembly of aws-lc: macOS Deck and Pier on the Mac,
  Windows Deck type-checked with `cargo xwin`, Linux Pier on the Xorg build
  host, Windows Pier, `capenc` and the credential provider on the Windows lab
  host.
- Connect-to-first-frame before (baseline binary) and after, on the free lab
  pair, with the method recorded in the issue; the oldest supported Intel Mac
  if one is reachable. Target: under 5 ms added to session start.
- One session per Pier OS with each Deck, the negotiated group read from the
  logs; an old Deck against a new Pier and the reverse, each ending with the
  plain message.
- Low-MTU UDP path check for the larger ClientHello.

## The way back
Revert the change. Nothing persists: no setting, no stored key. A field
machine returns to the baseline by installing the previous package on both
sides (the two ends must match). No flag turns the old key exchange back on,
by design.
