<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# Shared roadmap

This page records which portable decision moves into `shared/` next, who owns
it, and why the rest stays native. It is reviewed by people. Shared/Architecture
owns it.

It does not repeat the authoritative records. It links to them:

- [`shared-consumers.md`](shared-consumers.md): which product path uses which
  shared crate.
- [`platform-differences.md`](platform-differences.md): earned differences,
  open gaps and the clone baseline.
- [`shared-adoption-history.md`](shared-adoption-history.md): the Shared
  Adoption Index (SAI) per release.

## How to use it

- **One row per decision.** A row links its issue once the issue is filed.
  No issue number is invented.
- **Status** moves `candidate → agreed → shared API → all consumers →
  measured`. A decision that stays native is marked `retained` and links its
  `PD` row.
- **No early "shared".** A row is never marked shared while a product still
  bypasses the shared code.
- **At each release** (see [release
  preparation](../operations/versioning-and-releases.md)):
  - Review the owners and the blocked rows.
  - Choose the next cross-platform slice.
  - Record the SAI once for the release (`python3
    scripts/shared_adoption_index.py --record`), not once per extraction.
- **Clone baseline** (`scripts/ci/clone-baseline.toml`):
  - Lower the ceiling in the same PR that reduces it (`--write-clone-baseline`).
  - Never raise a ceiling without a reviewed `[raised]` reason. `python3
    scripts/check_shared_contracts.py --base main` fails a raise that names
    none.
- **SAI is a trend, not a target.** It weights shared dependency breadth,
  reach, reference depth and the portable fraction, not the clone count. A
  valuable extraction can leave the rounded score flat.

## Decisions

Owner roles are those in the root `AGENTS.md`. "Pair" is the Linux↔Windows
Pier clone count.

| ID | Decision | Issue | Products | Destination | Owners | Status | Next step | Guard |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| R1 | One direct-resume authority | #625 | Linux and Windows Piers | `arcen_session::resume_registry` (feature `resume-registry`) | Shared/Architecture; Linux Host, Windows Host | measured: pair 1,260 (v0.23.2) → 643 at step 4b-ii (#654), then 655 with step 4c's reviewed raise (#657); the two adapters' file pair 673 → 89; SAI flat | macOS Pier resume (GAP-003, macOS Host); live proof in #708 | `resume_registry/tests.rs`; `[[forbid]]` in `shared-contracts.toml` |
| R2 | QUIC session-lane message adapter and session negotiation | (not filed) | Linux and Windows Piers | `arcen_transport::quic::SessionLaneSocket` | Shared/Architecture; Linux Host, Windows Host | candidate | Next after R1 (GAP-020) | Clone baseline |
| O1 | Match My Layout negotiation and what each Pier can serve | #626 | Piers, Decks | `arcen_outputs` | Shared/Architecture; host owners | agreed | Lane B | `arcen-outputs` tests |
| O2 | Verify the layout a Pier actually got | #629 | Piers | `arcen_outputs` | Shared/Architecture; host owners | agreed | Lane B | `arcen-outputs` tests |
| O3 | Listed-mode fitting and restore decisions | #631 | Piers | `arcen_outputs` | Shared/Architecture; host owners | agreed | Lane B | `arcen-outputs` tests |
| O4 | Requested desktops and virtual monitors; sign-in failure classes | #632 | Piers | `arcen_outputs`, `arcen_telemetry` | Shared/Architecture; host owners | agreed | Lane B | `arcen-outputs` tests |
| M1 | Multi-monitor encoder candidates | #627 | Piers, capenc | `arcen_media` (`encoder_admission`), records in `arcen_telemetry::encoder_admission`, written by `arcen_observability::encoder_admission` | Shared/Architecture; host owners | measured: the `encoder_admission.rs` pair 43 (v0.23.2) → 0; Linux↔Windows Pier clones 439 → 396 | Released Linux differences GAP-074 (#631), GAP-077 and GAP-079 (Linux Host); macOS measured admission GAP-081 (macOS Host); live proof in #708 | `arcen-media` tests; both Piers' characterisation tables; clone baseline |
| M2 | Clipboard transfer validation and queueing | #628 | Piers, Decks | `arcen_media::clipboard` | Shared/Architecture; host and Deck owners | measured: Linux↔Windows Pier clones 641 → 571 | Live proof in the integrated qualification | `arcen-media` tests; `[[forbid]]` in `shared-contracts.toml` |
| M3 | Deck microphone ingress | #630 | Piers | `arcen_media::audio::microphone_ingress`, `arcen_observability::microphone` | Shared/Architecture; host owners | measured: Windows↔macOS Pier clones 103 → 12 | Live proof in the integrated qualification | `arcen-media` tests; clone baseline |
| A | Stream Statistics rows from presentation evidence | #633 A | macOS Deck, Windows Deck | `arcen_deck_core::screens::statistics::stream_stats_rows` | Shared/Architecture; macOS Client, Windows Client | measured: both Decks (#691); pair unchanged, as planned | Use the same presentation evidence in the other overlays, starting with the macOS health overlay; not a second renderer; live proof in #708 | Table tests; no pair delta |
| B | Tablet-mode result from both endpoints' claims | #633 B | Linux, Windows and macOS Piers | `arcen_input::negotiation::tablet_mode_result` | Shared/Architecture; all three host roles | measured: all three Piers (#677); pair −49 | Compare the initial refusal with the ended and denied wording, keeping their lifecycles distinct; live proof in #708 | Claims matrix test; clone baseline |
| C | Colour resolver tests once; quality and hello adapter | #633 C | Linux and Windows Piers | `arcen_media::video::policy::resolve_quality_colour` | Shared/Architecture; Linux Host, Windows Host | measured: both Piers (#676); pair −19 | Compare the typed auth-time helper with the quality-time mapping, not the capture providers; live proof in #708 | `arcen-media` tests |
| D | Pier support-bundle recipe | #633 D | Linux and Windows Piers | `arcen_observability::support_bundle::pier` (feature `support-bundle`) | Release/Security, Shared/Architecture; host owners | measured: both Piers (#688); pair −13 | The macOS Pier reuses the exclusions and constructor, keeping its own file names and config sources; crash collection stays GAP-040; live proof in #708 | Fixture tests; clone baseline |
| E | Probe report outcome, notes and UTC formatting | #633 E | macOS Deck, capenc | `arcen_media::video::probe_report` | Shared/Architecture; capenc owner (Linux Host), macOS Client | measured: both probes (#675); `clients/macos \| hosts/capenc` 24 → 0; pair unchanged | Audit calendar ownership across shared crates only if it stays dependency-light; no "misc" crate; live proof in #708 | `arcen-media` tests; clone baseline |
| F1 | Network-path event fields from one snapshot | #633 F1 | Linux and Windows Piers | `arcen_telemetry::network` | Shared/Architecture; Linux Host, Windows Host | measured: both emitters (#674); pair −40 | Compare further event builders by schema before extracting; live proof in #708 | Field-set tests; observability conformance |
| F2 | Native-event excerpt budget | #633 F2 | Linux and Windows Piers | `arcen_observability::event_excerpt` | Shared/Architecture; Linux Host, Windows Host | measured: both readers (#663); pair −14 | Shared byte and count metadata only once a common consumer exists; live proof in #708 | Boundary tests |
| F3 | Pier TLS lifecycle forwarding | #633 F3 | Linux and Windows Piers | `arcen_transport::HostTlsMaterial` used directly | Release/Security, Shared/Architecture; host owners | measured: both Piers (#687); pair −11 | Share forwarding with the macOS Pier only if its worker benefits, not its scheduling; live proof in #708 | Material and reload tests |
| G | Match My Layout's Separate Spaces preflight | #633 G | macOS Deck | Retained: PD-053 | macOS Client; Shared/Architecture | retained | Revisit only for an equivalent precondition on another OS | macOS Deck topology tests |
| P | Pairing on first sign-in: `via_broker`, proof of the broker's key, pending entries, one Pier one broker | #1051 | Piers, Decks | `arcen_protocol` (+ `WIRE.md`), `arcen_session::paired_status`, `arcen_deck_core` broker runtime | Shared/Architecture; host and Deck owners | candidate (needs an ADR and an earned-difference record) | The ADR; each Pier adds only storage and wiring (ADR 0033) | Session tests: no trust without proof, second broker refused, expiry, `revoke-all` |

Status reviewed at version 0.23.2. Each lane updates its rows as its PRs
merge.

## Measurements

The SAI v2 per product and the pair, measured on main at #706 once
#625–#633 had all landed (`python3 scripts/shared_adoption_index.py`, read
only):

| Linux Pier | Windows Pier | macOS Pier | macOS Deck | Windows Deck | capenc | Pair |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 79 | 74 | 74 | 68 | 69 | 73 | 396 |

The #633 review measured the pair at 1,260 at v0.23.2, against a checked-in
ceiling of 1,314, with SAI v2 78 / 73 / 74 / 68 / 69 / 73. The #625 steps
brought the pair to 643 (#654); #625 step 4c added a reviewed 12 (655,
#657); #633 F2 brought it to 641 (#663); the #625 close and the #626–#633
slices to 396 at #706. The ceiling in `scripts/ci/clone-baseline.toml`
is the measured 396; it follows each measured reduction and is never raised
without a reviewed `[raised]` reason. The live proof of #625–#633 on one
merged build is #708.

Measurements between releases live here and in the rows above, never in
[`shared-adoption-history.md`](shared-adoption-history.md): that history is
one row per release, recorded once in release preparation (`--record`
refuses a second row for a `VERSION`, and `check_shared_contracts.py` runs
`shared_adoption_index.py --check-record`).
