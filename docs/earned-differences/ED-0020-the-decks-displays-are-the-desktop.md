<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ED-0020: the Deck's displays are the desktop

- Status: agreed (maintainers, 2026-12-25)
- Issue: #1100
- Baseline: `v0.25.1`. A Deck with several displays owns the desktop on every
  Pier. A Deck with one display does not always:
  - Windows waits for the host to show exactly one output before it plans
    (`hosts/windows/src/session.rs`, `physical_topology_settled`), and turns
    other displays off only after that, and only on the direct-NVENC path.
  - A joined Xorg console at a desk keeps its own layout
    (`shared/session/src/console_session/connect_layout.rs`,
    `console_layout_ask`).
  - A private macOS desk, the default, stays the main display
    (`shared/session/src/console_session/attached_desk.rs`, `MirrorDark`).
    This record does not change that; see "Unchanged".

## Evidence that the baseline path is the cause
A field Windows Pier on a virtual GPU was given a second display (the virtual
machine's own, enabled to repair its boot partition). Every sign-in then
failed after 12 seconds: "expected 1 settled output(s) with one primary, found
2 output(s)". The Deck's own head was up with exactly the right EDID, so
provisioning had nothing to change, and the step that turns the other display
off runs after the wait that needed it off. Nothing on the Deck or the Pier
could get past it.

## Minimal fixes tried
None was merged. Dropping the count from the wait fits a Fix and ends the
refusal, but capture then takes output 0, which can be the host's display. It
also leaves the rule that caused it: the host's displays deciding what a Deck
with one display gets, differently on each Pier.

## The difference
One rule, shared: the Deck's displays replace the host's on every
connection, one as much as several.

- `console_layout_ask` takes only what the Deck asks. Its `origin` and
  `forced_outputs` parameters and `MatchOneDisplay` are gone. Callers: the
  Linux launcher (`deck_console_layout`) and its tests.
- New `arcen_outputs::deck_desktop`: outputs made for a Deck are ready by
  identity, and displays left on are named. Caller: the Windows Pier.
- Windows: `acquire_deck_desktop` wraps the display transaction for both
  single-display leases. An exact desktop that cannot be made alone is now
  the closest result instead of a refusal, except with deskside protection.
  `cfg.output_selector` follows the applied desktop, because a resume looks
  the output up again.
- Linux: a console that cannot take one display is served as before, and the
  Deck is told. The picture is the Deck's output alone when the X screen is
  larger than it.
- macOS: private desks are unchanged. A Mac whose own display stays the main
  one says so (`host_display_main`). An arrangement that cannot be given back
  stays owned until the recovery takes it, input places are read again after a
  failure (still owed and unreadable then: no stream or input starts and the
  hand-back ends the attachment, #1107), and a hand-back step whose thread
  cannot start still runs.
- Windows: the capture output is the one the applied desktop reports
  (`DisplayReport::adapter_output_index`), also after a partial isolation or a
  retarget. The wait for one display runs inside the setup-step budget, and
  each reading is bounded by the time left. A host display that keeps
  changing does not refuse the sign-in.
- Windows: after a resize or its rollback the report is what Windows shows
  now. A session the Deck was told runs beside a host display can be resized;
  a session that was alone treats a resize that is not alone as in v0.25.1.
  If the rollback fails too and Windows does not show the previous desktop
  (its size, and alone when the Deck was told so), every later resize is
  refused, so the session ends instead of restarting capture (#1103).
- Linux: a joined console's single display is asked for at a size this session
  can capture and encode. The `host_layout_kept` notice names the reason it
  knows and blames nothing for one it does not.
- The hello's `display_resolution` gains `host_displays_left_on`,
  `layout_notice` and `why`. Older Decks ignore them.

Unchanged: several displays on every Pier except the Windows wait; restore,
recovery journals and the lock before the hand-back; another product's
desktop while its client is attached; the macOS lock screen and login window;
a joined GNOME Wayland console (GAP-042); required desk privacy; and private
macOS desks. An earlier version of this change mirrored a private desk while
it was proved dark. It was taken out: it had never run on a real display, and
a wrong assumption would show the session in the room. The follow-up is
GAP-090: the Deck's display as the main one without mirroring, proved first on
a Mac with real monitors.

*Later, #1106:* closed. A private macOS desk is moved beside the Deck's
displays before it is darkened, never mirrored, and proved on two real
monitors.

Known limits: on a resume, a one-display console layout that cannot be proved
again leaves the console's own layout, shown as it is with the reason (#1105);
it is not planned afresh in that resume, as a new sign-in would. On Windows, a
host display that the HDR switch turns back on is not turned off again for a
one-display Deck unless desk privacy does it (not reproduced).

## Baseline pinned first
The existing tests of the display transaction, the console layout, the desk
arrangement and the hand-back describe the baseline and pass unchanged,
except those that stated the old rule. New tests: the field topology
(`deck_desktop`), the only display on every policy and its return, a display
that cannot be turned off, deskside protection still refusing, the console
rule, a resize and its rollback beside a display that stays on, and a Mac desk
that cannot be given back.

## Lab plan
Run 2026-12-25 with a one-display Deck at 1800x1130.

- Windows, virtual GPU, two active heads, Arcen's own already carrying the
  Deck's exact EDID (the field state). v0.25.1 refuses with the field's
  message. This change signs in, shows one 1800x1130 desktop during the
  session, and both host displays are back afterwards. The same with the
  host's extra head as the primary.
- Windows, the session agent killed: both builds restore the desk's two
  displays after 19 seconds.
- Linux, Xorg console on a desk with two 1920x1080 outputs. v0.25.1 serves
  3840x1080 to a Deck that asked for 1800x1130. This change serves 1800x1130
  exactly, and the desk's two outputs come back when the Deck leaves. With
  the Pier killed they are back after 12 seconds, the session locked.
- Linux, the same console with one output and the software encoder, a HiDPI
  Deck asking for 3600x2262: v0.25.1 refuses (the encoder stops at 2160
  lines). This change serves 3434x2158 and puts the console's size back.
- Run again on the final code: the Windows field state, the Linux one-display
  run, and the Linux Pier killed (back after 11 seconds, locked).
- Not run live: a resize on Windows (the lab's virtual GPU refuses every live
  resize, on v0.25.1 too), a Windows display that cannot be turned off, HDR
  bringing a host display back, a GPU without NVAPI, several displays on
  Windows. These rest on native tests or on reading. No macOS change has run on
  a Mac with a physical display.

## The way back
Revert the change. It stores nothing new: the recovery journals and the kept
mirror sets are the baseline's, so a Pier returned to v0.25.1 restores from
them as before.
