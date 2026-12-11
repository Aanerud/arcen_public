<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# Match My Layout: admission, candidate, readback, Deck notice

A Deck with Match My Layout asks a Pier for each of its monitors, up to
four, as its own picture and input region. The decisions are shared; each
Pier supplies the facts its operating system gives it and carries out the
chosen layout. The rules are
[ADR 0009](../adr/0009-multi-monitor-foundation.md) and its amendment of
2026-12-06 (a disclosed closest fit), and
[ADR 0025](../adr/0025-arcen-joins-the-users-session.md) for which desktop is
served.

## The sequence

| Step | Where | What is decided |
| --- | --- | --- |
| 1. Offer | `arcen_outputs::admission::offer_max_monitors` | Whether the Pier offers Match My Layout before sign-in, and for how many monitors: the least of what the Pier can show, the operator's ceiling and four. A Pier that cannot serve it withholds the offer. |
| 2. Ask | `arcen_deck_core::runtime::multi_monitor` (`bound_to_offer`, `negotiate_multi_monitor_v1`) | The Deck asks for its whole layout when the offer covers it. Otherwise it asks for its primary and then its other monitors in roster order up to the offer, a one-region request when the offer is one, and never above the offer. It keeps every local monitor as the request the served layout is compared with. |
| 3. Admit | `arcen_outputs::admission::admit_offered`, `arcen_media::negotiate_regions` | One gate order and one negotiation against the offer this connection sent: carrier, operator, inventory, offer, carrier choice, request, planning, media policy. A request the offer does not allow, an unknown carrier or an invalid roster is refused, never fitted. Windows runs the same check before it creates any output (`negotiate_offered`). |
| 4. Plan, exact first | each Pier's pure planner | The whole layout. |
| 5. One alternative | `arcen_outputs::closest_fit` | When the exact layout cannot be served: the Deck's primary and as many of its other monitors as the Pier can show, the Deck's roster order deciding ties. Exactly one alternative, after the exact attempt. |
| 6. Readback | each Pier | The applied layout is read back and published in the hello's `multi_monitor_v1` sidecar (`ResolvedMediaPlan::applied_media_plan_msg`), with the offer this session was sent. |
| 7. Notice | `arcen_protocol::served_layout`, `arcen_deck_core::display_note`, `multi_window::layout_note` | The Deck compares the served layout with its whole layout and names every monitor left out or shown at another size: "Closest fit:" or, for a host that keeps its own layout, "Host layout kept:". The strict smoke fails a layout with monitors left out unless it runs with `--accept-host-layout`. |

## The alternative, per Pier

| Pier | Facts the Pier gives `closest_fit` | When it is tried | Not fitted |
| --- | --- | --- | --- |
| Windows, physical outputs | An output shows a monitor when it has the monitor's rotation and an even mode for it (`windows_topology::fitted_mode`). | The exact plan fails; the shown plan (`plan_shown_topology`) is the alternative. A failed apply is planned once more by `windows_served_outputs::replan_after`. | No output can show the primary. |
| Linux, dedicated Xorg or a joined console | A head shows a monitor when the monitor's size is drivable and the head can make its turn; each candidate set is planned whole (`closest_fit_planned`), so a set too wide for the screen is passed over. | The exact plan fails for a fit-eligible reason (`LinuxTopologyError::fit_eligible`). | Wayland (exact only until a one-region sidecar is qualified there); an invalid request or inventory; a primary this desktop cannot show. |
| macOS, the session's virtual displays | The display WindowServer refused, when the failure names one; otherwise only the primary. | The exact set could not be created, and the failed set is proved gone (`display_truth::RestoreCheck`). | A failed HDR proof; a request fault; a failure on the primary. |

A streamed sign-in surface (the macOS lock screen and login window) serves
the Deck's primary on the existing display and reports `physical_outputs`;
the desktop that follows is a new attachment and a fresh decision.

## Resume

A transport resume is bound to exactly the request its grant was issued
for (`resume_request_digest`). The Deck's bound is deterministic, so a
resume against the same offer asks for the same layout. Against a
different offer the request differs, the Pier refuses the resume and the
Deck signs in afresh.

## What stays native

Reading outputs, applying modes and layouts, creating and removing virtual
outputs, capture and encode, and restoring the desk stay in each Pier; the
restore policy is [Display lifecycle](display-lifecycle.md).

See also [`shared/AGENTS.md`](../../shared/AGENTS.md) and the generated
[shared consumers register](shared-consumers.md).
