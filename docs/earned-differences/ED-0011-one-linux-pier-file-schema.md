<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ED-0011: the Linux installer and the Linux Pier read one file schema

- Status: agreed (orchestrator, owner-delegated review batches, 2026-12-15, pending owner confirmation)
- Issue: #981 (not #980, which stays with Release/Security)
- Baseline: `v0.24.1`. The installer reads only a subset of `pier.toml`
  through `shared/session/src/pier_config.rs` (duplicate keys and the
  `usb` table, `packaging/linux/installer/src/native_tablet.rs:199-214`).
  The Pier deserializes the whole file as
  `PierConfig<LinuxPlatformConfig>` (`hosts/linux/src/config.rs:10-135`,
  nested types in `hosts/linux/src/deskside.rs:121-151,252-260`).

## Evidence that the baseline path is the cause
#981: the installer accepts a file the Pier then refuses, for example
`audio.enabled = null` or a wrong nested type. The installer decides on the
packages first, and the service fails at start.

## Minimal fixes tried
None was attempted. Every partial check added to the installer would be a
third reading of the schema, and the two schemas would drift again. The
packaging crate may not depend on `hosts/linux` (root `AGENTS.md`,
dependency direction), so the Linux serde types must move to shared code to
reach the installer.

## The difference
- B3: `arcen_session::pier_config::linux::PierFileConfig`
  (= `PierConfig<LinuxPlatformConfig>`) holds the Linux serde declarations
  and their pure validators, moved exactly as written (serde attributes,
  defaults, aliases, `deny_unknown_fields`, redacted `Debug`). It does no
  native I/O.
- C4: `hosts/linux` re-exports those types under its old paths; loading,
  platform probes and path resolution stay native.
- D1: the installer validates the complete prospective document against
  `PierFileConfig` before any install action, keeping its existing
  duplicate-key and trailing-data checks.
- Callers checked: every `hosts/linux` user of the moved types, through
  the old paths, plus the installer's `policy` and `prospect`.

## Baseline pinned first
The existing `pier_config`, Linux config, deskside and installer
`native_tablet` tests pass unchanged. New fixtures run equivalent complete
documents through both readers.

## Lab plan
Linux Xorg and GNOME Wayland: install over a valid file, a `null` audio
flag and a wrong nested type. Both readers must refuse the same files with
the file unmodified, and a valid file must install and start unchanged.

## The way back
Revert C4/D1 and then B3; the Pier returns to its own declarations and the
installer to its subset check.
