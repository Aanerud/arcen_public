<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ED-0018: one C crypto library, aws-lc, for certificates too

- Status: agreed (maintainers, 2026-12-18, issue #1048)
- Issue: #1048. Decision: the amendment to
  [ADR 0032](../adr/0032-post-quantum-key-exchange.md), "What stays on `ring`"
- Baseline: `v0.24.2`. The TLS provider is aws-lc (ADR 0032) but `x509-parser`
  (`Cargo.toml` feature `verify`), `rcgen` (default `ring` feature) and the
  resume HMAC (`shared/session/src/resume_registry.rs`, `ring::hmac`) keep
  `ring` in every graph, so a Deck builds `ring` and aws-lc.

## Evidence that the baseline path is the cause
`cargo tree --locked -i ring -e normal -p arcen-deck-macos` (and the Windows
Deck, `arcen-deck-core`, `arcen-transport`) lists `x509-parser` through
`arcen-transport`. Nothing is broken; the cost is a second C crypto library to
build, audit and keep patched.

## Minimal fixes tried
Switching only `x509-parser` to `verify-aws` (a Fix-sized change) removes
`ring` from the Decks but leaves it in the Linux and macOS Piers through
`rcgen` and the HMAC, and a member that takes rcgen's default features brings
it back. The owner asked for the like-for-like moves in one change.

## The difference
- `x509-parser` feature `verify` becomes `verify-aws` (workspace declaration).
- `rcgen` is one workspace dependency with `default-features = false` and
  `crypto`, `pem`, `aws_lc_rs`; the seven member declarations inherit it.
- `ring::hmac` becomes `aws_lc_rs::hmac` in `RingResumeKey` (the name is kept: a rename
  is outside a Repair; it now holds an aws-lc key). `aws-lc-rs` is a workspace dependency at
  the version rustls already builds.
- Contracts: none changes. The wire, certificates (ECDSA P-256/P-384, SPKI and
  certificate pins), grants and every signature are unchanged. Callers of the
  HMAC: the two trait impls in `resume_registry.rs`, used by the Linux, Windows
  and macOS Piers through `ResumeRegistry`.
- Stays on `ring`, and why: `arcen-cp-ipc` (the credential provider's
  envelope), see the ADR amendment. Not like-for-like.
- Licences: `untrusted` 0.7.1 (ISC) joins `untrusted` 0.9.0 through
  `x509-parser`'s aws path; `legal/THIRD_PARTY_NOTICES.md` is regenerated and
  `ring` is listed for Windows only. `deny.toml` needs no change.
- New guard: `scripts/ci/check-workspace-boundaries.sh` fails if a Deck,
  `arcen-transport` or the Linux or macOS Pier links `ring`.

## Baseline pinned first
The 150 `arcen-transport` issuer tests, the 61 resume-registry tests and the
certificate validation tests pass unchanged. Added: a known-answer test of the
grant HMAC, and a test that ring-written P-256 and P-384 key files renew over
the same SPKI pin.

## Lab plan
Native builds and tests of the Linux Pier (Xorg host) and of the Windows Pier,
`capenc` and credential provider; then one session per Pier OS with the correct
pin and with a deliberately wrong pin, which must be refused. Results are in
the PR and the issue.

## The way back
Revert the change. Nothing is stored in a new format: certificates, keys and
`pier.json` are the ones the baseline reads, and resume grants live only for
one Pier process.
