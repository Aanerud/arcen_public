# Pier configuration reference

Every key a Pier accepts in `pier.json`, with its type, default, meaning, when
a change takes effect, and the release that first accepted it. The file is
strict JSON: an unknown key, a wrong type or an invalid value stops the Pier
at start with a message naming the key (see [Validation errors](#validation-errors)).

- Linux: `/etc/arcen/pier.json`
- Windows: `%ProgramData%\Arcen\pier.json`
- macOS: `/Library/Application Support/Arcen/pier.json`

`audio`, `microphone_input` and `platform` are required; every other section
may be omitted. Paths may be absolute; relative `tls`, `capture` and
disclaimer paths (and Linux `platform` paths) resolve against the directory
that holds `pier.json`. Secrets are never written into the file — TLS keys are
paths. Validate before restarting with `arcen-pier validate-config --config <path>`.
How the sections fit together, the installers' defaults and the audio policy
are explained in [Unified Pier configuration](pier-configuration.md); the
[administration guide](pier-administration.md) explains the policies behind
the video, GPU and session keys.

**Since.** The first Arcen release that accepted the key. `≤0.13` means the key
predates 0.13.0, the first release with tagged history. A Pier older than a
key's release refuses a file that contains it, so add a key only after the
Pier is upgraded, and keep the previous `pier.json` for a rollback.

**Kept in step with the code.** `scripts/pier_config_reference.py` reads the
configuration types (`shared/session/src/pier_config.rs` and each host's
`platform` section) and fails — in `python3 -m unittest
scripts/test_operations_references.py` and in
`scripts/check_shared_contracts.py` — when a key the Pier accepts is missing
here, a row names a key it no longer accepts, or a row lacks a type, default,
release or meaning. `--write` adds a row for each new key with its release
computed from git history; fill in the rest.

## Common keys

| Key | Type | Default | Since | Meaning | Takes effect |
| --- | --- | --- | --- | --- | --- |
| `audio.compressed` | bool | Required. Built-in `false`; packaged templates `true` | ≤0.13 | `false` selects PCM; `true` selects fixed Opus policy. | Restart |
| `audio.enabled` | bool | Required. Built-in `false`; packaged templates `true` | ≤0.13 | Enables host-to-Deck audio. | Restart |
| `audio.local_playback` | string | `muted` | ≤0.13 | Whether the host's own speakers stay audible during a session: `muted` (default) keeps the room silent for the whole session, detached time included, and refuses a session on a host that cannot prove it; `audible` keeps them playing. See [Local playback](pier-configuration.md#local-playback). | Restart |
| `auth.disclaimer.directory` | path string | Linux `/etc/arcen/disclaimers`; Windows `disclaimers` relative to config | ≤0.13 | Directory containing `<locale>.txt`. | Restart |
| `auth.disclaimer.enabled` | bool | `false` | ≤0.13 | Requires disclaimer acknowledgement before OS authentication. | Restart |
| `auth.disclaimer.locale` | string | `en_US` | ≤0.13 | Locale file stem. | Restart |
| `auth.reconnect_window_secs` | u32 | `180` | ≤0.13 | Direct resume window. Valid shared range is 0 through 7200. Zero disables resume. The host keeps its display authority for the whole window, so this is also how long another user waits after somebody disconnects. The session is locked as soon as the connection drops; on a Windows Pier the returning Deck then asks for the password, which unlocks the same session. | Restart |
| `capture.binary` | path string | unset | ≤0.13 | Legacy external-helper path; accepted with a warning and ignored because Pier always spawns its own `capenc` subcommand. | Restart |
| `capture.provider` | string or absent | absent (`auto`) | 0.16.1 | Linux. `auto` chooses from host facts (Xorg installed → X11; otherwise a qualified headless Wayland with DRM; otherwise refuse), `xorg` or `wayland` override it and refuse to start when they cannot be honoured. `wayland` is accepted only by a `wayland-provider` build. See "Which desktop a Linux Pier serves" under Installation. Windows and macOS refuse the key. | Restart |
| `capture.wayland_auto_requalify` | bool | `true` | 0.17.0 | Linux headless Wayland. Whether the Pier re-qualifies the host itself at start when an update made its record stale, or when the record skipped X11 applications for an unsafe `/tmp/.X11-unix` that is sound again (once per boot); `false` only refuses (stale record) or serves without X11 applications, naming the command to run. See "Qualifying a host for headless Wayland" in the [administration guide](pier-administration.md). | Restart |
| `capture.wayland_compositor_prefix` | path string | unset (`/usr`) | 0.17.0 | Linux headless Wayland. The prefix GNOME Shell or Mutter is installed in (`<prefix>/bin/gnome-shell`). A side-by-side install such as `/opt/arcen-gnome/51` is used only by Arcen's sessions. See "Upgrading the GNOME session on EL10" in the [administration guide](pier-administration.md). | Restart and requalify |
| `capture.wayland_qualification_record` | path string | unset (the production record) | 0.17.0 | Linux headless Wayland. The qualification record this Pier reads and `arcen-pier wayland qualify` writes. A development Pier names its own so it never reads or overwrites the installed service's. | Restart |
| `clipboard.content` | string | policy default `all`; packages `all` | ≤0.13 | `all`, `text`, or `image`. | Restart |
| `clipboard.direction` | string | policy default `both`; packages `both` | ≤0.13 | `both`, `client_to_host`, `host_to_client`, or `disabled`. | Restart |
| `clipboard.max_bytes` | usize | policy default and packages `8388608` | ≤0.13 | Encoded clipboard cap. Valid 1 MiB through 20 MiB. | Restart |
| `listen.host` | string | Linux built-in `127.0.0.1`, Linux package `0.0.0.0`; Windows `0.0.0.0` | ≤0.13 | Bind address. | Restart |
| `listen.port` | nonzero u16 | `18444` | ≤0.13 | Mandatory direct QUIC UDP port. Bind failure stops startup. | Restart |
| `listen.quic_port` | u16 or absent | absent | ≤0.13 | Deprecated migration alias for the QUIC UDP port; new configs must omit it. | Restart |
| `logging.level` | integer | `0` | ≤0.13 | Operational profile: 0 Critical, 1 Error, 2 Info, 3 Debug. | Linux SIGHUP, Windows control 201, restart |
| `logging.qos_targets.drop_critical_basis_points` | u16 | `500` | ≤0.13 | Critical drop threshold. 500 is 5%. | Linux SIGHUP, Windows control 201 |
| `logging.qos_targets.drop_degraded_basis_points` | u16 | `50` | ≤0.13 | Degraded drop threshold. 50 is 0.5%. | Linux SIGHUP, Windows control 201 |
| `logging.qos_targets.fps_critical_percent` | u8 | `70` | ≤0.13 | Critical FPS percent threshold, of the target or, when the capture proves a still source, of the changed-content rate (`fps_content`). | Linux SIGHUP, Windows control 201 |
| `logging.qos_targets.fps_degraded_percent` | u8 | `90` | ≤0.13 | Degraded FPS percent threshold, of the same expected rate. | Linux SIGHUP, Windows control 201 |
| `logging.qos_targets.heartbeat_critical_misses` | u32 | `3` | ≤0.13 | Missed-heartbeat critical threshold. | Linux SIGHUP, Windows control 201 |
| `logging.qos_targets.input_critical_ms` | u32 | `120` | ≤0.13 | Critical input latency. | Linux SIGHUP, Windows control 201 |
| `logging.qos_targets.input_degraded_ms` | u32 | `50` | ≤0.13 | Degraded input latency. | Linux SIGHUP, Windows control 201 |
| `logging.qos_targets.rtt_critical_ms` | u32 | `150` | ≤0.13 | Critical RTT threshold. | Linux SIGHUP, Windows control 201 |
| `logging.qos_targets.rtt_degraded_ms` | u32 | `60` | ≤0.13 | Degraded RTT threshold. | Linux SIGHUP, Windows control 201 |
| `logging.retention_days` | u16 | `30`, normalized 7 through 100 | ≤0.13 | Log archive retention. | Linux SIGHUP, Windows control 201 |
| `logging.verbosity` | integer | unset | ≤0.13 | Legacy one-release mapping: 0→Error, 1→Info, 2/3→Debug. Mutually exclusive with `logging.level`. | Linux SIGHUP, Windows control 201, restart |
| `microphone_input.enabled` | bool | Required. Built-in `false`; packaged templates `true` | ≤0.13 | Enables optional Deck microphone publication policy. | Restart |
| `redirection.timezone` | bool | Built-in `false`; packaged templates `true` | ≤0.13 | Linux sets `TZ` in authenticated desktop process tree. Windows temporarily changes machine time zone under journal. macOS sets `TZ` in the served GUI launchd session for newly launched apps only. | Restart |
| `tls.cert` | path string | package path | ≤0.13 | PEM certificate chain. Alias `certificate` maps to `cert`. | Restart or TLS reload |
| `tls.disabled_cipher_suites` | array of suite names | `[]` | ≤0.13 | Blacklists the three rustls/ring TLS 1.3 suites. | Restart or TLS reload |
| `tls.expected_sans` | array of strings | `[]` | ≤0.13 | Extra exact DNS/IP SANs that must appear in the leaf. | Restart or TLS reload |
| `tls.expiry_warning_days` | u64 | `30` | ≤0.13 | Warning window before certificate expiry. | Restart or TLS reload |
| `tls.key` | path string | package path | ≤0.13 | PEM private key. Alias `private_key` maps to `key`. | Restart or TLS reload |
| `tls.minimum_version` | `TLS1.3` | `TLS1.3` | ≤0.13 | Shipped QUIC requires TLS 1.3. | Restart or TLS reload |
| `tls.mode` | string | unset or `pem` | ≤0.13 | Only PEM files are supported. | Restart or TLS reload |
| `video.bit_depth` | string | Built-in `8`; packages `10` | ≤0.13 | Ceiling coded component depth: `8`, `10`, or `12`. This is a policy ceiling under `video.color_policy`'s `default-*` values (see [Colour fidelity policy](pier-administration.md#colour-fidelity-policy-videocolor_policy)), and an absolute value under its `always-*` values. Packaged hosts expose the proven 10-bit ceiling without forcing it. `12` requires the software encoder tier: NVENC has no 12-bit mode at any subsampling. | Restart |
| `video.chroma` | string or absent | absent in packages | ≤0.13 | Legacy host default (`yuv420` or `yuv444`). Use `video.variant` when the full format must be pinned exactly. | Restart |
| `video.codec` | string or absent | absent in packages | ≤0.13 | Optional exact administrator codec pin: `h264`, `h265`/`hevc`, or `av1`. Omit for automatic client-capability/hardware selection. | Restart |
| `video.color_matrix` | string | `bt709` | ≤0.13 | Ceiling matrix coefficients used to derive luma/chroma from RGB: `identity`, `bt709`, `bt601`, or `bt2020ncl`. | Restart |
| `video.color_policy` | string | `default-off` | ≤0.13 | `always-on`, `always-off`, `default-on`, or `default-off`. Governs how `bit_depth`/`color_range`/`color_matrix` interact with a negotiating client. See [Colour fidelity policy](pier-administration.md#colour-fidelity-policy-videocolor_policy). | Restart |
| `video.color_range` | string | Built-in `limited`; packages `full` | ≤0.13 | Ceiling coded sample range: `limited` or `full`. Existing hand-written deployments that omit it retain `limited`; packaged hosts expose the full-range ceiling under `default-off`. | Restart |
| `video.desktop_encoding` | string | `sdr` | ≤0.13 | Linux. What the Xorg desktop's code values mean, which Xorg cannot report: `sdr` or `rec2100-pq`. Set `rec2100-pq` only when a colour-managed application writes Rec.2100 PQ into the desktop (for example Flame's HDR UI with graphics monitor `Rec.2100-PQ`); a ten-bit HDR request then stays PQ / BT.2020 instead of resolving to Grading, a Grading session is converted to true BT.709 SDR, and eight-bit sessions (Auto, Speed) are refused with a message naming Grading and HDR. Windows rejects any value but `sdr` because it reads HDR state from the OS. | Restart |
| `video.encoder` | string | `auto` | ≤0.13 | `auto`, `nvenc`, or `software-h264` (`openh264` alias on Windows); Windows also takes `mf-hw`, the Media Foundation hardware encoder (Alpha). `nvenc`, `mf-hw` and `software-h264` are exact backend pins. | Restart |
| `video.fps` | u32 or absent | absent | ≤0.13 | Administrator frame-rate ceiling, 1 through 240, for every preset. Absent (the packaged default since this release): Auto and Speed follow the refresh the Deck reports for its display (up to 240; each monitor its own display's), capped only by what the host proves (encoder, capture) and lowered at run time when the link or the host cannot keep up; Grading and HDR keep 30 fps. Hosts installed from an older template keep its `"fps": 60`, which caps the rate at 60 (and is reported as `fps_basis=administrator` once a Deck reports a faster display); remove the key to follow the display. A Deck that states no request is served 60. | Restart |
| `video.qp_map` | string or object | Built-in `off`; packaged templates `{"auto":"on","speed":"on"}` | ≤0.13 | Linux, Windows; accepted/no-op on macOS. Damage-driven NVENC QP maps: `off`, `neutral`, or `on`, either as one string for every served pipeline or an object keyed by `auto`, `speed`, `grading`, `hdr`, `software`, `custom`. Missing object keys default to `off`. Linux eight-bit CUDA and macOS VideoToolbox do not carry maps. See `docs/architecture/qp-maps.md`. | Restart |
| `video.variant` | string or absent | absent | ≤0.13 | Strongest exact administrator pin: a complete probe-matrix variant id such as `hevc-444-10-full-bt709`. It overrides the individual format keys and the Deck's automatic codec choice. | Restart |
| `video.x11_desktop_depth` | string | `auto` | 0.17.0 | Linux (Xorg). The depth a new dedicated Xorg desktop is created at: `auto`, `24`, or `30`. Under `auto`, a desktop is created at 30 only for a ten-bit session (Grading, HDR, or ten-bit custom axes) or a `rec2100-pq` desktop, and at 24 otherwise. The depth is fixed for the desktop's whole life; see [Linux desktop depth](pier-administration.md#linux-desktop-depth). Set `30` on hosts used for grading (Flame, Resolve). Other hosts ignore it. | Restart |
| `video.software.cpu_share` | integer or absent | absent (= 50) | 0.21.0 | The share of the host's logical cores the software canvas pipeline (ADR 0028) may spend each frame, a whole percentage from 1 to 100. Its governor spends that budget on text and other exact updates first and lowers a moving surface's frame rate, then its quality, then its size before text waits. No Pier serves the canvas pipeline yet, so the key has no effect today. Out-of-range values fail configuration loading. | Restart |
| `video.lossless_refinement` | string | `enabled` (absent = `enabled`) | 0.19.1 | Exact still image. `enabled`: when part of the picture stops moving, the Pier sends those exact pixels losslessly and the Deck paints and checks them, for a Deck whose user has **Exact still image** switched on (the Deck's default), and only on eligible sessions: Grading or HDR, HEVC 4:4:4 ten-bit, a CPU refine source and one display — today Linux Xorg depth-30 desktops, Linux Wayland desktops on a compositor that serves Grading and HDR (GNOME 50 or later), Windows Grading and HDR sessions, and macOS Grading and HDR sessions. Every other session streams as before and the Deck's Stream Statistics show why it is off. It uses spare bandwidth only while the picture is still: up to half of what the connection has to spare, measured once a second, paused while video needs the link (the session's video bitrate is the limit only before the first measurement). `disabled`: never. `validate-config` prints the resolved state on Linux and Windows. On macOS the key also decides whether the daemon offers the refine lane. Unknown tokens fail configuration loading. See [Exact still image](../user-guide.md#exact-still-image). | Restart |
| `wayland.first_login_setup` | string | `run` | 0.17.0 | Linux (headless Wayland desktops); other Piers accept and ignore it. `run`: on a user's first desktop, GNOME's initial-setup assistant (`gnome-initial-setup --existing-user`) and GNOME Shell's welcome tour run exactly as after a GDM login. `skip`: before the desktop starts, Arcen writes GNOME's own completion markers for that user (`~/.config/gnome-initial-setup-done` and `org.gnome.shell welcome-dialog-last-shown-version`), as finishing them would have; nothing else changes and no input is faked. `wayland qualify` always skips for its temporary account. Unknown tokens fail configuration loading. | Restart |
| `wayland.lab_seat_pen` | bool | `false` | 0.17.0 | Lab only. Gives each headless Wayland session a virtual tablet on a private udev seat, for a compositor built with the headless-input lab patch. Not for production: it needs a patched Mutter and grants the session user its own virtual pen's event node. | Restart |
| `wayland.session_mode` | string | `auto` | 0.17.0 | Linux (Wayland desktops); other Piers accept and ignore it. `auto`: a new desktop runs natively on its own logind seat with a real pen when the qualification record proves it and the seat can be built (one per host), otherwise headless with the reason logged. `native_seat`: native or the sign-in is refused. `headless`: never native. See "Native desktops and the pen". Unknown tokens fail configuration loading. | Restart |
| `usb.native_tablet` | string | absent (= off) | 0.19.0 | Linux. `enabled`: the Pier offers Native tablet — a Deck's physical pen tablet attached to the signed-in user's X11 or native-seat Wayland desktop as a virtual USB device through the kernel's USB/IP `vhci-hcd` (ADR 0020, ADR 0021) — and loads `vhci-hcd` when it starts. `disabled` or absent: never offered; a Deck that forwards its tablet is told so on the tablet's row, keeps the tablet, and its pen uses Tablet support. The installer sets it with `--native-tablet` / `--no-native-tablet`. The 0.18 lab switch `ARCEN_USB_HARD_LAB=1` in the service environment is a deprecated alias for this release, honoured only while the key is absent. The Windows Pier accepts and ignores the key and offers Native tablet whenever the session's Windows Ink pen device exists: it attaches nothing to the kernel, reads the bridged pen itself and injects it as Windows Ink (ADR 0023 amendment); the macOS Pier accepts and ignores the key and offers Native tablet whenever it is signed with the virtual-HID entitlement (ADR 0022). Unknown tokens fail configuration loading. | Restart |
| `privacy.desk` | string | absent (= `on`) | 0.20.4 | Every Pier. Applies while a Deck is attached to a desktop the desk's own monitors show (a joined console session, another product's desktop, the macOS console owner's session, the Windows console session); a headless Wayland desktop is on no desk monitor and is unaffected. `required` since 0.21.3. `on`, or absent (what every installer ships): each Deck's user chooses (**Settings › Privacy › Keep the host's desk private**, on by default). For a Deck that keeps it on, the desk's monitors go dark and its keyboard and mouse are blocked as far as the Pier can; what it cannot do (a dummy plug or a monitor Windows cannot darken, a joined Wayland desk, input it cannot block) is logged once as a warning and shown on the Deck, and the session goes on, also when a check during the session fails. `required`: always private, whatever the Deck asks; a desk that cannot be made private refuses the attachment, or ends it when a check during the session fails (`console_privacy_unavailable`, see the error codes), for sites whose security rules demand it. On the macOS and Windows Piers, a session that will not lock when its Deck leaves keeps the desk dark and its input blocked until it locks (asked again every 30 s, logged as an error; a Deck that signs in meanwhile is told the host is busy and why); with `on` the macOS desk gets it back unlocked after a minute, and the Windows desk gets its monitors and input back before the lock, as before. `off`: the desk stays live; logged as a warning at every start and shown on the Deck. How each Pier darkens the desk differs (Linux zero gamma ramps, macOS zero transfer tables, Windows: the session is served on a virtual display and the desk's monitors are detached from the desktop, then restored exactly). Unknown tokens fail configuration loading. The macOS `platform.desktop.deskside.enabled` it supersedes is still accepted (`true` contradicts `off`; `false` no longer turns privacy off). | Restart |
| `usb.hid_devices.enabled` | bool | `true` (and `true` with `usb.hid_devices` absent) | 0.21.7 | Device forwarding (ADR 0030): the HID devices a Deck forwards to this host beside a pen tablet, such as colour panels, game controllers, 3D mice and button boxes. **On by default**: with `usb.hid_devices` absent, the Pier forwards every device the shared classifier admits and its route presents, with nothing to install or set up; several devices at once, each attached and given back on its own. `false` turns device forwarding off; the Deck's row says the host's administrator turned it off. Tablets are unaffected (`usb.native_tablet`). Keyboards, mice, pointers, pens, storage, audio, cameras and every other non-HID device are never forwarded, whatever the keys below say: keyboards, mice and pens reach the host through Tablet support and Arcen's own input. Linux Pier: the device stays on `seat0`, ignored by every display server and console, its `hidraw`, `event` and `js` nodes owned by the session's user, on any desktop with a signed-in user, the joined console included; its input reaches the host only once its nodes are proved (no keyboard, pointer or keyboard key, `hid-generic` the only driver), so a device a vendor HID driver takes is refused for now (the DualSense and DualShock 4; older 3Dconnexion mice with Logitech ids, such as the SpaceNavigator, under `hid-lg`; pads under `hid-nintendo`, `hid-steam` or `hid-lg`); it needs the kernel's `vhci-hcd`, which the Pier loads at start. The macOS and Windows Piers accept the keys and forward nothing yet. A malformed value fails configuration loading. | Restart |
| `usb.hid_devices.deny` | array of strings | `[]` | 0.21.7 | Devices this host refuses. Each entry is a class (`game_controller`, `multi_axis`, `consumer`, `vendor`), one product `vvvv:pppp` or every product of a vendor `vvvv:*` (four hexadecimal digits each). `deny` wins over `allow`. Unknown entries fail configuration loading. | Restart |
| `usb.hid_devices.allow` | array of strings | absent (= every admitted device) | 0.21.7 | When written, narrows forwarding to the devices it names: an entry as in `deny` that names the device's id or every one of its classes. An empty list fails configuration loading (use `enabled: false` to turn forwarding off). | Restart |
| `usb.hid_devices.max_devices` | integer | `16` | 0.21.7 | A safety bound against resource exhaustion, not a product limit: the most forwarded devices one connection holds at once on this Pier (each takes a virtual host controller port, a helper and a seat rule), 1 through 16. Out-of-range values fail configuration loading. | Restart |

## Linux `platform.*` keys

Linux Piers only. Paths may be relative to `pier.json`.

| Key | Type | Default | Since | Meaning | Takes effect |
| --- | --- | --- | --- | --- | --- |
| `platform.audio.capture_binary` | path string | package path | ≤0.13 | audiocap helper. **Target state:** becomes `arcen-pier audiocap`. | Restart |
| `platform.audio.pactl_binary` | path string | `/usr/bin/pactl` | ≤0.13 | PulseAudio/PipeWire-Pulse control binary. | Restart |
| `platform.audio.user` | string | `session` | ≤0.13 | `session` or `host` audio runtime owner. | Restart |
| `platform.auth.mode` | string | `pam` | ≤0.13 | Only `pam` is accepted in release builds. `none` is refused by SEC-001. | Restart |
| `platform.auth.pam_service` | string | `login` | ≤0.13 | PAM service name. | Restart |
| `platform.auth.unsafe_allow_remote_no_auth` | bool | `false` | ≤0.13 | Retired SEC-001 compatibility key. Parses, but release builds refuse startup when `true`. | Restart |
| `platform.capture.display` | string | `:0`, package `:0` | ≤0.13 | X display for capture. | Restart |
| `platform.capture.height` | u32 | `0` | ≤0.13 | Advertised height placeholder when live size not known. | Restart |
| `platform.capture.monitor` | u32 | `1` | ≤0.13 | **Linux 1-based** monitor index. Pier subtracts 1 for capenc. Not interchangeable with Windows `output_index`. | Restart |
| `platform.capture.width` | u32 | `0` | ≤0.13 | Advertised width placeholder when live size not known. | Restart |
| `platform.capture.xauthority` | path string | unset | ≤0.13 | Xauthority for capture child. | Restart |
| `platform.deskside.console_display` | string | unset | ≤0.13 | Physical console `DISPLAY`. | Restart |
| `platform.deskside.console_uid` | u32 | unset | ≤0.13 | Expected local seat0 owner UID. | Restart |
| `platform.deskside.console_xauthority` | path string | unset | ≤0.13 | Physical console Xauthority. | Restart |
| `platform.deskside.enabled` | bool | `false` | ≤0.13 | Physical-console privacy guard. | Restart |
| `platform.deskside.firmware_sha256` | string | empty | ≤0.13 | Pinned normalized DMI/chassis hash. | Restart |
| `platform.deskside.input_devices` | array of paths | `[]` | ≤0.13 | Expected keyboard/pointer devices. | Restart |
| `platform.deskside.outputs[].drm_sha256` | string | required per output | ≤0.13 | Pinned DRM identity hash. | Restart |
| `platform.deskside.outputs[].edid_sha256` | string | required per output | ≤0.13 | Pinned EDID hash. | Restart |
| `platform.deskside.outputs[].name` | string | required per output | ≤0.13 | Physical output name. | Restart |
| `platform.input.mode` | string | built-in `none`, package `uinput` | ≤0.13 | `none` or `uinput`; `uinput` requires PAM. | Restart |
| `platform.logging.managed_log` | path string | package `/var/log/arcen/arcen-pier.log` | ≤0.13 | Fixed JSONL file reopened on SIGHUP. | SIGHUP or restart |
| `platform.multi_monitor.advertise_enabled` | bool | `true` | ≤0.13 | Administrator off switch. `true` permits advertisement only after startup has found usable NVIDIA heads; `false` withholds `multi_monitor_v1`. | Restart |
| `platform.multi_monitor.allow_software_fallback` | bool | `false` | ≤0.13 | Permit exact overflow monitors to use OpenH264/H.264/4:2:0 when the NVENC ceiling is exhausted. Full-color displays receive NVENC priority and the complete roster still fails atomically if any software geometry is unsupported. | Restart |
| `platform.multi_monitor.heads` | array of strings | `[]` (discover) | ≤0.13 | Empty means run the NVIDIA Xorg head probe at service start. A non-empty list is an administrator override and ordered ceiling, for example `["DFP-0", "DFP-1"]`; Pier provisions the first N heads of the roster for an N-monitor request. | Restart |
| `platform.multi_monitor.nvenc_session_limit` | u8 or null | unset | ≤0.13 | Optional operator ceiling for simultaneous NVENC sessions. Unset uses measured runtime admission: Pier opens the planned encoder set rather than guessing from the GPU model. | Restart |
| `platform.session.agent_bin` | path string | discovered or package path | ≤0.13 | Session agent helper. **Target state:** becomes `arcen-pier session-agent`. | Restart |
| `platform.session.default_desktop` | string or absent | absent | 0.20.2 | Linux, console mode. The desktop a sign-in from a Deck starts for an account that never chose one: the name of an X session entry in `/usr/share/xsessions` without `.desktop` (`ls /usr/share/xsessions`; for example `gnome-classic`). Before the login screen takes the sign-in (or Arcen's own login session starts, on a host without a display manager), the Pier records it in the account's settings through AccountsService (`SetXSession`, `SetSession`), as choosing it on the login screen would, only when the account has no choice of its own (no setting, or the distribution template's `Session`); an account's own choice is never changed. Absent: GDM starts the account's setting (often the template's `gnome`). A name with other characters fails configuration loading; a desktop that is not installed is logged at start and never applied. See [Which desktop a sign-in from a Deck starts](pier-administration.md#which-desktop-a-sign-in-from-a-deck-starts). | Restart |
| `platform.session.desktop` | string | `gnome` | ≤0.13 | `gnome` or `gnome-classic`. The desktop of a dedicated desktop (`platform.session.mode` `dedicated`), and of Arcen's own login session on a host without a display manager when the account's settings name no desktop of its own (or one Arcen applied) and `platform.session.default_desktop` is absent. | Restart |
| `platform.session.disconnected_idle_timeout_secs` | u64 or null | unset/null | ≤0.13 | Linux-only opt-in hygiene. When set to a value greater than 0, a persistent desktop that has been continuously disconnected for longer than this limit is torn down before the next connection creates a fresh desktop. Omit or set `null` to preserve the default persistent-forever behaviour. | Restart |
| `platform.session.display` | string | built-in `:10`, package `:11` | ≤0.13 | Dedicated PAM display. Valid `:1` through `:99`. | Restart |
| `platform.session.gpu_head` | string | built-in `DFP-1`, package `DFP-2` | ≤0.13 | Dedicated NVIDIA head. Valid `DFP-0` through `DFP-3`. | Restart |
| `platform.session.mode` | `console` or `dedicated` | `console` | 0.20.1 | `console` joins the session the account already holds at the workstation (GDM, its own session in another remote-desktop product, or the one Arcen started) and completes a sign-in while nobody is signed in through GDM's login screen, so the desk later resumes it; on a host without a display manager it starts the account's real, persistent login session (`gnome-session` on `seat0`, PAM service `arcen-login`) and joins that. Disconnect locks the session and never ends it ([ADR 0025](../adr/0025-arcen-joins-the-users-session.md)). `dedicated` is an explicit opt-in, never a default: a private Xorg desktop per sign-in whose heads are created to the Deck's displays, ended when its connection ends; kept only for that Deck-shaped layout. Ignored when the desktop provider is Wayland. | Restart |
| `platform.session.guest_layout` | `deck` or `keep` | `deck` | 0.21.4 | Linux, console mode. Another remote-desktop product's desktop (its own X server on `seat0`). `deck`: a Deck that matches its layout lays the desktop out to its own monitors when it attaches, only after the Pier finds that product's own client not connected, and the Deck's layout stays when the Deck leaves (the session is still locked); the layout before is recorded in `/run/arcen/console-layout-before-deck.json`. `keep`: the product's layout is never changed; each Deck monitor shows the monitor in its place, fitted. See [Joining the user's session](pier-administration.md#joining-the-users-session-console-mode). Unknown tokens fail configuration loading. | Restart |
| `platform.session.launcher_bin` | path string | discovered or package path | ≤0.13 | Privileged PAM launcher. **Target state:** becomes `arcen-pier session-launcher`. | Restart |
| `platform.session.runtime_root` | path string | `/run/arcen/sessions` | ≤0.13 | Root-owned session artifact directory. | Restart |
| `platform.session.wayland_x11_apps` | `auto`, `on` or `off` | `auto` | 0.17.0 | X11 applications in headless Wayland sessions, through the compositor's Xwayland. `auto` serves them where `/usr/bin/Xwayland` is installed and the qualification record proves it (requalify after installing Xwayland); `on` refuses to start unless both hold; `off` starts every compositor with `--no-x11`. Each session then runs one Xwayland (about 80 MB of memory). Logged at start as `X11 applications in Wayland sessions: …`. See [X11 applications (Xwayland)](../architecture/linux-wayland-provider.md#x11-applications-xwayland). | Restart and requalify |
| `platform.session.xorg_bin` | path string | built-in `/usr/libexec/Xorg` | ≤0.13 | Xorg executable. | Restart |
| `platform.session.xorg_config_template` | path string | built-in `/run/arcen/xorg.conf`, package `/etc/arcen/xorg.conf` | ≤0.13 | Single-head NVIDIA Xorg template. Its `BusID` is checked against the host's NVIDIA GPUs before each X server starts. | Restart |
| `platform.session.zoneinfo_root` | path string | `/usr/share/zoneinfo` | ≤0.13 | Trusted IANA time-zone database root. | Restart |

## Windows `platform.*` keys

Windows Piers only. See also "Reserving a GPU on a multi-GPU host" and "Display scale" in the [administration guide](pier-administration.md).

| Key | Type | Default | Since | Meaning | Takes effect |
| --- | --- | --- | --- | --- | --- |
| `platform.desktop.adapter` | string | unset | ≤0.13 | Exact case-insensitive DXGI adapter description. Mutually exclusive with `platform.desktop.output_index`. | Restart |
| `platform.desktop.deskside.capture_sha256` | string | empty | ≤0.13 | Pinned capture output hash. | Restart |
| `platform.desktop.deskside.enabled` | bool | `false` | ≤0.13 | Pinned deskside: desk privacy that additionally requires bare-metal and monitor pins (the keys below) and refuses anything they do not prove. Desk privacy itself is on by default (`privacy.desk`); `true` here with `privacy.desk` `off` fails configuration loading. | Restart |
| `platform.desktop.deskside.firmware_sha256` | string | empty | ≤0.13 | Pinned SMBIOS firmware hash. | Restart |
| `platform.desktop.deskside.monitors[].edid_sha256` | string | required per monitor | ≤0.13 | Monitor EDID hash. | Restart |
| `platform.desktop.deskside.monitors[].identity_sha256` | string | required per monitor | ≤0.13 | Physical monitor identity hash. | Restart |
| `platform.desktop.output` | u32 | `0` when adapter is set | ≤0.13 | Adapter-local output ordinal. Valid only with `platform.desktop.adapter`. | Restart |
| `platform.desktop.output_index` | u32 | `0` | ≤0.13 | **Windows 0-based** global attached-output index. Not interchangeable with Linux `monitor`. | Restart |
| `platform.first_login_timeout_secs` | u64 | `300` | ≤0.13 | CP first-login session wait. Valid 30 through 1800. | Restart |
| `platform.font_smoothing` | string | `unchanged` | 0.17.0 | `grayscale` replaces ClearType with grey-scale text anti-aliasing for the length of each session and restores the user's setting when the session's agent ends. ClearType's sub-pixel colour fringes show as coloured text edges on a Deck, worst on 4:2:0 Auto/Speed streams. The user's stored preference is never written. A volatile per-session marker (`HKCU\Software\ArcenVolatile`, gone at logoff) records the change, so if the agent is killed, the next agent start in that session restores ClearType whatever the policy is then; logoff also restores it. Affects everything drawn in that Windows session, including a physical console. | Next session |
| `platform.iddcx.enabled` | bool | `false` | ≤0.13 | Dormant source-research gate. Supported packages do not ship an Arcen IddCx driver; leave `false`. | Restart |
| `platform.iddcx.render_adapter.description` | string | unset | ≤0.13 | Research-only exact adapter selector; has no supported packaged provider. | Restart |
| `platform.iddcx.render_adapter.stable_id` | string | unset | ≤0.13 | Research-only exact adapter selector; has no supported packaged provider. | Restart |
| `platform.logging.rotate_mb` | u64 | `32` | ≤0.13 | Active log rotation size in MiB. | Windows control 201 or restart |
| `platform.multi_monitor.advertise_enabled` | bool | `true` | ≤0.13 | Administrator off switch. `true` permits advertisement only after startup chooses an eligible live NVIDIA/NVENC streaming adapter; `false` withholds `multi_monitor_v1`. | Restart |
| `platform.multi_monitor.allow_software_fallback` | bool | `true` | ≤0.13 | Allow eligible non-4:4:4 monitors to use MF/H.264/YUV420 when exact geometry is supported; otherwise reject the complete roster. | Restart |
| `platform.multi_monitor.allowed_adapters` | array of strings | `[]` | ≤0.13 | Exact case-insensitive DXGI adapter descriptions that multi-monitor may use. Empty means any eligible adapter that is not excluded; startup resolves the effective streaming adapter. | Restart |
| `platform.multi_monitor.excluded_adapters` | array of strings | `[]` | ≤0.13 | Exact case-insensitive DXGI adapter descriptions multi-monitor must not use. Prefer this to reserve a GPU for other work. | Restart |
| `platform.multi_monitor.max_monitors` | u8 or null | unset | ≤0.13 | Optional operator ceiling on the advertised monitor count, 1 through 4. Native NVIDIA headless mode clamps this to its hardware-validated safe provider maximum (currently 2); an explicit lower value still wins. In ordinary attached-output mode the signed-in session reads the outputs: a layout with more displays than the PC has monitors opens on the monitors it has, so a ceiling only stops the Deck asking for more. | Restart |
| `platform.multi_monitor.nvenc_session_limit` | u8 or null | unset | ≤0.13 | Optional operator ceiling for simultaneous NVENC sessions across allowed adapters. Unset uses measured runtime admission: Pier attempts the complete planned encoder set and observes whether it meets the configured QoS thresholds. | Restart |
| `platform.multi_monitor.nvidia_headless_enabled` | bool or null | unset/null | ≤0.13 | Provision missing monitors through unused native NVIDIA display IDs on the selected streaming adapter. `null` lets startup enable it for a GRID/Quadro-class adapter, `false` is an off switch, and `true` forces the provider. Cannot be combined with `platform.iddcx.enabled`. | Restart |
| `platform.media_foundation_hardware` | bool | `true` | 0.20.3 | Lets Auto serve a GPU without NVENC (Intel, AMD, or any vendor that registers a hardware encoder MFT) through its Media Foundation hardware encoder, labelled **Alpha**: after NVENC, before OpenH264, and only once a per-session admission probe has encoded a picture whose SPS proves H.264 or HEVC 8-bit 4:2:0. `false` keeps such hosts on OpenH264. Grading and HDR stay refused on this path; multi-monitor sessions use OpenH264. `video.encoder: "mf-hw"` pins it (a failed admission then refuses the session). | Next session |

## macOS `platform.*` keys

macOS Piers only. The macOS Pier is not yet a supported host release.

| Key | Type | Default | Since | Meaning | Takes effect |
| --- | --- | --- | --- | --- | --- |
| `platform.agent_bundle_id` | string | `pier.arcen.tech.agent` | ≤0.13 | Bundle identifier of the per-session agent the Pier launches into the GUI session. Must not be empty. | Restart |
| `platform.desktop.deskside.enabled` | bool | absent | 0.20.3 | Superseded by `privacy.desk` (on by default) in 0.20.4. Still accepted: `true` is what the Pier does anyway (and fails configuration loading with `privacy.desk` `off`); `false`, which the 0.20 package wrote, no longer turns desk privacy off and is logged at start. With desk privacy on, every display but the Pier's own virtual displays goes dark (an all-zero transfer table, read back) and an event filter drops every keyboard, pointer, scroll, tablet, gesture and system-key event the Pier did not post; a display that stays lit for two seconds is reported to the Deck (and ends the session when `privacy.desk` is `required`); never at the login window; a session that cannot be made private is refused `console_privacy_unavailable` only when `privacy.desk` is `required`. Needs the Accessibility grant keyboard input already needs (without it the desk's input stays live and the Deck is told); `input_backend` `virtual_hid` cannot block the desk's input (a virtual keyboard cannot be told from the desk's), so a private session keeps the displays dark and reports the input live, and the configuration fails to load with `privacy.desk` `required`. While an application holds Secure Event Input (a password field) the desk's keystrokes reach it unfiltered; Siri, Voice Control and dictation at the desk, and displays fed by screen capture (DisplayLink, Sidecar, AirPlay), are not covered. See [deskside recovery](deskside-recovery.md). | Restart |
| `platform.input_backend` | string | `auto` | ≤0.13 | How keyboard input reaches a signed-in desktop: `auto` (CGEvent in a signed-in session, virtual HID at the login window), `coregraphics`, or `virtual_hid` (a virtual HID keyboard wherever one can be created). The pointer stays on CGEvent. The login window always uses virtual HID. | Restart |
| `platform.multi_monitor.advertise_enabled` | bool | `false` built in; packaged template `true` | ≤0.13 | Explicit opt-in for Match My Layout. Necessary, not sufficient: the host also needs native multi-display capture, region input and virtual displays before it advertises. | Restart |
| `platform.multi_monitor.max_monitors` | u8 or null | unset | ≤0.13 | Optional operator ceiling on the advertised monitor count. | Restart |
| `platform.native_login_enabled` | bool | `false` | ≤0.13 | Retired; nothing reads it. Still accepted so an existing `pier.json` keeps loading. | — |
| `platform.privileged_broker_enabled` | bool | `false` | ≤0.13 | Retired; nothing reads it. Still accepted so an existing `pier.json` keeps loading. | — |
| `platform.service_user` | string | `_arcen` | ≤0.13 | The unprivileged account the Pier's service side runs as. Must not be empty. | Restart |
| `platform.virtual_display_enabled` | bool | `false` | ≤0.13 | Retired; nothing reads it. Still accepted so an existing `pier.json` keeps loading. | — |
## Accepted values

`tls.disabled_cipher_suites` takes exactly these names:
`TLS13_AES_256_GCM_SHA384`, `TLS13_AES_128_GCM_SHA256`,
`TLS13_CHACHA20_POLY1305_SHA256`, `TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384`,
`TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256`,
`TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256`,
`TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384`,
`TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256`, and
`TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256`.

`logging.qos_targets` must be ordered: FPS degraded at most 100 and above FPS
critical; RTT degraded nonzero and below RTT critical; drop degraded below drop
critical, and drop critical at most 10000; input degraded nonzero and below
input critical; heartbeat critical misses nonzero.

## Validation errors

The messages a Pier prints when it refuses a configuration, and what each
means, are listed under "Validation errors operators will see" in the
[administration guide](pier-administration.md#validation-errors-operators-will-see).
Every refusal a running Pier sends to a Deck, and every code the Deck's
connection test reports, is in [Error codes](error-codes.md).
