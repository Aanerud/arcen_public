# ED-0009: what each display is served and what the Deck can prove

- Status: agreed (maintainer, 2026-12-14, Batch 3 scope)
- Baseline: `v0.24.0`. Rechecked after the runtime batch (ED-0008).

## Evidence that the baseline path is the cause

- `hosts/macos/src/multi_monitor.rs:1361–1372` publishes an empty encoder
  class and local cursor for each display. The session can decide otherwise
  (`hosts/macos/src/session.rs:1345,2292`). Its admission path at `:3168`
  passes one video plan for the set; the requirement for 4:4:4 belongs to
  each requested monitor, not just the session. Verify this with a mixed
  request; a 4:2:0 assignment cannot satisfy a required 4:4:4 display.
- `hosts/macos/src/session.rs:1498–1507` can substitute a type-only hello
  when the applied capability or its serialization fails. This loses the
  reason and asks a Deck to interpret an incomplete success as a real plan.
- `clients/windows/src/present/composition.rs:180,290` owns fit locally;
  `shared/deck-core/src/present/fit.rs:78` snaps the picture to physical
  pixels. `clients/windows/src/present/depth.rs:90` interprets composition
  and Advanced Color. Different facts are legitimate; different rounding
  for the same display or asserting precision without evidence is not.
  Use fixture counterexamples before changing the resulting picture.
- The Windows connection form does not supply the shared connection-test
  action. Check the shared colour check and paste-as-keys surfaces too
  (GAP-023/024). The Windows Deck already draws stream statistics; do not
  create a second renderer. The Pier support bundle reports an omission
  when asked for crash reports (GAP-040); crash data must never be taken
  by default. Check whether the Mac service aggregates session health
  before changing it (GAP-055).
- The HID ledger must describe what the current build and helper can
  actually offer. Check the Mac `with_usb_hid_forward` route and both
  `start_usb_device_responder` implementations against GAP-061. Availability
  to a specific user or device cannot be inferred from a symbol.

## Minimal fixes tried

Changing a descriptor string alone would not validate the selected encoder,
and a single primary-screen flag cannot express different monitor intents.
Rounding the input coordinate alone cannot fix a differently drawn picture.
The existing shared Linux/Windows encoder candidate change in #707 already
uses `region_chroma` (`shared/media/src/encoder_admission/candidates.rs:668`)
and publishes regional reasons (`hosts/linux/src/net/server.rs:7943`).
Preserve it unless a specific counterexample fails. Do not replace working
code solely to match an older review. No live rendering fault is claimed.

## The difference

Use shared admission and applied-plan types. Preserve all four pipelines:
Auto/Speed remain on the existing 8-bit path, Grading stays SDR, and only a
proven PQ transfer enables HDR. A bandwidth-optimized display may use 4:4:4.
Respect the evidence available at each handshake step: never predict a later
cursor or hardware decision. Keep per-display ids, epochs, geometry and
rates authoritative. A failed hello must follow the authenticated cleanup
path and report a bounded setup failure.

Keep portable geometry, output verdicts, diagnostic and support-bundle
decisions in shared code. Both Decks use the same picture for presentation
and inverse mapping; platform adapters supply measured native facts. Keep
the Windows D3D and macOS Metal presenters separate. Connect missing shared
screens and user actions through existing menus and permission boundaries.
Crash evidence is opt-in, size-bounded, limited to verified product sources,
and sanitized; retain an explicit omission where a safe source is unproved.
No arbitrary dump ingestion, new permissions or CI changes.

## Baseline pinned first

Run existing `a_bandwidth_display_in_a_ten_bit_444_contract_is_refused_and_says_why`,
`every_pier_serves_chroma_by_the_shared_rule_and_linux_keeps_its_cap`,
`each_monitor_is_served_and_arranged_at_its_own_rate`,
`aspect_fit_centres_snaps_and_falls_back_to_the_container` and
`a_ten_bit_panel_needs_advanced_colour_or_a_direct_path` where supported.
Pin per-display, refusal and geometry cases with independent fixtures.

## Lab plan

The maintainer checks both Decks against every Pier after the batches.
Compare actual capture and encoded/received stream truth to hello and the
presented picture. Exercise mixed encoder capacity, cursor fallback, odd
window sizes, fractional scaling, rotation, SDR output with a 10-bit stream,
HDR headroom loss, denied diagnostic access, opt-in and disabled collection.
Check physical output restoration on failure. Keep the Mac Pier preview.

## The way back

Revert this batch and rebuild the affected products together. No new
driver, installer, persisted display configuration or CI job is required.
Verify the old presentation and diagnostic surfaces and release all leases.
