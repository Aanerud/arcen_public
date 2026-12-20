<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ADR 0035: An optional NTP server, and a clock a Pier and a Deck share

**Status:** Accepted 2026-12-18 (maintainers, recorded in issue #1041). Product-wide (every Pier, both Decks). Builds on
[ADR 0026](0026-one-timeline-for-every-monitor.md), which already stamps every
frame with the Pier's wall clock and estimates the Deck's offset from it.
Earned-difference record: [ED-0016](../earned-differences/ED-0016-optional-ntp-frame-clock.md).

## Context

Stream Statistics shows how long a frame takes on the network and in the
decoder, but not how old a frame is when it is shown. The maintainers want that
figure, and wants it to be a fact rather than a guess, for one viewer and for
several viewers of one Pier at the same moment.

ADR 0026 already carries most of the mechanism:

- every access unit's header carries `timestamp_ms`, the Pier's wall clock in
  epoch milliseconds truncated to 32 bits (`now_wire_timestamp_ms`), stamped by
  all three Piers when they receive the frame from their encoder;
- `PierClockSync` estimates the Pier's clock against the Deck's NTP-style from
  the health ping/pong, and the multi-monitor timeline logs an absolute
  absolute latency figure with it.

What that does not give is a figure a user can read in Stream Statistics, nor
one that does not rest on the ping's path being symmetric, nor one comparable
across viewers: each Deck's estimate is its own, per connection. #1041 first
asked for a per-frame microsecond field and an offset protocol; it was
narrowed (17 Dec) to no offset protocol, only a documented configuration,
and on 18 Dec the maintainers asked that ADR 0026 be reused rather than a second clock
mechanism built.

## Decision

### 1. Reuse ADR 0026's stamp; add no frame field and no offset protocol

The frame's `timestamp_ms` is the Pier's wall clock when it received the encoded frame. Nothing is added to a video or
canvas header, `VideoHeader` is unchanged, and no capability is negotiated, so
an older Deck or Pier is untouched. The first draft of this change added a
microsecond field behind a header flag and a Deck capability; it duplicated
ADR 0026's stamp at the cost of every Pier's in-place framing path and was
dropped. The resolution is whole milliseconds, which the stated uncertainty
includes.

### 2. How ADR 0026's offset and a shared server relate

They answer different questions and the shared server does not replace the
estimate:

| | ADR 0026 `PierClockSync` | This ADR |
| --- | --- | --- |
| Source | health ping/pong of this connection | a named NTP server, checked by each end |
| Error | the path's asymmetry, up to half the round trip; shortest-RTT filter | each end's offset from the server, both stated |
| Holds for | one connection, restarts each | every connection and every viewer that names the server |
| Used for | multi-monitor playout delay (differences cancel the offset); the logged absolute figure | the figure Stream Statistics shows, and only when comparable |

The multi-monitor timeline keeps `PierClockSync` unchanged: it needs no
agreement between the clocks. A shared NTP server makes the absolute figure
independent of the ping's symmetry and comparable between Decks. When the
clocks are not shared, Stream Statistics says so; ADR 0026's logged estimate is
not shown there, because an estimate presented in the same row as a measured
figure would read as one.

### 3. Configuration, off by default

`pier.json` gains `"time": { "ntp_server": "..." }` (shared
`PierConfig::time`, all three Piers); the Deck gains `ntp_server` in
`settings.json`. A value is a host name or address, optionally `:port`, at
most 255 bytes, no whitespace; anything else fails the Pier's configuration
load and is ignored by the Deck. Absent, nothing starts and no hello or
statistics row differs except the Deck's explicit "clock not shared".

### 4. The Pier and the Deck check; neither sets the clock

Each end asks the server what time it is (SNTP, RFC 4330, one UDP exchange a
minute) and compares it with its operating-system clock. The alternatives were
to read each OS's synchronisation state (chrony, `timedatectl`, `w32tm`,
`sntp`/`timed`) or to set the clock. Reading three different OS states is
three adapters that can disagree with each other and say nothing about
*this* server's offset; setting a clock needs privilege the Pier does not
hold and is a larger, riskier change. One SNTP query is the same on every OS,
so there is no OS adapter and no `platform-differences` row. The cost is that
the check needs UDP 123 to the server from the Pier.

`synced` is true when the last reply was valid (server mode and version, not an
alarm, stratum 1 to 15, the reply echoes our transmit time, the four timestamps
consistent), the offset is within 50 ms either way, and the check is under
three minutes old. 50 ms is looser than a good NTP client achieves and tighter
than the latencies being measured are meaningful at. `offset_ms` is server time
minus local time.

### 5. Wire: the hello states the claim, every health window restates it

`server_hello.clock { source: "ntp", server, synced, offset_ms }`, absent for
"clock: none" and from older Piers (additive, no version bump; documented in
`shared/protocol/WIRE.md`). The hello is read once, so it cannot stand for a
whole session: a server that becomes unreachable or a clock that steps would
leave a confident figure on the screen. `health_stats.clock` carries the same
claim in every health window (about every five seconds), built in the one
shared `SessionHealth::health_stats` every Pier calls. A Deck reads the hello's
claim only until the first window arrives; after that only the windows' claim
counts, so a Pier that stops claiming a clock, or reports `synced: false`,
turns the row to "clock not shared" within a window. A claim older than three
minutes (`CHECK_VALID_FOR`, measured from the window that carried it) reads as
out of date, which covers windows that stop arriving. Trust rules: the claim is the Pier's own
statement, never authentication; a receiver treats an unknown `source`, an empty
or over-long server, or a `synced` claim without a finite offset as no claim.

### 6. Comparable or not, and the figure

Comparable only when both ends are configured, both `synced`, and name the same
server (case, a trailing dot and `:123` do not make a different server). Then

> encoder output to decode = Deck wire clock when the decoder finishes the
> frame − frame `timestamp_ms`

shown as the median of the last 60 frames, labelled `Encoder output to decode`
and as an *estimate*, with the sum of the two ends' offsets stated
(`clock offsets N ms`), never as a ± bound. The label names exactly the two
moments measured: the Pier stamps `timestamp_ms` when it receives the encoded
frame from its encoder, and the Deck's figure ends when its decoder finishes
that frame. Time inside the encoder before the stamp, the presenter queue and
the monitor's scan-out are not in it, so it is not capture-to-display and is
lower than a glass-to-glass reading.

Why no error bound: each end's offset comes from one SNTP round trip that
assumes the two directions take equally long. A 20 ms one-way imbalance biases
that end's offset by 10 ms even when the measured offset reads zero, and the
Deck does not know the imbalance. The wire clock's whole milliseconds are also
not stated as precision. The honest figure is an estimate with its inputs shown.
Carrying each end's half round trip would turn the offsets into a bound; it is
not built (the Pier's claim would need the delay too).

Otherwise the row says `clock not shared` with the reason (the Pier names no
server, a clock is not synchronised, different servers, the Pier's status is
out of date). An older Pier reads as "names no time server". A Deck that names
no server shows no row at all: the feature is unused. An age more negative than
the offsets and the one-millisecond resolution allow, or over ten seconds, is
shown as a disagreement, not a number.

**Currency.** A claim is as old as the message that carried it, measured on the
Deck's monotonic clock from receipt: the hello's claim from the hello, a health
window's from that window. The same three-minute rule (`CHECK_VALID_FOR`)
expires both, and a claim whose receipt time is unknown reads as stale. A frame
age sample is kept with the instant it was taken and the server the clocks
shared when it was shown; a sample older than three seconds is dropped
(decoding stalled while health continued), and all samples are dropped when the
clocks stop being comparable or the server changes, so a stall or a
resynchronisation never shows a figure taken before it.

### 7. Where it lives

- `arcen-telemetry::clock`: the sans-I/O SNTP build and parse, the offset
  arithmetic, the comparability rule, and the blocking query and the one
  background check each process runs. Chosen over `arcen-protocol` (the SNTP
  packet is RFC 4330's wire, not Arcen's, and the protocol crate must stay a
  pure description of Arcen's messages) and over `arcen-session` (every Deck
  and Pier already depends on telemetry; session would add a dependency to
  none of them but is about policy over sessions). It adds no dependency: std
  `UdpSocket` and a thread.
- `arcen-protocol::clock`: the hello's wire type and its trust rules.
- `arcen-session::pier_config`: `time.ntp_server`, validated at load.
- `arcen-deck-core`: the setting, the frame-age sample
  (`ClientTelemetry::record_capture_age`), the row
  (`frame_clock::frame_age_row`), and `stream_stats_rows`'
  `frame_clock` facts.
- Each Pier adds one call at configuration load and one field in its hello;
  each Deck adds one call at start and passes its facts to the shared rows.

## Consequences

- A Pier that names a server and cannot reach it reports `synced: false`; the
  session is unaffected. A server that answers wrongly can only make the
  claim false, never the stream.
- Stream Statistics gains a row only on a Deck that names a server; the other
  Decks are unchanged. No frame, framing or timing path changes.
- The Deck setting has no Settings page yet; it is a `settings.json` key, read
  at start.
- Whole-millisecond resolution; a microsecond stamp would need a header change
  gated by a Deck capability and is not built (open question in the PR).

## Alternatives considered

- *A per-frame microsecond field and a Deck capability*: built first and
  dropped (§1).
- *An offset protocol between Pier and Deck*: removed on 17 Dec;
  ADR 0026 already has one.
- *OS synchronisation-state readers*: §4.
- *Setting the OS clock*: §4.
- *Showing ADR 0026's estimate when the clock is not shared*: §2.
