# ED-0002: one USB passthrough switch on every Pier

- Status: agreed (owner, 2026-12-11)
- Issue: #963 (follows #947)
- Baseline: `v0.24.0`. Two administrator keys in `pier.json` govern USB
  forwarding, each resolved separately:
  - `usb.native_tablet` (Native tablet only), through
    `NativeTabletPolicy::resolve` with a per-Pier `NativeTabletDefault`
    (`shared/session/src/pier_config.rs`): off on Linux
    (`hosts/linux/src/usb_bridge/mod.rs`, `NativeTabletDefault::Off`), on
    where capable on Windows (`hosts/windows/src/main.rs`) and macOS
    (`hosts/macos/src/session.rs`). Platform difference PD-058.
  - `usb.hid_devices` (every other HID device), an
    `arcen_usb_bridge::HidForwardPolicy` with `enabled`, `allow`, `deny` and
    `max_devices`, on by default on every Pier (ADR 0030).
  - Every Linux installer template from 0.19.0 to 0.24.0 writes
    `usb.native_tablet = "disabled"`, as the installer's own default.
  - The Linux installer installs `kernel-modules-internal` (Rocky/RHEL)
    only when Native tablet is enabled explicitly.
  - When device forwarding is off, the Deck shows its own fixed wording
    ("hasn't turned on USB forwarding"); the tablet's refusal carries the
    Pier's text. The two reasons differ.

## Evidence that the baseline path is the cause

- #963: an administrator of a secure workstation who sets
  `usb.native_tablet = "disabled"` in 0.24.0 (as the 0.24.0 release notes
  suggest for "turning Native tablet off") still has every colour panel,
  game controller and 3D mouse forwarded, because `usb.hid_devices` is a
  second, independent switch that defaults to on. #947 was scoped to the
  tablet key alone; the requirement was "an administrator can disable USB
  passthrough on the Pier".
- The two keys are resolved in different places with different defaults,
  so a reader of either key alone draws the wrong conclusion. The per-Pier
  default (PD-058) makes the same file mean different things on Linux and
  on Windows/macOS.

## Minimal fixes tried

- A Repair that makes `usb.native_tablet = "disabled"` also turn device
  forwarding off (about 20 lines in three Piers) keeps two keys, keeps the
  per-Pier default and its PD row, keeps `allow`/`deny`, and gives
  `usb.native_tablet` a meaning its name does not say. The maintainers decided
  instead (2026-12-11, issue comment): one setting, `usb.passthrough`,
  enabled by default on every Pier, nothing else configurable. That
  retires a key, a platform difference and a policy shape, which is a
  Rewrite.

## The difference

- `arcen_session::pier_config`: `usb.passthrough` (`UsbPassthroughSetting`,
  `"enabled"` / `"disabled"`), resolved once by `UsbConfig::passthrough`
  into `UsbPassthroughPolicy` (`enabled`, `source`) and the warnings a Pier
  logs at start. `USB_PASSTHROUGH_DISABLED_REASON` is the one reason;
  `offer` and `unprovidable_warning` replace `NativeTabletPolicy`'s, and
  `hid_forward_policy` gives the forwarding policy (default, or disabled)
  through `HidForwardPolicy`'s own parser. `NativeTabletPolicy`,
  `NativeTabletDefault`, `NativeTabletSetting`, `NativeTabletSource` and
  `UsbConfig::hid_forward_policy` are removed.
- Deprecated keys stay accepted (`deny_unknown_fields`):
  `usb.native_tablet` (`"disabled"` turns passthrough off, `"enabled"` no
  effect) and `usb.hid_devices` (`enabled: false` turns it off; an
  `allow`, `deny` or `max_devices` restriction, with any value, also holds
  it off unless `usb.passthrough` is written, decision c below). One
  warning per key present, naming `usb.passthrough`; `usb.passthrough`
  wins, and a disagreeing old `enabled` is logged as a conflict.
- `arcen_protocol`: `server_hello` `device_capabilities`
  `usb_passthrough_disabled` (a bounded string), set only by a Pier whose
  administrator disabled passthrough. Additive; older Decks ignore it.
- `arcen_deck_core::hid_devices::HostFacts` reads it, and every device's
  row (tablets included) shows `"<host>: <reason>"`.
- Linux Pier: `configure_usb_passthrough` replaces
  `configure_native_tablet` and `forwarded::configure(Option<&HidForwardPolicy>)`;
  the hello is gated (`gate_usb_passthrough`). Default is now on: the Pier
  loads `vhci-hcd` at start and degrades with the missing module named
  (never fails to start). The installer's `--usb-passthrough` /
  `--no-usb-passthrough` write `usb.passthrough` and remove the deprecated
  keys (`--native-tablet` / `--no-native-tablet` are aliases). It installs
  `kernel-modules-internal` on Rocky/RHEL only when passthrough is enabled
  explicitly, as 0.24.0 did (decision b below); `--no-native-tablet-modules`
  still opts out. The template no longer writes a `usb` section; an
  upgrade keeps an older `usb.native_tablet = "disabled"` (decision a
  below). Explicit switch edits go through the installer's site-config
  writer, which keeps the file's owner and never widens its mode.
- Windows Pier: `HostConfig.usb_passthrough` replaces `hid_forward` and
  `native_tablet`, and the service hands the policy to the agent
  (`AgentConfig.usb_passthrough`). `usb_forward::unavailable_reason` takes
  the passthrough policy; `with_usb_forwarding` states forwarding and the
  reason.
- macOS Pier: `SessionPolicy.usb_passthrough` replaces `hid_forward` and
  `native_tablet`; `AdvertisedCapabilities.usb_passthrough_disabled` carries
  the reason into the hello and the forwarding terms.
- Unchanged: the shared classifier (`hid_admission.rs`, the only filter),
  `HidForwardPolicy`, the 16-device bound, every route, the wire records,
  Tablet support.

Behaviour that changes, by Pier:

| | Linux Pier | Windows Pier | macOS Pier |
| --- | --- | --- | --- |
| No `usb` section | Native tablet and forwarding on (Native tablet was off) | unchanged (both on) | unchanged (both on) |
| `usb.passthrough = "disabled"` | neither offered, one reason | neither offered, one reason | neither offered, one reason |
| `usb.native_tablet = "disabled"` (0.19.0 to 0.24.0 Linux templates, or an administrator) | forwarding off too (was on); the installer keeps it and names `--usb-passthrough` | forwarding off too (was on) | forwarding off too (was on) |
| `usb.native_tablet = "enabled"` | no effect (on by default) | unchanged | unchanged |
| `usb.hid_devices.allow` / `deny` / `max_devices`, no `usb.passthrough` | passthrough off, warning naming them (forwarding was restricted; Native tablet was off) | passthrough off, warning (forwarding was restricted; Native tablet was on) | the same as Windows |
| The same with `usb.passthrough = "enabled"` | both on, every admitted device, warning that they no longer apply | the same | the same |
| `usb.hid_devices.enabled = false` | Native tablet off too (was on) | Native tablet off too | Native tablet off too |
| A malformed `usb.hid_devices` list | loads, passthrough off, warning (failed to load) | the same | the same |
| The Deck's reason when disabled | the administrator's, on every row | the same | the same |
| Linux installer, Rocky/RHEL, no flag, no `vhci-hcd` | installs nothing (unchanged); says passthrough is unavailable and why | - | - |

## Interim decisions (2026-12-11, integration; confirmation by the project owner pending)

The open questions of #964 and the review findings on it were settled by
the integration maintainer while the project owner was unavailable. They
are recorded here and in the pull request, and stand until the project
owner confirms or changes them.

**(a) An ambiguous old opt-out is kept.** Every Linux installer template
from 0.19.0 to 0.24.0 wrote `usb.native_tablet = "disabled"`, and 0.24.0's
`--no-native-tablet` against that template wrote nothing, so a file
byte-identical to a released template may hold an administrator's explicit
choice. (A first revision of this record removed that value on upgrade; a
review found that it could reverse an explicit opt-out, and it was
withdrawn.) The rule now:

- An upgrade keeps `usb.native_tablet = "disabled"` as written: it maps to
  `usb.passthrough = "disabled"` with its deprecation warning. The key is
  not rewritten to `usb.passthrough`, so a rollback to 0.24.0, which
  refuses the unknown key, still starts.
- A file whose SHA-256 equals one of the seven released templates that
  carry the key (`INSTALLER_TEMPLATES` in
  `packaging/linux/installer/src/native_tablet.rs`, each from
  `git show <tag>:packaging/linux/arcen-pier.json | sha256sum`) gets one
  line instead of the generic warning: passthrough is kept off because the
  value may be an administrator's `--no-native-tablet`, and
  `--usb-passthrough` (or `usb.passthrough = "enabled"` and a restart)
  turns it on.
- Records checked before settling on this: 0.19.0 to 0.24.0 keep no state
  file or manifest for the choice. They append each run's notes to
  `/var/log/arcen/install.log`, and 0.24.0 writes a line for an explicit
  `--no-native-tablet`. That log cannot prove that no opt-out was ever
  given: it is appended only when `/var/log/arcen` exists, can be removed
  by an administrator or by `--purge`, does not cover a hand edit that
  left the same bytes, and older lines are worded differently. No record
  proves the absence of an opt-out, so no upgrade turns passthrough on.
- A new install has no `usb` section: passthrough is on.
- Tests: `an_unedited_installer_template_keeps_passthrough_off_and_says_how_to_turn_it_on`,
  `an_edited_file_keeps_its_deprecated_setting_without_the_template_note`,
  `an_upgrade_keeps_an_old_usb_opt_out_and_an_explicit_choice_keeps_file_access`
  (staging prefix, through `apply_choice`).

**(b) No new package install.** The installer does not start installing
`kernel-modules-internal` by default on Rocky/RHEL. It keeps 0.24.0's
behaviour: the package is installed only when the administrator enables
passthrough explicitly (`--usb-passthrough`, its alias `--native-tablet`,
or `"enabled"` already written in `pier.json`). With passthrough enabled
only by default and no `vhci-hcd`, passthrough is unavailable with the
existing visible reason (`missing_vhci_hcd_reason`, in the installer, the
Pier log, `validate-config` and on the Deck). A default install of the
package needs Release/Security review first. Tests:
`rocky_without_the_module_installs_it_only_when_explicitly_enabled`,
`only_an_explicit_enable_asks_for_the_controller_package`.

**(c) An upgrade never widens a device restriction.** `usb.hid_devices`
`allow`, `deny` and `max_devices` cannot be expressed by the one switch.
When any of them is written and `usb.passthrough` is not, USB passthrough
stays off on every Pier (shared `UsbConfig::passthrough`), and the warning
names the restrictions no longer applied and says that writing
`usb.passthrough = "enabled"` accepts forwarding every device the shared
classifier admits (at most 16). With one switch this also holds Native
tablet off where 0.24.0 had it on (Windows, macOS): narrower, never wider,
and stated. Tests: `deprecated_usb_keys_still_parse_map_to_usb_passthrough_and_warn`,
`an_explicit_usb_passthrough_accepts_the_broader_policy_over_old_restrictions`.

**(d) File access.** Explicit `--usb-passthrough` / `--no-usb-passthrough`
edits use the installer's site-config writer (owner kept, mode never
widened); covered by the staging test above with a 0600 file.

**(e) An unknown policy is never shown as enabled.** The installer's
`--check` and install step use the default (enabled) only when `pier.json`
is missing or has no `usb` section. A file that exists but cannot be read
(for example a root-owned 0600 file and an operator without access), is
not a JSON object, or whose `usb` section the Pier would refuse is
reported as "cannot read policy: <reason>", with no enabled plan and
nothing installed. Test:
`check_reports_an_unknown_policy_instead_of_the_enabled_default`.

## Amendment (2026-12-12): migration hardening before 0.24.1

The release review of `v0.24.0..main` after #964 found five places where the
installer or the shared resolution could still widen, misreport or misread a
site's policy. They are fixed in this record's terms, as a Rewrite under
it:

- **The 0.24.0 option `--native-tablet` never broadens a restriction.** It
  enabled only Native tablet in 0.24.0; it now maps to `usb.passthrough`, so
  an unchanged upgrade command could have deleted `usb.hid_devices` and
  turned on every device. `Choice::LegacyEnable` keeps the file unchanged
  where `usb.passthrough = "disabled"`, `usb.hid_devices.enabled = false` or
  any `usb.hid_devices` restriction is written, and says that
  `--usb-passthrough` accepts the broader policy. Test:
  `the_old_native_tablet_flag_never_lifts_a_forwarding_restriction`.
- **`--check` previews the install, and the install decides before it
  writes.** Both resolve the same prospective configuration (`kept_config`,
  then `prospect`): the packaged template under `--force` (the site file is
  then not opened), otherwise the site file's original bytes, read as the
  install reads it (no link followed, regular file only, never blocking on a
  FIFO), then any USB option. The install takes that decision (`decide`)
  right after its preflight, before any write or the QUIC migration
  re-serialises `pier.json`; a file the Pier would refuse stops the install
  with nothing changed or installed, and the decision is carried to the USB
  step (`apply_decision`), which re-parses the file on disk and stops with
  nothing further changed if its `usb` section differs from the one decided
  from (configuration management may have added a restriction or revoked
  the opt-in meanwhile). `--check` reads the configuration once the same
  safe way (the template under `--force`), gives that one snapshot to every
  preview, and exits non-zero where the install would stop; desktop
  detection reads `pier.json` the same safe way. Tests:
  `check_and_install_resolve_the_same_prospective_configuration`,
  `the_site_file_is_read_without_following_a_link_or_waiting_on_a_fifo`,
  `an_install_refuses_a_pier_json_the_pier_refuses_before_migrating_it`,
  `a_usb_decision_is_not_applied_over_a_file_changed_since`,
  `check_fails_where_the_install_would_stop`. Under `--force` too, both
  preflights refuse a `pier.json` that exists but is not a regular file (a
  link, FIFO, directory or device), inspected without opening it, before
  anything is written; the writer's descriptor check stays. Test:
  `force_refuses_a_pier_json_that_is_not_a_regular_file_before_writing`.
- **Known residual (accepted for 0.24.1, follow-up to be filed).** Both need
  a second root writer editing `pier.json` while the installer runs: the
  `usb` section is compared and then the edited file renamed into place,
  so a change between the two is not seen; and desktop detection reads its
  own snapshot of `pier.json`, not the one the USB decision was taken from.
- **One typed parse, as the Pier's.** `UsbConfig::from_document` (shared)
  reads the `usb` section from the document's own deserializer and refuses
  a key written twice anywhere in the document, as the Pier refuses it,
  instead of resolving to its last value. Other sections' types and `null`s
  are not checked (the Pier's own schema; a known follow-up). The installer derives the effective policy, the
  restrictions and the package authorisation from that one parse. Tests:
  `a_documents_usb_section_is_read_as_a_pier_reads_it`,
  `a_key_written_twice_is_refused_as_the_pier_refuses_it`.
- **A restriction written as `null` is written.** `allow`, `deny` and
  `max_devices` record presence whatever their value, so `"deny": null` holds
  passthrough off like any other restriction (decision c). Test:
  `deprecated_usb_keys_still_parse_map_to_usb_passthrough_and_warn`.
- **Retiring 0.24.0's Wacom X class** opens the path without following a
  link and without blocking (`open_site_file`), keeps a link, FIFO or other
  non-regular entry, and reads at most one byte more than Arcen's text. Test:
  `the_legacy_xorg_wacom_pen_class_is_removed_only_when_it_is_arcens`.

## Baseline pinned first

The behaviour kept is pinned by the existing tests, ported to the new
policy: the Windows hello and negotiation tests from #956
(`server_hello_reports_applied_display_and_backend`,
`native_tablet_needs_only_the_sessions_windows_ink_pen`, the refused
forwarded tablet), the macOS tests from #957
(`native_tablet_is_advertised_exactly_when_the_adapter_can_present_it`, the
refused forwarded tablet), the Linux tablet-mode reason test, the Deck's
device-list tests and the installer's configuration-edit test. New tests:
shared resolution (absent, enabled, disabled, each old key, conflicts,
0.24 policies that still parse and keep passthrough off), the wire capability, the Deck row, and per
Pier a disabled Pier offering neither capability with the reason.

## Lab plan

On a Linux Pier (X11), a Windows Pier and a macOS Pier, each with
`usb.passthrough = "disabled"`: a Deck forwarding a Wacom Intuos and a game
pad gets neither, and **Settings › USB forwarding** shows the
administrator's reason on both rows; the pen works through Tablet support.
The same Piers with the key removed: both are forwarded (Linux: after
`vhci-hcd` is available). A Linux Pier upgraded over an unedited and over
an edited 0.24.0 `pier.json` keeps passthrough off, with the installer's
one-line note and the Pier's deprecation warning; a Pier upgraded with a
0.24.0 `usb.hid_devices.allow` keeps passthrough off with the warning
naming it. Run by the maintainers before release.

## The way back

Revert the merge commit of #963. Configurations written with
`usb.passthrough` must then be edited back to `usb.native_tablet` /
`usb.hid_devices` (a 0.24.0 Pier refuses the unknown key); a Linux host
returns to the opt-in by setting `usb.native_tablet` as before. An
upgraded `pier.json` the installer did not edit needs nothing.
