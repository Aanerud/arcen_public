# ED-0007: one scroll and input-capability contract for the five products

- Status: agreed (maintainer, 2026-12-14)
- Baseline: `v0.24.0` (`scripts/ci/public-baseline.toml`); compared with
  `v0.24.1`. This is one coordinated change, not a set of independent
  reversals in the native injectors.

## Evidence that the baseline path is the cause

A macOS Deck user reports reversed scrolling and missing gestures on a
Windows Pier. No incidence rate or live hardware reproduction is claimed.
On the baseline, `clients/macos/src/ui/app.rs:14303` maps egui content
movement to `(x,-y)`, while `shared/input/src/touchpad.rs:191` maps the
same translation to `(-x,y)` for the Windows Deck. The Mac test at
`app.rs:30732` expects a downward content movement of three points to
become -360 fixed-point units. Windows preserves the sign in both routes
(`hosts/windows/src/input.rs:66,1169,1200` and
`hosts/windows/src/multi_monitor_input.rs:282`). The two Decks cannot both
deliver the same document movement for the same content translation.

The adjacent contracts explain why a sign change alone is insufficient:

- The Mac secondary window always gathers detents (`app.rs:5383`).
  Both senders invent one unit for a stationary phase (`app.rs:13847`,
  `shared/deck-core/src/input/session_input.rs:445`).
- Linux consumes region travel without removing the point scale
  (`hosts/linux/src/input/uinput.rs:619`, `wayland.rs:827`); compare
  `edges.rs:164` and the Windows region conversion above. At unit scale,
  one point becomes 120 wheel units on Linux's region route and one on
  its single-display route. A complete notch is still 120 wheel units.
- The input offer describes gestures collectively. Linux and Windows
  decline rotation, smart zoom and swipe (`hosts/linux/src/net/server.rs:16154`,
  `hosts/windows/src/session.rs:16938`); pinch is a shortcut, not native
  magnification. Windows consumes side buttons without sending them
  (`clients/windows/src/input/mouse.rs:126`). Typed pen facts can disagree
  with the coarse hints (`hosts/linux/src/session/handshake.rs:128,220`,
  `hosts/windows/src/session.rs:10416,10472`). These are capability
  distinctions, not evidence of successful native injection.

## Minimal fixes tried

Source-level counterexamples, not claims of patches deployed in the field:
changing only the Mac sign expression (one line) leaves the Linux region
factor and stationary step intact. Dividing both axes by 120 unconditionally
also divides a full wheel notch. Removing the two fake phase deltas cannot
distinguish a fine wheel from pixel travel or tell a Deck which gestures the
Pier actually accepts. Changing a Pier's sign instead breaks the other Deck.
No local fix can express the missing input facts at the other endpoint.

## The difference

Keep OS capture and injection native. Change the shared input revision and
refuse mismatched peers before accepting input. Keep the single-display and
region routes; do not build a second compatibility protocol.

- `arcen-protocol`: input versions, hello facts, wheel units and button
  contract. Both Decks and all three Piers publish and check the same
  revision. Update fixtures and every constructor/decoder in the same change.
- `arcen-input`: one conversion from content translation, separate discrete
  and continuous travel, conserving per-axis fractions, zero-distance phase
  transitions, gesture handling and supported button/pen facts.
- `arcen-deck-core`: session input, region-to-single translation, current
  capabilities, route descriptions and settings. macOS root, secondary and
  command-line senders and Windows message/DirectManipulation senders use the
  same decisions. Preserve keyboard, focus, modal and pen ordering.
- Linux Xorg and Mutter, Windows single/region input and macOS Quartz and
  virtual HID adapters translate once, report actual support and release held
  input. Do not claim native multitouch when the result is a shortcut.
- Check direct and indirect callers against the integrated revision, including
  the adapter tests and all registered consumers. No changes to desktop
  ownership, transport selection, media pipelines or device permissions.

## Baseline pinned first

Existing tests on the public tag include
`a_smooth_wheel_s_fractions_of_a_line_add_up_to_whole_lines_on_a_precise_host`,
`dispatch_secondary_scroll_accumulates_sub_tick_deltas_and_forwards_whole_ticks`,
`a_two_finger_scroll_and_its_inertia_are_two_trains`,
`a_touchpad_scroll_keeps_its_phases_and_a_pinch_goes_only_where_taken`,
`the_wheel_never_moves_the_pointer_between_typed_pen_samples` and
`point_scroll_uses_fractional_windows_wheel_delta_units`.

The first five passed on macOS on unmodified `v0.24.0`:
two Deck tests, two Deck Core tests and one input test. The Windows test
still needs a native run. The passing Mac tests pin the current sign and
secondary-window notch behaviour, not their correctness. Add independent
direction, scale, partitioning, phase, focus, mismatch and capability vectors;
keep pen ownership and normal wheel behaviour pinned.

## Lab plan

The affected product owners exercise both Decks against each Pier. Start with
the reported pair and repeat against the same Windows application from the
Windows Deck. Record earlier/later rows and columns on both axes, not just
packet signs. Cover natural scrolling on and off, notched and high-resolution
wheels, a trackpad, scaling, rotation, primary/secondary windows, pinch with
Control held, declined gestures, side-button releases and interrupted input.
Test both Linux providers and both macOS pointer backends on isolated systems.
Record the exact build, capabilities and results without user input content.

## The way back

Revert the whole change and return all five product builds to the same
baseline input revision. Do not roll back just one injector. No stored user
preferences, desktop layout or OS permissions need migration for scroll signs.
