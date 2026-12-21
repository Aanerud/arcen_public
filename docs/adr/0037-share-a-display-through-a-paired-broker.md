<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ADR 0037: Share a display through a paired broker

**Status:** Accepted 2026-12-19 (proposed the same day). Its defaults (an administrator block is shown with a reason, audio and pointer are included, the broker dials the Pier, watchers are approved on the Deck) were confirmed at acceptance.
Earned-difference record:
[ED-0019](../earned-differences/ED-0019-share-a-display.md).
Supersedes [ADR 0031](0031-arcen-viewer.md) (#608, closed as not planned:
Arcen ships no Viewer apps). Builds on
[ADR 0026](0026-one-timeline-for-every-monitor.md) (one stream per monitor),
[ADR 0033](0033-paired-peer-status.md) (the status token),
[ADR 0034](0034-deck-broker-connections.md) (broker connections) and
[ADR 0036](0036-pair-on-first-sign-in-through-a-broker.md) (the paired
broker).

> Touches the trust boundary (a second party receives one display's pixels),
> the wire and every Pier. Shared/Architecture and Release/Security review
> each phase.

## Context

A Deck user in a session sometimes needs others to watch one display: a
review, a hand-over, a demonstration. ADR 0031 planned separate Viewer apps
that joined the Pier directly. Arcen will not ship apps. What is worth
keeping from ADR 0031 is its cheapest part: the Pier already holds each
display's encoded stream, and sending that stream a second time costs no
capture and no encode.

A Deck signed in through a broker (ADR 0034) already has a party that can
serve watchers, and since ADR 0036 the Pier knows that broker by its key.
Sharing is therefore offered only where such a broker exists: the Pier sends
one copy of one display to the paired broker, and what the broker does with
it, and for whom, is the broker's business.

What Arcen has today:

- One stream per monitor on one timeline (ADR 0026).
- A connection states its purpose in the control preface's `flags` byte
  (`LanePurpose`, `shared/protocol/src/lanes.rs`: session 0, status 1,
  pair 2, broker_pair 3). A Pier serves the peer purposes before it attaches
  anything for a session, and closes silently on any wrong record.
- A paired broker holds an ADR 0033 status token. The Pier stores only its
  hash and checks it in constant time (`arcen_session::paired_status`).
- A session opened through a broker carries `via_broker { fingerprint }`
  (ADR 0036 item 1). The Pier knows the paired broker's fingerprint and
  the address the session came from.

## Decision

### 1. Who sees the Share button

1. **The Pier decides.** In a session the Pier sends
   `share_available { available, reason }` on the control lane. `available`
   is true only when all of these hold:
   - a broker is paired with this Pier (ADR 0036 item 5);
   - this session came through that broker: its `via_broker` fingerprint
     is the paired broker's, and the session's source address is the address
     the pairing came from;
   - the Pier's administrator has not blocked sharing
     (`sharing = "allowed" | "blocked"`, default `allowed`).
2. **Only a signed-in desktop session.** A share is offered only in a session
   served by a signed-in user's desktop; never a login or pre-sign-in screen
   (the login window, a greeter, the logon screen). There the Pier sends no
   `share_available` at all.
3. **Without a paired broker the button is hidden.** That covers a direct
   session, a session through an unpaired broker, and every Pier earlier than
   this change (which never sends `share_available`).
4. **When the administrator has blocked it,** the Deck shows the button
   disabled and says why in words: "This computer's administrator has turned
   sharing off." (ADR 0031 decision 3: never hide a refusal)

### 2. The Deck user starts and stops a share

1. **Share** opens a picker of the session's displays (the monitors it is
   being served, ADR 0026). The user picks exactly one.
2. The Deck sends `share_start { session_monitor_id }`. The Pier checks the
   monitor is served in this session (a session without `multi_monitor_v1`
   serves one stream, which is session monitor **1**, because the wire
   forbids 0; `arcen_protocol::share::share_monitor_id` maps a record's 0 to
   it, for the Pier and the Deck alike) and answers
   `share_started { share_id, session_monitor_id }`, or
   `share_refused { reason, session_monitor_id? }` in words (the display of the
   request it answers, when the Pier can say). `share_id` is 128 random bits, hex,
   bound to this session, this monitor and the paired broker.
   After lost texts the Pier says live shares again as `share_started` with
   `replay: true`; a Deck that knows the id ignores it, one that does not
   adopts it.
3. The Deck tells the broker over its existing broker connection (ADR 0034):
   `broker_share_offer { server_name, share_id, display }`, where `display` is the
   monitor's name, size and video contract as the Deck received them.
4. While a share is live the Deck shows a persistent indicator, "Sharing
   display 2", with **Stop sharing**. It cannot be dismissed.
5. **Watchers are approved on the Deck.** The broker
   sends `broker_share_watcher { share_id, watcher_id, name }` and the Deck
   prompts "*name* wants to watch display 2: Allow / Decline". The Deck
   answers `broker_share_watcher_decision { share_id, watcher_id, allow }`.
   The Deck lists who is watching and can remove a watcher
   (`broker_share_watcher_remove`). The broker enforces these; the Pier never
   sees watchers.
6. **A share ends** on Stop sharing (`share_stop { share_id }`), sign-out,
   lock, disconnect, the session ending, the monitor leaving the session, or
   the administrator blocking sharing. The Pier forgets the `share_id`, closes
   the share connection and sends `share_ended { share_id, reason }` to the
   Deck. The Deck sends `broker_share_end` to the broker. One live share per
   monitor; a session may share several monitors, each its own share.

### 3. The broker fetches the stream

1. **The broker dials the Pier.** The broker
   opens an ordinary Arcen connection to the Pier with a new purpose,
   `LanePurpose::Share` (`flags` = 4, token `share`). Its first record is
   `share_attach { status_token, share_id }`. The Pier never dials out and
   needs no new firewall rule, because the broker already reaches it.
2. **The Pier accepts only if** all of these hold, checked in this order:
   - the token is the paired broker's valid ADR 0033 token (constant-time,
     hashed, unexpired, unrevoked);
   - the connection comes from the address the session came from;
   - `share_id` is live;
   - no other connection is attached to it.
   Anything else gets the ADR 0033 refusal: no message, a close after the
   same 250 ms floor. An older Pier refuses `flags` = 4 by the existing rule.
3. **The records ride media lanes.** After the attach the Pier grants the
   usual lanes and sends the display's records on the media lanes it opens:
   pictures and cursor on the video lane, audio on the audio-output lane, each
   a length-prefixed lane frame (up to 64 MiB on the video lane; audio keeps
   its own bound; the control lane's 1 MiB bound is unchanged), so the largest
   legal key frame or canvas reset fits.
4. **The connection is read-only.** The Pier sends; the broker may send only
   `share_keyframe_request` and `share_detach`. Any other record, including
   any input, closes the connection.

### 4. What is sent: the display's own stream, never re-encoded

1. The share carries exactly what the operator's Deck receives for that
   monitor: the same encoded access units, canvas operations and still-image
   refinement, the same frame headers (codec, bit depth, chroma, transfer,
   primaries, range, timeline), plus the pointer.
   Audio is the session's audio (ADR 0031 decision 5). Nothing is decoded, converted or re-encoded, whether eight-bit,
   Grading or HDR.
2. **The operator is protected:**
   - each share has its own bounded queue; when it is full, the share drops
     to the next key frame and is marked as skipping; the operator's
     stream, encoder and rate controller never wait for it and never see it;
   - `share_keyframe_request` is coalesced with the operator's own requests
     and limited to one every 2 seconds per share;
   - a newly attached share starts at the next key frame; the Pier forces one
     within that limit.
3. The share carries a `share_stats` record every second (sent, dropped to a
   key frame, queue depth). The Pier also sends it, naming the `share_id`, to
   the Deck on the session control lane once a second, so the Deck can show
   one row per share in its Stream Statistics.
4. **What a share of a display carries.** Canvas operations and still-image
   refinement exist only for the primary display (a single stream), so a
   share of another display carries none. The latest cursor image is sticky:
   a share that joins, or resumes after dropping to a key frame, receives it
   before any cursor position.
5. **Cost:** one more send of one display's bitrate on the Pier's link to
   the broker. No capture, no encode, no GPU time.

### 5. Security

- **Encryption:** the share is an Arcen QUIC connection: TLS 1.3, the
  ADR 0032 key exchange (X25519MLKEM768 only), the Pier's pinned certificate
  as on every connection the broker opens.
- **Authentication:** the paired broker's status token, its address, and a
  live single-attachment `share_id` that only the signed-in Deck user can
  create. A leaked `share_id` is useless without the token and the address;
  a leaked token is useless without a share the user started.
- **Consent and visibility:** only the signed-in Deck user starts a share;
  each share covers one display; the indicator is always visible; a share
  never outlives the session, its lock or its monitor.
- **Exposure:** the broker receives the shared display, decrypted at the
  broker. The operator's own session stays end to end between Deck and Pier
  and is never decrypted by the broker (ADR 0034 item 4). The Deck says so in
  the picker: "People you allow will see this display. Your other displays,
  keyboard and mouse stay private."
- **Logging:** the Pier logs share start, attach, refusal (as one reason
  token), end and its cause; never the token or the `share_id` in full.

### 6. Placement

| Concern | Where |
| --- | --- |
| `LanePurpose::Share`; `share_available`, `share_start`, `share_started`, `share_refused`, `share_stop`, `share_ended`, `share_attach`, `share_keyframe_request`, `share_detach`, `share_stats`; the broker-conversation share messages; `WIRE.md` | `shared/protocol` |
| The share registry: id, monitor, broker binding, lifetime, end conditions, the availability decision | `shared/session` |
| The fan-out policy: per-share bounded queue, drop to key frame, key-frame coalescing and limit, join point | `shared/media` |
| Button state, picker, indicator, watcher prompts, the broker relay | `shared/deck-core` |
| Tap one monitor's encoded output and serve the share connection | each `hosts/*` Pier, nothing more |
| Serving watchers | the broker, outside Arcen |

### 7. Order of work

Issues: #1062 (shared), #1063 (Deck), #1064, #1065 and #1066 (Linux, Windows
and macOS Piers).


1. `shared`: protocol, registry, fan-out policy, with tests that pin the
   operator's stream unchanged when a share is slow or absent.
2. Deck (`shared/deck-core`, then the macOS and Windows Decks' UI wiring).
3. One Pier at a time: Linux, then Windows, then macOS.
4. Lab: a loopback broker double that pairs (ADR 0036), receives an offer,
   attaches, records the share and checks it bit for bit against the
   operator's Deck capture.

## Consequences

- No new encoder load, so the number of watchers is the broker's bound, not
  the Pier's.
- A watcher sees the operator's quality, including its drops; there is no
  per-watcher adaptation in Arcen. A broker that needs one does it itself.
- Without a paired broker there is no sharing, and the button never appears.
- ADR 0031 is superseded. Its invitation, passcode, `shared/deck-ffi` and app
  decisions are withdrawn.
