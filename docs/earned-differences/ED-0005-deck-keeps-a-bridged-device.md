# ED-0005: a Deck keeps a device its bridge captured

- Status: agreed (integration owner, 2026-12-11, pending owner confirmation)
- Issue: #970 (pull request #973)
- Baseline: `v0.24.0`. A ticked device missing from this computer's listing
  is a placeholder row named `VVVV:PPPP` with "Not plugged in. It moves to
  the host once you plug it in." (`shared/deck-core/src/hid_devices.rs:1347`).
  The Devices menu names it `Tablet VVVV:PPPP` when no name was recorded
  (`shared/deck-core/src/session_devices.rs`, `name_of`).

## Evidence that the baseline path is the cause
A customer Mac Deck (0.23.2) showed the bridged tablet as `VVVV:PPPP`, "Not
plugged in", once connected; the user gave up on the bridge. The macOS
helper captures the whole USB device (`clients/macos/usb-helper/src/capture.rs`),
macOS unloads its HID driver, and the device leaves the I/O Registry the
Deck lists from. "Absent from the listing" is read as "unplugged".

## Minimal fixes tried
A Repair (94 lines) that remembered every device ever listed and kept
those a session's ticks named while it was connecting or on the host. Review
found two faults that need a different model, not a patch:
- a tick only *requested* (a saved tablet that is unplugged) was shown "on
  the host" before anything was captured;
- the memory outlived the session, and a tick saved without a serial
  number names every device of that model, so a later session could bring
  back another tablet's row.

## The difference
All in `shared/deck-core`, the same for both Decks:
- `SessionDevices::held` counts a tick as held only when this Deck's
  component *captured* it: on the host, or asked for under a handle (the
  engine asks only after capture). A requested tick is not held.
- `HeldDevices` binds each held tick to the one device it captured, only
  on evidence of the capture: the one device the tick named in a listing
  while it was ticked and not yet held (before capture began), the one of
  those that has left the listing since, or the only one that leaves the
  listing while it is held. A scan taken after capture began never binds
  the twin left behind. A new release count (the session
  ended) drops every binding, the listing it was bound from and every
  device read from before, cached or in flight, so a session binds only to
  what it read itself. A captured device is known
  by its key, not its tick: two devices of a model without serial numbers
  stay two rows, and the Devices menu's tablet is the captured one
  (`SessionDevices::set_captured`). Without that evidence the capture is
  unnamed: no named twin is marked, in Settings or the menu, and one
  unnamed row says it is on the host.
- The shared component reader (`NativeTabletComponent`) lists a bound device
  as last seen while it is held; Settings and the Devices menu say it is on
  the host (`ON_THE_HOST`, "On <host>."). The hold ends with the session
  (`runtime::usb::hold_epoch`).
- Contracts: new `ListContext::held` and `UsbForwardingView::held` fields,
  built only inside `shared/deck-core`; no platform code changes.

## Baseline pinned first
The existing `hid_devices` and `session_devices` tests (a ticked device
not plugged in shows "Not plugged in") still pass unchanged. New tests:
`a_device_the_component_holds_keeps_its_name_and_is_on_the_host`,
`a_held_tick_keeps_only_the_device_it_captured`,
`two_tablets_without_serial_numbers_stay_two_rows`,
`a_new_session_binds_nothing_from_the_last_sessions_reads`,
`the_menu_marks_the_captured_twin_not_the_first_one`,
`a_scan_after_capture_never_binds_the_twin_left_behind`,
`the_menu_marks_no_twin_when_the_capture_is_unnamed`,
`a_device_the_component_holds_is_on_the_host_not_unplugged`,
`a_tablet_is_held_only_once_the_host_has_it`.

## Lab plan
macOS Deck with the native-tablet helper and a USB pen tablet: tick it,
connect to a Pier that offers Native tablet, open Settings › USB and the
Devices menu (name kept, "on the host"); unplug it during the session ("Not
plugged in"); reconnect with a second tablet of the same model.

## The way back
Revert the pull request: the listing reverts to the baseline's rows.
