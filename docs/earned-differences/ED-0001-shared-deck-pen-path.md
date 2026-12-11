# ED-0001: one pen path for every Deck (macOS and Windows)

- Status: agreed (owner, 2026-12-10)
- Issue: #948
- Baseline: `v0.23.2`. Both Decks build the same `region_pen_event`/`pen_event`
  in shared code, but *when* a Deck sends pen and when it sends mouse is
  platform code, and the two platforms differ:
  - macOS Deck, secondary Match My Layout window: pointer moves and buttons
    are forwarded with no pen-authority check
    (`clients/macos/src/ui/app.rs:5571`, `forward_secondary_pointer_events`);
    the root window has one (`app.rs:5499`, `forward_root_pointer_events`;
    `app.rs:13917`, `pen_has_authority`).
  - macOS Deck, a tablet driver's barrel click posted as a plain right/other
    mouse event (no tablet subtype) is not a pen sample and only marks an
    ordering edge (`clients/macos/src/tablet/monitor.rs:188`), and while the
    pen has authority the mouse path drops it: the click is lost.
    The Windows Deck folds it into the pen's buttons
    (`shared/input/src/deck_pen.rs:323`, `route_mouse_while_pen`).
  - Fallback when the host takes no typed pen: macOS lets AppKit's mouse
    emulation through egui (`clients/macos/src/ui/pen_input.rs:366`,
    `send_allowed`); Windows sends the shared pointer fallback, left button
    only (`shared/deck-core/src/input/session_input.rs:504`).
  - Tip down without a pressure axis: Windows sends 0.5
    (`shared/input/src/deck_pen.rs:85`); macOS always has AppKit's pressure
    (`clients/macos/src/tablet/mapper.rs:227`).
  - `coalescable`/`timestamp_ns`: macOS marks motion coalescable and stamps
    the Unix epoch less the event's dispatch age
    (`clients/macos/src/ui/pen_input.rs:406`); Windows sends every sample
    not coalescable, stamped from a Deck-local epoch
    (`clients/windows/src/input/pen.rs:188-189`).

## Evidence that the baseline path is the cause

- Field: two Mac mini Decks (0.23.2, two monitors, Match My Layout) lose pen
  pressure and barrel clicks in a VFX compositing application on a Linux
  Pier, although they send pen events ("Input sent: 9510 · last
  region_pen_event"). A Windows Deck with two monitors and a single-monitor
  Mac Deck work on the same Pier.
- Code-cited review (10 December, issue #948): on a Linux Pier a mouse event
  between pen samples switches the X master pointer's source device, so
  pressure disappears mid-stroke and a pressure-less button-1 press arrives
  (`hosts/linux/src/input/uinput.rs:421-460`, note at `:609-616`). The
  macOS secondary-window path is the only Deck path that interleaves them,
  and only with two or more monitors: it matches every field observation.
- No pen-capture code changed between 0.23.2 and 0.23.3.

## Minimal fixes tried

- A Fix adding `pen_has_authority()` to `forward_secondary_pointer_events`
  (about 3 lines) closes divergence 1 only. It leaves the lost barrel click,
  the different fallback, tip pressure and stamping, and it keeps the rule
  in platform code where the next window path can miss it again, which is
  how divergence 1 happened. The owner asked for the rule to be shared so
  the Decks are identical by construction (#948); that is a Rewrite.

## The difference

One pen path, in shared code, fed by both Decks:

- `arcen_input::deck_pen`: `DeckPenSample` (what an operating system reports
  for one pen reading), `DeckPen` (sample to `PenEvent`: proximity, tool,
  contact, the tip-without-pressure rule, barrel buttons through
  `PenButtonMap`, the driver's clicks, the leave), `PenClock` (Unix epoch
  less the event's age, strictly increasing) and `route_mouse_while_pen`.
  The two OS decodings are pure and shared too: `WindowsInkSample` (Windows
  Ink's published ranges) and `AppKitPenPoint`/`AppKitPenProximity`
  (AppKit's documented conventions). `WindowsInkMapper` and the macOS
  `TabletMapper` logic are replaced by `DeckPen`.
- `arcen_deck_core::input::pen_path`: `PenSendMode::for_session` (the one
  tablet-mode gate: typed pen, Native tablet, or the pointer fallback),
  `PenOutlet` (edge/motion classification with `PenForwardingDispatcher`,
  and the one pointer fallback: move, tip = left, the pen's right and
  middle click as those mouse buttons, never swapped for an older Linux
  Pier's pen layout; a change of mode while a pen is in range releases it
  on its old path first) and `pen_wire` (the region or legacy
  wire, sequenced from the session counter at send).
- `DeckRegionRuntime` owns the pointer rule every Deck and every window
  goes through: while a pen holds the pointer (typed or fallback), mouse
  motion and button presses 1-3 are not sent; the mouse may still release
  a button it holds. The wheel scrolls where the fallback's pen is; with a
  typed pen in range it sends nothing (the host's pointer is not where the
  pen is, and moving it there would come between pen samples).
- `SessionInput` (Windows Deck) uses `PenOutlet` and `pen_wire`; the macOS
  `PenInput` uses the same `DeckPen`, `PenClock`, `PenOutlet` and
  `pen_wire`. The macOS monitor reports a non-tablet right/middle mouse
  click as a driver click, which the pen takes while in range.

Behaviour that changes, by Deck:

| | macOS Deck | Windows Deck |
| --- | --- | --- |
| Mouse in a secondary window while the pen is in range | dropped (was sent) | unchanged (dropped) |
| Driver barrel click without tablet data, pen in range | the pen's click (was lost) | unchanged |
| Hovering left click from the driver (side switch set to Left Click) | dropped (unchanged) | dropped (was sent as mouse) |
| Fallback (host takes no typed pen) | shared pointer fallback incl. right/middle (was AppKit emulation through egui) | right/middle added (were lost) |
| Tip down, no pressure axis | 0.5 (AppKit always reports one, so in practice unchanged) | unchanged |
| `coalescable` | unchanged | motion coalescable (was never) |
| `timestamp_ns` | unchanged | Unix epoch (was a Deck-local epoch) |
| A leave with nothing in range | not sent (was sent) | unchanged |
| The wheel while a typed pen is in range | not sent (was sent, moving the host pointer) | not sent (was sent, moving the host pointer) |
| Pen mode changes while the pen is in range | released on its old path first | released on its old path first |
| Fallback on an older Linux Pier (no `pen_button_actions`) | right click is button 3 | right click is button 3 |

Unchanged: the wire protocol, every Pier, Match My Layout routing by
window, the pen dot and host pointer mark, Tablet Monitor counters,
proximity release on focus loss and disconnect, the button-map settings,
the Mac's `HardUsbPen` path, the ordering barrier and its bound, AppKit
coalescing control and queue limits. Linux, Windows and macOS Piers ignore
`coalescable` and `timestamp_ns` for pen samples.

## Baseline pinned first

The behaviour kept is pinned by the existing tests, kept and ported:
`clients/macos/src/ui/pen_input.rs` (200 Hz forwarding at any UI rate,
dispatch-age timestamps, the ordering barrier and its bound, window routing,
the closed gate), `clients/macos/src/tablet/mapper.rs` (tools, contact,
side switches, driver clicks), the pen tests in `clients/macos/src/ui/app.rs`
(release on focus loss, region reuse for the final release, authority), and
`shared/input/src/deck_pen.rs` (Windows Ink axes, barrel, driver clicks).
New shared tests pin the agreed rule: no window's mouse motion or button-1
reaches the host while a pen is in range (one and two windows), a driver
right/middle click in range is a pen button, and the same pen input fed
through the macOS and Windows decodings gives the identical wire stream.

## Lab plan

1. macOS Deck with two displays (or `ARCEN_DECK_WINDOWED_MONITORS=2`), Match
   My Layout, Linux Pier, a pressure-sensitive application: draw on the
   second display. Debug log: no `mouse_move`/`mouse_button` sends between
   `region pen event forwarded` lines; pressure holds through the stroke;
   barrel buttons click (including a driver set to Right Click/Middle Click).
2. The same on the first display, and a single-monitor Mac Deck.
3. Windows Deck regression, one and two monitors: pressure, barrel, driver
   Middle Click, eraser, leave.
4. A host without typed pen (older Pier): the pen moves, clicks and
   right-clicks on both Decks.

Run by the maintainers on the lab machines before release.

## The way back

Revert the merge commit of #948. No setting, wire field or Pier changes, so
a field machine returns to the baseline by installing the previous Deck.
