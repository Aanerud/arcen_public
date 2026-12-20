<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ADR 0032: Post-quantum key exchange for every connection

**Status:** Accepted 2026-12-18 (owner instruction, #1042). Needs
Release/Security review before it merges.

## Context

Arcen sessions carry unreleased studio material. An attacker can record the
encrypted traffic today and decrypt it once a large quantum computer exists
("harvest now, decrypt later"). What stops that is the key exchange. The
certificate does not: forging a signature helps only an attacker who has a
quantum computer while the connection is being made.

Until 0.24.2 every Deck and Pier used rustls 0.23.46 through Quinn with the
`ring` provider, which has X25519, P-256 and P-384 and nothing post-quantum.
In rustls 0.23.46 the hybrid X25519MLKEM768 exists only in the `aws-lc-rs`
provider (`rustls/src/crypto/aws_lc_rs/pq/`).

## Decision

1. **X25519MLKEM768 is the only key exchange, with no fallback.** Arcen is
   pre-1.0, so there is no backwards compatibility. A Deck or Pier from 0.24.x
   or earlier cannot connect to one with this change, in either direction.
2. **Only two TLS 1.3 suites are offered:** `TLS13_AES_256_GCM_SHA384` and
   `TLS13_CHACHA20_POLY1305_SHA256`. Both use 256-bit keys, which keep about
   128-bit security against Grover's algorithm. AES-128 is dropped.
3. **Certificates and pinning do not change.** ECDSA P-256/P-384 with SPKI or
   certificate pinning stays, and stays classical.
4. **One provider, built in `arcen-transport`.** `arcen_transport::tls::
   crypto_provider()` is the only place a crypto backend is named; Deck, Pier
   and test code call it (or `client_config_builder`/`server_config_builder`,
   `quic::client_crypto`/`server_crypto`) and no longer name `ring` or
   `aws_lc_rs`. A later change of backend is a change to that one function.
5. **A peer that cannot is told so in plain words**, by whichever side can:
   - a current Deck that meets an older Pier shows "This Pier is too old for
     this Deck: update the Pier (post-quantum security)";
   - a current Pier that meets an older Deck logs "This Pier needs a newer
     Deck (post-quantum security)" with the peer's address. The older Deck
     cannot say anything of its own and shows its generic connection failure.
   The release notes say it plainly.
6. **The negotiated group is visible.** Both sides log it at handshake
   (`arcen::transport`, `key_exchange="X25519MLKEM768 (post-quantum)"`), and
   Stream Statistics shows "Key exchange: X25519MLKEM768 (post-quantum)".

### What we may claim

"Post-quantum encrypted sessions: every Arcen session's keys are agreed with
hybrid ML-KEM (X25519MLKEM768), and all streams are encrypted with 256-bit
AES-GCM or ChaCha20." The key exchange produces the keys for every lane:
video, audio, input, clipboard and USB. There is no separate post-quantum
stream cipher.

**Do not claim** "quantum-proof", "fully post-quantum" or post-quantum
authentication. The server identity is classical (ECDSA with pinning); it
moves to ML-DSA certificates when rustls and the platforms support them, a
follow-up outside this ADR.

## Wire format

TLS 1.3 inside QUIC, unchanged except for what is offered:

- `supported_groups` and `key_share` carry exactly `X25519MLKEM768`
  (0x11EC). The ClientHello grows by about 1.2 KB (the 1,184-byte ML-KEM-768
  encapsulation key plus the X25519 share) and the ServerHello by about 1.1 KB
  (the 1,088-byte ciphertext). A ClientHello that large can span two QUIC
  Initial packets, which Quinn and rustls handle.
- `cipher_suites` carries `0x1302` and `0x1303` only.
- A peer without the group gets the TLS alert `handshake_failure` (QUIC crypto
  error 0x128), which Quinn reports on both sides. No other group or suite is
  tried, so there is no downgrade to negotiate and none to attack.

### The QUIC Initial suite

RFC 9001 protects Initial packets with AES-128-GCM keys derived from the
public connection id. Quinn insists that the provider list that suite, so it
is handed to Quinn separately (`QuicServerConfig::with_initial`), while the
provider the handshake uses holds only the two 256-bit suites. The Initial
keys protect no secret; the test `only_the_two_256_bit_suites_and_one_group_
are_offered` reads the cipher suites off the wire.

## Alternatives considered

| Alternative | Why not |
| --- | --- |
| X25519MLKEM768 preferred, X25519 as the fallback | Decided against in #1042: a fallback is a downgrade an on-path attacker can force, and pre-1.0 needs no compatibility. |
| Keep `ring` and wait for rustls to add ML-KEM to it | rustls has no such plan for `ring`; the PQ groups are tied to aws-lc. |
| `rustls-post-quantum` (the separate crate) | It is the same aws-lc provider with the groups reordered; it adds a crate and keeps `ring` for the rest. |
| `rustls-openssl` or a native stack (SChannel, Network.framework) | Different TLS stacks per OS would defeat one shared transport. |
| Hybrid P-256 + ML-KEM-768 or pure ML-KEM | X25519MLKEM768 is what Chrome, Apple, Cloudflare and Signal deploy; a hybrid keeps the classical security if ML-KEM were ever broken. |
| Drop only the X25519 group but keep three suites | #1042 asks for 256-bit suites only (CNSA 2.0 requires AES-256). |

## Trust rules

- The provider is fixed in code. Neither the `tls.disabled_cipher_suites`
  setting nor a Deck setting can enable another group or suite. The setting
  can still disable one of the two suites; disabling both is refused, as
  before. `TLS13_AES_128_GCM_SHA256` is still accepted in that list so an
  earlier `pier.json` loads, and changes nothing.
- A rustls builder that names no provider would take the aws-lc default,
  which still offers classical groups. No product code uses one: every
  configuration is built by `arcen_transport::tls`, and the process default is
  installed from the same provider.
- The classical-only handshake is refused on both ends and tested in memory
  and over loopback QUIC.

## What stays on `ring`

*Amended 2026-12-18 (#1048, ED-0018, owner instruction). The first version of
this section kept `ring` for `rcgen`, `x509-parser` and the resume HMAC, and so
a Deck built two C crypto libraries. That cost was a follow-up, not a decision.*

`ring` now remains for one reason only:

- **The Windows credential provider's sealed envelope** (`arcen-cp-ipc`:
  X25519, HKDF-SHA256 and AES-256-GCM between the Pier and the credential
  provider DLL). It is not moved because it is not like-for-like: the
  provider is a separate cdylib loaded into LogonUI, so aws-lc would become a
  second C library in a different, privileged process, and the agreement and
  HKDF types differ between the two crates. Nothing in it touches a Deck or a
  session's keys. It is a candidate for its own change, with a Windows lab run
  of the sign-in path. `ring` therefore stays in the Windows Pier and the
  credential provider, and nowhere else.

What moved, with the same algorithms and the same outputs:

- **Certificate signature verification** (`x509-parser`, `verify` to
  `verify-aws`). Same checks (ECDSA P-256/P-384 and the RSA and EdDSA the
  parser already accepted), now through aws-lc. No Deck, Pier or shared crate
  links `ring` for it, so a Deck builds one C crypto library.
- **Certificate creation** (`rcgen`, the `issuer` feature) uses its `aws_lc_rs`
  feature, with `crypto` and `pem` as before, in one workspace declaration
  every crate inherits (a member that took rcgen's defaults would bring `ring`
  back). It still signs ECDSA P-256 and P-384. A signature is random per
  certificate, so nothing can be byte-identical; what is pinned instead is that
  key files written under the old provider (ring's PKCS#8) still renew over the
  same SPKI pin, and that a new key is P-256 PKCS#8 as before.
- **The resume registry's HMAC** (`arcen-session`, `resume-registry`) uses
  `aws_lc_rs::hmac` with the same HMAC-SHA256 and the same 32-byte process key.
  A fixed-key test pins the tag against a vector made by an independent
  implementation. The key is random per Pier process and never stored, so no
  grant outlives a Pier restart either way: there is no one-time effect.

`scripts/ci/check-workspace-boundaries.sh` now fails if a Deck, `arcen-transport`
or the Linux or macOS Pier links `ring` on a product target.

## Dependencies and licences

`aws-lc-rs` 1.20.0 (ISC AND Apache-2.0 OR ISC) and `aws-lc-sys` 0.48.0
(ISC AND Apache-2.0 OR ISC AND Apache-2.0 AND MIT AND BSD-3-Clause, from
AWS-LC, itself a fork of BoringSSL and OpenSSL) enter every release artefact,
with `dunce` (CC0-1.0 OR MIT-0 OR Apache-2.0) as a build dependency. All of
those licences are on the `deny.toml` allow list, so `deny.toml` does not
change; the `OpenSSL` and `SSLeay` terms that the AWS-LC LICENSE file recites
for old OpenSSL-derived files are not part of the crate's declared SPDX
expression, which Release/Security should confirm. Full notices are in
`legal/THIRD_PARTY_NOTICES.md`, in the hand-written table and, with the
complete licence text, in the generated inventory.

## Build toolchains

`aws-lc-sys` compiles C and assembly. `rustls` enables `aws-lc-rs/prebuilt-nasm`,
so Windows needs no NASM for it, and the `cc` crate drives the compiler it
already uses for `ring`, Opus and OpenH264. CMake is only a fallback in
`aws-lc-sys`'s build script for targets without a direct build and was not
needed on any target built for this change. Per OS:

| OS | Needs for aws-lc | Built for this change |
| --- | --- | --- |
| macOS (Deck, Pier) | Xcode command line tools (clang) | Release build of both on Apple silicon, deployment target 12.0; tests of `arcen-pier-macos` pass. An Intel macOS build was not run. |
| Linux (Pier) | gcc or clang; NASM is already required by the Pier build | Not built: the Linux build host was unreachable. Its code changes are renames and call-site swaps reviewed by hand; the Linux gate stays open. |
| Windows (Deck, Pier) | MSVC (already required); no NASM thanks to `prebuilt-nasm` | `cargo xwin check` of the Windows Deck (`--all-targets`) and the Windows Pier (`--tests`), which runs the `aws-lc-sys` build script for the MSVC target. Native MSVC builds of the Pier, `capenc` and the credential provider were not run: the Windows lab host was unreachable. |

`cargo deny check licenses` accepts `aws-lc-rs`, `aws-lc-sys` and `dunce`; its
only rejection is the `libusb1-sys` LGPL clarification that already fails on
the baseline.

## Consequences

- **Breaking.** 0.25 Decks and Piers do not connect to 0.24.x or earlier, in
  either direction. The version number moves with the release that ships it.
- The handshake adds one ML-KEM-768 key generation and decapsulation and the
  larger hello. It happens once per connection and per reconnect; the stream
  keeps using AES-GCM or ChaCha20. Measured over loopback QUIC on an Apple M4
  Pro (release builds, 300 connections, three runs each), connect-to-first-byte
  moved from a median of 0.49-1.03 ms to 0.59-1.18 ms, and the quietest run
  from 0.41 ms to 0.47 ms: about 0.1 ms, against a target of under 5 ms. The
  method and its limits (no network, no Intel Mac, not a Pier) are in the
  issue.
- Low-MTU paths: the ClientHello is split across two Initial packets by QUIC;
  a middlebox that drops fragmented or large UDP datagrams will now fail where
  0.24 worked. Operators can check a path with `arcen-deck diagnose`.
- Release builds get larger and slower to compile by the size of AWS-LC.

## Rollback

Revert the change. Nothing is stored: a session's keys exist for that
connection only, and `pier.json` is unchanged. See ED-0013.
