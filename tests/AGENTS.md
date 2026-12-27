# Cross-Component Test Ownership

**Owner roles:** Shared/Architecture and Release/Security

> **Earned differences.** The public release (`scripts/ci/public-baseline.toml`)
> is the baseline; review every change against it. A bug fix here is a Fix: at
> most 30 product-code lines in 3 files, no contract change (signature, return
> meaning, ordering, timeout, spawn, `Drop`), with evidence, a test and the
> platform build run. Anything larger stops until the maintainers agree. Rules:
> root `AGENTS.md`, "Earned differences"; check: `scripts/ci/check-fix-budget.py`.
> A user's report is handled as root `AGENTS.md`, "When a user reports a
> problem", says.

Own conformance, compatibility, end-to-end, hardware, network, and recovery
test contracts. Product owners supply platform fixtures without coupling
product crates to one another.

**Current state (2026-07-14):** automated coverage lives in the active product
crates. `tests/{compatibility,conformance,network}` are dormant packages out of
workspace `members`; the hardware workflow is deferred and not present in
`.github/workflows/`.

Run the root shared-crate test and strict Clippy gates plus affected product
tests on their target OS. Do not claim a workspace-wide suite. Hardware tests
remain disabled until protected self-hosted runners, environments, and tracked
harnesses are available.

Escalate protocol expectation changes to Shared/Architecture and trust,
credential, hardware-runner, or release-gate changes to Release/Security.
