<!-- SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception -->
<!-- Copyright (C) 2026 TUTTIFRUTTI AS -->
# ADR 0031: Arcen Viewer — a monitor for the client

**Status:** Superseded 2026-12-19 by
[ADR 0037](0037-share-a-display-through-a-paired-broker.md). Arcen ships no
Viewer apps (#608 closed as not planned). Only the fan-out idea survives, as
a Deck's display share through a paired broker. Was: Accepted 2026-12-08 (proposed the same day). Amended
2026-12-08: §7, the Deck's *Collaborate* menu; §3, one reusable invitation
per collaboration with a separate passcode (decisions 7 and 9 as amended).
Decided at acceptance:

1. A Viewer mirrors first; a display of its own follows.
2. The Deck user invites, confirms and revokes. A desk-side invitation
   comes later.
3. Viewers are the Deck user's decision. A Pier needs no opt-in. Its
   administrator may block Viewers, and the Deck then says so in words,
   never by hiding the feature.
4. There is no fixed number of Viewers. A mirroring Viewer receives the
   operator's encoded stream as it is sent (fan-out, no extra encode).
   Only a Viewer that needs its own encode uses encoder capacity, and the
   Pier refuses it with a reason when there is none. Bandwidth per Viewer
   is the bound.
5. A Viewer receives the session's audio.
6. A Viewer is a monitor for the client. It shows exactly what the
   operator sees: the same codec, bit depth and transfer. The exceptions
   are a separate display the Deck user asks for, and a remote Viewer
   that cannot carry the mirrored stream; that one gets its own adaptive
   HEVC encode, ten-bit when the operator's stream is ten-bit and the
   Viewer's decoder probe passes.
7. *(Amended.)* One invitation per collaboration, reusable by everyone
   it is sent to. An unused invitation expires after one hour. Once a
   Viewer has been accepted, the invitation stays valid until the
   operator stops collaborating or the Deck's session ends. An accepted
   Viewer may rejoin while the invitation is valid. Within 60 seconds of
   going to the background it rejoins without a new prompt.
8. iPadOS/iOS first, then Android and Android TV.
9. *(Amended.)* No cloud and no hosted service. A link or QR code
   carries the Pier's addresses, its certificate pin and a high-entropy
   invitation secret, and is resolved locally. A separate six-digit
   passcode goes with it. Remote joining through a separate, self-hosted
   relay component is a later feature. Nothing here may require a
   cloud service.
10. Distribution through the App Store with TestFlight, Google Play and
    F-Droid.
11. A new shared crate, `shared/deck-ffi`, and an Apple-platform video
    library shared by the macOS Deck and the iOS Viewer.
12. Minimum iPadOS/iOS 17 and Android 11 (API 30).
13. The name is "Arcen Viewer" (`arcen-viewer`).
14. Validation is automated and needs nobody watching a screen:
    - a headless Viewer command line that joins lab Piers, checks the
      stream and measures it;
    - iOS Simulator tests;
    - Android and Android TV emulators in CI;
    - TestFlight builds for acceptance on one iPad.

Nothing is implemented yet. Builds on
[ADR 0013](0013-one-ordered-stream-keyframe-recovery.md),
[ADR 0014](0014-quic-lanes-and-capture-contracts.md),
[ADR 0024](0024-windows-deck.md),
[ADR 0025](0025-arcen-joins-the-users-session.md),
[ADR 0026](0026-one-timeline-for-every-monitor.md) and
[ADR 0028](0028-canvas-damage-first-software-pipeline.md).

> Touches the trust boundary (a second party receives a session's pixels
> and sound), the admission gate every Pier shares, the wire, and store
> distribution of two new apps. Shared/Architecture and Release/Security
> review each implementation phase.

## Context

A Deck is a whole client. It signs in as an account, holds the Pier's one
session slot, and drives the desktop with keyboard, pointer, pen and USB
devices. Some people need much less, on devices that are not computers:

- a client reviewing work on a tablet, away from the studio, while someone
  else drives the session;
- a projector or TV in a review room showing a workstation's display;
- the session's own user adding a tablet as one more screen.

All three want *a monitor*: the pictures and the sound, no input and no
sign-in. None of them should cost the operator their session, their
layout, their desk privacy or their stream's quality.

### What Arcen has today

- **One Deck per Pier.** Admission is capacity-one
  (`SessionAdmissionRuntime`, `shared/session/src/session_admission.rs:708`);
  a second sign-in is refused (ADR 0025 §6, "Two Decks"). Nothing else
  receives a session's video.
- **Per-monitor streams.** A Deck that matches its layout gets one capture,
  one encoder and one stream per monitor on one timeline (ADR 0025 §6,
  ADR 0026), at most four (`MAX_MULTI_MONITOR_COUNT`,
  `shared/media/src/multi_monitor.rs:17`).
- **Ten bits means 4:4:4.** Every ten-bit plan, Grading and HDR, is HEVC
  Main 4:4:4 10. A client without 4:4:4 decoding is served the eight-bit
  Standard plan (`resolve_video_plan`,
  `shared/media/src/session_plan.rs:274`, the `chroma_444` check at
  line 334, `ResolvedVideoPlan::hdr` at line 251). `supports_main12` is on
  the wire (`shared/protocol/src/messages.rs:2898`), but no plan serves
  twelve bits.
- **Capabilities are probed, not assumed.** A Deck advertises ten-bit only
  after a real decode session succeeds (`supports_main10`,
  `shared/protocol/src/messages.rs:2895`). `shared/media/src/hevc_sps.rs`
  reads what a stream really is from its sequence parameter set.
- **Trust.** A Pier's certificate is pinned by the SHA-256 of the
  certificate or of its SPKI (`TlsPin`, `shared/transport/src/tls.rs:327`).
  A Deck pins on first use and fails hard on a change
  (`shared/deck-core/src/trusted_pins.rs`).
- **Single-use grants.** The shared identity crate already has the shapes
  this needs:
  - a grant bound to one live attachment, taken by its first use and
    refused once the attachment ends (`AttachmentGrants`,
    `shared/identity/src/local_proof.rs:242`);
  - a replay-protected one-time nonce (`GrantReplayConsumer`,
    `shared/identity/src/lib.rs:748`);
  - a holder-bound resume grant (`DirectResumeGrantClaims`,
    `shared/identity/src/direct_resume.rs:235`).

  ADR 0025 §3's greeter token is the same idea: a record keyed by the
  token's SHA-256, removed before it is believed.
- **Rate and capacity.** Bitrate control is shared and runs per stream
  (`RateController`, `shared/media/src/rate_control.rs:370`). Encoder
  admission measures what a host's encoders keep up with and states each
  step down (`shared/media/src/encoder_admission.rs`). The client reports
  its network scope (`NetworkScopeMsg`,
  `shared/protocol/src/messages.rs:4339`).
- **The portable Deck.** `shared/deck-core` owns the session engine, the
  canvas interpreter, refinement and audio, and the seams a platform
  fills: `DeckServices` (`services.rs:38`), `VideoDecoderBackend`
  (`decode.rs:315`) and `VideoPresenterSink` (`present.rs:379`). The macOS
  Deck's VideoToolbox decoder and Metal presenter are Rust (objc2), in
  `clients/macos/src/pipeline/video_decoder.rs` and
  `clients/macos/src/ui/video_metal_layer.rs`.

### What the devices can do

Researched 2026-12-08. The sources are in the design report.

- **iPadOS/iOS:**
  - Hardware HEVC Main and Main10 decode exists since the A9.
  - Apple publishes nothing about hardware decode of HEVC 4:4:4, 4:2:2 or
    twelve-bit on iPhone or iPad. A decode session that requires
    hardware fails when the hardware cannot decode the format, so a probe
    is the only truth.
  - EDR through `CAMetalLayer` needs iPadOS 16 or later.
  - In the background the GPU is unavailable and the decoder may be
    invalidated.
  - A connection to a LAN address needs the local-network permission.
- **Android / Android TV:**
  - The API has HEVC Main10 (API 21) and its HDR10 and HDR10+ variants
    (API 29).
  - It has no Main12, no 4:2:2 and no ten-bit 4:4:4 HEVC profile.
  - The CDD requires H.265 decoding on handhelds, and Main10 Level 5 on
    UHD TVs with a hardware HEVC decoder.
  - `KEY_LOW_LATENCY` (API 30) and vendor keys reduce decoder buffering.
- **Encoders:** NVENC encodes HEVC at up to ten bits. No Pier encoder
  produces twelve bits.

So a Viewer can show an operator's ten-bit 4:2:0 or eight-bit stream on
every target. It can show an operator's ten-bit 4:4:4 stream only where a
probe proves the decoder. Twelve bits is reachable nowhere today.

## Decision

### 1. A Viewer is a monitor attached to the operator's session

An **Arcen Viewer** receives what a session's operator sees and hears. It
joins a session a Deck already holds, by invitation from that Deck's user.
It never signs in and never holds the Pier's session slot. It never
starts, unlocks, locks or switches a session, and it sends no input. The
*operator* is the Deck user whose attachment invited it.

| Kind | What the Viewer shows | Encode | Phase |
| --- | --- | --- | --- |
| **Mirror** | One display exactly as the operator's Deck receives it: the same access units, canvas operations, refinement, pointer records and audio | None: the Pier sends the operator's stream to the Viewer as well (fan-out) | First |
| **Mirror, own encode** | The same display, re-encoded for a Viewer that cannot carry or cannot decode the operator's stream | One encode of the same capture | First |
| **Own display** | A display the Pier adds to the session, placed by the Deck user in their layout | One capture and one encode | Later |

**Fan-out is the default.** The Viewer's engine is the `shared/deck-core`
receive path, so whatever the operator's Deck decodes in shared code the
Viewer decodes the same way: video, canvas, refinement, pointer and audio.
Only the hardware decoder differs. Fan-out works as follows:

- **Joining.** A Viewer starts at a join point: the next key frame for
  video and a full refresh from the Pier's canvas mirror for canvas. If
  none is due soon, the Pier asks the operator's encoder for one key
  frame. Joins are coalesced, and at most one such key frame is forced
  per display every two seconds.
- **Never in the operator's way.** Each Viewer has its own QUIC
  connection and its own bounded send queue. A full queue drops that
  Viewer's frames up to the next join point. It never holds back the
  operator's encoder or send path. Viewer key-frame requests follow the
  same coalescing and limit. The operator's `RateController` reads only
  the operator's own path.
- **Sound.** The session's audio frames go to every Viewer as they go to
  the operator, on the Viewer's audio priority stream. The Viewer mutes
  locally.

**Own encode.** A mirroring Viewer gets its own encode of the same capture
when the Pier measures that the Viewer's path cannot carry the operator's
stream (its queue keeps overflowing, or its rate stays below the
operator's), or when its decoder probe rejects the operator's contract.
The encode is HEVC with its own `RateController`, at the operator's bit
depth and transfer where the Viewer's probe passes (§4). It uses encoder
capacity and is admitted only while capacity allows (§5). A Viewer that
cannot get one is told why and stays on fan-out at join points, or
leaves.

**Own display** reuses Match My Layout. The Viewer's display facts join
the Deck's own layout request as one more monitor, within the
four-monitor bound. The Pier serves it with the provider it already uses
for a Deck monitor: a spare head on a Linux console, `IddCx` on Windows,
`CGVirtualDisplay` on macOS. Otherwise it refuses with a typed reason. The
display goes when the Viewer goes, under the display-lease rules
(`shared/outputs/src/display_lease.rs`), and the windows on it move back.

### 2. Authority: the operator decides; an administrator may block

- **Who may invite.** Only the operator, while attached and unlocked. A
  Pier needs no configuration to allow Viewers.
- **An administrator may block Viewers** (`viewer.blocked = true` in the
  Pier's configuration). The Pier says so in its server hello. The Deck
  shows "Viewers are disabled by this Pier's administrator" where the
  invitation would be. It never hides the feature without a reason. A
  Pier without `viewer_v1` says nothing, and the Deck shows "This Pier
  does not support Viewers".
- **What joining grants.** The pictures and the sound of the named
  display, for as long as the inviting attachment lasts. Nothing else:
  no keyboard, pointer, pen, touch, USB, clipboard, microphone or file
  transfer. The role is fixed at admission, and the Pier ignores any such
  message on a Viewer connection.
- **Consent is live.** An invitation and its passcode admit nobody by
  themselves. For every join, the Pier asks the operator's Deck, which
  shows the Viewer's chosen name, its device kind and the display. The
  operator presses Accept or Decline. A small check code derived from
  the Viewer's TLS session appears on both screens, for anyone who wants
  to compare. No answer within 60 seconds counts as Decline (§3 states
  what a Decline does to the passcode).
- **Always visible.** While any Viewer watches, the Deck shows who and
  which display, with *Remove* beside each. The Pier records
  `viewer_joined`, `viewer_left` and `viewer_refused` events
  (`shared/telemetry`).
- **Revocation.** A Viewer's attachment ends at once, before anything else
  changes on the desktop, when:
  - the operator removes it or stops collaborating;
  - the inviting attachment ends or loses its connection (the session will
    lock, ADR 0025 §4, and a Viewer never sees a session nobody is
    driving);
  - the session locks, changes account or signs out;
  - its display goes away;
  - the administrator blocks Viewers;
  - the Pier restarts.
- **The user's session is untouched.** A Viewer is not a Deck, so ADR 0025
  holds as written: one session per account, entered from the desk, a
  Deck or another product. Desk privacy is unchanged: it hides the desk
  from the session, and a Viewer sees only what the operator chose to
  show.

A desk-side invitation, for a session used at the desk with no Deck
attached (the review room), needs a consent prompt inside the session from
each Pier's own agent. It is a later phase.

### 3. Pairing: one invitation per collaboration, and a passcode

Inviting is meant to be simple. The operator makes **one invitation per
collaboration** and sends it to everyone who should watch. It has two
parts:

- **The invitation link**, also shown as a QR code. It is local and
  carries everything a Viewer needs to reach and trust the Pier, with no
  service in between:

  ```text
  arcen-view:v1?e=<endpoint>[,<endpoint>…]&p=<SPKI SHA-256, base64url>&s=<invitation secret, base64url>&n=<Pier name>
  ```

- **The passcode**, six digits, which the Viewer types on joining. It is
  never in the link or the QR code.

*Copy invitation* puts the link and the passcode in one message. Each
can also be copied on its own, and sending them by different channels is
safer if a message is forwarded or lands with the wrong person.

**Lifetime.**

- The Deck asks the Pier for an invitation (`viewer_invite_request`)
  when the operator presses *Invite* (§7).
- The Pier draws a 32-byte secret and a six-digit passcode. It keeps a
  record keyed by the secret's SHA-256, never the secret itself. The
  record holds:
  - the inviting attachment;
  - the native session identity (`NativeSessionIdentity`,
    `shared/session/src/session_handover/mod.rs:193`);
  - the shared display;
  - the passcode, kept as a salted hash;
  - the attempt counter.

  The record lives in memory, so a Pier restart voids it.
- **Unused, it expires after one hour.** Once the operator has accepted
  any Viewer, it has no time limit.
- **It stays valid until the operator presses *Stop collaborating*,** or
  the Deck's attachment ends, locks or changes account. Stopping ends
  every Viewer and voids the invitation. Pressing *Invite* again while
  collaborating shows the same invitation. A new one exists only after a
  stop.

**Joining.**

1. The Viewer connects only to the link's endpoints and accepts only the
   link's pin. There is no first-use prompt and no fingerprint dialog.
2. It presents the invitation secret, the passcode, the name chosen for
   the device, and its capabilities and display facts.
3. The Pier checks the secret, then the passcode, then the
   administrator's block, then that the inviting attachment is live and
   unlocked on the same native session. It then asks the operator (§2).
4. On Accept the Viewer is admitted (§5). The Viewer also gets a rejoin
   grant, bound to its own holder nonce on the pattern of
   `DirectResumeGrantClaims` and valid only while the invitation is
   valid. With it the Viewer rejoins without the passcode:
   - silently within 60 seconds of a drop or of going to the background;
   - after that, with a new Accept from the operator.

**The passcode rules.**

- **A wrong secret never reaches the invitation.** Without a valid
  secret a request is just a failed sign-in. It counts against the
  pre-sign-in bounds (`PREAUTH_CAPACITY`, `PREAUTH_PER_SOURCE`) and the
  sign-in throttle (`shared/session/src/auth_throttle.rs`).
- **Five wrong passcodes retire the passcode.** The count covers all
  sources together, for one valid secret. The invitation link stays
  valid. The Deck says "Passcode retired after repeated wrong attempts"
  and shows a new passcode for the operator to send. Wrong passcodes
  never reach the operator as prompts.
- **Anything but Accept retires the passcode.** That covers Decline and
  no answer within 60 seconds. The declined device is refused, and the
  Deck shows the new passcode beside the invitation. A declined party
  therefore cannot try again with the passcode it holds, whatever name it
  gives its device. Viewers already watching are not affected, and nor
  are accepted Viewers rejoining with their grant.
- **One request at a time per invitation waits for an answer.** A
  further request is told to try again shortly.

The passcode is a second factor, not the only one. The secret is 256
bits and the passcode is checked only after it. A guesser who holds a
leaked link gets five tries at one in a million per passcode, and even a
right guess only puts a named request in front of the operator.

**Reach.** A Viewer reaches the Pier the way a Deck does: on the LAN, or
over a routed path or VPN the site already has. Every Viewer uses the
Pier's one QUIC port (UDP 18444), as its own connection. Some
collaboration products open one UDP port per collaborator (a range to
open in every firewall); Arcen deliberately does not, so collaboration
needs no firewall change. Joining from outside the site's network, through a
self-hosted relay, is a later feature of that component. It must keep the
end-to-end pin and the invitation's factors, and must not add a cloud
dependency to the direct path.

The OS-free half is shared (`shared/identity`, `shared/session`,
`shared/protocol`): invitation records, passcode rules, the link format,
the rejoin grant, the check code and the revocation rules. Each Pier only
routes the Viewer's connection to the session it joins.

**Threats.**

| Threat | Answer |
| --- | --- |
| The invitation message is forwarded, or lands with the wrong person | The message carries both factors, so the live Accept is the barrier. The operator sees an unexpected device name and declines, which retires the passcode. *Stop collaborating* voids everything. Sending the link and the passcode separately keeps one forwarded message from being enough |
| Only the link leaks (a QR code photographed, a link pasted in a channel) | Without the passcode it admits nothing. Five wrong passcodes retire the passcode, never the operator's attention |
| Shoulder surfing of the Deck's screen (link, QR code and passcode) | It gives the same as a forwarded message, and the same live Accept applies. The Deck shows the passcode only in the *Invite* view, not in the Viewer list |
| An attacker on the LAN | The pin travels in the link, so a rogue device posing as the Pier is never trusted. Discovery and addresses never carry trust. TLS 1.3 hides the secret, the passcode and the stream. Wrong secrets are throttled before any invitation is touched |
| A declined party retries | Its passcode is retired at the Decline, so it needs a new code from the operator |
| Guessing secrets | Secrets are 256 bits, and requests are bounded and throttled as above |
| Replay of a captured exchange | TLS 1.3 protects the exchange. The rejoin grant is bound to the Viewer's holder nonce and to the invitation's validity |
| A Viewer tries to act on the desktop | The role is fixed at admission, and the Pier has no input, clipboard or USB path for it |
| A Viewer outlives the operator's intent | It ends as §2 describes, and with *Stop collaborating*. Nothing survives the inviting attachment |

**Alternatives kept for later.**

- **A code shown on the Viewer, typed on the Deck, bound by SPAKE2**
  (RFC 9382) over the TLS session, for a TV without a camera.
- **LAN discovery by mDNS/DNS-SD** (`_arcen._udp`), which only lists
  Piers and never carries trust.
- **A remembered Viewer** with its own key, for a fixed projector.

**Rejected:**

- **A single-use secret per Viewer.** It is safer per link, but the
  operator would have to make and send a link for every person. The
  passcode, the live Accept and the passcode rules above give the
  reusable invitation enough protection.
- **A Viewer signing in with an account's password.** It would hold the
  session slot and take the session over (ADR 0025 §13). That would be a
  mobile Deck.

### 4. The codec contract: exactly the operator's stream, unless it cannot be

| Case | Served |
| --- | --- |
| Mirror, the Viewer can decode the operator's contract and carry its rate | The operator's stream itself: same codec, bit depth, chroma, transfer, primaries, range and refinement |
| Mirror, the Viewer cannot decode the operator's contract (for example ten-bit 4:4:4 on Android) | Own encode at the nearest contract it decodes: **Grading 4:2:0** (HEVC Main10 4:2:0, the same transfer, primaries and range) for a ten-bit source, HEVC Main for an eight-bit one; the plan names the degradation (`client_lacks_chroma444`) |
| Mirror, the Viewer's path cannot carry the operator's rate | Own encode, HEVC with its own `RateController`; ten-bit if the operator's stream is ten-bit and the Viewer's probe passes, otherwise eight-bit; the plan says which |
| An HDR source on a Viewer without an HDR panel (no EDR headroom on iPadOS; no HDR10 in `Display.isHdr` on Android) | Fan-out still sends PQ, and the Viewer tone-maps for display and says so; or, on request, an own encode converted to SDR on the Pier (`shared/media/src/video/convert.rs`) |
| Own display | Resolved like a Deck monitor, from the Viewer's capabilities |
| No HEVC at all | H.264, eight-bit, own encode |

- **Never more than the source.** A Viewer's plan never claims more than
  the operator's stream has. Ten-bit pictures of an eight-bit desktop are
  not ten-bit content.
- **Twelve bits is not offered.** No Pier encoder produces it, and no
  target publishes twelve-bit HEVC decode. A Viewer sends
  `supports_main12 = false`. Changing that needs an amendment, not a flag.
- **Grading 4:2:0 is a new contract.** It is added to
  `shared/media/src/session_plan.rs` with its own tier name and its own
  tests. It is not a relabelled fast path, and the eight-bit fast path is
  not widened (AGENTS.md, Streaming pipeline boundary).
- **Advertising.** A Viewer sends the existing capability record
  (`ClientVideoCapabilitiesMsg`) from real decode probes, and a display
  record: size, refresh, EDR headroom or HDR types, and gamut
  (`DisplayColorMsg`).
  - On iPadOS the probe is a hardware-required decode session for each
    profile, with real parameter sets.
  - On Android it is the codec list's profile levels, confirmed by a
    decode.

  The Pier compares the record with the operator's served pipeline
  (`ServedPipelineMsg`) and chooses fan-out or an own encode.

### 5. Capacity: no fixed count; bandwidth is the bound

- **Fan-out costs no encoder.** There is no limit on the number of
  mirroring Viewers. Each one costs the Pier's uplink the operator's
  bitrate. The pre-sign-in bounds still apply to joins.
- **The operator's stream is protected.** If the operator's
  `RateController` cuts while Viewers share the Pier's uplink, the Pier
  sheds Viewer traffic first: the newest Viewer is paused to join points,
  then dropped, each with a stated reason. The operator's stream is never
  stepped down for a Viewer.
- **Own encodes use measured capacity.** A Viewer that needs its own
  encode (§1, §4) is admitted by the shared measured encoder admission,
  with the operator's displays at a higher priority. It is stepped down
  (frame rate, then size) or refused with `viewer_encoder_capacity`, and
  the Deck and the Viewer both show the reason. Past a hardware
  encode-session ceiling, the shared software encoder (OpenH264, eight-bit
  H.264) may serve it, and the plan says so.

### 6. Where the code goes

| Part | Goes in |
| --- | --- |
| `viewer_v1`: invitation, Viewer hello, consent, roster, removal, rejoin, the administrator's block | `shared/protocol` |
| Invitation records, passcode rules and attempt counter, rejoin grant, check code, link format | `shared/identity` |
| Viewer attachments: consent state, revocation ordering against lock and hand-back, shedding order | `shared/session` |
| Fan-out policy: join points, key-frame coalescing, bounded per-Viewer queues, the own-encode decision | `shared/media` |
| Grading 4:2:0, resolving a Viewer against the operator's served pipeline | `shared/media` |
| Own-display placement in the Deck's layout | `shared/outputs`, `shared/deck-core` |
| The Viewer engine (connect, pin, join, receive video, canvas, refinement, pointer and audio, rejoin) | `shared/deck-core`, as a receive-only profile |
| Swift and Kotlin bindings (UniFFI), with no logic in them | `shared/deck-ffi` (new) |
| VideoToolbox decoding and Metal/EDR presentation, shared by the macOS Deck and the iOS Viewer | an Apple-platform library under `clients/`, each use recorded in `scripts/ci/platform-differences.toml` |
| `AMediaCodec` into a `Surface`, audio output, the app shells, QR camera, lifecycle and permissions | `clients/ios`, `clients/android` |
| Headless Viewer for automated validation (joins, checks each stream's parameter sets with `hevc_sps`, measures latency, loss, audio and join time; decodes where the host has a decoder) | `clients/viewer-cli`, judged by shared `smoke_contract` rules |
| Route a Viewer to its session; fan-out; the own encode | each `hosts/*` |

### 7. Deck user interface: *Collaborate*

*Amended 2026-12-08.* Both Decks get a top-level **Collaborate** menu: in
the macOS menu bar, and in the Windows Deck's menu bar and fullscreen
connection bar. Both render the same shared command model
(`shared/deck-core/src/screens/menu.rs`, `MenuCommand`). Its screens are
shared `deck-core` screens, and the flow is kept short:

1. **Enable collaboration.**
   - When the Pier's administrator has blocked Viewers, the entry stays
     visible but cannot be used, and the menu says "Viewers are disabled
     by this Pier's administrator".
   - A Pier without `viewer_v1` shows "This Pier does not support
     Viewers".
   - The feature is never hidden without a reason.
2. **Choose the screen to share** from the displays the Pier serves to
   this Deck, by the names and arrangement the Deck shows.
3. **Invite.** The menu shows the invitation (§3):
   - the link, with its QR code and a Copy button;
   - the passcode, with a Copy button;
   - **Copy invitation**, which puts the link and the passcode in one
     message, for any channel the operator likes: chat, mail or a
     message.

   Pressing Invite again while collaborating shows the same invitation.
4. **Viewers.** A live list shows each Viewer's name, device kind and
   display:
   - join requests with **Accept** and **Decline**;
   - **Remove** beside each Viewer;
   - when a passcode has been retired, the new passcode and the reason.
5. **Stop collaborating.** It ends every Viewer and voids the invitation.

The channel the operator uses is not trusted. An invitation is safe in
transit only because of four properties, never because of how it
travels:

- **Pin-bound.** The Viewer accepts only this Pier's certificate.
- **Two factors.** The link holds a 256-bit secret, and the passcode
  travels with it or separately.
- **Limited.** Five wrong passcodes, a Decline or an unanswered request
  retires the passcode; an unused invitation expires after an hour; and
  *Stop collaborating* voids everything.
- **Approved live.** Every join waits for Accept, and the request shows
  the joining device's name.

Drawing the QR code needs a QR encoder in shared code. That is a new
dependency, reviewed like any other (`deny.toml`,
`legal/THIRD_PARTY_NOTICES.md`).

## Consequences

- Every Pier gains a second kind of attachment. The capacity-one gate for
  Decks is unchanged. Viewers depend on the attachment that invited them
  and have no count limit of their own.
- Mirroring costs no encoder. The engineering risk moves to the fan-out:
  join points, forced key frames and send queues must never touch the
  operator's latency. Each Pier proves that with frame-time telemetry
  before it ships Viewers.
- A new contract, Grading 4:2:0, exists for every client.
- The Viewer receives the session's audio, so a review needs no second
  call for sound.
- Nothing in the design needs a cloud service. Remote joining outside a
  site's own network waits for the self-hosted relay.
- Two app stores enter the release process. `LICENSE-EXCEPTION.md`
  already permits conveying the work through the App Store and similar
  stores (§1, §2), and the copyright holder does not depend on it (§5).
  The F-Droid build carries no proprietary libraries (no QR scanner from
  a proprietary SDK). Each new third-party dependency needs
  Release/Security review and a notice in `legal/THIRD_PARTY_NOTICES.md`.
  Apple's guideline 4.2.7 restricts only remote-desktop apps that mirror
  *specific software*. A Viewer mirrors a host display.
- New rows in `scripts/ci/platform-differences.toml` for each difference
  between the Viewers and the Decks, and consumer records in each shared
  crate the Viewers use.
- A TV needs the code-and-SPAKE2 pairing and LAN discovery before it is
  usable without a camera.

## Validation

Validation is automated and needs nobody watching a screen. One iPad is
used for acceptance.

- **Shared tests (any OS):**
  - the invitation record:
    - the one-hour deadline while unused, and no deadline once a Viewer
      has been accepted;
    - void after *Stop collaborating*, detach, lock, account change or an
      administrator's block;
    - the same invitation shown on a second *Invite*;
  - the passcode rules:
    - a wrong secret never touches the counter;
    - the fifth wrong passcode retires it;
    - Decline or timeout retires it;
    - a retired passcode is refused;
    - one pending request at a time;
  - the link parser, and the rejoin grant within and beyond 60 seconds;
  - the consent timeout and the revocation ordering;
  - the fan-out policy: join-point coalescing, the forced key-frame limit,
    queue overflow dropping to a join point, and shedding order;
  - the resolver rows of §4, including "never more than the source" and
    "twelve bits never".
- **Headless Viewer (`clients/viewer-cli`) against lab Piers:**
  - a run joins with an invitation from a lab Deck in its smoke mode. A
    developer build's automatic consent exists only behind `dev-tools`
    and never in a release build;
  - it proves that the Viewer's stream equals the operator's (parameter
    sets, timestamps, audio);
  - it proves that the operator's frame times do not change with one and
    with several Viewers;
  - it proves that a throttled Viewer link moves to its own encode or is
    refused with its reason;
  - it proves that Viewers end before the session locks when the Deck
    leaves.
- **iOS:** Simulator tests for the app logic (link handling, consent and
  revocation states, lifecycle and rejoin). The Simulator does not prove
  hardware decoding.
- **Android and Android TV:** emulator tests in CI for the same logic.
- **Real devices:** decode probes, recorded in the design report's device
  table. TestFlight builds go to the one iPad for acceptance only.
