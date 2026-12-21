# Arcen Wire Protocol — Contract & Changelog

`arcen-protocol` is the **single source of truth** for the Arcen wire.
It supersedes the legacy Python `common/messages.py`. Every peer — the macOS
client and the native Linux/Windows hosts — depends on this crate so the wire
stays byte-identical across all three.

**Ownership:** the macOS-client/protocol session owns this crate. All wire and
crate-API changes route through that session. Host sessions request changes; the
owner implements, versions, updates this file, and announces the diff.

---

## Versioning

- **`wire::PROTOCOL_VERSION: u16`** — the on-wire handshake version. Bump **only**
  on a breaking binary/JSON change. Adding an *optional* field (with
  `#[serde(default)]`) is backward-compatible and does **not** bump it.
- **`input_protocol_version`** (in the hellos) — input-capability sub-version,
  independent of `PROTOCOL_VERSION`.
- **`audio_output.protocol_version`** (in the hellos) — audio-output
  capability/configuration sub-version, independently fixed at v1.
- **Crate semver** — signals Rust API intent to workspace consumers. Before
  `arcen-protocol` reaches 1.0 we may harden Rust-only constructors, field
  visibility, and `#[non_exhaustive]` coverage without changing the wire or
  bumping `PROTOCOL_VERSION`; those are crate-API breaks, not wire breaks.

Current: `PROTOCOL_VERSION = 5`, `input_protocol_version = 5`, crate `0.1.0`.
Version 5 moved the session onto isolated QUIC lanes (one stream per role,
`arcen_protocol::lanes`, ADR 0014); the messages below are unchanged, only
their envelope (`SessionRecord` on the control, input/cursor and bulk lanes;
the length-prefixed media frame on the video, audio-output and microphone
lanes) and the lane each travels on. A version-4 peer is refused with the
shared "update the Deck and the Pier to the same release" message. Older
"remains 3" notes below record the version at the time of each change.

Lane-era vocabulary (v5): `clipboard_transfer_failed` (control lane,
`{sequence, reason: bulk_lane_full | bulk_lane_unavailable}`) tells the
client a host-to-client clipboard transfer was abandoned; the client
discards what arrived of that sequence only (never a newer transfer: the
notice and the bulk lane are unordered) and treats a later offer for it as
stale. `key_reset_modifiers` with reason
`input_lane_recovery` (`RELEASE_ALL_HELD_INPUT_REASON`) asks a host to
release every held key, button, pen and region focus state; any other
reason keeps its key-only meaning.

The region-scoped input structs below are additive, dormant wire vocabulary.
Products do not advertise or send them yet, so neither active version constant
changes in this tranche. A later product-adapter delivery must add explicit
capability negotiation before enabling them.

---

## Transport framing

Control messages are UTF-8 JSON text frames (each has a `"type"` discriminator).
Media and negotiated clipboard chunks are binary: a fixed big-endian header
followed by the payload.

### Legacy single-monitor video header — 10 bytes, big-endian `!BBBBIH`
| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | 1 | `frame_type` | `FrameType` (`0x01` full … `0x04` H265, `0x05` AV1) |
| 1 | 1 | `codec` | `VideoCodec` (`0x00` JPEG … `0x04` AV1) |
| 2 | 1 | `chroma` | `ChromaSubsampling` (`0x00` 420, `0x01` 422, `0x02` 444) |
| 3 | 1 | `flags` | frame flags (e.g. keyframe) |
| 4 | 4 | `timestamp_ms` | `u32` |
| 8 | 2 | `monitor_id` | must be `0` |

### Region video v1 header — 26 bytes, big-endian `!BBBBIHQQ`
| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | 1 | `frame_type` | region-only full/H264/H265/AV1 = `0x06..=0x09` |
| 1 | 1 | `codec` | `VideoCodec` |
| 2 | 1 | `chroma` | `ChromaSubsampling` |
| 3 | 1 | `flags` | frame flags (e.g. keyframe) |
| 4 | 4 | `timestamp_ms` | `u32` |
| 8 | 2 | `monitor_id` | nonzero negotiated session monitor id |
| 10 | 8 | `topology_generation` | nonzero applied topology generation |
| 18 | 8 | `stream_epoch` | nonzero epoch for this monitor's current encoder stream |

Region sessions use only this v1 header. A legacy 10-byte video type with a
nonzero monitor id, a short region header, or a zero region generation/epoch is
malformed and rejected before queueing or decoding.

### Audio header — 8 bytes, big-endian `!BBHI`
| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | 1 | `frame_type` | always `FrameType::Audio` = `0x10` |
| 1 | 1 | `codec` | `AudioCodec` (`0x00` Opus, `0x01` PCM) |
| 2 | 2 | reserved | zero |
| 4 | 4 | `timestamp_ms` | `u32` |

### JPEG header — 9 bytes, big-endian `!BHHHH` (legacy compat)
`frame_type`, `x`, `y`, `w`, `h`. Size constant `JPEG_HEADER_SIZE = 9`.

Other constants: `PNG_MAGIC`, `PNG_MAX_BYTES = 64 MiB`, `CHUNK_BYTES = 1 MiB`.

### Clipboard v1 header — 20 bytes, big-endian

Clipboard frames are legal only when both peers negotiated exact
`clipboard_protocol_version = 1`. `PROTOCOL_VERSION` remains 3.

| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | 1 | `frame_type` | `FrameType::Clipboard = 0x20` |
| 1 | 1 | `kind` | `0x00` UTF-8 text, `0x01` PNG |
| 2 | 2 | reserved | must be zero |
| 4 | 8 | `sequence` | nonzero monotonic sender `u64` |
| 12 | 4 | `total_size` | `1..=20 MiB` |
| 16 | 4 | `offset` | next contiguous byte offset |
| 20 | N | payload | `1..=CHUNK_BYTES`; checked end ≤ total |

An accepted `ClipboardDataMsg` precedes its chunks. Receivers retain one
reassembly, accept contiguous metadata-matching chunks only, expire after five
seconds without progress, and replace/scrub an older partial item only for a
newer accepted sequence.

### Hard USB bridge v1 frames — little-endian, reliable stream only

These frames are legal only when both peers advertise `usb_hard_v1` and the
connection requested/accepted `TabletModeMsg::UsbTabletBridge` (wire token
`wacom_usb_bridge`, see "Tablet mode split" below). They are
normalized URBs, not USB/IP packets, and remain on Arcen's authenticated QUIC
session.

| Type | Value | Fixed bytes | Payload |
| --- | --- | --- | --- |
| `UsbBridgeUrbSubmit` | `0x40` | 33 | OUT data only |
| `UsbBridgeUrbCancel` | `0x41` | 13 | none |
| `UsbBridgeUrbComplete` | `0x42` | 20 | successful IN data only |

Every frame binds a nonzero attachment generation and URB ID. Submit also
carries endpoint, transfer kind (`control|interrupt`), setup-presence flag,
timeout (`1..=1000 ms`), declared length, and an eight-byte setup packet slot.
Completion carries a closed status enum and exact actual length. Metadata is
validated before payload dispatch; stale/zero IDs, unsupported types, nonzero
reserved bytes, mismatched lengths, oversized payloads, and data on failed
completions fail closed.

Control/cancel submissions route as `ReliabilityClass::Control`; completions
route as `InputLowLatency`, which remains `ReliableStream` and is never
datagram-eligible.

### Host cursor update v1 (`0x50`) — big-endian, input/cursor lane

Sent host → Deck only on the input/cursor lane, only to a Deck that declared
`AuthResponse.cursor_image_v1`, and only while `local` cursor authority is
active (`arcen_protocol::cursor`). One record is the whole current cursor
state, so a sender may keep only the newest one.

| Offset | Bytes | Field |
| --- | --- | --- |
| 0 | 1 | `0x50` |
| 1 | 1 | version `1` |
| 2 | 1 | flags: bit0 visible, bit1 image inline; other bits must be zero |
| 3 | 1 | fallback `CursorShapeKind` index (`default`=0 … `hidden`=17; unknown reads as `default`) |
| 4 | 8 | sequence, strictly increasing per attachment |
| 12 | 4 | host's output number, stable for the desktop (0: single output); not a session monitor id |
| 16 | 4 | output generation of the image's pixel space |
| 20 | 4 | image id (0 exactly when hidden) |
| 24 | 8 | width, height, hotspot x, hotspot y (`u16` each, stream pixels) |
| 32 | 4 | PNG length (0 unless inline) |
| 36 | n | straight-alpha RGBA PNG |

A visible image is 1–256 pixels per side with its hotspot inside it; an
inline PNG is at most 60 KiB, so a record never exceeds the input lane's
64 KiB frame. The image travels inline only when the receiver does not hold
its id: both ends run the same deterministic LRU (`arcen_input::cursor`),
touched once per record in lane order and reset when the input lane is
reopened. Malformed records are dropped and the current cursor kept. Routed
as `InputLowLatency` (reliable stream, never a datagram).

Sources (ADR 0014 Amendment 17): a Wayland desktop's cursor metadata, an
Xorg desktop's `XFixes` image, a Windows desktop's cursor bitmaps. The
fallback byte carries the host's own name for the cursor where it has one
(X cursor name, Windows `IDC_*`), `default` otherwise. A Pier whose session
runs in an agent (Windows, macOS) has the agent send every visible record
with its image inline; the broker's relay
(`arcen_protocol::cursor::CursorRecordRelay`) renumbers the records for the
lane and strips images the Deck holds, so the Deck sees exactly the contract
above. A host adds at most 30 new images per second; known images travel by
id. The macOS Pier sends no records (no public API reports the desktop's
cursor image).

---

## Control messages

Each JSON object carries a `type` string. See `messages.rs` for the authoritative
struct definitions and defaults; consts are `messages::{CLIENT_HELLO, …}`.

### Multi-monitor v1 foundation negotiation (protocol v3, additive)

Deck and the Linux/Windows Piers use this contract for negotiated region
sessions. Peers that do not negotiate `multi_monitor_v1` remain on the legacy
primary-only path.

- `AuthRequest.multi_monitor_v1` is an optional pre-auth host offer carrying
  `{max_monitors,supported_rotations,carriers}`. Missing offer means
  "unsupported": a client must keep authentication primary-only and must not
  send a Match My Layout v1 request that a legacy host would silently degrade.
- `AuthResponse.multi_monitor_v1` is optional and now carries an auth-time
  request wrapper `{requested_topology,carriers}` only after the preceding
  `AuthRequest.multi_monitor_v1` explicitly advertised support. The
  `requested_topology` contains the richer Match My Layout roster: bounded
  opaque `client_display_id` strings plus separate legacy `client_monitor_id`
  compatibility values, requested logical layout
  (`x`,`y`,`logical_width`,`logical_height`), requested stream size
  (`width_px`,`height_px`), rotation, physical size, and safe area policy.
  `carriers` is the client's ordered, non-empty supported carrier list. Auth
  construction rejects requests whose carrier list has no intersection with the
  advertised host offer, so the host can choose `selected_carrier` before
  display apply / `ServerHello`. The existing `monitors[]` roster remains the
  legacy primary-only fallback and is still what old peers understand.
- `ClientHelloMsg.device_capabilities["multi_monitor_v1"]` may carry additive
  client capability and diagnostic echo data:
  `{max_monitors,supported_rotations,carriers,requested_topology}`.
  When `requested_topology` is present, the legacy `client_hello.screen_width`
  and `screen_height` must still echo that topology's primary monitor
  `width_px/height_px`, matching `AuthResponse`. This sidecar is not the
  carrier-selection authority; auth-time `{requested_topology,carriers}` is.
- `ServerHelloMsg.device_capabilities["multi_monitor_v1"]` may carry additive
  host capability and applied-topology metadata:
  `{max_monitors,supported_rotations,fixed_topology,topology_backend,carriers,applied_topology}`.
  `applied_topology` holds `{topology_generation,desktop_x,desktop_y,
  desktop_width_px,desktop_height_px,translation_x,translation_y,
  selected_carrier}`. Every `applied_topology.desktop_*`,
  `applied_topology.translation_*`, and mirrored applied-monitor
  `x/y/width_px/height_px` value is in one coherent host-pixel desktop space;
  none of them are derived by mixing the requested logical origin with a
  physical extent.
- `ServerHelloMsg.monitors` keeps its pre-existing legacy JSON schema exactly.
  The richer applied multi-monitor roster stays only in
  `device_capabilities["multi_monitor_v1"].applied_topology.monitors`, whose
  entries are
  `{client_display_id,session_monitor_id,x,y,width_px,height_px,refresh_hz,
  rotation,is_primary,media_plan}` objects, where `media_plan` carries
  `{stream_epoch,encoder_backend,encoder_class,codec,chroma,width_px,height_px,fps,
  bitrate_kbps,cursor_mode,degraded}`. `session_monitor_id` must be in
  `1..=65535`; `0` is reserved for legacy single-monitor framing only.
  `stream_epoch` is nonzero and fences that monitor's decoder state across
  pipeline replacement. `bitrate_kbps` is the host-authoritative per-region
  bitrate budget and must be nonzero; hosts derive it from the single shared
  `arcen-media` `BitrateBudgetKbps` policy and Deck revalidates it through
  that value object's `100..=500_000` kbps band. The wire field's type and
  nonzero invariant are unchanged. Every entry is authoritative independently:
  clients
  must not infer a monitor's codec, chroma, backend, dimensions, or fps from
  the primary/first entry or from the legacy global hello fields. A
  multi-monitor applied entry without `stream_epoch` is rejected.
- `RotationMsg` tokens are `degrees0|degrees90|degrees180|degrees270`;
  `SafeAreaPolicyMsg` is `standard_fullscreen|full_frame`;
  `TopologyBackendKindMsg` is `dedicated_xorg|physical_outputs|virtual_outputs`;
  `MultiMonitorCarrierMsg` is
  `muxed_reliable_stream|per_monitor_reliable_stream`.
- `applied_topology.topology_generation` is nonzero when present. Every region
  video frame repeats that generation plus its roster entry's `stream_epoch`
  in the 26-byte region header. `monitor_id=0` remains exclusive to the legacy
  10-byte single-monitor header.
- Old peers stay primary-only. Missing `AuthRequest.multi_monitor_v1` or
  `device_capabilities["multi_monitor_v1"]` means "unsupported", not "degrade
  silently". A new Deck must therefore omit `AuthResponse.multi_monitor_v1`
  entirely when talking to a legacy host. Unknown additive fields are ignored
  per current JSON compatibility policy.
- Session-global audio remains unchanged; there is no monitor identity in audio
  headers or audio control messages.
- Match My Layout sessions use region-scoped pointer/pen wire vocabulary.
  Legacy single-monitor sessions retain the desktop-coordinate messages.

### Input revision 5: scroll, buttons and gesture routes

Both hellos must report **exactly** `input_protocol_version = 5`. Missing,
older or newer revisions fail setup before input is accepted. Update both
ends together. The lower version numbers below identify when individual
features first appeared, not which builds can connect today.

Scroll direction is positive up and right in viewport coordinates. The
Deck converts a rightward/downward content translation to `(-x, +y)` once;
raw wheel messages already use the wheel convention. Decode the **declared**
unit, not the size of the delta:

| `unit` | Single-display `dx`, `dy` | Region `delta_x`, `delta_y` |
| --- | --- | --- |
| `line` (default) | Notches | 120 units per notch |
| `wheel` | 120 units per notch | 120 units per notch |
| `pixel` | Logical content pixels | 120 units per pixel |

`point` is no longer a wire unit. `phase` defaults to `none`. `began`,
`changed`, `ended` and `cancelled` describe a continuous gesture. A
boundary may carry zero travel and must not add a synthetic step.
`precise_scroll_v1` alone does not establish pixel injection: a Deck sends
`pixel` only when precise scrolling and an accepted `input_capabilities.pixel_scroll`
route are both offered. `native` delivers pixels; `emulated` uses one wheel
unit per pixel, with the application deciding the final displacement.

For gestures, `gestures = available` and an accepted per-gesture route
are both required. `gesture_routes` names `magnify`, `rotate`, `smart_zoom`
and `swipe` independently. `native` and `emulated` are distinct; `refused`
and `unknown` do not authorize the gesture. `mouse_buttons` names `left`,
`middle`, `right`, `back` and `forward` (ids 1 through 5). A new press
needs `available`; an already-held button must still be released.
For pen input the typed `pen` and axis capabilities are authoritative,
not the coarse `supports_pen` hint.

### Region-scoped input v1 (introduced in input protocol v4)

The typed JSON DTOs are `RegionPointerMotionMsg`,
`RegionPointerButtonMsg`, `RegionPointerScrollMsg`,
`RegionPointerEnterMsg`, `RegionPointerLeaveMsg`, and `RegionPenEventMsg`.
Their type discriminators are respectively `region_pointer_motion`,
`region_pointer_button`, `region_pointer_scroll`, `region_pointer_enter`,
`region_pointer_leave`, and `region_pen_event`.

Every message carries:

- nonzero `region_generation: u64`;
- nonzero `region_id: u32`;
- signed `logical_x` / `logical_y` in region-local 1/120-logical-pixel units;
- a nonzero globally increasing `sequence`, `timestamp_ns`, and
  `coalescable`.

Scroll deltas use the unit-specific scale above, independently of position.
Only button ids 1 through 5 are valid. Pen pressure/tilt/rotation retain the validated ranges
of `PenEventMsg`. Golden JSON vectors live under
`shared/protocol/tests/vectors/`.

The existing normalized `x`/`y` plus mapped `server_x`/`server_y` fields on
`MouseMoveMsg`, `MouseButtonMsg`, `MouseScrollMsg`, `KeyEventMsg`, and
`PenEventMsg` remain byte-compatible for deployed products but are **legacy
desktop-coordinate forms**. They may be used only by non-region
single-monitor sessions. A Match My Layout session requires both peers to
advertise `input_protocol_version = 5` and
`input_capabilities.region_input = available`; Deck then sends only the
Region* pointer/pen forms, and Pier maps the typed region generation/id and
fixed-point logical position through its committed region adapter. Unknown,
missing, or input-v3 capability fails Match My Layout closed rather than
falling back to `server_x`/`server_y`.

Region input v1 has no relative-motion DTO. Deck therefore disables pointer
lock for Match My Layout and must not send legacy `mouse_move_relative` until
a region-scoped relative-input contract is negotiated.

### Build identity capability

Both hellos may carry a typed
`device_capabilities["build_identity"]` object:

```json
{
  "product": "arcen-deck-macos",
  "version": "0.1.0",
  "build_id": "region-20260809T174248Z",
  "source_revision": "0123456789ab+dirty.abcdef012345",
  "build_profile": "release",
  "feature_profile": "quic-default",
  "artifact_sha256": "...",
  "signing_state": "developer-id-release"
}
```

The field is optional for legacy peers. `artifact_sha256`, when present, is the
runtime hash of the exact executable that sent the hello. It is diagnostic
artifact identity, not a trust anchor; TLS identity, platform code signing, and
license verification remain separate security decisions.

### Clipboard subprotocol negotiation (protocol v3, clipboard v1)

- `ClientHelloMsg.clipboard_protocol_version` defaults to zero. The four legacy
  flat clipboard booleans now default false and cannot enable clipboard without
  exact version 1.
- `ServerHelloMsg.clipboard` is optional and carries
  `{protocol_version,direction,content,max_bytes}`. Hosts advertise their
  authoritative policy; disabled/ineligible sessions use Disabled or absence.
- `ClipboardDataMsg` has `type="clipboard_data"`, nonzero `sequence`,
  `kind`, nonzero `size_bytes`, and text-only `truncated`.
- New Deck + old Pier and old Deck + new Pier remain clipboard-disabled. Unknown
  binary-frame tolerance is not assumed; no clipboard frame is sent without
  exact negotiation.

### Audio-output subprotocol negotiation (protocol v3, audio v1)

- `ClientHelloMsg.audio_output` and `ServerHelloMsg.audio_output` default to
  absent. Audio-v1 capabilities are valid only for exact version 1, 48 kHz,
  stereo, 20 ms, at most the two existing codecs, and disabled FEC/DTX.
- `AudioStreamResultMsg` has `type="audio_stream_result"`, an enabled flag,
  optional exact configuration, and a bounded enum reason. The valid bitrate
  tiers are off, 32, 64, 128, 256, and 510 kbps.
- A host sends real Opus only after exact v1 capability selection. A Deck
  accepts real Opus only after an enabled, valid v1 result selecting Opus.
- Missing/mismatched/malformed capabilities fail closed. Legacy peers receive
  byte-compatible PCM and no audio-v1 result.
- The eight-byte binary audio header and `AudioCodec` discriminants remain
  unchanged. The old Opus-tagged raw-PCM workaround is legal only in legacy
  Deck mode and cannot activate the real Opus decoder.

### Client QoS/network telemetry (protocol v3, additive)

This is an additive **health-exchange extension**, not a remote logging
control channel. It exists so that a host, at its own local log profile (see
`docs/architecture/ObservabilityStandard.md`), can show the end-to-end client
experience/network story in its own log — the client's local log profile is
never controlled or overridden by anything in this extension. **No field here
ever selects, raises, lowers, or otherwise controls a peer's local log
level/profile** — every numeric/enum field is validated on untrusted
deserialization (out-of-range and semantically impossible combinations are
rejected, not coerced), and the one field carried here that is itself
sensitive (SSID) is additionally gated by an explicit local disclosure policy
described below — it is never a "non-sensitive facts only" channel.

- **Sequence reuse:** application RTT reuses the existing
  `HealthPingMsg.sequence` echoed by `HealthPongMsg.sequence`. There is no
  second, telemetry-specific sequence field anywhere in this extension.
- `ClientHelloMsg.network_snapshot: Option<ClientNetworkSnapshotMsg>` carries
  the client's *initial* network-path facts. Absent means legacy/unavailable,
  never a healthy/default guess. Subsequent snapshots do **not** get a new
  message type; they ride the existing periodic `HealthPingMsg` (client sends
  every ~5 s) via `client_telemetry.network`, so the host log sees path
  changes over the life of the session.
- `HealthPingMsg.client_telemetry: Option<ClientTelemetrySnapshotMsg>` carries
  the client's bounded QoS sample (`client_telemetry.qos`) and/or its current
  network snapshot (`client_telemetry.network`). Either sub-field, or the
  whole envelope, may be absent independently — absence always means "not
  observed this window", never zero/healthy. `HealthPingMsg` keeps its full
  `Eq`/`PartialEq` contract: every telemetry field added by this extension is
  integer, enum, or a validated bounded newtype, never a float.
- `ClientQosSampleMsg` fields are all `Option`: `frames_received`,
  `frames_decoded`, `frames_presented`, `frames_superseded` (decoded frames
  handed on but not shown because a newer frame took their place or the
  compositor kept the same picture; absent from older clients),
  `frames_submitted_untimed` (the part of `frames_superseded` the compositor
  received and returned without a presentation time; only these and
  presented frames prove the presenter alive; absent from older clients),
  `frames_dropped` (`u64`),
  `decode_time_ms`, `display_time_ms`, `input_send_time_ms` (`u32` whole
  milliseconds — integral by construction, so negative/NaN timings cannot be
  represented), `client_health` (`HealthStateMsg`), `sample_window_secs`
  (`SampleWindowSecs`, a validated `1..=3600` second aggregation window; zero
  and out-of-range values are rejected on deserialization), and
  `sample_age_ms` (`u64`, how stale the sample was when the ping was sent).
- `ClientNetworkSnapshotMsg` mirrors `arcen-telemetry::NetworkSnapshot`'s
  vocabulary and bounds exactly (without `arcen-protocol` depending on
  `arcen-telemetry`) and validates every value on deserialization via a
  private wire shape plus constructor, never trusting raw input:
  - `interface_kind` (`NetworkInterfaceKind` = `ethernet | wifi | cellular |
    vpn | loopback | other`) and `scope` (`NetworkScopeMsg` = `lan | wan`) are
    **mandatory** once a snapshot is present at all — there is no `unknown`
    fallback variant, so a partially populated snapshot is rejected as
    malformed rather than silently defaulted;
  - `link_mbps: Option<u32>` — when present, must be nonzero;
  - `rssi_dbm: Option<i32>` — when present, must be in `-127..=0` dBm;
  - `mtu: Option<u32>` — when present, must be in `576..=65_536` bytes. The
    upper bound intentionally exceeds the 16-bit `65,535` Ethernet/jumbo-frame
    ceiling because real loopback interfaces report a larger, still-bounded
    value: Linux `lo` and current Windows loopback adapters both default to
    exactly `65,536` bytes, and this defensive `u32` range represents that
    truthfully instead of rejecting or silently clamping it;
  - `ssid: Option<NetworkIdentityMsg>` — a bounded, non-empty,
    control-character-free identity string (`1..=MAX_NETWORK_IDENTITY_BYTES =
    64` UTF-8 bytes) safe to place directly into a log line;
  - `ssid`/`rssi_dbm` are only valid when `interface_kind == wifi`; attaching
    either to any other interface kind is rejected
    (`WifiFactsOnOtherInterface`), since those facts are physically impossible
    on a non-Wi-Fi link.
  - **Privacy (SSID is sensitive, disclosure is not implied by read
    permission):** a raw SSID is a sensitive network/location identity — it
    can identify or approximately geolocate the network a device is on. The
    local OS/user permission that lets a client *read* its own SSID is
    **not**, by itself, authorization to *disclose* that SSID to a remote
    host over this wire field. Populating `ssid` on the wire therefore
    additionally requires **explicit local Deck/operator policy** that
    authorizes remote disclosure of network identity for that session/device;
    absent such policy, the client MUST omit `ssid` even though the
    `interface_kind`/`scope`/other facts may still be sent. Default client
    behavior (no explicit disclosure policy configured) is to omit `ssid`.
    Any exported support bundle or shared log that does carry a disclosed
    SSID MUST apply the identity-pseudonymization policy in
    `docs/architecture/ObservabilityStandard.md` (default redaction) before it leaves
    the collecting device. This is a wire-contract requirement frozen now;
    the local policy/consent mechanism itself is platform behavior for a
    later PR.
- `HealthStateMsg` is the shared three-state `ok | degraded | critical`
  vocabulary (mirrors, without depending on, `arcen-telemetry::HealthState`).
  It is only ever carried inside an `Option`; the containing field being
  absent means "not assessed", not `ok`.
- `HealthStatsMsg` gains two purely additive optional fields for **host**
  health metadata that were genuinely missing: `health_state`
  (`Option<HealthStateMsg>`) and `sample_window_secs`
  (`Option<SampleWindowSecs>`, the same validated `1..=3600` second
  aggregation window as above). Every existing field and default is
  unchanged.
- Compatibility is fully additive and `PROTOCOL_VERSION` stays 3:
  - an **old client + new host** sends none of these fields; the host sees
    them as absent (never zero/healthy) and behaves exactly as before;
  - a **new client + old host** may send `network_snapshot`/
    `client_telemetry`, which an old host's JSON decoder silently drops as
    unknown fields (existing "unknown fields are ignorable" policy);
  - a **new host + old client**'s emitted `HealthStatsMsg.health_state`/
    `sample_window_secs` are simply absent fields an old client's decoder
    ignores;
  - no combination of old/new peers ever causes one peer to alter the
    other's local log level, log profile, or sink behavior.
- **Host-side end-to-end visibility, independent of local profile:** the
  point of this extension is that either Pier can surface the *other* side's
  QoS/network facts in its own local log at its own local verbosity — a host
  choosing a more/less verbose local log profile never asks the client to
  change its profile, and a client sending a richer telemetry sample never
  raises what the host chooses to log locally. The wire carries facts only;
  logging policy (what gets written, at what level, and where) is entirely
  local per `docs/architecture/ObservabilityStandard.md` and out of scope here.

### Host-measured QUIC path (`HealthStatsMsg.path`, additive)

`HealthStatsMsg.path: Option<PathQualityMsg>` carries the host's own
measurement of the QUIC connection that sends the Deck its video, sampled
once per `health_stats` window (two seconds on the Linux and Windows Piers).
The host is the media sender: only it sees its congestion window, the
controller pacing it and the packets it had to retransmit, so a Deck shows
these numbers instead of inferring a path type.

- Fields (all `#[serde(default)]`, integers only): `congestion_control`
  (token: `bbr`, `cubic`, `newreno`), `rtt_us` (smoothed RTT), `min_rtt_us`
  (lowest RTT over the recent baseline window; the difference is queueing
  delay), `cwnd_bytes`, and window deltas `sent_packets`, `lost_packets`
  (declared lost, therefore retransmitted), `congestion_events` and
  `wire_bytes` (every UDP byte sent, all lanes and retransmissions), over
  `window_ms`. Since 0.19.0 also `mtu_bytes` (the UDP payload size the host
  sends now, its QUIC path MTU; 0 = not reported) and `black_holes` (loss
  bursts QUIC's path MTU black-hole detector flagged in the window; heavy
  congestion loss trips it too, so read it beside `lost_packets`).
- A receiver treats the token as untrusted text:
  `PathQualityMsg::congestion_control_token` accepts at most
  `MAX_CONGESTION_CONTROL_TOKEN_BYTES` (16) ASCII alphanumerics, `-` or `_`,
  and anything else is shown as unknown. `loss_permille` clamps lost to sent
  and rounds up; `wire_bps` is `None` for a zero window.
- Compatibility: no version bump. An old Deck ignores the unknown field; an
  old Pier (and the macOS Pier today) omits it, and the Deck says the path is
  not reported rather than showing a perfect path.

### Each monitor's rate (`HealthStatsMsg.monitors`, additive)

`HealthStatsMsg.monitors: Vec<MonitorRateMsg>` (absent when empty) carries,
for a multi-monitor session whose monitors run at their own rates, one entry
per monitor: `session_monitor_id`, `fps_target` (the rate it is served at),
`fps_actual` (frames it sent per second over the window) and, while it sent
below what its content owed for two windows running, `limited_by` (a
frame-rate basis token; `host_shortfall` today). The Deck shows the reason
(`MonitorRateMsg::limited_by_token` accepts at most 32 lowercase ASCII
letters, digits or `_`; anything else is shown as no reason).

- Compatibility: no version bump. An old Deck ignores the field; an old Pier
  omits it, and the Deck shows no per-display host line. Every Pier (Linux,
  Windows, macOS) fills it for a multi-monitor session.

### Host notice (`HealthStatsMsg.host_notice`, optional)

`HealthStatsMsg.host_notice: Option<String>` (absent when there is nothing to
name) carries a condition at the host that the Deck names while it lasts, as a
stable token:

- `secure_prompt`: Windows shows a secure prompt (User Account Control on the
  secure desktop) in the joined session, and the Pier's secure-desktop bridge
  serves it. The Deck shows the prompt and can answer it.
- `secure_prompt_unserved`: a secure prompt has the input and nothing serves it
  (no bridge, or one that ended). The Deck keeps its last picture, its input
  reaches nothing, and the prompt is answered only at the host; the picture
  returns when it closes.

Absent means no notice: a Deck clears what it showed. Receivers map the tokens
they know (`arcen_session::console_session::secure_prompt::HostNotice::from_token`)
to their own words and ignore a token they do not know.

- Compatibility: no version bump. An old Deck ignores the field; an old Pier,
  and every Linux and macOS Pier, omits it.

### Modeled in Rust today (Tier A)
`quality_settings`, `auth_request`, `auth_response` (+ `monitors[]` of
`ClientMonitor`, `displays_mode`, optional `session_log_id`), `auth_result`,
`client_hello` (optional `session_log_id` consistency echo), `server_hello`
(+ `color_caps`), `health_pong`, `health_stats`, `mouse_move`, `mouse_move_relative`, `mouse_button`,
`key_event`.

### Display colour (additive)

`ClientMonitor.color` and `RequestedMonitorDescriptorMsg.color` optionally carry
a `DisplayColorMsg` for each client display: `gamut` (`srgb`, `display_p3`,
`bt2020`), `hdr_headroom` (how far above SDR white the display reaches, `1.0`
SDR, `0.0` unknown), and `peak_nits`, `max_frame_average_nits` and `min_nits`
only when the client's OS states them. Absent from older clients; hosts that
predate it ignore it. Hosts interpret it only through
`arcen_media::display_color` (stated luminance first, otherwise headroom × 100
nits) and turn it into EDID bytes only through `arcen_outputs::edid`, so every
host describes the same display the same way.

### sRGB-coded SDR (additive)

`ClientVideoCapabilitiesMsg.srgb_transfer` (auth-time, `initial_video`) and
its `ClientHelloMsg.supports_srgb_transfer` mirror say the client presents a
stream whose transfer is `srgb` (IEC 61966-2-1, H.273 transfer
characteristics 13) as sRGB, and accepts it as the exact answer to a `bt709`
SDR request (`TransferCharacteristics::serves_request`). Both default to
`false` and are omitted when false, so older peers see byte-identical
messages.

A host whose capture is linear light uses it to keep the desktop's code
values: the Windows Pier's ten-bit capture is WGC FP16 scRGB, and for a
capable client it re-encodes with the sRGB curve DWM linearised with, tags the
VUI 13 and reports `active_transfer: "srgb"` in the hello and READY
(`arcen_media::video::sdr_desktop_transfer`). The served pipeline is
still Grading. Without the claim the host keeps the legacy BT.709 OETF and
`bt709` tag. Since 0.19.0 the Linux Xorg and macOS Pier ten-bit Grading
captures, which already carry the desktop's sRGB code values (XShm RGB10, an
sRGB `ScreenCaptureKit` surface), state `srgb` under the same claim without
touching the codes, and a declared PQ Xorg desktop is converted on the sRGB
curve. Eight-bit sessions keep their tag. No frame-header field changes;
transfer travels only in the hello/READY.

### Tablet mode split (additive, reconnect-scoped)

- `ClientHelloMsg` adds:
  - `tablet_mode_requested: local_termination | wacom_usb_bridge | disabled_mouse_compat`
  - `tablet_mode_capabilities` (`local_termination`, `wacom_usb_bridge`, `disabled_mouse_compat`)
- **`wacom_usb_bridge` is a legacy name for a vendor-neutral mode.** It means
  "Native tablet (USB bridged)": the client's physical pen tablet, of any
  make, is bridged so the host's own driver owns it. Rust names the variant
  `TabletModeMsg::UsbTabletBridge` and the capability field
  `TabletModeCapabilitiesMsg::usb_tablet_bridge`, but both keep the 0.15 wire
  spelling through `#[serde(rename = "wacom_usb_bridge")]`, so 0.15 and 0.16
  peers read each other unchanged in both directions. The neutral spelling
  `usb_tablet_bridge` is accepted on input (`#[serde(alias)]`) and never
  emitted; a capabilities object must carry only one of the two keys.
  `arcen_input::TabletMode` uses the same token. Round-trip tests in
  `messages.rs` pin the 0.15 JSON byte-for-byte.
- `ServerHelloMsg` adds `tablet_mode_capabilities` with the same shape.
- Host sends `tablet_mode_result` (`TabletModeResultMsg`) after setup with:
  `requested`, `active`, `accepted`, bounded `reason`, and `reconnect_required`.
- Old peers remain compatible via serde defaults; missing mode fields imply
  `local_termination` request with unknown capabilities. An older client
  that proves input-v3 `pen=available` retains local termination even without
  the newer mode-capability field; that compatibility evidence never
  authorizes `wacom_usb_bridge`.
- `wacom_usb_bridge` must never silently fall back and claim success; if a
  bridge backend is unavailable, hosts return `accepted=false` with explicit
  reason and `active=disabled_mouse_compat`. A host never substitutes
  `local_termination`; the user must explicitly select Tablet support.


### Hard USB device facts and pen-tablet classification (additive)

`ClientHelloMsg.usb_hard_device` (`UsbHardDeviceMsg`) describes the device the
client's privileged helper captured: `vendor_id`, `product_id`, `bcd_device`,
`device_class`, `speed`, and, since 0.16.0, `hid_report_descriptors` — one
`{interface, descriptor}` entry per HID interface, `descriptor` being the
verbatim HID report descriptor as lowercase hexadecimal. The field is
`#[serde(default, skip_serializing_if = "Vec::is_empty")]`: a 0.15 client omits
it and a 0.15 host ignores it.

- Vendor and product ids are informational only. A host authorizes Hard USB
  with `arcen_usb_bridge::authorize_hard_usb_tablet(device_class,
  descriptors)`: the device class must be `0x00` or `0x03`, at most
  `MAX_INTERFACES` (16) descriptors of at most
  `MAX_HID_REPORT_DESCRIPTOR_BYTES` (4096) bytes each with unique interface
  numbers, at most `MAX_CLAIMED_REPORT_DESCRIPTOR_BYTES` (12 KiB) in total,
  the descriptors must classify as a pen tablet
  (`arcen_usb_bridge::classify_pen_tablet`), and no descriptor may carry a
  Generic Desktop joystick, gamepad or multi-axis controller collection at
  any collection depth, because every interface is forwarded. Keyboard and keypad collections
  (express keys) are forwarded with a pen tablet: the Deck can already send
  any keystroke through the input channel, so they grant nothing new.
- `UsbHardDeviceMsg::report_descriptors()` decodes the set and refuses it
  whole on any non-hex, odd-length, oversized or excess entry.
- A host that receives no descriptors (a 0.15 Deck) refuses Hard USB with an
  explicit reason rather than admitting the device by vendor id; Tablet
  support is unaffected.
- After attaching, the host checks every standard `GET_DESCRIPTOR`
  completion against the authorization before giveback
  (`arcen_usb_bridge::BridgedDeviceGuard`): device and device-qualifier
  descriptors (class `0x00`/`0x03`, the hello's vendor/product/`bcd_device`,
  one configuration), configuration and other-speed configuration
  descriptors (bounded, interrupt endpoints only, every interface HID,
  exactly the interface numbers of `hid_report_descriptors`, and each HID
  class descriptor well formed with exactly one Report entry advertising
  exactly the length of that interface's claimed descriptor), and report descriptors (exactly `min(wLength, claimed
  length)` bytes of the claimed descriptor). A violation ends the session as a protocol error before the host
  kernel parses the descriptor. The hello's identity fields are therefore
  binding for the attached device, though they still never authorize it.

Pen-tablet classification (`shared/usb-bridge/src/hid_digitizer.rs`) reads
only the report descriptor: a standard Digitizers-page (`0x0D`) collection
whose usage is Pen or Digitizer (or that nests a Stylus) and reports X/Y plus
Tip Switch, Tip Pressure or In Range is a pen. On the vendor-defined
Digitizers page (`0xFF0D`, usage ids mirroring the Digitizers page) an
application collection whose usage is Digitizer or Pen is a pen even with
opaque reports, unless the device also publishes a Generic Desktop joystick,
gamepad or multi-axis controller collection; its
capabilities are then unknown. Any other `0xFF0D` collection counts only
together with a standard digitizer collection on the same device, and other
vendor pages never qualify. Keyboards, mice, gamepads, vendor-only and touch-only
devices, and malformed descriptors are refused. The classifier also reports
the declared pen surface (pressure range, tilt, twist, eraser, barrel
switches) for diagnostics.

### Tier-B Stage-1 types now modeled in Rust

These five contracts are additive to protocol v3:

| Rust type | Wire `type` | Fields and Python-compatible defaults |
|---|---|---|
| `RequestFullFrameMsg` | `request_full_frame` | no payload fields |
| `HealthPingMsg` | `health_ping` | `timestamp_ms: u64 = 0`, `sequence: u64 = 0`, `client_state: String = ""` |
| `MouseScrollMsg` | `mouse_scroll` | `x/y/dx/dy: f64 = 0.0`, `unit = line`, `phase = none`, `motion_mode = absolute`, `server_x/server_y: i32 = -1`, `sequence/timestamp_ns: u64 = 0`, `coalescable: bool = false` |
| `KeyResetModifiersMsg` | `key_reset_modifiers` | `reason: String = "unknown"` |
| `TextCommitMsg` | `text_commit` | `text: String = ""` |

Every struct exposes `msg_type: String` as the JSON `"type"` field, implements
`Default`, and applies serde defaults to every field. `HealthPingMsg` models the
Python dataclass state before `HealthPing.to_json()` stamps the current wall-clock
time; Rust callers that emit a ping remain responsible for assigning the send
timestamp.

> Note: the Rust `auth_response`/`client_hello` already carry honest display
> layout (`monitors[]`, `displays_mode`, real primary `screen_width/height`) that
> the legacy Python dataclasses lacked. This crate is the forward source of truth;
> unknown extra fields were (and are) ignored by older Python peers.

`session_log_id` is a canonical Deck-generated UUID used only for diagnostic
correlation. Authenticated hosts consume it from `auth_response` before creating
session-scoped helpers. Its optional echo in `client_hello` is not authoritative
because helper startup may already have occurred. Missing or invalid values are
replaced at the host edge. These optional fields are additive, so
`PROTOCOL_VERSION` remains 3.

### `key_event` compatibility contract (protocol v3)

- `scan_code` is the legacy field name for a **Qt key identifier**. It is not
  an evdev scan code. Deployed Python hosts pass it directly to XTest or map it
  from Qt to the platform-native code before injection. Changing this field's
  domain requires a future protocol-version migration.
- `modifiers` is the live compact wire mask after client destination policy
  (for example Cmd-to-Ctrl translation) is applied: Shift=`0x01`,
  Ctrl=`0x02`, Alt=`0x04`, Meta=`0x08`, Keypad=`0x10`. These are not Qt's
  high-bit enum values. It defaults to zero when absent so older messages
  remain readable.
- `caps_lock_on`, `num_lock_on`, and `scroll_lock_on` are optional. An omitted
  field means the client cannot observe that lock state; `false` specifically
  means known-off. Hosts must not treat omission as false. Older boolean
  payloads continue to deserialize as known values. A host sets its locks
  to the stated values before it types the key. A lock key's own event
  states that lock as it is after the key's own toggle, so a host does not
  set that lock before the key (it would toggle twice); the next key event
  sets it if the two still differ. A client states lock values only to a
  host whose hello says `input_capabilities.lock_states = "available"`
  (below).

These fields are additive/optional JSON changes, so `PROTOCOL_VERSION` remains 3.

### Key identifiers, `AltGr` and the ISO key (additive)

`arcen_protocol::keys` names the identifiers products share beyond letters,
digits and punctuation (which are their ASCII/US character codes):
`KEY_SHIFT` `0x01000020`, `KEY_CONTROL` `0x01000021`, `KEY_META`
`0x01000022` (the Windows key, Super, or a Mac host's Command), `KEY_ALT`
`0x01000023` (left Alt / Option), and two extended keys:

| Identifier | Value | Key | Windows set-1 | Linux evdev |
| --- | --- | --- | --- | --- |
| `KEY_ALTGR` | `0x01001103` (`Qt::Key_AltGr`) | right Alt as `AltGr` | `E0 38` | `KEY_RIGHTALT` (100) |
| `KEY_INTL_BACKSLASH` | `0x01001104` (unassigned in Qt; Arcen's) | ISO key between left Shift and Z (`<>`) | `56` | `KEY_102ND` (86) |

- `AltGr` is a key, not a modifier: a client never sets the Alt bit (`0x04`)
  for it, and a host's modifier synchronisation never presses or releases it
  (nor the left Control Windows adds to it under an `AltGr` layout).
- A client sends them only to a host whose hello says
  `input_capabilities.extended_keys = "available"`
  (`supports_extended_keys_v1`). `unknown` (every older host) gets right
  Option as Alt and the ISO key as before. The Deck advertises `available`
  too: it may send them. The Windows and Linux Piers advertise them; the
  macOS Pier says `unavailable`.
- Positions, not characters: the host's layout decides what the key types.
  The Windows Pier injects scan codes (`KEYEVENTF_SCANCODE`) from the shared
  `arcen_input::keyboard::scancode` table for every key with one; keypad,
  lock, Pause and Print keys keep their Virtual-Keys.

### PC keys a host injects (additive)

`InputCapabilitiesMsg.pc_keys` (`PcKeysMsg`, omitted while unknown) tells a
client which PC keys outside the main block and F1–F12 a host presses, so a
Send Key menu can grey out what the host would drop:

```json
"pc_keys": {"insert": "available", "print_screen": "available",
            "scroll_lock": "available", "pause": "available",
            "menu": "available", "last_function_key": 24}
```

Each key field is an `InputCapabilityAvailability`; `last_function_key` is
the highest function key injected (24 for F1–F24, 12 for none above F12, 0
when the host does not say). The identifiers are Qt's: `Qt::Key_Insert`
`0x01000006`, `Qt::Key_Print` `0x01000009`, `Qt::Key_ScrollLock`
`0x01000026`, `Qt::Key_Pause` `0x01000008`, `Qt::Key_Menu` `0x01000055`,
`Qt::Key_F13` `0x0100003C` … `Qt::Key_F24` `0x01000047`. One shared table,
`arcen_input::keyboard::host_keys::PC_HOST_KEYS`, holds every Pier's code
for them; a Pier's hello is `advertised_pc_keys(platform)` and a client reads
one with `host_accepts(pc_keys, platform, qt_key)`, which answers for a host
that predates the field from its platform (Linux and Windows took Insert,
Print Screen, Scroll Lock and Pause; nobody took Menu or F13–F24; the macOS
Pier none of them).

| Key | Linux evdev | Windows | macOS |
| --- | --- | --- | --- |
| Insert | `KEY_INSERT` 110 | `VK_INSERT` (scan `E0 52`) | — (the Mac key there is Help) |
| Print Screen | `KEY_PRINT` 210 (never `KEY_SYSRQ`) | `VK_SNAPSHOT` | — |
| Scroll Lock | `KEY_SCROLLLOCK` 70 | `VK_SCROLL` | — |
| Pause | `KEY_PAUSE` 119 | `VK_PAUSE` | — |
| Menu | `KEY_COMPOSE` 127 (keysym `Menu`) | `VK_APPS`, extended | `kVK_ContextualMenu` `0x6E` |
| F13–F24 | `KEY_F13` 183 … `KEY_F24` 194 | `VK_F13` … `VK_F24` | `kVK_F13` … `kVK_F20`; no F21–F24 |

The Linux, Windows and macOS Piers advertise their columns. On an Xorg
session the Linux Pier makes F13–F24 type the keysyms `F13` … `F24` (stock
keymaps put `XF86Tools`, `XF86Launch5`… there) while a Deck uses them; on
Wayland the compositor's keymap names them (`fkeys:basic_13-24` in
xkeyboard-config 2.43 and later).

### Pointer-only Meta release mask (additive)

`InputCapabilitiesMsg.meta_pointer_mask` (`supports_meta_pointer_mask_v1`),
default `unknown`. Windows opens Start when the Windows key is released with
no other *key* between its press and release; a click, scroll or drag does
not count, so a Mac client's Command+click (sent as Windows+click) would open
Start when Command is let go. A host that says `available` masks that itself:
the Windows Pier injects the unassigned virtual key `0xE8` (AutoHotkey's
"menu mask key", typing nothing) right before such a Windows-key release, and
a lone Windows-key tap still opens Start. A client then sends nothing extra;
for a host without it (`unknown`, older Windows Piers) the Deck taps Control
before the release instead. The Windows Pier advertises `available`; the
Linux and macOS Piers `unavailable`; clients leave it `unknown`.

### Lock states a host reconciles (additive)

`InputCapabilitiesMsg.lock_states` (`supports_lock_states_v1`), omitted while
`unknown`. A host that says `available` sets its Caps, Num and Scroll Lock to
the values a `key_event` states, from the locks its desktop really has, before
it types the key, and never sets a lock before that lock's own key. Only then
does a client state its locks: a host that predates the field toggled a lock
key's own lock twice (a Linux Xorg Pier up to 0.22.2), which inverted the case
of what followed. With it, the Windows Deck states its Caps Lock on every key
and sends a letter typed under Caps Lock as its key, as a desk keyboard
would, instead of as committed text. A host says `available` only where
pressing its Caps Lock key provably sets Caps Lock: on a layout or option
that remaps that key (`caps:escape`, `ctrl:nocaps`, Colemak) setting it would
type Escape, Control or Backspace instead. The Windows Pier and a Linux Xorg
session whose Caps Lock key types `Caps_Lock` advertise `available`; a Linux
Wayland session (its compositor's keymap arrives after the hello) and the
macOS Pier (its virtual HID route ignores lock states, and Secure Event Input
reads a posted key's string without Caps Lock) `unavailable`; clients leave
it `unknown`.

### A Pier's clock claim (additive, ADR 0035)

`server_hello.clock` is present only when the Pier's `pier.json` names
`time.ntp_server`:

| Field | Type | Notes |
|---|---|---|
| `source` | string | `ntp`. Any other value is read as no claim. |
| `server` | string | The configured server, as written (at most 255 bytes). |
| `synced` | bool | The Pier's clock agreed with `server` within 50 ms at a check under three minutes old. |
| `offset_ms` | number, optional | Server time minus the Pier's, at the last check; absent before the first. A `synced` claim without a finite `offset_ms` is malformed and read as no claim. |

`health_stats.clock` (same shape) restates the claim in every health window.
A receiver reads the hello's claim only until the first window arrives and
only the windows' claim after that, treating one older than three minutes as
out of date.

Absent means "clock: none": no server named, or an older Pier. A receiver
compares a frame's `timestamp_ms` (the Pier's wall clock in epoch
milliseconds, ADR 0026) with its own clock only when both ends are `synced`
against the same server (compared without case, trailing dot or `:123`); the
figure's uncertainty is the two offsets added. The Pier never sets its clock.
No frame header field is added.

### Host platform (additive)

`ServerHelloMsg.platform` is the host's operating system: `"windows"`,
`"linux"` or `"macos"`, omitted by older hosts. Read it through
`ServerHelloMsg::host_platform()` (`HostPlatform::{MacOs, Windows, Linux,
Unknown}`), which falls back to `session_type` (`aqua` → macOS; `x11`,
`wayland` → Linux) and then to the build identity's `product`
(`arcen-pier-windows`, `arcen-pier-linux`, `arcen-pier-macos`). An unknown
token falls through to those fallbacks rather than failing the hello. The
Deck chooses its keyboard policy from it (`arcen_input::keyboard`).
`session_type` keeps its meaning (a session transport; empty on Windows).

### Cursor authority and relative input (protocol v3, input v2)

Pointer transport and cursor rendering are independent. `PointerMotionMode` is
`absolute` or `relative`; `CursorMode` is `local` or `host`. Cursor authority is
fixed during setup and requires reconnect to change. Pointer lock may switch
motion transport during a connection.

- `AuthResponse.cursor_preference` and
  `ClientHelloMsg.cursor_preference` default to `local` and must agree.
- Both hellos carry typed `input_capabilities` for `absolute_pointer`,
  `relative_pointer`, and `host_cursor`. Missing values are `unknown`.
- Relative input was introduced in input v2. A Deck sends it only after
  revision agreement and `relative_pointer = available`.
- `MouseMoveRelativeMsg` has `type = "mouse_move_relative"`, signed `dx/dy`,
  and the existing sequence/timestamp/coalescing metadata.
- `MouseButtonMsg.motion_mode` and `MouseScrollMsg.motion_mode` default to
  `absolute`. In `relative` mode hosts emit the edge/wheel without an absolute
  position first.
- `CursorModeResultMsg` carries requested/active modes, acceptance, and a
  control-free reason bounded to 160 UTF-8 bytes. Deck changes authority only
  after this result.

Sequence zero remains legacy/unsequenced. Every nonzero keyboard, absolute
motion, relative motion, button, and wheel event participates in one strictly
increasing stream. Duplicate or out-of-order events are rejected before native
input state changes.

Historical compatibility at the introduction of input v3 (superseded by
revision 5's exact version check):

- old Deck to new Pier defaults to absolute motion and local cursor;
- new Deck to old Pier sees no confirmed input-v2 capability, cannot lock, and
  keeps local cursor authority;
- an unavailable host-cursor path returns active `local` with a negative result
  or fails setup with a bounded reason; it never confirms false host authority.

### Negotiated typed pen (protocol v3, input v3)

`input_protocol_version` moved from 2 to 3 to add a negotiated typed-pen
sample. This is purely additive: `wire::PROTOCOL_VERSION` stays 3, and every
new field/message defaults safely on an old peer.

- Both hellos' `input_capabilities` gained six pen fields — `pen`,
  `pen_pressure`, `pen_tilt`, `pen_rotation`, `pen_eraser`, `pen_proximity` —
  each an `InputCapabilityAvailability` (`available` \| `unavailable` \|
  `unknown`, default `unknown`). They mirror `arcen_input::InputCapabilities`'s
  pen truth exactly. As with every other typed capability in this file,
  `unknown` never authorizes the feature: a product may enable typed pen only
  when **both** peers advertise `input_protocol_version >= 3` **and**
  `pen = available` (plus whichever of `pen_pressure`/`pen_tilt`/
  `pen_rotation`/`pen_eraser`/`pen_proximity` it depends on).
- `PenEventMsg` / `PEN_EVENT` (`"pen_event"`) carries one pen sample:
  `x`/`y` (normalized `f64`), `server_x`/`server_y` (`i32`, `-1` sentinel for
  unmapped — same convention as `MouseMoveMsg`/`MouseButtonMsg`/`KeyEventMsg`),
  `pressure` (`f32`), `tilt_x_degrees`/`tilt_y_degrees` (`f32`),
  `rotation_degrees` (`f32`), `tool` (`PenToolMsg`: `tip` \| `eraser`),
  `in_proximity`/`touching` (`bool`), `buttons` (`u16` bitset),
  `sequence`/`timestamp_ns`/`coalescable` (the same low-latency metadata shape
  used by every other input message).
- `PenToolMsg` and `PenEventMsg` mirror `arcen_input::PenTool`/`PenEvent`
  field-for-field so a product's conversion is a straight checked mapping.
  `arcen-protocol` does **not** depend on `arcen-input` (and must not): the
  canonical semantic `PenEvent` stays in `arcen-input`, this crate carries only
  the wire shape, and a product performs the checked conversion at its own
  boundary.
- **Validation is `PenEventMsg::validate()`, not a custom `Deserialize`.**
  `serde` alone accepts a non-finite or out-of-range payload (JSON has no
  NaN/Infinity, but an untrusted peer can still send an out-of-range finite
  value, e.g. `pressure: 2.0`); a product **must** call `validate()` and
  reject the message before converting it, advancing its input sequence, or
  injecting native input. Checked ranges: `x`/`y` inclusive `0.0..=1.0`,
  `pressure` inclusive `0.0..=1.0`, `tilt_x_degrees`/`tilt_y_degrees` inclusive
  `-90.0..=90.0`, `rotation_degrees` inclusive `0.0..=360.0`. Rotation's `0`
  and `360` both denote the same physical angle, so both bounds are accepted
  regardless of a sender's convention.
- `sequence` participates in the same one globally ordered input stream as
  keyboard, absolute motion, relative motion, button, and wheel events;
  sequence zero remains legacy/unsequenced and a rejected/out-of-order
  sequence must not advance product state.
- The pressure/tilt/rotation ranges are vendor-neutral: no tablet's own
  resolution travels on the wire. Conversion into and out of them is shared
  code, `arcen_input::pen_axes` (`normalize_logical`, `scale_unit`,
  `tilt_unit_to_degrees`, `tilt_logical_to_degrees`,
  `twist_logical_to_degrees`, `wrap_rotation_degrees`, `whole_tilt_degrees`,
  `whole_rotation_degrees`). Hosts map the normalized pressure to their own
  device range (`TYPED_PEN_PRESSURE_RANGE` `0..=65535` for the Linux virtual
  pen, `WINDOWS_INK_PRESSURE_RANGE` `0..=1024` for Windows Ink).

Compatibility remains additive:

- an input-v2 peer (or older) never advertises the six pen capability keys —
  they default to `unknown` — so it is never authorized to send or receive
  `PEN_EVENT`, and it never sees an `input_protocol_version` above 2;
- old Deck to new Pier / new Deck to old Pier: neither side confirms pen
  capability, so both keep pre-existing mouse-only behavior — no
  `pen_event` is ever sent;
- adding the pen fields does not change any existing `MouseMoveMsg`,
  `MouseButtonMsg`, `MouseScrollMsg`, `KeyEventMsg`, or `InputCapabilitiesMsg`
  pointer/cursor field's legacy default.

### Committed text (protocol v3, additive, capability-gated)

A key event names a key position and the host's layout picks the character.
Committed text names the characters: what the client's input method composed
(dead keys, IME conversions, emoji) and keystrokes the host's layout would type
differently. It is gated by two `InputCapabilitiesMsg` fields, both
`#[serde(default)]` and therefore `Unknown` on a peer that predates them; no
input-protocol version bump:

| Field | From the client | From the host |
|---|---|---|
| `text_commit` | it sends `text_commit` and understands `text_commit_result` and `host_keymap` | it types `text_commit` and reports what it could not type |
| `text_commit_unicode` | — | it can type characters its session layout lacks |

`supports_text_commit_v1(caps)` is true only for `text_commit = available`. A
client sends `text_commit` only to a host that advertised it; a host sends the
two notices only to a client that advertised it.

| Rust type | Wire `type` | Direction, lane | Fields |
|---|---|---|---|
| `TextCommitMsg` | `text_commit` | client → host, input/cursor | `text: String`, `sequence: u64 = 0` (omitted when 0). `validate()`: non-empty, ≤ `MAX_TEXT_COMMIT_BYTES` (1024) UTF-8 bytes, no C0/C1/DEL control, no noncharacter. |
| `TextCommitResultMsg` | `text_commit_result` | host → client, input/cursor | `sequence`, `delivered_chars`, `refused_chars`, `refused_text` (≤ 64 characters, omitted when empty), `reason: TextRefusalReason`, `unverified: bool` (omitted when false). Sent only when something was refused or typed without proof. |
| `HostKeymapMsg` | `host_keymap` | host → client, input/cursor | `generation`, `source` (`compositor_keymap`, `eis_keymap`), `layouts` (XKB names in group order), `active_layout?`, `keys: [{qt_key, base?, shift?}]` (≤ 128). Sent at attach and on every layout change; absent means "unknown". |

`TextRefusalReason` tokens: `not_in_session_layout`,
`compositor_lacks_text_input`, `keymap_unknown`, `invalid_text`,
`input_unavailable`, `host_unsupported`, `rate_limited`, and `unknown`
(`#[serde(other)]`, so a newer reason never fails to parse). Text is never
logged by either side, only counts.

How a host types a commit is its own business, but every Arcen Pier decides
per character with the shared `arcen_input::text::route_char` rule: by its
key on the host's own layout only when that layout provably types exactly
that character (base, Shift, `AltGr` or Shift+`AltGr` level, lock keys as
they are), no key is held and the layout is not an input method's; otherwise
by the host's text route. Which hosts advertise `text_commit` (all with
`text_commit_unicode = available` unless noted):

| Host | Text route | Since |
|---|---|---|
| Linux Wayland | proven key strokes within the session layout (keycodes with Shift/`AltGr`, replayed on the compositor's keymap first; Mutter keysyms before 0.18.0); `ei_text` beyond it (`text_commit_unicode` follows the seat); with several differing groups only strokes every group agrees on unless the compositor reports the live group (input-source settings are not trusted); refused (`keymap_unknown`) otherwise or while the keymap is unknown | 0.17.0 |
| Windows | `KEYEVENTF_UNICODE` | 0.18.0 |
| Linux Xorg | an unused key (F13–F24, two Japanese keys) mapped to the character's keysym for as long as it is needed | 0.18.0 |
| macOS | none: `unavailable` | — |

A client's **Paste as Keystrokes** and **Characters** mode use this message
unchanged: printable runs go as `text_commit`, line breaks and tabs as
`key_event` Return and Tab (`arcen_protocol::keys::KEY_RETURN`, `KEY_TAB`),
which no commit may carry. A client never sends key positions for clipboard
text to a host that does not advertise `text_commit`.

### Legacy mouse/key input compatibility (protocol v3)

Pre-Phase-3 clients send only the original fields shown below. Rust consumers
must apply the Python dataclass defaults when the later input metadata is absent:

| Rust type | Legacy required fields | Defaults for absent additive fields |
|---|---|---|
| `MouseMoveMsg` | `type`, `x`, `y` | `server_x/server_y = -1`, `sequence/timestamp_ns = 0`, `coalescable = true` |
| `MouseButtonMsg` | `type`, `x`, `y`, `button`, `pressed` | `server_x/server_y = -1`, `sequence/timestamp_ns = 0`, `coalescable = false` |
| `KeyEventMsg` | `type`, `scan_code`, `pressed` | `modifiers = 0`, lock states omitted/unknown (`None`), `server_x/server_y = -1`, `sequence/timestamp_ns = 0`, `coalescable = false` |

The `-1` coordinates preserve normalized-coordinate fallback. Missing key lock
states remain unknown rather than known-off; serialization continues to omit
those `None` fields. These are deserialization fixes for already-additive fields,
so `PROTOCOL_VERSION` remains 3.

### Experimental raw-HID passthrough (quarantined, `experimental_raw_hid`)

The binary `HidDeviceAdded`/`HidDeviceRemoved`/`HidReport` frames (see the
`HID passthrough (HoIP)` layout comment in `wire.rs`) carry raw IOHID input
reports from pen-tablet HID interfaces of any make — chosen by what their
report descriptors declare, never by vendor id — from Arcen Deck to a host's
`/dev/uhid`. This path is **quarantined** and is not part of default builds or
the default wire contract:

- Both `ClientHelloMsg` and `ServerHelloMsg` carry an additive,
  `#[serde(default)] experimental_raw_hid: bool` field (default `false`).
  This is independent of `INPUT_PROTOCOL_VERSION`/typed-pen negotiation above
  and does not gate or is gated by it.
- Actually admitting/sending frames additionally requires each peer's own
  compile-time `experimental-raw-hid` Cargo feature (default off) and an
  explicit runtime opt-in (env var), in addition to both peers advertising
  `experimental_raw_hid = true`.
- `decode_hid_device_added`/`decode_hid_report` reject any claimed descriptor
  or report length above `MAX_HID_DESCRIPTOR_LEN`/`MAX_HID_REPORT_LEN` (4096
  bytes each) unconditionally, regardless of negotiation state, so a hostile
  or buggy peer can never hand an oversize payload to a host's kernel-facing
  `/dev/uhid` parser.
- Default builds and any peer that predates this field (`experimental_raw_hid`
  absent → `false` via `#[serde(default)]`) never send or accept raw HID.
- The client offers only interfaces whose descriptor declares a digitizer and
  forwards reports only from interfaces that declare a pen; the host admits a
  device through `arcen_usb_bridge::RawHidAdmission`, which creates a
  `/dev/uhid` device only for a pen-bearing interface whose device (grouped by
  vendor/product id) classifies as a pen tablet, bounded to 8 offered devices
  per session.

### In legacy Python, not yet in Rust (Tier B — ported on host demand)
`monitor_list` (+ `MonitorInfo`), `select_monitor`,
`resize_request`, `session_configure`, `cursor_update`, `device_capabilities`,
`device_policy`, `input_device_add`/`input_device_remove`, `hid_report`,
`device_feedback`, `device_error`, `error` (`ProtocolErrorMsg`),
`connection_profile`.

Each Tier-B type is ported verbatim from its Python dataclass (field names +
`#[serde(default)]` semantics) with a round-trip test before any host relies on it.
The legacy `resize_request` is superseded by the acknowledged `display_update`
subprotocol below and will not be ported. The legacy `pen_event`/`pen_proximity`
pair is superseded by the single negotiated `PenEventMsg`/`PEN_EVENT` above,
which folds proximity into one typed pen sample rather than a separate message.

### Mid-session stream resize (protocol v3, additive — `display_update`)

Dynamic display fit: the client retargets the single active stream surface to
match its actual viewer size (window resize, fullscreen, HiDPI toggle). Two new
message types and one capability flag; no `PROTOCOL_VERSION` bump.

| Message | Field | Contract |
|---|---|---|
| `ServerHello` | `supports_display_update: bool = false` | Host accepts `display_update` for this session. Absent on old hosts (parses false). Hosts advertise true only when the session actually holds display control. Clients must never send `display_update` unless this was true. |
| `DisplayUpdate` (client→host) | `sequence: u64` | Client-monotonic starting at 1. The host ignores requests whose sequence is not greater than the last applied, so a stale in-flight resize never overrides a newer one. |
| | `width`, `height: u32` | Requested stream size in pixels. Must be even and within 320–16384 × 240–8640 (`MIN_STREAM_*`/`MAX_STREAM_*` in `messages.rs`); the client pre-clamps, the host re-validates. |
| | `scale: f32` | Backing scale the client applied (1.0 logical, 2.0 HiDPI). Diagnostic only. |
| | `reason: String` | `"connect_fit"` \| `"fullscreen"` \| `"resize"` \| `"retina_toggle"`. Logging only. |
| `DisplayUpdateResult` (host→client) | `sequence`, `accepted` | Answers every request with its sequence. |
| | `width`, `height` | The size actually streaming after processing — the new size when accepted, the unchanged current size when rejected. |
| | `message: String` | Bounded human-readable rejection reason; empty on success. |

Rules: `display_update` is legal only after `client_hello`. The host applies at
most one resize per second (later requests coalesce, latest wins). On accept the
host restarts its encoder at the new size and the next access unit carries fresh
parameter sets + IDR — the client decoder rebuilds from the SPS change; the
video framing itself is unchanged. Hosts that predate the message ignore the
unknown type (existing dispatcher contract), which the capability flag makes
unreachable anyway.

### A single stream follows its window to another display (protocol v3, additive — `display_refresh_update`)

A single-stream session's rate follows the Deck display that shows it
(`AuthResponse.display_refresh_v1.stream_display_id`, stated at connect).
When the window moves to another display, or that display's refresh changes,
the Deck says so mid-session. One message type and one capability flag; no
`PROTOCOL_VERSION` bump.

| Message | Field | Contract |
|---|---|---|
| `ServerHello.stream_rate` | `follows_display_moves: bool = false` | The host follows `display_refresh_update`. Absent on hosts that do not (parses false); a Deck must not send the message then. |
| `DisplayRefreshUpdate` (client→host) | `sequence: u64` | Client-monotonic from 1 within one attachment (a resumed attachment starts again at 1); a host ignores a sequence not greater than the last it applied on that attachment. |
| | `refresh: DeckDisplayRefreshMsg` | The displays' refresh and `stream_display_id`, the display the window is on now. |

Rules: sent only in a single-stream session, once the window has stayed on
the new display for 500 ms (`arcen_deck_core::display_follow::SETTLE`), so a
window dragged across a display reports nothing for it. Each attachment
starts from what its own `AuthResponse` stated (a resume states the first
connection's display), so a Deck re-reports a move the resumed host has not
seen. The host serves the
session at the new display's refresh within the limits it applied at connect
(administrator, encoder, capture source) and reports the rate it serves in
`health_pong.fps_target`. No reply message.

### Direct-session resume (protocol v3, additive)

Session resume adds optional/defaulted fields to the existing authentication
messages. It does not add a message type or change `PROTOCOL_VERSION`, which
remains 3. The current product carries these messages over direct QUIC.

| Message | Field/value | Implemented contract |
|---|---|---|
| `AuthRequest` | `auth_methods[] = "resume"` | Advertises that this direct Pier permits resume. Absence means unsupported. During a held detached session, the request still advertises `resume` but omits the already-bound disclaimer. |
| `AuthResponse` | `resume_requested: bool = false` | An initial authenticated connection opts in only when the host advertised `resume`. |
| `AuthResponse` | `resume_holder_nonce: Option<String>` | Initial opt-in and resume attempts carry the same Deck-generated 32-byte nonce as 64 lowercase hexadecimal characters. |
| `AuthResponse` | `resume_grant: Option<String>` | A resume attempt presents the opaque host grant here; an initial request does not. |
| `AuthResponse` | `method = "resume"` | Selects credential-free resume. `username` and `credential` (the password field for PAM/password methods) must both be empty, and `resume_requested` must be false. Display topology, time zone, holder nonce, grant, and the new attempt's `session_log_id` remain present for binding and diagnostics. |
| `AuthResult` | `resume_grant: Option<String>` | On initial opt-in, carries generation 1. On successful resume, carries the already-rotated successor. While an opted-in attachment is streaming, the host also reuses `AuthResult` as an in-band one-slot grant refresh. |
| `AuthResult` | `resume_window_secs: Option<u32>` | Accompanies an issued grant and reports the host-selected post-loss reconnect window `W` (`1..=7200`). The signed claim lifetime is bounded to `2W`; Deck does not start its `W` deadline until transport loss. |
| `AuthResult` | `resumed: bool = false` | True only when the connection attached to the existing native session. |
| `AuthResult` | `error_code: Option<ResumeErrorCode>` | Machine-readable resume failure. Successful results omit it. |
| `AuthResult` | `session_setup_failed: bool = false` | On a failure, true when the credentials were accepted but the host could not start the session (display, encoder or session agent). The Deck reports it as a host problem, not as a refused sign-in. Omitted when false. |

An in-band refresh has the exact shape `type="auth_result"`, `success=true`, a
bounded `message`, nonempty `resume_grant`, `resume_window_secs` in
`1..=7200`, `resumed=false`, and no `error_code`. It is a streaming control
update, not another authentication pause, and Deck sends no
`AcceptAuthentication` acknowledgment. A failure result or malformed refresh
shape during streaming is a terminal protocol error. Legacy or non-opted-in
attachments are never sent a refresh.

The host rotates before sending a refresh or resume-success result. A known
successor serialization/send failure enters final drain immediately. If Deck
later presents the authenticated, unexpired exact predecessor while the slot is detached, the host returns
`replayed` and enters the same drain; it does not accept the predecessor or
return the undisclosed successor. Once cleanup removes the held session, a
subsequent connection may use ordinary visible authentication. Other invalid or
stale candidates do not gain authority to drain the held session.

The stable `error_code` wire strings are:

| Value | Meaning |
|---|---|
| `unsupported` | Direct resume is unavailable or a normal auth attempt arrived while a detached slot requires resume. |
| `expired` | The grant or authoritative reconnect deadline expired. |
| `replayed` | The token was malformed, invalid, stale, already consumed, or did not match the current generation/nonce/holder. |
| `native_identity_changed` | The bound SID/WTS session or uid/logind session changed. |
| `topology_changed` | The TLS SPKI host identity or bound client/display topology changed. |
| `session_gone` | The bound active host session no longer exists. |
| `internal_failure` | The host failed closed without exposing internal detail. |

All additions use serde defaults and are omitted when absent/false. Therefore:

- new Deck + old Pier: no `resume` advertisement, no opt-in, and ordinary
  protocol-v3 authentication continues;
- old Deck + new Pier: unknown fields/advertisement are ignored, no holder nonce
  is sent, no grant is issued, and ordinary authentication continues;
- new peers with reconnect disabled (`resume_window_secs = 0` host policy): no
  advertisement or grant is emitted;
- a detached resumable session accepts only `method = "resume"`; invalid resume
  never falls through to PAM, password authentication, or Credential Provider.

`resume_grant`, `resume_holder_nonce`, credentials, passwords, and HMAC key
material are secrets. Debug output redacts the grant, holder nonce, and
credential; logs and support bundles must not contain them. See
[`../../docs/architecture/session-auto-reconnect.md`](../../docs/architecture/session-auto-reconnect.md).

---

### Paired-peer status (protocol v3, additive; ADR 0033)

A peer that signed in once may hold a **status token** and ask the Pier whether
it is free, before any sign-in. Additive and omitted when unused; no version
bump and no new capability: a Pier that does not know the fields ignores them.

| Message | Field/value | Contract |
|---|---|---|
| `AuthResponse` | `status_token_requested: bool = false` | Asks for a status token. Honoured only when the sign-in succeeds. |
| `AuthResponse` | `purpose: "session" \| "pair"`, omitted for `session` | `pair` checks the credentials and issues a token and nothing else: no session slot is claimed, no desktop or display is touched, nobody is displaced. Display fields are ignored. |
| `AuthResult` | `status_token: {token, valid_secs}` | The token: 64 lowercase hexadecimal characters (32 random bytes), and the seconds it stays valid (90 days). A secret: redacted in `Debug`, never logged. A pairing-only sign-in that cannot issue one answers `success: false`. |
| `status_query` | `{type, token}` | The first record of a connection that stated the `status` purpose (below), on its control lane; sent at once, without waiting for the Pier's prompt. |
| `status` | `{type, state: "ready" \| "in_use"}` | The whole answer to a valid query; the Pier then closes. |

An unknown, expired, revoked or malformed token, a query without a token, and
a Pier that cannot read its store all get the same thing: the connection is
closed with no message. Every query is held for the same floor time (250 ms)
before the reply or the close, so timing does not tell them apart. The answer
never says who is signed in. "In use" is the Pier's admission decision
(`SessionAdmissionRuntime::observe_use`), never a copy of it. A peer sends the
token only after verifying the Pier's pinned certificate. A pairing that
meets a disclaimer sends nothing until the caller supplies the exact text a
person accepted.

#### Connection purpose (additive; ADR 0033, ADR 0036)

The control lane's opening preface (lane protocol v1, 36 bytes) carries a
`flags` byte that was reserved and zero. It now states what the connection is
for, before any prompt:

| `flags` | Purpose | The Pier then accepts only |
|---|---|---|
| 0 | `session` (every earlier Deck wrote it) | the ordinary sign-in, `purpose` omitted or `session` |
| 1 | `status` | `status_query`, then closes |
| 2 | `pair` | a pairing-only sign-in (`AuthResponse.purpose: "pair"`); the Pier prompts first |
| 3 | `broker_pair` | `broker_pair_begin` and its proof |
| 4 | `share` | `share_attach` (ADR 0037), then only `share_keyframe_request` and `share_detach` |

Any other value, and any non-zero value on a non-control lane, is refused as
reserved. On a connection with a peer purpose anything else is closed with no
word; a `purpose: "pair"` sign-in on a `session` connection is refused. A Pier
serves a peer purpose before it attaches, starts or wakes anything for a
session (the macOS service dispatches it itself). An earlier Pier refuses a
non-zero flags byte, which the peer reads as no answer.

---

### Pairing on the first sign-in through a broker (additive; ADR 0036)

A Pier and a broker pair automatically on the first successful sign-in that
came through that broker. Additive; a Deck that did not come through a broker
sends nothing new, and a Pier that does not know these messages ignores
`via_broker` and closes a `broker_pair_begin` as it closes any other message
that is not a sign-in answer.

| Message | Direction, lane | Fields |
|---|---|---|
| `via_broker` | Deck → Pier, inside the session, control | `fingerprint`: 64 lowercase hexadecimal characters, the SHA-256 of the broker certificate's DER as the Deck pinned it at the broker's sign-in. Sent once, after the session is set up. The Pier records it as pending with the connection's source address and trusts nothing. |
| `broker_pair_begin` | broker → Pier, control | `fingerprint`. The first record of a connection that stated the `broker_pair` purpose; sent at once, without waiting for the Pier's prompt (a Pier that prompts first has its prompt skipped). |
| `broker_pair_challenge` | Pier → broker, control | `nonce`: 64 lowercase hexadecimal characters (32 random bytes), fresh for this connection. |
| `broker_pair_proof` | broker → Pier, control | `certificate` (the DER, hexadecimal, at most 4096 bytes), `scheme` (the TLS `SignatureScheme` code point), `signature` (hexadecimal, at most 1024 bytes) over `"arcen-broker-pair-v1" 0x00 nonce 0x00 pier_identity`, `pier_identity` being the Pier's `spki-sha256:<hex>` identity of the key the broker dialled. |
| `broker_paired` | Pier → broker, control | `status_token {token, valid_secs}` (ADR 0033). The Pier then closes. |

The Pier answers `broker_pair_begin` only on a connection that stated the
`broker_pair` purpose (below), and only when a pending fingerprint matches
and the connection comes from the same source address the session came
through, and only when no other broker is paired. In every other case, and for
a bad proof, it closes with no message, after the same floor time as a status
question (250 ms). The certificate's SHA-256 must equal the pending
fingerprint and the signature must verify under that certificate's public key.
A pending entry lives 10 minutes; a Pier holds at most 4, dropping the oldest.
The first broker to complete pairing wins; the administrator's
`paired-peers revoke-all` (or revoking the broker's token) frees the Pier.

---

### Confirmed change of account (protocol v3, additive, capability-gated)

A Deck whose account authenticated may find another account's session
holding the workstation with no remote client attached to it. Such a Pier
may offer to sign that account out gracefully (ADR 0025 §13). The offer
reaches only a Deck that asked for it: `AuthResponse.account_switch_v1 =
true` (`#[serde(default)]`, omitted when false). An older Pier ignores it.
Nothing destructive is inferred from silence. No version bump.

The capability also gates three refusal codes that came with it (ADR 0025
§7, `ConsoleRefusal::since_account_switch_v1`): `console_remote_state_unknown`,
`console_switch_in_progress` and `console_signing_out`. A Pier sends them
only to a Deck that set `account_switch_v1`. An older Deck never sets it
and keeps the refusal it has always had: `console_other_user*` for another
account's session, whatever is attached to it and whether a change of
account is pending, `console_in_use_other_product` (older than the
capability) for its own desktop while the product that holds it uses it, and `console_session_changed` when its own session is
being signed out (`HandoverRefusal::console_refusal`).

| Rust type | Wire `type` | Direction, lane | Fields |
|---|---|---|---|
| `AccountSwitchOfferMsg` | `account_switch_offer` | Pier → Deck, control | `offer_id` (64 lowercase hexadecimal characters: a one-use 32-byte nonce), `expires_in_secs` (`1..=600`). Sent in place of `auth_result`, after the Deck's credentials and account policy passed. Names no account and shows nothing of the other session. |
| `AccountSwitchReplyMsg` | `account_switch_reply` | Deck → Pier, control | `offer_id`, `choice`: `confirm` or `cancel`. Any other choice fails to parse and never confirms. |
| `AccountSwitchResultMsg` | `account_switch_result` | Pier → Deck, control | `offer_id`, `outcome`: `signed_out`, `cancelled`, `expired`, `stale`, `rejected`, `logout_vetoed`, `logout_timed_out`, `logout_failed`, or `unknown` (`#[serde(other)]`). |

`validate()` on each checks its `type` and `offer_id`, and the offer its
lifetime; `Debug` redacts `offer_id`.

The exchange, on one connection:

1. Deck → `auth_response` with `account_switch_v1 = true`.
2. Pier → `account_switch_offer`. The Deck shows Cancel (the default) and
   Sign out and continue.
3. Deck → `account_switch_reply`. Leaving, or not answering before the
   offer expires, cancels.
4. Pier → `account_switch_result`. On `signed_out` the other account's
   session ended (proved) and the Pier signs the Deck's account in, then
   sends `auth_result`; every other outcome changes no session, or stops a
   logout an application refused, and the Pier closes the connection.

A Pier revalidates immediately before it asks for the logout: the same
native session (account, id, boot, generation), still no remote client
attached, the same ownership epoch. A returning client, an expired, replayed
or mismatched `offer_id`, a reply from another connection, or a Pier restart
makes the offer void. The logout is the operating system's graceful one; it
is never forced (`arcen_session::session_handover`).

### Broker conversation (protocol v5, additive, capability-gated; ADR 0034)

A broker is an Arcen endpoint a Deck signs in to once; it lists the machines
the user may open. It is an ordinary QUIC connection (UDP 18444, the same TLS,
the broker's certificate pinned on first use like a Pier's). Its
`server_hello` carries `device_capabilities.broker_v1 = true`
(`BROKER_V1_CAPABILITY`); a hello without it is not a broker and the Deck
sends nothing.

| Rust type | Wire `type` | Direction, lane | Fields |
|---|---|---|---|
| `BrokerSignInMsg` | `broker_sign_in` | Deck → broker, control | `username` (1..=256 bytes, no control characters), `password` (1..=1024 bytes). `Debug` redacts the password. |
| `BrokerMachinesMsg` | `broker_machines` | broker → Deck, control | `machines`: at most 256 of `{id, name, server_name, status}`. `id` is 1..=64 bytes and unique in the list; `name` is 1..=128 bytes of printable text; `server_name` is a DNS name of at most 253 bytes; `status` is `ready`, `in_use` or `unreachable` (`#[serde(other)]`: a status a Deck does not know reads as `unreachable`). Sent after a sign-in and again whenever the set or a status changes; each list replaces the one before. |
| `BrokerRefusedMsg` | `broker_refused` | broker → Deck, control | `reason` (1..=240 bytes, no control characters), in words a user can read. The broker closes the connection after it. |

Opening a machine is not a message. The Deck dials the broker's address with
TLS server name (SNI) set to the machine's `server_name`. The broker forwards
that connection to the machine without decrypting it. The Deck then pins and
checks the machine's own certificate under `server_name` exactly as on a
direct connection, and signs in to the machine with the same username and
password. A Pier changes nothing: it sees an ordinary Deck.

A Deck that receives a list that fails `validate()`, or a `broker_machines`
or `broker_refused` before it sent `broker_sign_in`, ends the conversation.
Connect is offered for `ready` and `in_use` only.

### Sharing one display through a paired broker (additive; ADR 0037)

A Deck user in a session may share one display with people a paired broker
serves. Additive: a Pier that does not know these messages never sends
`share_available`, so no Deck shows a Share button for it, and it refuses
`flags` = 4 as it refuses any unknown purpose. Nothing here changes what the
operator's Deck receives.

A Pier sends `share_available` only for a signed-in desktop session, never for a login or pre-sign-in screen.

**Session, control lane (Deck ↔ Pier).**

| Message | Direction | Fields |
|---|---|---|
| `share_available` | Pier → Deck | `available` (bool), optional `reason` (1..=240 bytes of printable text, only with `available: false`). True: show the Share button. False with a `reason`: show it disabled and say the reason. False without one: hide it. Sent after the session is set up, and again when the answer changes. |
| `share_start` | Deck → Pier | `session_monitor_id` (1..=65535), a display the session is served. |
| `share_started` | Pier → Deck | `share_id` (32 lowercase hexadecimal characters, 128 random bits, bound to the session, the monitor and the paired broker), `session_monitor_id`, optional `replay` (true only on a start the Pier says again to reconcile after lost texts; a Deck that knows the share ignores it, one that does not adopts it; absent otherwise). |
| `share_refused` | Pier → Deck | `reason` (1..=240 bytes, in words), optional `session_monitor_id` (the display of the `share_start` it answers, 1.., so a Deck can match a late or replayed refusal to its own request; absent when the Pier cannot say, for example a refusal lost with the text queue or an unreadable request). |
| `share_stop` | Deck → Pier | `share_id`. |
| `share_ended` | Pier → Deck | `share_id`, `reason`: `stopped`, `signed_out`, `locked`, `disconnected`, `session_ended`, `monitor_left`, `blocked`, `broker_detached`, `broker_unpaired`. A reason a Deck does not know reads as `other`. |

**Share connection (broker → Pier).** The broker dials the Pier with the
`share` purpose. The first record is `share_attach {status_token, share_id}`.
The Pier accepts only if, checked in this order, the token is the paired
broker's valid ADR 0033 token, the connection comes from the address the
session came from, `share_id` is live and no other connection is attached to
it. Anything else is closed with no message after the 250 ms floor of ADR
0033. After an accepted attach the Pier sends the ordinary `lane_attachment`
grant (ADR 0014), so the connection's lanes work as a Deck's do, and then:

- **Where the records ride.** On the media lanes the Pier opens, never on the
  control lane (whose frames are bounded at 1 MiB): every picture and cursor
  record (video access units, canvas operations, refinement, the cursor image
  and position) on the **video** lane in the order the operator's lane accepted
  them, audio on the **audio-output** lane. Each record is one length-prefixed
  lane frame (at most 64 MiB on the video lane, so the largest legal key frame
  or canvas reset fits; audio keeps its own, much smaller, frame bound); a Pier queues up to one such record plus 8 MiB per share before it
  drops to the next key frame. `share_stats` stays on the control lane.

- the display's own records (on the lanes above), byte for byte what the
  operator's Deck receives for that monitor: the video access units (with their frame headers), canvas
  operations, still-image refinement, the cursor position update, and the
  session's audio, each as one binary record in the same framing as on the
  operator's lanes. Nothing is decoded, converted or re-encoded;
- `share_stats` once a second: `sent_records`, `sent_bytes`,
  `dropped_to_key_frame` (times the share fell behind and dropped to the next
  key frame), `dropped_records`, `queue_depth`, `skipping`.
  The Pier sends the same record, with `share_id` (always present there), to
  the Deck on the session control lane once a second while the share lives,
  zeros until a broker attaches, so
  the Deck can show one row per share. On the share connection `share_id` is
  optional.

**Which monitor, and what a share carries.** `session_monitor_id` of a share
is the id the video, canvas and cursor-position records name. A session
without `multi_monitor_v1` serves one stream whose records use 0; the wire
forbids 0 as a session monitor id, so that stream is shared as session monitor
**1** (`arcen_protocol::share::share_monitor_id`; the Pier and the Deck both
map with it). Canvas operations and still-image refinement exist only for the
primary display (a single stream), so a share of another display carries none.
The latest cursor image (`0x50`) is sent first when a share attaches, and again
when it resumes after dropping to a key frame, before any cursor position
(`0x51`).

The broker may send only `share_keyframe_request` and `share_detach` (text
records of at most 4096 bytes); every other record, of any kind (binary, ping,
pong, close or other text), closes the connection. A
share starts at a key frame; after it falls behind, it resumes at one. A
key-frame request is honoured at most once every 2 seconds per share and is
coalesced with the operator's own requests.

**Broker conversation (Deck ↔ broker, ADR 0034).**

| Message | Direction | Fields |
|---|---|---|
| `broker_share_offer` | Deck → broker | `server_name` (the machine's, as listed), `share_id`, `display {session_monitor_id, name, width_px, height_px, codec, chroma, bit_depth, transfer?, primaries?, range?}` as the Deck received them. |
| `broker_share_watcher` | broker → Deck | `share_id`, `watcher_id` (1..=64 bytes), `name` (1..=128 bytes). |
| `broker_share_watcher_decision` | Deck → broker | `share_id`, `watcher_id`, `allow`. |
| `broker_share_watcher_remove` | Deck → broker | `share_id`, `watcher_id`. |
| `broker_share_end` | Deck → broker | `share_id`. |

A Pier logs share start, attach, refusal (one reason token), end and its
cause; never a token or a whole `share_id`.

---

### QUIC lane preface v1 (dormant, ADR 0014)

`arcen_protocol::lanes` defines the target transport layout: one QUIC stream
per role, each starting with a fixed 36-byte preface (big-endian):

| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | 4 | magic | `ARLN` |
| 4 | 2 | version | `LANE_PROTOCOL_VERSION` = 1 |
| 6 | 1 | role | 1 control, 2 video, 3 audio_output, 4 input_cursor, 5 microphone, 6 bulk_aux |
| 7 | 1 | flags | reserved, zero |
| 8 | 8 | attachment generation | zero for control, nonzero otherwise |
| 16 | 4 | lane generation | nonzero, strictly increasing per role |
| 20 | 16 | binding | zero for control; the Pier-issued binding otherwise |

After authentication the Pier sends `lane_attachment`
(`lane_protocol_version`, `attachment_generation`, `binding` as 32 lowercase
hex digits, `roles`) on the control lane; unknown fields are rejected. Media
lanes carry the audio priority stream's framing: each binary frame prefixed
by its `u32` length. A lane endpoint that meets the legacy
`arcen-direct-v1\0` preface or another lane version closes with application
code `0x41524C01` and a readable reason. No product sends any of this yet;
`PROTOCOL_VERSION` moves to 5 when products switch.

### Exact still image — lossless refinement v1 (protocol v5, additive, capability-gated; ADR 0016)

Live from the first slice: a Linux Pier serving an Xorg depth-30 Grading or
HDR session to one monitor, and the macOS Deck. The records and the
capability are `arcen_protocol::refine`. All binary headers are big-endian;
`monitor_id`, `topology_generation` and `stream_epoch` mean what they mean in
the region video v1 header (they name the refinement scope; legacy
single-monitor video frames keep their own header). Every record carries a
nonzero `refine_generation`.

**Capability (additive, serde-default).** `AuthResponse.lossless_refine_v1`
(`{domains: ["rgb", "ycbcr"], codecs: ["delta-zstd1"]}`; a Deck that lists
only `rgb` is never sent Y′CbCr tiles): sent at authentication
because the Pier starts its encoder before the hellos, and only while the
Deck's user switch (**Exact still image**) is on; omitted otherwise and by
older Decks. `ServerHelloMsg.lossless_refine` (`{state: "on"|"off", reason?,
domain?, bit_depth?, codec?, still_ms?, max_mbps?}`) is sent only to a Deck
that asked; `reason` is a stable token (`operator_off`, `eight_bit`,
`not_444`, `zero_copy_capture`, `ycbcr_source_not_yet`, `deck_unsupported`,
`deck_eight_bit_fallback`, `multi_monitor`, `not_compiled`); an unknown
`state` reads as off. A Pier lists the `refine` lane role (7) in
`lane_attachment.roles` **only** when the shared plan is on for a Deck that
asked: an older Deck's grant validator refuses an unknown role token and a
role list as long as its own role table. `RefineFence`/`RefineBarrier` are
sent on the video lane only when `refine` was granted, and a Deck processes
refinement records only for a connection that asked and whose Pier offered
it.

**Forwarding rule.** A Pier writes a fence or barrier immediately before the
access unit it describes. When its send queue drops or suppresses access
units, their records are not dropped: before the next access unit it sends,
it writes the newest barrier among them (if any) and one fence with the
union of their invalidations under the newest fence number
(`arcen_media::refine::carry`).

| Type | Name | Lane | Purpose |
|---|---|---|---|
| `0x0A` | `RefineFence` | video | precedes **every** access unit of a monitor while refinement is granted; source fence + invalidated blocks |
| `0x0B` | `RefineTiles` | refine (7) | one lossless rectangle |
| `0x0C` | `RefineDigest` | refine (7) | canonical digest of the covered blocks at a fence |
| `0x0D` | `RefineBarrier` | video | starts a refinement generation (ordered reset) |

Common prefix, 24 bytes: `frame_type u8`, `version u8` (= 1),
`monitor_id u16`, `topology_generation u64`, `stream_epoch u64`,
`refine_generation u32`.

`RefineFence` (`0x0A`): prefix, `fence u64` (strictly increasing within a
generation), `block_count u32` (the monitor's 16×16 grid), `run_count u32`,
then `run_count × (start u32, len u32)` ascending, non-overlapping,
non-empty runs of invalidated block indices, all `< block_count`.

`RefineBarrier` (`0x0D`): prefix (with the **new** generation), `reason u8`
(1 start, 2 recovery, 3 geometry, 4 contract, 5 reset request, 6 re-enable),
contract `domain u8` (1 rgb, 2 ycbcr), `depth u8`, `transfer u8`,
`primaries u8`, `matrix u8` (H.273 `matrix_coefficients` of Y′CbCr codes:
1 BT.709, 6 BT.601, 9 BT.2020 NCL; 0 for rgb), `range u8` (0 limited,
1 full), `chroma u8` (2 = 4:4:4),
`source_width u32`, `source_height u32` — 40 bytes.

`RefineTiles` (`0x0B`): prefix, `valid_from_fence u64`, `domain u8`,
`depth u8`, `codec u8` (1 = `delta-zstd1`), reserved `u8` zero, `x u16`,
`y u16`, `width u16`, `height u16`, `payload_len u32`, payload — header 48
bytes. `x`, `y` are multiples of 16 in visible source pixels; `width ≤ 256`,
`height ≤ 64`, multiples of 16 except at the source's right/bottom edge.
`width × height × 6 ≤ 98,304` and `payload_len ≤ 131,072`, both checked
before any allocation.

`delta-zstd1` payload: one Zstandard frame whose declared content size is
exactly `width × height × 6`, window ≤ 128 KiB, no dictionary, no skippable
frame, no trailing bytes. Content: for each plane (R′, G′, B′; Y′, Cb, Cr
for a `ycbcr` tile) the residual
of each code against its left neighbour (the pixel above for a row's first
pixel, zero for the tile's first), modulo `2^depth`, zigzag-folded; written
as `width × height` low bytes then `width × height` high bytes, plane by
plane.

A barrier is authoritative: a Deck starts over on every barrier it reads
on the video lane. A fence whose identity differs from the current
generation, that goes backwards, or that names another grid clears the
monitor and is answered with `refine_reset`. A barrier that repeats the
current identity with another source size is refused.

`RefineDigest` (`0x0C`): prefix, `fence u64`, `digest [u8; 16]` (canonical
digest v1, ADR 0016 R4, XXH3-128 little-endian), `covered_count u32`,
`run_count u32`, runs as in `RefineFence`.

Control (session JSON, control lane, only after a `refine` grant): Deck →
Pier `refine_reset {monitor_id, stream_epoch, reason}` (start a new
generation) and `refine_control {monitor_id, enabled}` (stop or resume tiles
for a monitor, for example when the Deck falls back to eight-bit
presentation).

### Canvas v1 (protocol v5, additive, capability-gated; ADR 0028)

The records, capability and messages are modelled in
`arcen_protocol::canvas`. Every Pier's software loop sends them to a Deck
that offers `canvas_v1`; no Deck offers it yet. The checks
that need the canvas size belong to the shared state owner
(`arcen_media::canvas::CanvasState`), which every receiver must use. A Deck keeps one
persistent eight-bit canvas per monitor and applies ordered commands to it;
the Pier keeps a bit-exact mirror (lossless commands) of the same canvas.

**Capability (additive, serde-default).** `AuthResponse.canvas_v1`
(`{max_canvas_px, max_surfaces_per_monitor, cache_bytes, cache_slots,
tile_codecs: ["delta-zstd1"]}`): sent at authentication, only by a Deck that
implements canvas v1 and has it on. A Pier clamps it to the protocol bounds
(`CanvasCapability::terms`: canvas side ≤ 16,384, surfaces ≤ 4, cache ≤ 1 GiB
and ≤ 65,536 slots) and refuses it without `delta-zstd1`, without a surface
or with a canvas smaller than one block. `ServerHelloMsg.canvas`
(`{state: "on"|"off", reason?, tile_codec?, cache_bytes?, cache_slots?,
max_surfaces_per_monitor?, monitors: [{monitor_id, state, reason?}]}`) is sent
only to a Deck that asked; terms never exceed the Deck's, and the Deck enforces
the ones stated (an omitted term is the Deck's offer, a zero cache budget or
zero slots is no cache: `CanvasStatusMsg::effective_terms`); at most 16 distinct
monitors are listed, reasons are lowercase tokens of at most 32 bytes
(`CanvasStatusMsg::validate`); an unknown `state` reads as off. Canvas
records arrive only for a monitor listed `on`. No lane role is added.

**Record `0x0E` (`Canvas`), video lane, reliable.** It is never a datagram
and never dropped on its own: a sender that must discard canvas records
discards the rest of the generation and starts a new one with a reset
(reason 2). Common prefix, 26 bytes: `frame_type u8` (0x0E), `version u8`
(= 1), `kind u8` (1 reset, 2 frame), reserved `u8` zero, `monitor_id u16`,
`topology_generation u64`, `stream_epoch u64`, `canvas_generation u32`
(nonzero). The whole record is at most 16 MiB, checked first.

Reset (kind 1), 38 bytes: prefix (with the **new** generation), `reason u8`
(1 start, 2 recovery, 3 geometry, 4 reset request), `format u8` (1 = opaque
BGRA8, the desktop's own sRGB-coded values), reserved `u16` zero,
`width u32`, `height u32` (1..=16,384; the largest canvas is exactly the
largest grid, 2^20 blocks). A reset clears the canvas to
opaque black, closes every surface and empties the cache.

Frame (kind 2): prefix, `fence u64` (nonzero, strictly increasing within a
generation), `timestamp_ms u32` (wire clock), `block_count u32` (the
canvas's 16×16 grid, 1..=2^20, equal to the generation's),
`command_count u32` (≤ 65,536 and ≤ what the record can hold at 10 bytes a
command, checked before the list is allocated), then the commands. A frame
is applied whole, in order, before the canvas is presented. The area a
frame's commands write (every `Fill`, `Copy`, `Tile`, `CacheStore` and
`CachePaint` rectangle and every block a `SurfacePaint` lists) is at most
four times the canvas area (`MAX_FRAME_AREA_FACTOR`); the state owner
refuses a frame above it.

Command: `type u8`, reserved `u8` zero, `length u32`, then exactly `length`
bytes of body. An unknown type, a nonzero reserved field, an unknown flag or
a body of the wrong length refuses the record. Rectangles are
`x u16, y u16, width u16, height u16`, nonempty and inside 16,384 × 16,384;
the receiver's state owner also checks them against the canvas. "Grid" means the origin
is a multiple of 16 and each size is whole blocks unless it ends at the
canvas's right or bottom edge.

| Type | Command | Body |
|---|---|---|
| 1 | `Fill` | rect (any pixels), `r u8, g u8, b u8`, reserved `u8` — 12 bytes |
| 2 | `Copy` | source rect, `dst_x u16, dst_y u16` — 12 bytes; overlap allowed (as if through a temporary) |
| 3 | `Tile` | rect (grid, ≤ 256 × 64), `codec u8` (1 = `delta-zstd1`), `depth u8` (= 8), reserved `u16`, payload (1..=131,072 bytes, the rest of the body) |
| 4 | `CacheStore` | `slot u32` (< 65,536), rect (grid, ≤ 256 × 64) — 12 bytes; canvas pixels into the slot |
| 5 | `CachePaint` | `slot u32`, `dst_x u16, dst_y u16` (multiples of 16) — 8 bytes |
| 6 | `CacheEvict` | `slot u32` — 4 bytes |
| 7 | `SurfaceOpen` | `surface u8` (< 4), `codec u8` (1 = H.264 Constrained Baseline 4:2:0 8-bit, Annex-B), reserved `u16`, `width u16, height u16` (even, ≤ 8,192, ≤ 139,264 macroblocks) — 8 bytes; opens or replaces the surface, whose next paint is an IDR |
| 8 | `SurfaceClose` | `surface u8`, reserved `[u8; 3]` — 4 bytes |
| 9 | `SurfacePaint` | `surface u8`, `flags u8` (bit 0 IDR), reserved `u16`, dest rect (grid, any size), `run_count u32`, runs as in `RefineFence` (`< block_count`, inside dest), `au_len u32` (1..=8 MiB, exactly the rest of the body), one access unit |

`Tile` payloads are refine's `delta-zstd1` at depth 8: planes R′, G′, B′,
each residual modulo 256 zigzag-folded and written as the low-byte plane
then the (all-zero) high-byte plane; expanded size `width × height × 6`
≤ 98,304, checked before decoding. A `SurfacePaint` with no runs is decoded
(it stays in the prediction chain) and paints nothing; with runs, those
blocks take the decoded picture scaled from the surface size to the dest
rect. Lossless commands (`Fill`, `Copy`, `Tile`, `Cache*`) are exact; a
surface paint is lossy.

Admission on the Deck: a single-monitor session's records name monitor 0
with topology generation and stream epoch 0, as its legacy video records; a
multi-monitor session's records pass region-frame admission (the committed
topology generation, a monitor of the roster, that monitor's stream epoch).
A record that is not admitted is dropped as stale without touching the
canvas.

Control (session JSON, control lane, only for a monitor the hello listed
`on`): Deck → Pier `canvas_ack {monitor_id, generation, fence,
unprocessed_bytes, decode_ms_p95}` (flow control only, never correctness;
once per presented frame, and at least every 250 ms while frames
arrive) and `canvas_reset_request {monitor_id, generation,
reason}` (the Pier answers with a reset, reason 4).

## Auth

- `auth::hash_password(password, challenge)` = `sha256(f"{password}:{challenge}")`
  hex (64 chars). Golden-locked in tests.
- `auth::generate_challenge()` = 64 hex chars from 32 OS-random bytes
  (`secrets.token_hex(32)` equivalent). Host-issued.

---

## Session state machine (`fsm`)

Client states, server states, the client transition table, and the allowed
client/server state pairs (`ALLOWED_PAIRS`, `is_state_pair_allowed`) mirror the
legacy `common/session_fsm.py` contract.

---

## Changelog

- **2026-12-19 — share records ride media lanes (additive)** — The records of
  a share connection travel on the video lane (64 MiB frames) and the
  audio-output lane (its own frame bound), not the 1 MiB control lane (`arcen_session::share_driver`, ADR
  0037).

- **2026-12-19 — sharing one display through a paired broker (additive)** —
  Add the connection purpose `share` (`flags` = 4) and the messages
  `share_available`, `share_start`, `share_started`, `share_refused`,
  `share_stop`, `share_ended`, `share_attach`, `share_keyframe_request`,
  `share_detach`, `share_stats` and the broker conversation's
  `broker_share_offer`, `broker_share_watcher`,
  `broker_share_watcher_decision`, `broker_share_watcher_remove` and
  `broker_share_end` (`arcen_protocol::share`, ADR 0037). No
  protocol-version bump.

- **2026-12-18 — protocol v5 additive broker conversation** — Add the
  `broker_v1` hello capability and `broker_sign_in`, `broker_machines` and
  `broker_refused` (`arcen_protocol::broker`, ADR 0034). A machine is opened by
  an SNI-routed dial of the broker's address, not by a message. No
  protocol-version bump.

- **2026-12-18 — a Pier's clock claim (additive)** — Add
  `ServerHelloMsg.clock` (`source` `ntp`, `server`, `synced`, optional
  `offset_ms`), omitted when the Pier's `pier.json` names no `time.ntp_server`
  and from older Piers, and the same claim on `HealthStatsMsg.clock` in every
  health window. No frame field changes: the header's `timestamp_ms`
  (ADR 0026) is the Pier's wall clock. No version bump (ADR 0035).

- **2026-12-18 — connection purpose (additive)** — The control preface's
  reserved `flags` byte states the purpose (`session`, `status`, `pair`,
  `broker_pair`) before any prompt; a Pier serves a peer purpose without
  attaching anything (ADR 0033 item 11, ADR 0036). Zero is unchanged. No
  version bump.

- **2026-12-18 — pairing on the first sign-in through a broker (additive)** —
  Add the messages `via_broker`, `broker_pair_begin`, `broker_pair_challenge`,
  `broker_pair_proof` and `broker_paired` (ADR 0036). Nothing is sent unless a
  Deck signed in through a broker. No version bump. Needs Shared/Architecture
  and Release/Security review.

- **2026-12-18 — paired-peer status (additive)** — Add
  `AuthResponse.purpose` (`pair`), `AuthResponse.status_token_requested`,
  `AuthResult.status_token` and the messages `status_query` and `status`
  (ADR 0033). Nothing is sent unless a peer asks. No version bump. Needs
  Shared/Architecture review.

- **2026-12-14 — input revision 5** — Distinguish pixels from wheel
  fractions, negotiate gesture and button support, and require the same input
  revision on both ends. The QUIC lane envelope is unchanged (ED-0007).

- **2026-12-01 — lock states a host reconciles (additive)** — Add
  `InputCapabilitiesMsg.lock_states` (omitted while unknown) and
  `supports_lock_states_v1`. A client states `caps_lock_on` only to a host
  that says `available`. No version bump.
- **2026-11-26 — confirmed change of account (additive, capability-gated)**
  — Add `AuthResponse.account_switch_v1` (default `false`, omitted when
  false) and the control messages `account_switch_offer`,
  `account_switch_reply` and `account_switch_result`. Only a Deck that sets
  the capability is ever sent an offer; older peers keep today's refusal.
  No product sends them yet. No version bump. Needs Shared/Architecture
  review.

- **2026-11-19 — PC keys a host injects (additive)** — Add
  `InputCapabilitiesMsg.pc_keys` (`PcKeysMsg`, omitted while unknown):
  Insert, Print Screen, Scroll Lock, Pause and Menu availability and the
  highest function key a host injects. Older peers ignore it; a client
  reads an older host's silence by its platform. No version bump. Needs
  Shared/Architecture review.

- **2026-11-18 — canvas v1 (additive, capability-gated, not yet enabled)**
  — `AuthResponse.canvas_v1`, `ServerHelloMsg.canvas`, record `0x0E`
  (reset and frame), `canvas_ack` and `canvas_reset_request` are modelled
  in `arcen_protocol::canvas` (ADR 0028); no product sends them. Frame type
  `0x02` (a partial-frame type no product sent) is removed and reserved; a
  peer reading it treats it as an unknown frame type. No version bump.
- **2026-11-13 — Y′CbCr tiles in use (values only, no format change)** —
  A macOS Pier refines its `xf44` Grading and HDR captures in the `ycbcr`
  domain (2), already defined: barriers carry the codes' matrix and range,
  tiles and digests carry planes Y′, Cb, Cr. The macOS Deck advertises
  `ycbcr` beside `rgb`, composites such tiles only over a picture with the
  same matrix and range, and verifies them to level 2 (the rendered pixel
  is the matrix of the code). A Deck that lists only `rgb` gets
  `deck_unsupported`. No version bump.
- **2026-11-13 — exact still image live (additive, capability-gated)** —
  `AuthResponse.lossless_refine_v1` (Deck → Pier, replaces the drafted
  `ClientHelloMsg` placement: the encoder starts before the hellos) and
  `ServerHelloMsg.lossless_refine`; the `refine` lane, records `0x0A`–`0x0D`
  and `refine_reset`/`refine_control` are now sent between a Linux Pier and
  the macOS Deck when both sides switch it on. Older peers omit or ignore
  every field and never see the role or the records. No version bump.

- **2026-11-09 — lossless refinement v1 (DRAFT, not live)** — Records
  `0x0A`–`0x0D`, the `refine` lane role and the `lossless_refine_v1`
  capability are modelled in `arcen_protocol::refine`; no product sends them.
  The grant lists `refine` only for a Deck that advertised the capability.
  No version bump.
- **2026-11-09 — path MTU in the host-measured path (additive)** — Add
  `PathQualityMsg.mtu_bytes` and `PathQualityMsg.black_holes`, both
  `#[serde(default)]` integers. Older Decks ignore them; older Piers omit
  them and the Deck shows no MTU. No version bump.
- **2026-11-09 — sRGB-coded SDR (additive)** — Add
  `ClientVideoCapabilitiesMsg.srgb_transfer` and
  `ClientHelloMsg.supports_srgb_transfer` (default `false`, omitted when
  false). A Windows Pier serves ten-bit Grading as `srgb` to a client that
  sets it. No version bump.
- **2026-11-09 — committed text on Windows and Xorg hosts (no wire change)**
  — The Windows Pier and Linux Xorg sessions now advertise `text_commit` and
  `text_commit_unicode`; Paste as Keystrokes and Characters mode use the
  existing messages. `arcen_protocol::keys` gains `KEY_ESCAPE`, `KEY_TAB`
  and `KEY_RETURN` (existing Qt identifiers). No version bump.

- **2026-11-08 — pointer-only Meta release mask (additive)** — Add
  `InputCapabilitiesMsg.meta_pointer_mask` (default `Unknown`) and
  `supports_meta_pointer_mask_v1`. No version bump.
- **2026-11-08 — host platform and extended keys (additive)** — Add the
  optional `ServerHelloMsg.platform` with `host_platform()`/`HostPlatform`,
  `InputCapabilitiesMsg.extended_keys` (default `Unknown`) with
  `supports_extended_keys_v1`, and the `keys` module with
  `KEY_ALTGR = 0x01001103` and `KEY_INTL_BACKSLASH = 0x01001104`. Older peers
  ignore the new hello fields and never receive the new key identifiers; no
  version bump. Needs
  Shared/Architecture review.
- **2026-11-08 — cursor images from X11 and Windows Piers** — No wire
  change: the `CursorUpdate` record, `cursor_image_v1` and the lane cache are
  unchanged. X11 and Windows Piers now send records, the agent/relay split is
  specified above, and `CursorImageCache` moved to `arcen_protocol::cursor`.
- **2026-11-08 — host-measured QUIC path (additive)** — Add
  `HealthStatsMsg.path` (`PathQualityMsg`): congestion controller, smoothed
  and minimum RTT, cwnd, and per-window sent/lost packets, congestion events
  and wire bytes, measured by the host. Optional and omitted when absent; no
  version bump.
- **2026-10-18 — host cursor images (additive)** — Add
  `FrameType::CursorUpdate = 0x50` on the input/cursor lane
  (`arcen_protocol::cursor`), `AuthResponse.cursor_image_v1` and its
  `ClientHelloMsg` echo, and `CursorModeResultMsg.cursor_images`. All new
  fields default to `false` and are omitted when false, so older peers see
  byte-identical messages; `wire::PROTOCOL_VERSION` stays 5. Older Decks
  never receive the record and keep the `cursor_shape` names.
- **2026-10-18 — committed text** — Additive, no version bump:
  `InputCapabilitiesMsg.text_commit` / `text_commit_unicode` (default
  `Unknown`), `TextCommitMsg.sequence` and `validate()`, new host notices
  `text_commit_result` and `host_keymap` on the input/cursor lane, the
  `TextRefusalReason` vocabulary, and `supports_text_commit_v1`. Needs
  Shared/Architecture review.
- **2026-10-17 — dormant QUIC lane contract (ADR 0014)** — Add
  `arcen_protocol::lanes`: role table, fixed 36-byte lane preface v1,
  `lane_attachment` grant DTO, and legacy/other-version classification.
  Nothing is sent by any product, so `wire::PROTOCOL_VERSION` stays 4; it
  becomes 5 in the change that switches Deck and Pier to lanes, with no
  legacy single-stream fallback.
- **2026-09-28 — `AuthResult.session_setup_failed`** — Additive, defaulted
  `bool`, omitted when false; `wire::PROTOCOL_VERSION` unchanged. A Windows
  Pier sets it on every refusal after the credentials were verified, so a
  failed display, encoder or session agent no longer reaches the Deck as
  "authentication failed". Older peers ignore it and see the same message.
- **2026-08-09 — input-v4 region-input-v1 cutover** — Bump
  `input_protocol_version` 3 -> 4 (`wire::PROTOCOL_VERSION` remains 3) and add
  additive `InputCapabilitiesMsg.region_input`. Match My Layout requires both
  peers to prove v4 plus `region_input=available`; Deck serializes
  `region_pointer_enter|leave|motion|button|scroll` and `region_pen_event`
  directly, with no `server_x`/`server_y`. Linux and Windows Pier consume
  those commands through their shared region-state/coordinate adapters and
  reject capability downgrade. The temporary desktop-coordinate adapter is
  limited to non-region single-monitor compatibility sessions.
- **2026-07-28 — protocol v3 additive input-v3 negotiated typed pen** — Bump
  `input_protocol_version` 2 -> 3 (`wire::PROTOCOL_VERSION` unchanged at 3).
  Add six additive `#[serde(default)]` pen fields to `InputCapabilitiesMsg`
  (`pen`, `pen_pressure`, `pen_tilt`, `pen_rotation`, `pen_eraser`,
  `pen_proximity`), mirroring `arcen_input::InputCapabilities`'s pen truth;
  `unknown` never authorizes typed pen. Add `PenToolMsg` (`tip` \| `eraser`)
  and `PenEventMsg`/`PEN_EVENT` (`"pen_event"`) carrying normalized `x`/`y`,
  `-1`-sentinel `server_x`/`server_y`, `pressure`, `tilt_x_degrees`/
  `tilt_y_degrees`, `rotation_degrees`, `tool`, `in_proximity`/`touching`, a
  `buttons` bitset, and the shared `sequence`/`timestamp_ns`/`coalescable`
  metadata. Field ranges are enforced by `PenEventMsg::validate()` (not a
  custom `Deserialize`); a product must call it before converting, advancing
  its input sequence, or injecting native input. Keep the wire DTOs in
  `arcen-protocol` and the canonical `arcen_input::PenEvent` in `arcen-input`
  with no new protocol-to-input crate dependency; product adapters perform
  the checked conversion. Supersedes the deferred legacy `pen_event`/
  `pen_proximity` Tier-B pair. Add golden/round-trip, minimal-JSON-default,
  malformed/out-of-range-`validate()`, and input-v2-peer-never-authorized
  tests.
- **2026-07-25 — protocol v3 client QoS/network telemetry final review
  fixes** — Raise `mtu`'s upper bound from `65,535` to `65,536` bytes: Linux
  `lo` and current Windows loopback adapters both truthfully report exactly
  `65,536`, one past the 16-bit Ethernet/jumbo-frame ceiling, so the
  defensive `u32` range must include it rather than reject/clamp it. Correct
  the contradictory "only non-sensitive facts cross the wire" wording:
  freeze the requirement that raw SSID is a sensitive network/location
  identity whose local OS read permission is not, by itself, authorization to
  disclose it to a remote host — the wire `ssid` field may only be populated
  under explicit local Deck/operator disclosure policy, defaults to omitted,
  and disclosed values in support exports must still be pseudonymized. No
  platform/policy behavior implemented yet; this only freezes the wire-level
  requirement.
- **2026-07-25 — protocol v3 additive client QoS/network telemetry review
  fixes** — Replace floats with `Eq`-safe integer/enum wire types across
  `ClientQosSampleMsg`/`ClientNetworkSnapshotMsg` and restore
  `HealthPingMsg`'s full `Eq` derive. Validate all client QoS/network facts on
  untrusted deserialization via a private wire shape + constructor: reject
  zero link rate, out-of-range MTU (`576..=65_535`)/RSSI (`-127..=0` dBm),
  Wi-Fi-only facts on non-Wi-Fi interfaces, empty/oversized/control-character
  SSIDs, and zero/out-of-range `SampleWindowSecs` (`1..=3600` s, shared by
  `ClientQosSampleMsg` and `HealthStatsMsg`). Align `NetworkInterfaceKind`
  (`ethernet | wifi | cellular | vpn | loopback | other`) and `NetworkScopeMsg`
  (`lan | wan`) exactly with `arcen-telemetry::NetworkSnapshot`'s vocabulary
  (added `loopback`, renamed `internet` to `wan`, dropped the `unknown`
  fallback variants and the `status` field). Correct SSID privacy language:
  it is a sensitive network/location identity requiring applicable
  permission/consent and default export redaction, not a cosmetic label.
- **2026-07-24 — protocol v3 additive client QoS/network telemetry** — Add
  `ClientHelloMsg.network_snapshot`, `HealthPingMsg.client_telemetry`
  (`ClientTelemetrySnapshotMsg` = `ClientQosSampleMsg` + `ClientNetworkSnapshotMsg`),
  and `HealthStatsMsg.health_state`/`sample_window_secs`. Reuse the existing
  `HealthPingMsg.sequence`/`HealthPongMsg.sequence` pair for RTT — no new
  sequence mechanism. Bounded `NetworkLabel` (64 UTF-8 bytes, no control
  characters) covers SSID/status; every new field is optional and absent means
  unavailable/legacy, never zero/healthy. Carries no log-level, log-profile, or
  remote logging-control field. No protocol-version bump.
- **2026-07-22 — protocol v3 additive mid-session stream resize** — Add
  `display_update` / `display_update_result` message pair with client-monotonic
  sequencing, shared `MIN_STREAM_*`/`MAX_STREAM_*` bounds, and the defaulted
  `supports_display_update` capability in `server_hello`. Supersedes the
  deferred legacy `resize_request`. No protocol-version bump.
- **2026-07-21 — protocol v3 additive input v2 cursor modes** — Add typed
  absolute/relative/host-cursor capabilities, defaulted local cursor preference
  in auth/client hello, relative motion, relative edge/wheel semantics, and a
  bounded cursor result. Keep one global input sequence and protocol version 3.
- **2026-07-21 — protocol v3 additive direct-session resume** — Advertise
  `auth_methods[] = "resume"`; add defaulted/optional `AuthResponse`
  opt-in/grant fields and `AuthResult` grant/window/resumed/error fields; lock
  the seven `ResumeErrorCode` wire strings; reuse successful `AuthResult`
  in-stream for one-slot grant refresh without an acknowledgment; add legacy
  JSON, secret-redaction, and result-shape coverage. No protocol-version bump.
- **2026-07-11 — 0.1.3** — Restore backward-compatible deserialization for
  legacy `mouse_move`, `mouse_button`, and `key_event` JSON by applying the
  exact Python defaults to absent coordinate, sequence, timestamp, and
  coalescing metadata. Preserve omitted key lock states as unknown `Option`
  values. Add golden legacy JSON tests. No protocol-version bump.
- **2026-07-10 — 0.1.2** — Tier-B Stage-1 extraction: add
  `RequestFullFrameMsg`, `HealthPingMsg`, `MouseScrollMsg`,
  `KeyResetModifiersMsg`, and `TextCommitMsg` with public wire-type constants,
  exact Python-compatible field defaults, legacy/minimal JSON parsing, and
  round-trip coverage. Additive JSON/API only; protocol version remains 3.
  `ResizeRequestMsg` is deferred to Tier-B Stage 2.
- **2026-07-10 — 0.1.1** — Lock protocol-v3 `key_event` compatibility:
  document legacy `scan_code` as a Qt key identifier, add the defaulted live
  compact-wire `modifiers` mask, and represent unobservable lock states as
  omitted/unknown values instead of false claims. Additive JSON change; no
  protocol-version bump.
- **2026-07-10 — 0.1.0** — Initial extraction from `client/rust/src/protocol/*`.
  Tier-A messages, binary headers, FSM, and `auth` lifted verbatim (wire-verified
  against the Linux host, both chroma modes). `PROTOCOL_VERSION = 3`.
