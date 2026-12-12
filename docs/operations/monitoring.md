# Monitoring Arcen Pier and Deck

Audience: sysadmins and SRE/monitoring teams operating Arcen hosts (Pier) and
clients (Deck) who do not have access to, and do not need, the Rust source.
Every path, command, field name, and event ID below is taken directly from the
shipped code and packaging as of this writing; none of it is aspirational.

This guide covers: operational log levels, the canonical JSON Lines (JSONL)
schema, the stable event-ID vocabulary, where records land on each platform
(including native OS log mirrors), reusable monitoring recipes, host-side
end-to-end diagnosis, and incident workflows. It intentionally does not
duplicate:

- Certificate lifecycle and rotation mechanics — see
  [`tls-certificates.md`](tls-certificates.md).
- Support-bundle collection, redaction, and privacy guarantees — see
  [`support-bundles.md`](support-bundles.md).
- Trust boundaries between Pier, Deck, and the network — see
  [`../security/trust-boundaries.md`](../security/trust-boundaries.md).
- The full observability design rationale — see
  [`../architecture/ObservabilityStandard.md`](../architecture/ObservabilityStandard.md)
  (design reference; this document describes what has actually shipped).

## 1. Operational profiles and severity

Arcen separates **how much is logged** (the operational profile) from **how
bad an individual event is** (its severity). They are independent axes.

### 1.1 The four cumulative profiles

| Level | Name       | Meaning                                            |
| ----- | ---------- | --------------------------------------------------- |
| 0     | Critical   | Only events an operator must see to know the service is broken. |
| 1     | Error      | Level 0 plus events worth investigating soon.      |
| 2     | Info       | Level 1 plus routine lifecycle audit trail.        |
| 3     | Debug      | Level 2 plus verbose diagnostics for active troubleshooting. |

Profiles are **cumulative**: raising the level never hides a lower-level
event, it only adds more. A process running at Level 2 (Info) still emits
every Level 0 and Level 1 event.

- **Production default: Level 0 (Critical).** Packaged configuration ships
  `"level": 0` explicitly (`packaging/linux/arcen-pier.json`,
  `packaging/windows/pier.json`).
- **Development/test default: Level 2 (Info).** Development deployment
  configuration overrides raise the profile to 2 (see
  `hosts/windows/INSTALL.md`).
- A legacy `logging.verbosity` (Quiet/Normal/Debug/Trace, 0-3) setting still
  works and is migrated to the new profile as Quiet→Error(1),
  Normal→Info(2), Debug→Debug(3), Trace→Debug(3). `logging.level` and
  `logging.verbosity` are mutually exclusive in one config file — setting
  both is a configuration error.

### 1.2 Reload surfaces (no restart required)

| Platform | Command | Effect |
| -------- | ------- | ------ |
| Linux (Pier) | `sudo systemctl reload arcen-pier` | Sends `SIGHUP`, which reopens the log file and re-reads the configured profile/QoS thresholds. |
| Windows (Pier) | `sc.exe control ArcenPier 201` | Reloads the configured profile and QoS thresholds from `pier.json`. |
| Windows (Pier), temporary override | `sc.exe control ArcenPier 200` | Switches to Level 3 (Debug) **temporarily**, for active troubleshooting, without editing the config file. |
| Windows (Pier), TLS only | `sc.exe control ArcenPier 202` | Reloads the TLS certificate only — it does **not** change the log level. |
| macOS (Deck) | "Log level" control in the Deck UI | Applies immediately via the in-process handle; there is **no file-watch/hot-reload of a config file** on macOS — the UI control is the only reload surface. |

All three surfaces ultimately call the same in-process
`ObservabilityHandle::reload_profile()` (or `reload_profile_with()` for a
temporary override), so the effect is identical regardless of which
platform-specific trigger you use.

Every successful profile change (including at startup) emits an
`EFFECTIVE_PROFILE` record (event ID 1805, see §3) with fields
`profile_level`, `profile_name`, and `profile_source`. Observed
`profile_source` values include `production_default`, `config_level`,
`config_legacy_verbosity`, `cli_override` (Linux), and `startup`,
`user_setting` (macOS) — use this event to confirm what level a process is
actually running at, rather than assuming the packaged default is still in
effect. At start a Pier's record also carries its effective operator settings,
each value with where it came from: `multi_monitor` (for example
`multi_monitor.enabled=true (legacy_platform_key), max_monitors=host_limit
(default), …`) and `log_policy` (the level, rotation, retention and managed
log). They are in the record at every level, including 0.

**There is no remote log-level control.** A Deck cannot change a Pier's
profile, and a Pier cannot change a Deck's profile. Each process's profile is
controlled only by its own local config file, CLI flag, or (Windows/macOS)
local reload surface above.

### 1.3 Proof-of-life vs. QoS cadence

| Signal | Cadence | Purpose |
| ------ | ------- | ------- |
| `HEALTH_SNAPSHOT` (event 1806) | 60 seconds, on every platform, at every profile including Level 0 | Mandatory proof-of-life: if you have not seen a `HEALTH_SNAPSHOT` from a process in over ~2 minutes, treat the process as unresponsive even if nothing else in the log says so. |
| Deck→Pier QoS sample (`HealthPingMsg.client_telemetry`) | 5 seconds | Client-side frame/RTT/drop sampling, sent to the host over the existing session transport. |
| Pier aggregate health rollup | 10 seconds | Host-side aggregated health assessment (`HealthState`) computed from the last window of samples. |
| Pier internal detail samples | 2 seconds | Finer-grained internal sampling window feeding the 10-second rollup; only interesting at Debug. |

The three-state health rollup (`ok` / `degraded` / `critical`) uses two
consecutive windows of unhealthy samples before declaring `degraded` or
`critical` (hysteresis), and two consecutive healthy windows before
declaring `ok` again — a single bad sample does not flip the state, and a
single good sample does not clear a degraded/critical state either. A
Pier counts each Deck sample as one window, however many of its own ticks
see it. Default
QoS thresholds: frame delivery below 90%/70% of the expected rate, RTT above
60ms/150ms, drop rate above 50/500 basis points, input latency above
50ms/120ms, or 3 missed heartbeats — first number is the `degraded`
threshold, second is `critical`.

**Frame rate is judged against the content that changed, not only the
target.** Every Arcen capture path sends a frame only when the screen changed,
plus a keepalive at least once a second, so a still desktop legitimately sends
a few frames a second against a target of 30 or 60. When the capture path can
prove the source set the pace over the **whole** health window, the expected
rate is the smaller of the target and that changed-content rate, reported as
`fps_content` in `HEALTH_SNAPSHOT`:

- macOS: captured, shed and superseded frames, less those Keel skipped as
  unchanged, and only in a window with positive evidence that the screen did
  not change — `ScreenCaptureKit` buffers marked `SCFrameStatus::Idle`, a
  frame Keel skipped as unchanged, or nothing delivered at all since the
  source's last buffer said the screen was still (`ScreenCaptureKit` reports
  `Idle` once when the screen stops changing, then goes quiet until it
  changes again; shared `DamageSourceIdle`). A capture wait that merely timed
  out is never evidence: `ScreenCaptureKit` falling behind a busy screen just
  delivers fewer frames, and one that stops in the middle of motion left
  changed content as its last word. Each display is proven on its own, and
  a multi-display session owes each display's proven content or, unproven,
  its whole rate. Every frame a Detail stream skipped to hold its
  interval (paced from the previous sent frame's arrival, with half a frame
  of margin) counts as content that was not sent.
- Linux: every capenc stats second in the window classified
  `fps_limiter=no_damage` or, on the NvFBC loop (which grabs between its
  encodes, so an unchanged grab proves nothing), counted its changes: the
  grabs that returned a new frame (`capture_new`) plus the frames the NvFBC
  server generated while the loop was away encoding (`capture_behind`). That
  is the changed-content rate whatever pace the loop kept.
- Windows (Desktop Duplication, WGC and Media Foundation alike): every capenc
  stats second in the window had an empty poll or an encode skipped for want
  of a new frame.

A host that falls behind the changes (an encoder or network backlog, a rate
cap, frames superseded or shed) is still `degraded`/`critical`, because those
frames count as content and never as sent; a window that sent nothing at all
is a stall whatever the content; and a window with any second the capture
path cannot prove (rate control, a busy pipeline, the X11 OpenH264 fallback)
is judged against the target as before. A multi-monitor session is judged on
every monitor's frames together, against the sum of every monitor's own
served rate (a 30 Hz and a 120 Hz Deck display owe 150 a second, not twice
the primary's rate), each monitor owing what its own capture proved (two
still monitors owe nothing but their keepalives; a busy monitor that proved
nothing owes its whole target). Each monitor brings its own one-frame
window slack and idle floor, so two still monitors are judged like two still
desktops. A window that still sends frames is `degraded` only when it falls
three frames a second or more short on each monitor
(`FPS_DEGRADED_MIN_SHORTFALL`): a Pier sends on change, and content and sent
frames counted at different instants differ by a frame or two a second (two
monitors at 27 sent of 31 changed is that noise, not degradation). It is
`critical` only when it falls five frames a second or more short on each
monitor (`FPS_CRITICAL_MIN_SHORTFALL`); a smaller, low-motion shortfall
(2 of 5 changed frames) is at most `degraded`. Each monitor is also judged
on its own: one that sends nothing in a window while its screen changes
(more than two changed frames a second, or unproven) makes the window
`critical`, whatever the others send, and its `HEALTH_CRITICAL` says so:
`fps_rule=stalled_stream`, `session_monitor_id` and that monitor's
`fps_content`, with `value` its rate (0) and `threshold` 1. `health_stats.fps_target` and `fps_actual`
stay per stream, the rate a Deck paces each monitor by, and so do
`HEALTH_SNAPSHOT`'s `fps_target` (the rate each monitor is served at: 30 for
two monitors at a 30 fps contract), `fps_actual` and `fps_content`, with
`outputs` the number of monitors. The `HEALTH_DEGRADED`/`HEALTH_CRITICAL`
`value` and `threshold` are the session's totals, which is what was judged,
except under `fps_rule=stalled_stream` (the stalled monitor's own rate).
`value_unit` says how to read them: `fps`, `ms`, `misses`, or
`basis_points` for `loss` and `unpresented` (533 is 5.33 %, never frames);
for `fps`, `fps_rule` says what the rate was judged against (`content`, the
changed-content rate; `target`; `silent`, nothing sent; `stalled_stream`).
`unpresented` judges only what a Deck could show: the frames of a
multi-monitor window that is minimised, hidden or covered leave its
`frames_decoded` (the windows that can be seen are judged as ever; the
Windows Deck can tell minimised, hidden and on another virtual desktop, not
covered), and a window in which the Deck's main window could not be seen is
not judged for presentation at all. Frames still on their way to a window
when the Deck's five-second window ends count in the next one. An
`unpresented` event carries the Deck's counts it was judged on:
`frames_decoded`, `frames_presented`, `frames_superseded` (replaced by a
newer frame before they were shown; excused up to 3 % of the decoded frames)
and `frames_submitted_untimed` (returned by the compositor without a
presentation time; excused).
`HEALTH_SNAPSHOT`'s `overall_state` is the session's committed state, the
one the last `HEALTH_*` event reported, with its `dominant_cause` while it
is degraded or critical; `window_state` is the last window's own assessment,
which two windows in a row must confirm before it is committed. `health_stats.monitors` gives each monitor's own served and sent
rate; a monitor that sent below what its content owed for two windows
running carries `limited_by: host_shortfall`, the Pier logs it at WARN
(`a monitor delivers below what its content owed`, with `owed_fps` and
`fps_actual`) and INFO when it keeps up again, and both Decks show the line
in Stream Statistics (`Host displays: 1 60 fps (up to 60) · 2 41 fps (up to
60) limited by the host keeping up`) and log each change. A monitor counts
as limited only by more than the counting noise (three frames a second, as
above), and Stream Statistics never shows a sent rate as a fraction of the
target: a Pier sends on change, so a still desktop's `Host delivery: 1.0 fps
sent on change (up to 30)` is healthy. The client side is
judged the same way against the frames it received: a Deck that presents
every keepalive of a still desktop is healthy. One decoded frame still in
flight at a window boundary is not counted as `unpresented`, and
`unpresented` is judged only on windows of at least ten decoded frames: a
keepalive a second cannot be superseded, so a shortfall there is accounting
lag (a client that presents nothing at all is still caught as a frame-rate
stall).

A `HealthState` field of `null` in a canonical record means the health
subsystem had no assessment available yet (for example immediately after
startup), **not** that health is `ok`. Never treat a missing/`null` health
value as healthy.

## 2. Canonical JSON Lines schema (schema-v1)

Every Pier and Deck process writes one JSON object per line to its canonical
log file (and, where noted in §4, mirrors selected fields into the native OS
log). All Arcen processes on all platforms use the identical set of
top-level keys in the identical order — there is one schema, not a
per-platform fork.

### 2.1 Top-level keys

| Key | Type | Always present? | Notes |
| --- | ---- | ---------------- | ----- |
| `schema_version` | integer | yes | Currently `1`. |
| `timestamp` | string | yes | RFC 3339 UTC with microseconds, e.g. `2026-07-24T16:00:00.000000Z`. |
| `sequence` | integer | yes | Monotonic counter, **per process, starting at 1 for the first record emitted after each process start** and incrementing by 1 for every subsequent record from that same process — not a global counter across processes or across restarts. Use `(host, pid-equivalent, sequence)` together, not `sequence` alone, to detect gaps. |
| `profile_level` / `profile_name` | integer / string | yes | The minimum operational profile required for **this record** to be emitted. For a stable lifecycle event this is fixed per event ID (§3) and can be higher than the event's own severity would suggest. For an ad-hoc diagnostic (no `event_id`) it is derived directly from the emitted severity (`error`→0, `warn`→1, `info`→2, `debug`→3). This field is **not** the process's currently configured profile — use `EFFECTIVE_PROFILE` (§1.2) for that. |
| `severity` | string | yes | One of `debug`, `info`, `warn`, `error` — the true severity of this specific record, independent of `profile_level`. |
| `role` | string | yes | `host` (Pier) or `client` (Deck). |
| `component` | string | yes | Free-form bounded lowercase identifier (≤32 bytes), not a closed enum. Observed values: `pier` (Linux broker), `pier_broker` / `pier_diagnostic` (Windows broker/diagnostic processes — note the platform-specific string, same schema key), `session_agent` (per-session process, both platforms), `deck` (macOS client). |
| `platform` | string | yes | `linux`, `windows`, or `macos`. |
| `target` | string | yes | Canonical subsystem tag, always prefixed `arcen::` (e.g. `arcen::session`, `arcen::net`, `arcen::health`, `arcen::tls`, `arcen::display`, `arcen::media`, `arcen::capenc`, `arcen::hid`/`arcen::input`, `arcen::telemetry`, `arcen::auth`, plus platform-only tags such as `arcen::cppipe` and `arcen::eventlog` on Windows and `arcen::ui`/`arcen::audio` where applicable). |
| `event_id` | integer | **omitted** for ad-hoc diagnostics | Present only for stable lifecycle events (§3). Field is entirely absent from the JSON object when there is no lifecycle event — it is not serialized as `null`. |
| `event_name` | string | omitted with `event_id` | e.g. `SESSION_AUTH_OK`. |
| `category` | string | omitted with `event_id` | e.g. `machine_authentication` (§3). |
| `outcome` | string | omitted with `event_id` | One of `started`, `succeeded`, `failed`. |
| `sid` | string or `null` | always present, nullable | Correlation ID for one session. Present on every record tied to a session; `null` for process-scoped records emitted before/without a session (e.g. `SERVICE_START`). |
| `user` | string or `null` | always present, nullable | Identity string when known (e.g. `DOMAIN\artist`); `null` when not applicable to this record. |
| `host` | string or `null` | always present, nullable | Host identifier. |
| `peer_addr` | string or `null` | always present, nullable | Remote socket address when applicable. |
| `health_state` | string or `null` | always present, nullable | `ok`, `degraded`, `critical`, or `null` (no assessment yet — see §1.3). |
| `message` | string | yes | Bounded (≤512 bytes) human-readable summary. **Never** parse this for machine facts — every fact it could contain is already a structured field or a dedicated top-level key. |
| `fields` | object | yes | Bounded structured payload (see §2.3); `{}` when a record has none. |

### 2.2 Worked example

This is the frozen golden-fixture record shipped in
`shared/telemetry/tests/fixtures/canonical-record-v1.jsonl`:

```json
{"schema_version":1,"timestamp":"2026-07-24T16:00:00.000000Z","sequence":42,"profile_level":0,"profile_name":"critical","severity":"info","role":"host","component":"pier","platform":"windows","target":"arcen::session","event_id":1100,"event_name":"SESSION_AUTH_OK","category":"machine_authentication","outcome":"succeeded","sid":"canonical-session-correlation-id","user":"DOMAIN\\artist","host":"pier-01","peer_addr":"192.0.2.10:54000","health_state":"ok","message":"session authentication succeeded","fields":{"auth_method":"password","display_backend":"dxgi"}}
```

Note: the `fields.display_backend` value `"dxgi"` in this fixture is an
illustrative placeholder from the test data, not a value ever produced by
shipped code — see §2.4 for the actual observed `display_backend` and
`encoder_backend` strings.

### 2.3 The `fields` object

- Keys are bounded lowercase `snake_case` (≤64 bytes); values are booleans,
  signed integers, or bounded strings (≤512 bytes, no control characters).
- At most 16 fields per record.
- Keys are always serialized in sorted (`BTreeMap`) order, so the same event
  always produces byte-identical field ordering across platforms.
- Reserved keys `sid`, `user`, `host`, `peer_addr` cannot be reused inside
  `fields` (they already exist as top-level keys).
- Keys containing `password`, `secret`, `token`, `credential`,
  `authorization`, `cookie`, `passphrase`, `private_key`, `key_path`, or
  `session_key` (as a substring) are rejected outright — the schema itself
  refuses to accept secret-shaped field names.
- Which fields exist, and whether each is required or optional for a given
  event, is fixed per event ID (§3). An optional field that has no value is
  omitted from `fields` entirely (same omit-not-null rule as §2.1), not sent
  as `null`.

### 2.4 Same key, platform-specific value — never a schema fork

The schema key stays identical everywhere; only the string a given platform
puts into it differs. Real, observed examples:

| Field | Linux value(s) | Windows value(s) |
| ----- | --------------- | ------------------ |
| `display_backend` | `nvctrl` | `change-display-settings-ex-temporary`, `change-display-settings-ex-temporary-fallback`, `set-display-config-plus-exact-devmode`, `nvapi-purge-plus-set-display-config-exact` |
| `encoder_backend` | `native-nvenc`, `openh264-sw-h264` | `native-nvenc`, `openh264-sw-h264` |
| `component` (broker) | `pier` | `pier_broker` |

A monitoring rule that filters on `event_id`/`event_name`/`category` and
treats `fields.*` values as opaque strings works unchanged across platforms.
A rule that hard-codes an expected `fields` *value* (e.g. `display_backend
== "nvctrl"`) is inherently platform-specific — build such rules per
platform, not as a cross-platform assumption.

## 3. Stable event-ID table

Event IDs, names, categories, and outcomes are append-only and never
renumbered or reused (`shared/telemetry/src/lifecycle.rs`,
`#[non_exhaustive]`). Build alerting on `event_id` (numeric, most stable) or
`event_name` (human-readable, equally stable) plus `outcome`/`severity` —
**never** on the free-text `message`.

### 3.1 Alert classification rule

This guide classifies every event using its shipped `severity` alone, since
that is what the source itself uses to distinguish "operator must act" from
"routine":

- **`error` severity → page/alert.** Something failed and needs a human.
- **`warning` severity → investigate.** Degraded or interrupted, worth a
  ticket but not necessarily a page.
- **`information` severity → audit-only.** Expected lifecycle noise; useful
  for correlation and support-bundle context, not for alerting.

### 3.2 ⚠ Gating gotcha: some alert-worthy events are invisible at the production default

`profile_level` (§2.1) is set **per event**, independent of its severity. At
the Level-0 (Critical) production default, the following `warning`- or
`error`-severity events are **not emitted at all** because their own
`profile_level` requires Level 1 (Error) or higher. If you rely on any of
these for alerting, you must raise the monitored process to at least Level 1
(see §1.2) — Level 0 alone will not surface them:

| Event ID | Name | Severity | Requires level ≥ |
| -------- | ---- | -------- | ----------------- |
| 1202 | `DISPLAY_RESTORE_DEGRADED` | warning | 1 (Error) |
| 1401 | `TLS_CERTIFICATE_EXPIRING` | warning | 1 (Error) |
| 1506 | `CLIENT_RECONNECT` | warning | 1 (Error) |
| 1604 | `HID_PASSTHROUGH_ERROR` | **error** | 1 (Error) |
| 1702 | `NETWORK_PATH_LOST` | warning | 1 (Error) |
| 1901 | `PERMISSION_DENIED` | warning | 1 (Error) |
| 1902 | `PERMISSION_REVOKED` | warning | 1 (Error) |

`HID_PASSTHROUGH_ERROR` (1604) is the notable case: it is `error`-severity
(a page/alert-class event by the rule in §3.1) yet is still gated behind
Level 1 at the default Level 0 profile. If your alerting is built only
against Level-0 log output, you will never see it fire.

### 3.3 Full event table

| ID | Name | Category | Outcome | Severity | Min. level | Class |
| -- | ---- | -------- | ------- | -------- | ---------- | ----- |
| 1000 | `SERVICE_START` | health | succeeded | information | 0 | audit-only |
| 1001 | `SERVICE_STOP` | health | succeeded | information | 0 | audit-only |
| 1002 | `SERVICE_FAILED` | health | failed | **error** | 0 | **page/alert** |
| 1100 | `SESSION_AUTH_OK` | machine_authentication | succeeded | information | 0 | audit-only |
| 1101 | `SESSION_AUTH_FAIL` | machine_authentication | failed | warning | 0 | investigate |
| 1102 | `SESSION_STREAM_START` | streaming | succeeded | information | 0 | audit-only |
| 1103 | `SESSION_END` | cleanup | succeeded | information | 0 | audit-only |
| 1104 | `SESSION_INTERRUPTED` | reconnect | failed | warning | 0 | investigate |
| 1108 | `RESUME_HOLD_ENDED` | reconnect | succeeded | information | 0 | audit-only |
| 1109 | `SESSION_HANDOVER` | reconnect | succeeded | information | 0 | audit-only |
| 1110 | `SESSION_PREAUTH_END` | machine_authentication | succeeded | information | 0 | audit-only |
| 1200 | `DISPLAY_ARMED` | health | started | information | 2 | audit-only |
| 1201 | `DISPLAY_RESTORED` | cleanup | succeeded | information | 2 | audit-only |
| 1202 | `DISPLAY_RESTORE_DEGRADED` | cleanup | succeeded | warning | 1 | investigate (gated, §3.2) |
| 1203 | `DISPLAY_RESTORE_FAILED` | cleanup | failed | **error** | 0 | **page/alert** |
| 1204 | `WATCHDOG_RESTORE` | cleanup | succeeded | warning | 0 | investigate |
| 1300 | `CP_LOGON_OK` | machine_authentication | succeeded | information | 0 | audit-only |
| 1301 | `CP_LOGON_FAIL` | machine_authentication | failed | warning | 0 | investigate |
| 1400 | `TLS_CERTIFICATE_ACTIVE` | health | succeeded | information | 0 | audit-only |
| 1401 | `TLS_CERTIFICATE_EXPIRING` | health | started | warning | 1 | investigate (gated, §3.2) |
| 1402 | `TLS_CERTIFICATE_RELOADED` | health | succeeded | information | 2 | audit-only |
| 1403 | `TLS_CERTIFICATE_RELOAD_FAILED` | health | failed | **error** | 0 | **page/alert** |
| 1404 | `TLS_CERTIFICATE_EXPIRED` | health | failed | **error** | 0 | **page/alert** |
| 1500 | `CLIENT_START` | health | succeeded | information | 0 | audit-only |
| 1501 | `CLIENT_STOP` | health | succeeded | information | 0 | audit-only |
| 1502 | `CLIENT_CONNECT_ATTEMPT` | connection | started | information | 2 | audit-only |
| 1503 | `CLIENT_CONNECT_OK` | connection | succeeded | information | 0 | audit-only |
| 1504 | `CLIENT_CONNECT_FAIL` | connection | failed | **error** | 0 | **page/alert** |
| 1505 | `CLIENT_SESSION_END` | cleanup | succeeded | information | 0 | audit-only |
| 1506 | `CLIENT_RECONNECT` | reconnect | started | warning | 1 | investigate (gated, §3.2) |
| 1600 | `HID_DEVICE_ATTACHED` | peripheral | succeeded | information | 2 | audit-only |
| 1601 | `HID_DEVICE_DETACHED` | peripheral | succeeded | information | 2 | audit-only |
| 1602 | `HID_PASSTHROUGH_START` | peripheral | started | information | 2 | audit-only |
| 1603 | `HID_PASSTHROUGH_END` | peripheral | succeeded | information | 2 | audit-only |
| 1604 | `HID_PASSTHROUGH_ERROR` | peripheral | failed | **error** | 1 | **page/alert** (gated, §3.2) |
| 1700 | `NETWORK_PATH_ACTIVE` | network | succeeded | information | 2 | audit-only |
| 1701 | `NETWORK_PATH_CHANGED` | network | succeeded | information | 2 | audit-only |
| 1702 | `NETWORK_PATH_LOST` | network | failed | warning | 1 | investigate (gated, §3.2) |
| 1703 | `NETWORK_PATH_RESTORED` | network | succeeded | information | 1 | audit-only (gated) |
| 1800 | `HEALTH_OK` | health | succeeded | information | 0 | audit-only |
| 1801 | `HEALTH_DEGRADED` | health | started | warning | 0 | investigate |
| 1802 | `HEALTH_CRITICAL` | health | failed | **error** | 0 | **page/alert** |
| 1803 | `HEARTBEAT_LOST` | health | failed | **error** | 0 | **page/alert** |
| 1804 | `TELEMETRY_DROPPED` | telemetry | failed | warning | 0 | investigate |
| 1805 | `EFFECTIVE_PROFILE` | telemetry | succeeded | information | 0 | audit-only |
| 1806 | `HEALTH_SNAPSHOT` | health | succeeded | information | 0 | audit-only (proof-of-life, §1.3) |
| 1900 | `PERMISSION_GRANTED` | permission | succeeded | information | 2 | audit-only |
| 1901 | `PERMISSION_DENIED` | permission | failed | warning | 1 | investigate (gated, §3.2) |
| 1902 | `PERMISSION_REVOKED` | permission | failed | warning | 1 | investigate (gated, §3.2) |
| 1903 | `PERMISSION_PENDING` | permission | started | information | 2 | audit-only |

**The session summary on `SESSION_END` and `SESSION_INTERRUPTED`.** Both
events carry, at every logging level including 0, a compact summary of the
session so a level-0 log still says who connected with what and how it went:
`deck` (the Deck's platform, `macos`, `windows`, `linux` or `other`, from
the build identity it advertised, and its release when that is a version
string: `windows/0.22.3`), `monitors_requested` (what the Deck's sign-in asked
for) and `monitors_served`, `text_commits` (committed-text messages
received, a count only: their text is never logged), `caps_lock_used`
(whether any key event reported Caps Lock on), and `worst_health` with
`worst_health_cause` (the worst state a `HEALTH_*` event committed, and the
cause it named). A field the Pier cannot tell is left out, never reported as
zero; a Deck that advertises no build identity has no `deck` field.

## 4. Where the records live

### 4.1 Linux (Pier)

- Canonical JSONL: `/var/log/arcen/arcen-pier.log`, mode `0640`, owned
  `root:root`.
- Rotation: the Pier starts a new file when the next record would take the
  active one past `logging.rotate_mb` (32 MiB by default), and the packaged
  `logrotate` policy (`packaging/linux/arcen-pier.logrotate`) adds a **daily**
  rotation, keeps 100 generations and compresses with a one-cycle delay.
  Both name archives `arcen-pier.log-YYYYMMDD-<unix-epoch>`; logrotate
  compresses the files it rotates (`.gz`), while a file the Pier rotates by
  size stays uncompressed until it expires. After its
  rotation logrotate sends
  `systemctl kill --kill-who=main -s HUP arcen-pier.service`, and the process
  reopens its file and deletes archives older than `logging.retention_days`
  (default 30 days, bounded 7-100).
- Reload: `sudo systemctl reload arcen-pier` (see §1.2).
- Native mirror — journald: every record that has an `event_id` (i.e. every
  stable lifecycle event, never ad-hoc diagnostics) is also sent to journald
  with `SYSLOG_IDENTIFIER=arcen-pier`, `PRIORITY` mapped from severity
  (error→3, warn→4, info→6, debug→7), and structured fields
  `ARCEN_EVENT_ID`, `ARCEN_EVENT_NAME`, `ARCEN_CATEGORY`, `ARCEN_OUTCOME`,
  `ARCEN_SEVERITY`, `ARCEN_CORRELATION_ID` (when a `sid` is present), and one
  `ARCEN_FIELD_<UPPERCASE_KEY>` per structured field, in sorted order. When
  journald is unavailable, output falls back to `/dev/log` using classic RFC
  3164 syslog framing (no RFC 5424 structured data in v1).
- Sensitive paths: `/run/arcen/sessions/**` (session runtime state, e.g.
  `Xorg.log`/`Xauthority`) is never traversed by log or support-bundle
  collection and should not be exposed to monitoring agents.

### 4.2 Windows (Pier)

- Canonical JSONL (broker): `%ProgramData%\Arcen\logs\arcen-pier.log`.
- Canonical JSONL (per-session agent):
  `%ProgramData%\Arcen\logs\sessions\arcen-session-agent-<sid>.log`.
- Rotation: the broker runs its own maintenance pass at startup and every 24
  hours (internal size/age thresholds identical to Linux, §4.1). Archives
  land under `logs\archive` (broker) and `logs\archive\sessions`
  (per-session), named `arcen-pier-<unix-epoch>[-<n>].log` and
  `arcen-session-agent-<sid>-<unix-epoch>[-<n>].log` respectively (the
  `-<n>` numeric suffix only appears on a same-second collision). The
  active log's age is its creation time, which a new log after an archive
  sets to now (before 0.22.3 NTFS file-name tunnelling gave it the
  archived file's, and every Pier start archived the log again). An
  archive's age, for retention, is the time since its last record.
- Size in a listing: the broker and each agent hold their log open, and
  NTFS shows a file's size and last-write time in a directory listing
  (`dir`, Explorer, `Get-ChildItem`) only as of the last flush or close.
  Since 0.22.3 the Pier flushes its logs to disk at most every 10 s while
  it writes, so a listing lags by about that much; before, an active log was
  listed at 0 bytes and its start time for as long as the Pier ran, though
  it was being written. `Get-Item`, `Get-Content` and the support bundle
  always read the real size.
- Reload: `sc.exe control ArcenPier 201` (reload configured profile/QoS) or
  `sc.exe control ArcenPier 200` (temporary Level 3 debug) — see §1.2.
- Native mirror — Windows Event Log: provider `ArcenPier`, channel
  `Application`. **No message-table DLL is registered** for this provider
  (confirmed: `packaging/windows/host/eventlog-source.ps1` never writes an
  `EventMessageFile`/`CategoryMessageFile` registry value), so Event Viewer
  cannot render a formatted description — it will show a "description not
  found" note. All the facts are still there as raw, deterministic
  insertion strings: element 0 is a human summary
  (`ArcenPier lifecycle event {id} {NAME} ({severity})`), and the remaining
  elements are sorted `key=value` pairs including `event_id`, `event_name`,
  `category`, `outcome`, `severity`, `correlation_id`, and every schema
  field. The numeric `EventID` in Event Viewer is the lifecycle `event_id`
  itself, so filtering/alerting by `EventID` works without any message
  table.
- Permissions: the broker log is written by the service account; session
  logs are ACL'd per Windows session and are not readable across sessions
  without administrative rights.

### 4.3 macOS (Deck)

- Canonical JSONL: `~/Library/Logs/Arcen/arcen-client.log`, rolled daily.
- Overridable log directory (all platforms, dev/support use): `ARCEN_LOG_DIR`
  environment variable.
- Reload: the "Log level" control in the Deck UI applies immediately — there
  is **no config-file watcher** on macOS; changing a config file on disk
  while the app is running has no effect until the app restarts or the UI
  control is used.
- Native mirror: file only. There is no journald/Event-Log equivalent
  mirrored on macOS in the current build.

## 5. Reusable monitoring recipes

### 5.1 Generic JSONL tailing

```bash
tail -F /var/log/arcen/arcen-pier.log | while read -r line; do
  echo "$line" | jq -c 'select(.severity == "error")'
done
```

### 5.2 jq

```bash
# All page/alert-class events (error severity) since the last rotation
jq -c 'select(.severity == "error")' /var/log/arcen/arcen-pier.log

# One session's full timeline, by correlation id
jq -c --arg sid "canonical-session-correlation-id" 'select(.sid == $sid)' \
  /var/log/arcen/arcen-pier.log

# Count events by event_name
jq -r 'select(.event_name != null) | .event_name' /var/log/arcen/arcen-pier.log \
  | sort | uniq -c | sort -rn
```

### 5.3 JSONPath

Any JSONPath-capable log platform can select on the same flat keys, e.g.
`$[?(@.event_id==1802)]` for `HEALTH_CRITICAL`, or
`$[?(@.severity=="error" && @.role=="host")]` for host-side page/alert
events.

### 5.4 Regex (when a JSON-aware tool is unavailable)

Because the schema field order and keys are frozen, a conservative
line-anchored regex is stable enough for basic triage tools that cannot
parse JSON:

```
"event_id":1802         # matches only HEALTH_CRITICAL records
"severity":"error"      # matches every page/alert-class record
```

Never regex-match against `"message":"..."` content for anything you can get
from `event_id`/`event_name`/`fields` instead — message text is not part of
the stable contract and may be reworded at any time.

### 5.5 Zabbix `log[]` / `logrt[]` (concept only, no version-specific claims)

Arcen log files are plain newline-delimited JSON text files, so they work
with Zabbix's standard active-agent log-monitoring items. Two applicable
item keys:

- `log[<file>,<regexp>,<encoding>,<maxlines>,<mode>,<output>,<maxdelay>]` —
  monitors one fixed file (matches Windows' single broker log path).
- `logrt[<file_regexp>,<regexp>,<encoding>,<maxlines>,<mode>,<output>,<maxdelay>]`
  — monitors the newest file matching a filename pattern, which is the
  correct choice on Linux where `logrotate` renames the active file (use a
  pattern matching `arcen-pier\.log$`, not the dated archives, so the item
  keeps following the currently-active file across rotation).

Both are **active-agent-only** items (there is no passive/"agent test"
equivalent), and neither key decompresses `.gz` archives — they only see the
live, uncompressed file, which matches Linux's `delaycompress` rotation
policy.

A conceptual template item, with the path expressed as an overridable user
macro so the same template works across a Linux install path and a custom
override, without hard-coding a host-specific path into every item (this is
descriptive documentation of the pattern, not shipped Zabbix
import/export YAML):

```
Macro:  {$ARCEN_PIER_LOG_PATH}   Default value: /var/log/arcen/arcen-pier.log

Item key:
  logrt[{$ARCEN_PIER_LOG_PATH},"\"severity\":\"error\"",,,skip,,]

Trigger expression (conceptual):
  count(/Arcen Pier/logrt[{$ARCEN_PIER_LOG_PATH},"\"severity\":\"error\"",,,skip,,],#1)>0
```

Use `mode = skip` so Zabbix only evaluates lines appended since the last
check (matching the append-only nature of the canonical log), and capture
`event_id`/`event_name` via the item's output/regex capture group instead of
alerting on raw text where possible.

### 5.6 journald queries (Linux)

```bash
# Follow only lifecycle events, formatted for a human
journalctl -t arcen-pier -f -o cat

# Everything at page/alert severity, structured JSON
journalctl -t arcen-pier -o json --no-pager | jq -c 'select(.ARCEN_SEVERITY == "error")'

# Filter by stable event ID, most recent first (the exact invocation Arcen's
# own support-bundle collector uses internally)
journalctl -t arcen-pier -o json --no-pager -r -n 200 \
  | jq -c 'select(.ARCEN_EVENT_ID == "1802")'
```

### 5.7 Windows Event Viewer / PowerShell

```powershell
# Last 20 ArcenPier events of any kind
Get-WinEvent -LogName Application `
  -FilterXPath "*[System[Provider[@Name='ArcenPier']]]" |
  Select-Object -First 20 TimeCreated, Id, LevelDisplayName, Message

# Only HEALTH_CRITICAL (event ID 1802)
Get-WinEvent -LogName Application `
  -FilterXPath "*[System[Provider[@Name='ArcenPier'] and (EventID=1802)]]"

# Every page/alert-class event: Windows Error level maps 1:1 to Arcen's
# error severity for lifecycle events
Get-WinEvent -LogName Application `
  -FilterXPath "*[System[Provider[@Name='ArcenPier'] and (Level=2)]]"
```

Because no message-table DLL is registered (§4.2), filter on `EventID`
and/or `Level` rather than any rendered description text, and read the raw
`key=value` insertion strings in `Message` for `event_name`/`fields`.

### 5.8 Loki / Elastic ingestion

Both ingest newline-delimited JSON directly with no transform:

- **Loki (Promtail)**: a `json` pipeline stage mapping `event_id`,
  `event_name`, `severity`, `sid`, and `role`/`component`/`platform` to
  labels (keep label cardinality bounded — do not label on `sid` or
  `sequence`), with the full line kept as the log line for later
  jq/LogQL-style filtering.
- **Elastic (Filebeat)**: a JSON input (`json.keys_under_root: true`) reading
  the canonical file directly, since every top-level key is already a valid
  flat Elasticsearch field name; no ingest-pipeline grok pattern is needed
  because there is no free-text to parse.

## 6. Host-side end-to-end diagnosis

- **The host log is the end-to-end story for one session.** Every Pier-side
  record for a session — auth, stream start, QoS rollups, health state,
  network path changes, session end — carries the same `sid`. The Deck-side
  QoS/network samples for that same session ride to the host over the
  existing session transport (`HealthPingMsg.client_telemetry`, every 5
  seconds) and are folded into the host's own health rollup, so **the host's
  own log already reflects the client's reported experience** without you
  needing to correlate two separate log streams by timestamp guessing.
- **Health disagreement is a real diagnostic signal.** If the host reports
  `health_state: "ok"` while a user reports a bad experience, or vice versa,
  that disagreement itself points at the network path between Pier and Deck
  (delivery succeeded per the host's own measurement but did not translate
  to a good client experience, or the reverse) — check `NETWORK_PATH_*`
  events (1700-1703) around the same `sid` and timeframe before assuming a
  measurement bug.
- **Legacy per-encoder-frame telemetry is not part of the canonical
  schema and is not persisted.** The `capenc` helper process (the
  platform-specific screen-capture/encode child) writes its own pre-schema,
  free-text stats line to its own stdout pipe (`enc_fps=… avg_encode_ms=…
  kbps=…`), consumed internally by the host process to compute the
  `fps_actual`/`fps_target`/etc. fields surfaced in `HEALTH_SNAPSHOT` (1806).
  The raw per-frame line itself is not written to the canonical log,
  journald, Event Log, or the support bundle — if you need that level of
  encoder detail you must reproduce the issue live and rely on the derived
  `HEALTH_SNAPSHOT`/QoS fields, not go looking for the raw line after the
  fact.
- **No remote log-level control exists** (§1.2). A host cannot be made more
  verbose by anything the client does, and vice versa; each side's profile
  is a purely local decision.

## 7. Incident workflows

### 7.1 Who, when, from where

Answer with `SESSION_AUTH_OK`/`SESSION_AUTH_FAIL` (1100/1101,
`fields.auth_method`, `user`, `peer_addr`) for identity and origin, and
`CLIENT_CONNECT_OK`/`CLIENT_CONNECT_FAIL` (1503/1504) plus
`CLIENT_START` (1500, `fields.version`/`os`/`arch`, plus the Deck's
`bundle_short_version`/`bundle_version`/`build_id`/`source_revision`/`bundle_path`)
on the Deck side for build/platform context. All are correlated by the shared `sid`.

### 7.2 Working / degraded / critical

Use `health_state` and the `HEALTH_OK`/`HEALTH_DEGRADED`/`HEALTH_CRITICAL`
events (1800-1802) as the three-state summary; treat `health_state: null` as
unknown, not healthy (§1.3). `HEALTH_SNAPSHOT` (1806) gives you the
underlying `fps_actual`/`rtt_ms`/`drop_basis_points`/`heartbeat_misses`
numbers behind the state, every 60 seconds even at the production default.

### 7.3 Network path changes

The four `NETWORK_PATH_*` events (1700-1703) each carry a different, fixed
set of fields — do not assume one shape applies to all four:

- `NETWORK_PATH_ACTIVE` (1700): required `interface_kind`, `scope`; optional
  `link_mbps`, `ssid`, `rssi_dbm`, `mtu`.
- `NETWORK_PATH_CHANGED` (1701): required `old_kind`, `new_kind`; optional
  `old_mbps`, `new_mbps`, `reason_class`.
- `NETWORK_PATH_LOST` (1702): required `interface_kind` only — no `scope`,
  `ssid`, or link-speed fields.
- `NETWORK_PATH_RESTORED` (1703): required `interface_kind` and `gap_ms`
  (how long the path was down).

Remember `NETWORK_PATH_LOST` (1702) requires Level 1 to be visible at all
(§3.2) — if your incident timeline is missing a path-loss event you expect,
confirm the process's effective profile first via `EFFECTIVE_PROFILE`
(1805) before concluding the network was actually stable.

### 7.4 Telemetry loss

`TELEMETRY_DROPPED` (1804, `fields.sink`, `fields.dropped_count`) indicates
the process itself could not keep up with its own bounded telemetry sink —
treat any gap in `sequence` numbers, or a `TELEMETRY_DROPPED` record, as
"the record you're missing is unrecoverable," not as evidence nothing
happened. Cross-check `HEALTH_SNAPSHOT` cadence (§1.3): if 60-second
snapshots stop arriving entirely, treat the process as unresponsive.

### 7.5 Export and support-bundle privacy

For a full timeline handoff (support escalation, post-incident review),
collect a support bundle rather than hand-copying raw log files — canonical
JSONL records are pseudonymized per bundle (identity/user/host values are
replaced with a keyed `anon:`-prefixed token, not removed, so the same
identity still correlates across records within one bundle without
revealing the real value), and native OS log excerpts included in the
bundle are separately redacted of secrets/TLS material. See
[`support-bundles.md`](support-bundles.md) for exact collection commands,
storage location, and the full redaction contract. Do not paste raw
`user`/`peer_addr`/session-log content (which may include native-OS
identity strings) into tickets or chat; use the pseudonymized bundle export
instead.

## 8. USB forwarding records

Native tablet (and the HID devices it grows to carry) writes one vocabulary
on every Deck and Pier, on target `arcen::hid` (`arcen_telemetry::usb_forward`).
These are not lifecycle events: they have no `event_id`. Each message starts
with the record's name and carries its facts as `key=value` tokens, free text
last as `reason="…"`, so it reads the same in a text log, the canonical JSONL
and a support bundle. To compare a Deck's and a Pier's records, see
[Testing USB forwarding](testing-usb-forwarding.md).

| Record | Level | When | Tokens |
| --- | --- | --- | --- |
| `usb.forward.guard_violation` | 0 | A descriptor the device served contradicts what was admitted; the frame is dropped and the bridge ends | `side`, `route`, `gen`, `vid`, `pid`, `violation` (`report_unsafe` with `unsafe`=`too_large`, `malformed` or `position_axis`; `report_mismatch`, `report_unclaimed`, `report_truncated`, `device_descriptor`, `configuration`, `too_many_pending`), `reason` |
| `usb.forward.failed` | 0 | A forwarding failure ended the device or the bridge | as above |
| `usb.forward.usbip_error` | 0 | A USB/IP protocol error ended the host controller's connection | `side`, `route`, `reason` |
| `usb.forward.attach_failed` | 1 | The device could not be attached | `side`, `route`, `vid`, `pid`, `reason` |
| `usb.forward.detach_failed` | 1 | The device could not be detached cleanly | as above |
| `usb.forward.capture_failed` | 1 | A Deck could not capture the device | `side`, `route`, `reason` |
| `usb.forward.config_refused` | 1 | Not written since 0.24.1: the deprecated `usb.hid_devices` is accepted with a warning (see `usb.passthrough`). Written by 0.21.7 to 0.24.0 when `usb.hid_devices` in `pier.json` was refused | `setting`, `reason` |
| `usb.forward.unexpected_status` | 1 | A completion other than success, cancelled or stall; the first of each status per attachment, the rest are counted in the summary | `gen`, `seq`, `ep`, `xfer`, `status` |
| `usb.forward.usbip_op_refused` | 1 | The USB/IP server refused a client's import | `refusal`, `reason` |
| `usb.forward.usbip_submit_refused` | 1 | The USB/IP server refused one URB (for example an isochronous one); the first of each kind, then `refusal=total` with the counts when the port detaches | `usbip_seq`, `refusal`, `packets` |
| `usb.forward.policy` | 2 | A Pier's device-forwarding policy, at start (Linux and macOS Piers) | `enabled` (`1`, `0`: `usb.passthrough`), `source` (`default` when nothing is configured, which is on; `config` when `usb.passthrough` or a deprecated key decided), `allow` (always `all` since 0.24.1), `deny` (always `0`), `max` (16) |
| `usb.forward.request` | 2 | A device's attach or detach was asked for, during the session as well as at connect | `handle`, `action` (`attach`, `detach`), `by` (`deck`: ticked, plugged in, given back; `pier`: its nodes did not prove, its bridge failed), `vid`, `pid`, `serial` (`yes`, `no`; the number itself is never written), `reason` |
| `usb.forward.session` | 2 | Whether this session may take the device, and by which path | `handle`, `vid`, `pid`, `seat` (`x11_desktop`, `arcen_seat`, `joined_console`, `seatless`, `console_seat`; `aqua_console` on a macOS Pier), `path` (`forwarded`, `tablet_bridge`; on a macOS Pier also `published`: the driver check of a published device, refused with the driver macOS bound), `decision` (`admitted`, `refused`), `reason`. On a joined console a forwarded device is admitted; a tablet's raw bridge is refused with its reason (the desktop's X server is not one Arcen starts) and it takes the host-decoded route |
| `usb.forward.device_seen` | 2 | A device was offered | `side`, `vid`, `pid`, `interfaces` |
| `usb.forward.classified` | 2 | What the shared classifier made of it | `outcome` (below), `reason` |
| `usb.forward.admitted` / `usb.forward.refused` | 2 | Admission let it through on a route, or refused it | `route`, `reason` |
| `usb.forward.attached` | 2 | The bridge is up | `handle` (a forwarded device's, on the Pier), `gen` (`-` on a Deck, which learns it from the first frame), `vid`, `pid`, `kept`, `hidden` |
| `usb.forward.detached` | 2 | The bridge ended | `handle`, `reason` (given back, refused after it attached, its bridge ended, the session ended) |
| `usb.forward.summary` | 2 | The detach summary (below) | the counters, `seconds`, `reason` |
| `usb.forward.usbip_imported` / `usb.forward.usbip_port_reset` | 2 | A USB/IP client imported the device, or reset its port | `devid`, `usbip_seq`, `count` |
| `usb.forward.hid_view` | 2 | Not written yet: emitted once a product forwards non-tablet devices (Phase 2). The view a composite device is shown with | `kept` (host interface numbers, the device's in brackets when renumbered), `hidden` (`number:class/subclass/protocol`), `rewritten`, `bcd_usb` |
| `usb.forward.withheld` | 2 | An interface the host's publish policy does not present | `iface`, `refusal` (`host_publishes_none`, `pointer`, `multi_axis`, `input`, `collection`, `apple_page`, `malformed`), `reason` |
| `usb.forward.urb` | 3 | One URB frame | below |
| `pen.button` | 3 | One pen button edge | `side`, `path`, `button` (`left` tip, `right`, `middle`, `eraser`), `pressed`, `lost` |
| `usb.forward.hidden_stall` | 3 | Not written yet: emitted once a product forwards non-tablet devices (Phase 2). A request the HID view stalled without the device | `target` (`interface`, `endpoint`, `configuration`, `device_qualifier`, `request`), `number`, `setup` |

**The classifier's outcome** (`usb.forward.classified`) is the shared
classifier's own decision on the report descriptors a device declares, on
every Deck and Pier: `outcome=tablet`; `outcome=input_path` with `kind`
(`keyboard`, `pointer`, `pen`, `system_control`); `outcome=admitted_hid` with
`classes` (`game_controller`, `multi_axis`, `consumer`, `vendor`); or
`outcome=refused` with `refusal` (`malformed` with `descriptor_error`, for
example `ambiguous_usage_page` or `unpaired_usage_range`; `configuration`
with `view_error`, for example `super_speed` with `bcd_usb`;
`xbox_controller`; `interface_class` with `class`; `position_axis` with
`axis_defect`; `digitizer`; `power_device`; `unrecognised`; `no_collection`;
`no_hid_interface`; `device_class`; `bounds`; `claims`). Whether the route
then took the device is the next record, `usb.forward.admitted` or
`usb.forward.refused`. A tablet's refusal carries the route's `reason`; a
forwarded device's (Linux Pier) names its `refusal` too (`not_allowed`,
`denied`, `disabled`, `too_many_devices`, `route` with `publish_refusal`,
`deck_without_forwarding`, `input_path`, `tablet`, `classifier`).

**One device among several.** A connection may carry many devices, each
with its own `handle` (`0` for the device of the hello, from `1` for the
ones attached later) and its own attachment generation (`gen`): follow one
device by its `handle` through `usb.forward.request`, `usb.forward.session`,
`usb.forward.admitted` or `usb.forward.refused`, `usb.forward.attached` and
`usb.forward.detached`, then by its `gen` through its `usb.forward.urb`
records. A device that stops leaves every other device and the session
running.

**Refused after it attached (Linux Pier).** A forwarded device's input
reports are held until its nodes are proved; `usb.forward.request` with
`action=detach` and `by=pier`, then `usb.forward.detached`, name why it was
stopped (a keyboard or pointer node, keyboard
keys, a node off the bridge rule, a driver other than `hid-generic`, input
held past the bound before the proof, a second answer to a held input
report or an answer to a request the host never made, or a descriptor that
contradicts its admission), and none of its held reports reached the host. The same ids are
then refused at once for the rest of the connection: `usb.forward.refused`
with `reason` "was refused on this connection already".

`usb.forward.usbip_imported` and `usb.forward.usbip_op_refused` come from a
USB/IP server that runs the import handshake (the Windows Pier's usbip-win2
route, still in development); the Linux Pier's `vhci-hcd` attaches without
one.

`side` is `deck` or `pier`. `route` is how the device reaches the other side:
`vhci` (Linux Pier, the in-tree `vhci-hcd`), `usbip-win2` (Windows Pier),
`iohiduserdevice` (macOS Pier), `host-read` (a Pier that reads the pen
itself), and on a Deck `iousbhost`, `libusb`, `winusb` or `synthetic`.
`right` is the pen's right-click barrel button (Windows Ink's
`PEN_FLAG_BARREL` on a Windows Pier); `path` names where the side read or
injected the pen (`tablet_support` on a Deck; `windows_ink`, `uinput`,
`wayland` or `cgevent` on a Pier).

**A frame record** (`usb.forward.urb`): `gen` and `seq` are the attachment
generation and the URB id on the wire, the same numbers on the Deck and the
Pier. `dir` is `pier_to_deck` (a `submit` or `cancel`) or `deck_to_pier` (a
`complete`). Then `vid`, `pid`, `iface` and `ep` (`-` when unknown), `xfer`
(`control`, `interrupt`), `setup` (the control setup packet in hex), `status`,
`len` (asked for, or returned), `lat_us` (how long the transfer was
outstanding on this side), `data` (the payload in hex, at most 64 bytes) and
`trunc` (`1` when `data` holds less than `len`).

**The detach summary** (`usb.forward.summary`) carries every counter of the
attachment. On a healthy bridge all but `max_in_flight`, the two latencies
and `trace_dropped` are equal on the Deck and the Pier:

| Counter | Counts |
| --- | --- |
| `submits`, `cancels`, `completions` | Frames of each kind |
| `reports_p2d`, `reports_d2p` | Reports to the device (interrupt OUT, HID `SET_REPORT`) and from it (interrupt IN with data, HID `GET_REPORT`) |
| `bytes_p2d`, `bytes_d2p` | Payload bytes each way |
| `drops_p2d` | Submissions this side could not pass on, and those still unanswered when the device detached |
| `drops_d2p` | Completions this side refused (a guard violation, a malformed frame) or could not pass on |
| `unmatched` | Completions of a transfer that was not outstanding (the second answer to one cancelled after it completed) |
| `errors`, `stalls` | Completions with an unexpected status; stalls |
| `in_flight` | Transfers outstanding at the end |
| `max_in_flight` | The most outstanding at once, on this side. A transfer is outstanding on the Pier from the submit it sends to the answer it receives, which always contains the Deck's window, so the Pier may count one more |
| `max_lat_us`, `max_in_hold_us` | Longest control or OUT transfer, and longest interrupt IN (an idle device holds one until it has something to report) |
| `untracked` | Transfers beyond the 1,024 the log follows |
| `trace_dropped` | Level 3 records the log could not keep up with |

When a Pier ends an attachment while the Deck is still there (the session
goes on), its last frames (the cancellations, a mode restore) are still
answered: the Pier keeps the attachment's log open for those answers, at most
2 seconds, and writes the detach summary after them, so both sides count the
same frames.

Level 3 never slows the device: frame records are written by one background
thread through a bounded queue, and when the log falls behind, records are
dropped and counted in `trace_dropped`. The counters are always exact. A
Deck's USB component (the macOS helper, the Windows USB service) also writes
the same counters, as the device saw them, to its own log when a session
ends (`forwarding counters …`).

**Privacy.** Treat a Level 3 log on either side as a record of everything
typed and pressed. Every Deck and Pier writes every report a forwarded device
sends and every pen button edge. The macOS Deck also writes every key it
sends, and the Windows Pier every key it types into the session; the Windows
Deck, the Linux Pier and the macOS Pier write no keys today. Keyboards and
mice are never forwarded. Level 3 is off by default (Level 0); raise it only
for a test, and lower it after. Credentials never appear in these records.
