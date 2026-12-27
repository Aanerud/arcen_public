# Error codes

Every failure Arcen reports carries a stable code next to its message: the
connection test's and the colour check's findings, the codes a Pier sends a
Deck when it refuses, the reason classes in the Pier's log, and the numbered
log events. This page
lists every one, what it means and what to do. Search it for the code you
see. Symptoms without a code are in [Troubleshooting](troubleshooting.md).

Where the codes appear:

| Code family | Where you see it |
| --- | --- |
| `diag.*` | The Deck's **Test connection** report and `arcen-deck diagnose <host>` |
| `colour.*` | The Deck's **Colour check** panel and its copied or saved report |
| Session resume | The Deck's reconnect message; the resume result's `error_code` on the wire |
| Linux sign-in refusals | The Deck's sign-in error; `reason_class` of `SESSION_AUTH_FAIL` (1101) and `SECURITY:` lines in the Linux Pier log |
| Disconnected desktop, deskside, native seat | The Deck's sign-in error and the Pier log |
| Grading and HDR refusals | The Deck's sign-in error (a Windows Pier leads it with the code), the Colour check's "last connection ended", and the Pier log |
| Windows HDR session refusals | The Deck's sign-in error (the code leads the message) and the Windows Pier's `session agent failed` line |
| Wayland provider, qualification, installer | `arcen-pier wayland qualify`, the installer, `DESKTOP_PROVIDER_UNAVAILABLE` (2005) and the Pier's start-up log |
| Display restore and served displays | The Pier log; on Windows the Deck's status line shows `display_restore_pending` as "The displays could not be put back after an earlier session." |
| Lane refusals | `reason_class` of `LANE_REFUSED` (2000) in either side's log |
| Numbered events | `event_id` / `event_name` in the JSON Lines log, the journal and the Windows event log; the full schema is in [Monitoring](monitoring.md) |

**Kept complete by a check.** `scripts/error_code_reference.py` reads each
code from the enum that produces it and fails — in `python3 -m unittest
scripts/test_operations_references.py` and `scripts/check_shared_contracts.py`
— when a code is added without a row here, a row names a code that no
longer exists, or a code source has an arm it cannot read (a catch-all, or a
code taken from another enum without a declared, itself-checked delegation). A Pier configuration that will not load reports a message,
not a code; those are listed in the
[administration guide](pier-administration.md#validation-errors-operators-will-see).

## Connection test

Run from a connection's **⋮** menu or the connection form (**Test connection**) in the Deck, or the command line
(`"/Applications/Arcen Deck.app/Contents/MacOS/arcen-deck" diagnose <host[:port]>`;
on an Intel Mac, `Arcen Deck Intel.app`).
It checks, in order: name resolution, UDP reachability (a real QUIC handshake),
the certificate against the identity this Deck remembers, the Pier's greeting
before sign-in, the path MTU and the round trip. It never sends a user name or
password. Exit status: 0 ready, 1 warnings, 2 cannot connect.

| Code | Meaning | What to do |
| --- | --- | --- |
| `diag.dns.resolved` | **PASS.** The name resolved. | Nothing. |
| `diag.dns.no_addresses` | **FAIL.** The name exists but has no address. | Check the spelling, or use the Pier's IP address. If the name only resolves inside your organisation, connect to its network or VPN first. |
| `diag.dns.failed` | **FAIL.** The name could not be resolved. | Check the spelling, or use the Pier's IP address. If the name only resolves inside your organisation, connect to its network or VPN first. |
| `diag.dns.timeout` | **FAIL.** The name server did not answer in time. | Check that this Mac is online and its name servers answer, or use the Pier's IP address. |
| `diag.udp.handshake_ok` | **PASS.** The Pier answered on its UDP port and the encrypted handshake completed. | Nothing. |
| `diag.udp.refused` | **FAIL.** The machine answered, but nothing is listening on that UDP port. | The Pier service is not running or listens on another port. On the Pier: Linux `systemctl status arcen-pier`, Windows `Get-Service ArcenPier`, macOS `launchctl print system/com.arcen.pier`; compare `listen.port` in pier.json with the port you used. |
| `diag.udp.local_network_unreachable` | **FAIL.** This Mac has no route to that local-network address. | Allow Arcen Deck in System Settings › Privacy & Security › Local Network, then check that the Pier is switched on and on the same network. |
| `diag.udp.unreachable` | **FAIL.** There is no route to the Pier. | Check that the Pier is switched on, that this Mac's network or VPN is up, and that no router drops the route. |
| `diag.udp.timeout` | **FAIL.** Nothing answered on that UDP port. | The Pier is down, the port is wrong, or a firewall drops UDP to it. Check that the Pier service runs and listens on this port (listen.port, default 18444), then allow inbound UDP on the Pier's firewall and on any firewall or VPN in between. Arcen uses UDP only, never TCP. |
| `diag.udp.transport_mismatch` | **FAIL.** The Pier answered but speaks a different Arcen transport version. | Update the Deck and the Pier to the same Arcen release. |
| `diag.udp.handshake_failed` | **FAIL.** The Pier answered but the handshake failed. | Note the detail line, update the Deck and the Pier to the same release, and check the Pier's log for a TLS or listener error. |
| `diag.cert.remembered` | **PASS.** The Pier presented the identity this Deck remembers. | Nothing. |
| `diag.cert.supplied_match` | **PASS.** The Pier presented the fingerprint you supplied. | Nothing. |
| `diag.cert.system_trusted` | **PASS.** The certificate is issued by an authority this computer trusts. | Nothing. |
| `diag.cert.first_use` | **INFO.** This Deck has not met this Pier before; it will show the fingerprint and ask you to confirm it. | Before you trust it, compare the SPKI fingerprint below with the Pier's: host.spki-sha256 in the Pier's configuration directory, or the spki_sha256 field of its TLS_CERTIFICATE_ACTIVE (1400) log record. |
| `diag.cert.mismatch` | **FAIL.** The Pier presented a different identity from the one this Deck expects. | Do not sign in. Ask the Pier's administrator whether its certificate was replaced and compare the SPKI fingerprint below with host.spki-sha256 on the Pier. Only if they match, choose Trust the new identity… in the Deck and confirm. |
| `diag.cert.name_mismatch` | **FAIL.** The certificate does not name the address you connected to. | Connect with a name or address the certificate lists, or reissue the certificate with this name (tls.expected_sans, or rerun the installer). |
| `diag.cert.expired` | **FAIL.** The Pier's certificate has expired. | Renew the Pier's certificate (rerun the installer; Linux and macOS also `arcen-pier new-host-cert`), and check that the Pier's and this Mac's clocks are right. |
| `diag.cert.not_yet_valid` | **FAIL.** The Pier's certificate is not valid yet. | Renew the Pier's certificate (rerun the installer; Linux and macOS also `arcen-pier new-host-cert`), and check that the Pier's and this Mac's clocks are right. |
| `diag.cert.expiring` | **WARN.** The Pier's certificate expires soon. | Renew the Pier's certificate before it expires. A renewal that keeps the key keeps the SPKI fingerprint, so Decks are not asked again. |
| `diag.cert.unusable` | **FAIL.** The Pier's certificate cannot be used. | Replace the Pier's certificate with one the installer generates, or one from your authority with an RSA ≥ 2048 or ECDSA key. |
| `diag.greeting.sign_in` | **PASS.** The Pier is ready and asks for sign-in. Diagnostics stop here; no credentials were sent. | Sign in with an account on the Pier. The Pier's version, platform and capabilities appear in the Deck's session details after sign-in. |
| `diag.greeting.no_sign_in` | **WARN.** The Pier served without asking for sign-in, which a release build never does. | This is a laboratory build. Do not use it on a network you do not control. |
| `diag.greeting.unexpected` | **FAIL.** The Pier sent something other than a sign-in request. | Update the Deck and the Pier to the same Arcen release. |
| `diag.greeting.closed` | **FAIL.** The Pier closed the connection before asking for sign-in. | Read the Pier's log at the time of this test for the reason it closed the connection (for example a full host or a refused peer). |
| `diag.greeting.timeout` | **FAIL.** The Pier completed the handshake but did not ask for sign-in. | The Pier may be overloaded or stuck. Check its log and restart the service if it does not answer. |
| `diag.mtu.fits` | **PASS.** Arcen's packets cross this path in both directions. | Nothing. |
| `diag.mtu.too_small` | **FAIL.** The network interface is too small for Arcen's packets. | Raise the MTU of the VPN or tunnel to at least 1280; QUIC cannot run below 1200-byte packets. |
| `diag.mtu.unknown` | **INFO.** The path size could not be checked. | Nothing. |
| `diag.rtt.good` | **PASS.** Round trips are fast enough for interactive work. | Nothing. |
| `diag.rtt.degraded` | **WARN.** Round trips are slow enough to notice. | Prefer a wired connection or a closer network path; choose Speed for a lighter stream. |
| `diag.rtt.high` | **WARN.** Round trips are slow; drawing and typing will lag. | Use a closer or wired network path; a VPN that hairpins through a distant site adds every millisecond here. |
| `diag.rtt.unknown` | **INFO.** The round-trip time could not be measured. | Nothing. |
| `diag.not_run` | **SKIP.** An earlier step failed, so this one did not run. | Nothing. |

## Colour check

The Deck's **Colour check** (Session › Colour Check…, or Settings › Streaming ›
Colour check…) explains what the host serves, what this Mac does with it and
whether the code values arrive exactly; see the
[colour check guide](colour-check.md). **PASS** is right for colour-critical
work, **INFO** is a fact, **WARN** is a caveat and **FAIL** means what you see
is not what the host has. No fix changes a host setting.

| Code | Meaning | What to do |
| --- | --- | --- |
| `colour.host.not_connected` | **INFO.** Not connected: what a host serves can only be checked in a session. | Connect to a host, then open Colour check from the Session menu. |
| `colour.preset.served` | **PASS.** The host serves the preset this Deck asked for. | Nothing. |
| `colour.preset.downgraded` | **FAIL.** The host served a different pipeline from the one this Deck asked for. | Read the host's reason and its prerequisite below. Fix that on the host, or choose a preset this host can serve; the Deck never changes host settings. |
| `colour.preset.eight_bit` | **WARN.** Auto and Speed are eight-bit 4:2:0 streams: right for everyday work, not for judging colour. | Switch to Grading (ten-bit 4:4:4, full range, BT.709) — or HDR on an HDR display — for colour-critical review. |
| `colour.preset.custom` | **WARN.** A developer-defined stream is active instead of one of the four presets. | Choose Grading or HDR to return to a supported, documented contract. |
| `colour.preset.unreported` | **INFO.** This host does not report which pipeline it served; the items below rely on its colour description alone. | Update the Pier to the same Arcen release as this Deck. |
| `colour.codec.profile` | **PASS.** The codec and profile carry the chroma and depth asked for. | Nothing. |
| `colour.codec.changed` | **WARN.** The host chose a different codec from the one asked for. | Nothing, if chroma and depth pass; otherwise read the host's reason. |
| `colour.codec.unknown` | **INFO.** The host did not name its codec. | Nothing. |
| `colour.chroma.full` | **PASS.** Full 4:4:4 chroma: every pixel carries its own colour. | Nothing. |
| `colour.chroma.reduced` | **FAIL.** The host subsampled chroma although 4:4:4 was asked for: fine colour detail and thin coloured lines are averaged. | See the host's reason under Preset and its prerequisite below. |
| `colour.chroma.subsampled` | **WARN.** 4:2:0 chroma: colour is stored once per 2×2 pixels, so coloured text and thin lines fringe. | Switch to Grading (ten-bit 4:4:4, full range, BT.709) — or HDR on an HDR display — for colour-critical review. |
| `colour.chroma.unknown` | **INFO.** The host did not describe its chroma sampling. | Nothing. |
| `colour.depth.ten` | **PASS.** Ten bits per sample: the stream adds no banding. | Nothing. |
| `colour.depth.reduced` | **FAIL.** The host served eight bits although ten were asked for. | See the host's reason under Preset and its prerequisite below. |
| `colour.depth.eight` | **WARN.** Eight bits per sample: smooth gradients can band. | Switch to Grading (ten-bit 4:4:4, full range, BT.709) — or HDR on an HDR display — for colour-critical review. |
| `colour.depth.unknown` | **INFO.** The host did not describe its bit depth. | Nothing. |
| `colour.signal.sdr` | **PASS.** SDR with the transfer and primaries asked for (Grading is SDR by design). | Nothing. |
| `colour.signal.hdr` | **PASS.** HDR as asked for: PQ transfer with BT.2020 primaries. | Nothing. |
| `colour.signal.changed` | **FAIL.** The host's transfer or primaries differ from the request (for example HDR served as SDR). | See the host's reason under Preset and its prerequisite below. |
| `colour.signal.unknown` | **INFO.** The host did not describe its transfer or primaries. | Nothing. |
| `colour.coding.full` | **PASS.** Full-range coding with the matrix asked for: every code value is used. | Nothing. |
| `colour.coding.limited` | **WARN.** Limited (video) range: on the eight-bit scale, codes below 16 and above 235 cannot be told apart. | Switch to Grading (ten-bit 4:4:4, full range, BT.709) — or HDR on an HDR display — for colour-critical review. |
| `colour.coding.changed` | **FAIL.** The host's range or matrix differs from the request. | See the host's reason under Preset and its prerequisite below. |
| `colour.coding.unknown` | **INFO.** The host did not describe its range or matrix. | Nothing. |
| `colour.frames.agree` | **PASS.** The decoded frames' own headers match what the host announced. | Nothing. |
| `colour.frames.disagree` | **FAIL.** Decoded frames describe a different picture from the host's announcement. | Copy this report and send it with the Pier's log: this is a defect. |
| `colour.frames.none` | **INFO.** No frame has been decoded yet. | Nothing. |
| `colour.capture.implied` | **INFO.** The host does not tell the Deck its capture source; this is the source its served pipeline uses on this platform. | Nothing. |
| `colour.encoder.hardware` | **PASS.** Hardware encoder. | Nothing. |
| `colour.encoder.software` | **WARN.** Software encoder: colour follows the contract, but frame rate is limited. | Check the host's GPU and its free encoder sessions; see the Pier's log. |
| `colour.encoder.unknown` | **INFO.** The host did not say whether its encoder is hardware. | Nothing. |
| `colour.display.reference` | **PASS.** macOS reports a reference mode on this display: it renders without tone mapping up to its reference level. | Nothing. |
| `colour.display.not_reference` | **WARN.** macOS reports no reference mode on this display: brightness, True Tone and ambient adaptation change what you see. | For judging colour, use a calibrated display or a reference preset (System Settings › Displays › Preset, for example HDTV Video BT.709-BT.1886 for Grading), and turn off True Tone and automatic brightness. |
| `colour.display.unknown` | **INFO.** The Deck could not read this display's colour state. | Nothing. |
| `colour.display.profile` | **INFO.** macOS converts the Deck's tagged picture into this display's profile: colours match by appearance; the codes sent to the panel equal the stream's only when the profile is the tag. | Nothing. |
| `colour.display.hdr_ready` | **PASS.** This display has HDR headroom for the PQ stream. | Nothing. |
| `colour.display.no_headroom` | **FAIL.** The stream is HDR but this display shows no HDR headroom: highlights clip at SDR white. | Use an HDR display (Liquid Retina XDR, Pro Display XDR, or an external display with HDR turned on in System Settings › Displays), or switch to Grading. |
| `colour.display.sdr` | **INFO.** SDR stream: the display's HDR headroom is not used. | Nothing. |
| `colour.present.ten_bit` | **PASS.** Ten-bit stream on the dedicated ten-bit Metal layer: no eight-bit step on this Mac. | Nothing. |
| `colour.present.fallback` | **FAIL.** A ten-bit stream is shown through the eight-bit fallback. | Reconnect to rebuild the layer. If it persists, copy this report: the reason is below. |
| `colour.present.eight_bit` | **PASS.** Eight-bit stream on the ordinary SDR path, as its contract says. | Nothing. |
| `colour.present.none` | **INFO.** Nothing is being presented yet. | Nothing. |
| `colour.edr.correct` | **PASS.** EDR follows the transfer: on only for PQ. | Nothing. |
| `colour.edr.mismatch` | **FAIL.** EDR does not match the stream's transfer. | Copy this report and reconnect: this is a defect. |
| `colour.edr.unknown` | **INFO.** The presentation layer's EDR state is not known yet. | Nothing. |
| `colour.scale.one_to_one` | **PASS.** One stream pixel lands on one screen pixel. | Nothing. |
| `colour.scale.integer` | **WARN.** The picture is enlarged by a whole number: each stream pixel covers several screen pixels. | Stream at Retina resolution (HiDPI) for this display so one stream pixel is one screen pixel. |
| `colour.scale.resampled` | **FAIL.** The picture is resized to fit: resampling blends neighbouring pixels, so the values on screen are not the stream's. | Enter fullscreen or make the window large enough for 1:1; when already fullscreen, reconnect so the host can match this screen's size. |
| `colour.scale.unknown` | **INFO.** The picture's scale is not known yet. | Nothing. |
| `colour.exact.not_run` | **INFO.** Exactness has not been measured in this session. | Show the Arcen test pattern full-screen at one image pixel per screen pixel on the host (Save pattern writes a PNG at this stream's exact size), then press Measure. |
| `colour.exact.waiting` | **INFO.** Waiting for the next decoded frame to measure. | Nothing. |
| `colour.exact.exact` | **PASS.** Every pixel of the pattern arrived with its exact code values. | Nothing. |
| `colour.exact.near` | **WARN.** Within two codes of the pattern: the lossy codec's quantisation. Close, not bit-exact. | Expected for a lossy stream. For bit-exact still frames, see lossless refinement below. |
| `colour.exact.off` | **FAIL.** Code values differ from the pattern by more than two codes. | Check that the pattern fills the host's screen at 1:1 with no viewer scaling, border or colour management, that it is the pattern selected here, and that the preset is Grading. |
| `colour.exact.bt709_reencoded` | **WARN.** The host re-encoded the desktop's sRGB values with the BT.709 transfer: the code values differ from the desktop's (up to 16/255 in the shadows), and shown as SDR they make dark tones darker than on the host. | Expected from a Windows Pier before 0.18.0, which captures linear light and re-encodes it as BT.709, and from a Linux Pier before 0.19.0 serving a declared Rec.2100 PQ desktop or a Wayland HDR composition as Grading. Current Piers serve this Deck the desktop's own codes (sRGB transfer). |
| `colour.exact.localised` | **WARN.** Within two codes everywhere except a few pixels or one small area: something on the host is drawn over the pattern there (a notification, a watermark, a pointer). | Close or move what covers the area named below, then measure again; the rest of the picture is already measured. |
| `colour.exact.hdr` | **INFO.** HDR maps the SDR desktop to PQ at 203-nit white, so the desktop's code values change by design: there is nothing to compare code for code. | Measure code values in Grading. |
| `colour.exact.unavailable` | **INFO.** This frame could not be read back for measurement. | Measure again; the detail line says why. |
| `colour.exact.refinement` | **INFO.** Bit-exact still frames need lossless refinement (ADR 0016), which is proposed and not in this release: a lossy stream's exactness is measured here, not assumed. | Nothing. |
| `colour.host.ready` | **PASS.** Nothing on the host stands between it and the preset asked for. | Nothing. |
| `colour.host.grading_needs` | **INFO.** What Grading and HDR need on this host. | This is a host setting: ask the host's administrator, using the linked documentation. The Deck never changes it. |
| `colour.host.linux_depth` | **WARN.** This Xorg desktop runs at depth 24, so it cannot serve ten-bit colour. | An Xorg desktop keeps the depth it started with: sign out of it (that closes its applications) and reconnect with Grading, which starts a depth-30 desktop under x11_desktop_depth auto — or ask the host's administrator to set x11_desktop_depth to 30. On the computer's own desktop, which Arcen joined, signing out does not help: the administrator must configure that display server at depth 30 (see "Linux desktop depth" in the administration guide). The Deck never changes it. |
| `colour.host.xorg_hdr` | **INFO.** Xorg cannot report HDR: HDR is served as Grading unless the host's administrator declares a Rec.2100 PQ desktop. | This is a host setting: ask the host's administrator, using the linked documentation. The Deck never changes it. |
| `colour.host.wayland` | **WARN.** This Wayland desktop cannot serve Grading or HDR: GNOME's screen sharing carries ten-bit and HDR only from Mutter 50. | This is a host setting: ask the host's administrator, using the linked documentation. The Deck never changes it. |
| `colour.host.windows_hdr` | **WARN.** Windows serves HDR only when the display Arcen captures is proven to be in HDR mode. | This is a host setting: ask the host's administrator, using the linked documentation. The Deck never changes it. |
| `colour.host.macos_pier` | **INFO.** The macOS Pier is a preview: HDR needs its virtual display to report headroom above SDR white. | This is a host setting: ask the host's administrator, using the linked documentation. The Deck never changes it. |
| `colour.host.reason` | **WARN.** The host gave a reason for serving less than asked for. | This is a host setting: ask the host's administrator, using the linked documentation. The Deck never changes it. |

## Session resume refusals

A Deck that lost its connection presents a one-time resume grant instead of a
password (`auth.reconnect_window_secs`). When the Pier refuses the grant the
Deck asks for the password again; nothing is lost but the shortcut.

| Code | Meaning | What to do |
| --- | --- | --- |
| `unsupported` | The Pier does not offer resume (`auth.reconnect_window_secs` is 0, or an older Pier), or, on a Windows Pier, the session it holds was locked when the connection dropped and only the password unlocks it ("The session was locked when the connection dropped. Sign in again to unlock it."). | Sign in again: a Windows Pier unlocks the same session. Raise `auth.reconnect_window_secs` if resume is wanted. |
| `expired` | The grant outlived the reconnect window. | Sign in again; the desktop is still there if it has not idled out. |
| `replayed` | The grant was already used once. | Sign in again. Repeated occurrences without a second Deck point at a replayed packet; check the network. |
| `native_identity_changed` | The account or OS session behind the grant changed (signed out, switched user). | Sign in again. |
| `topology_changed` | The Pier's identity or transport changed (new certificate, Pier restarted on another address). | Sign in again; if the certificate changed, verify it first. |
| `session_gone` | The desktop the grant pointed at no longer exists. | Sign in again; a fresh desktop starts. |
| `internal_failure` | The Pier failed while checking the grant and does not say why. | Sign in again, and read the Pier log at that time. |

## Linux sign-in refusals

The Linux Pier's privileged launcher either joins the session the account
already holds at the workstation (`platform.session.mode` `console`, the
default; [ADR 0025](../adr/0025-arcen-joins-the-users-session.md)) or, on a
host set to `dedicated`, opens the PAM session and starts the desktop. When
it cannot, the Deck shows the message (a `console_*` refusal leads with its
code) and the Pier logs the reason class below (`SESSION_AUTH_FAIL`, 1101, and the launcher's own lines in
`/var/log/arcen/arcen-pier.log`). The polkit codes are the launcher refusing a
desktop it could not keep away from the console's administrator rights.

| Code | Meaning | What to do |
| --- | --- | --- |
| `binary_unavailable` | The session launcher is not installed where the Pier expects it. | Rerun the installer, or fix `platform.session.launcher_bin`. |
| `rejected` | The account or password was refused by PAM. From this release `SESSION_AUTH_FAIL` names it `credential_verification` / `invalid_credentials`, as every Pier does ([Sign-in failure names](#sign-in-failure-names-the-same-on-every-pier)); the launcher's own line still says `rejected`. | Check the account and password; read the system journal for the PAM service (`platform.auth.pam_service`, default `login`). |
| `protocol_error` | The Pier and its launcher disagreed (often a partially upgraded install). | Rerun the installer so the Pier and launcher are the same build, then restart the service. |
| `timeout` | The launcher did not answer in time. From this release `SESSION_AUTH_FAIL` names a PAM check that did not answer `credential_verification` / `sign_in_service_unavailable`, as every Pier does. | Check host load and the launcher's log; a hung PAM module (for example an unreachable directory server) shows here. |
| `io_error` | The launcher process failed to run. | Read the Pier log for the operating-system error. |
| `identity_invalid` | The authenticated account cannot have a desktop: root, an unknown user, or a user whose runtime directory or session bus is missing or unsafe. | Use an ordinary account; check `/run/user/<uid>` ownership and that `systemd --user` starts for it. |
| `agent_error` | The per-session agent failed to start or answer. | Read the newest session log under `/run/arcen/sessions/<sid>/`. |
| `pam_init_failed` | PAM could not be initialised. | Check `/etc/pam.d/<pam_service>` exists and is valid. |
| `pam_session_failed` | PAM accepted the password but could not open the session. | Read the journal for the failing PAM module (often `pam_systemd`, `pam_selinux`, home-directory mount). |
| `logind_session_missing` | `pam_systemd` did not create the logind session the desktop needs. | Make sure the PAM service includes `pam_systemd`, and that the Pier runs as the packaged systemd service. |
| `root_required` | The launcher is not running as root. | Reinstall; do not run the Pier by hand as a normal user. |
| `xorg_config_invalid` | The dedicated Xorg template is invalid or names no NVIDIA GPU. | Rerun the installer, or fix `BusID` in `/etc/arcen/xorg.conf` (see the administration guide). |
| `xorg_start_failed` | The dedicated X server did not start. | Read `/run/arcen/sessions/<sid>/Xorg.log`; `(EE) No devices detected` means a wrong `BusID` or no `nvidia` driver. |
| `xorg_verify_failed` | The X server started but its outputs were not the ones asked for. | Read the Xorg log and the head-probe log in `/run/arcen/sessions/discovery/`. |
| `xorg_release_failed` | A previous X server could not be proved gone. | Wait a few seconds and sign in again; if it persists, restart the Pier. |
| `logind_activation_failed` | logind would not make the session active on its seat. | Check `loginctl list-sessions`; another active session on `seat0` blocks it. |
| `seat_occupied` | Another X11 desktop holds `seat0` (one X11 desktop per host); on a `dedicated` host, any user's console session on any virtual terminal. | Sign out of the other desktop, or let it reach its idle timeout. A host with a display manager should run `platform.session.mode` `console` (the default), which joins the user's own session instead. |
| `seat_occupied_other_product` | `dedicated` mode only: another remote-desktop product's desktop (a `seat0` session the display manager did not start) holds the host's display, and a second X server is never started beside it on the same GPU. The Deck names that service as the host reports it (PAM service, and the system service or process that started it). | Sign out of that product's session, or use `platform.session.mode` `console`, which joins your own session in it. |
| `logind_unlock_failed` | The session could not be unlocked after sign-in. | Read the journal for logind errors; sign in again. |
| `deskside_refused` | Physical-console privacy (`platform.deskside`) refused this desktop. | See [Deskside privacy refusals](#deskside-privacy-refusals). |
| `wayland_unavailable` | This Pier was built without the headless Wayland provider. | Install the Wayland-enabled Pier build, or install Xorg. |
| `wayland_start_failed` | The headless Wayland session did not become ready. | Read the session log; requalify with `arcen-pier wayland qualify --write` after any GNOME or driver update. |
| `local_playback_refused` | The host could not prove its own speakers silent (`audio.local_playback: muted`). | Fix the user's audio server, or set `audio.local_playback` to `audible`. |
| `wayland_release_failed` | A previous Wayland session could not be proved gone. | Sign in again; if it persists, restart the Pier. |
| `selinux_context_refused` | SELinux policy will not let the launcher start the session in the context PAM assigned. | Load the `arcen` module (`semodule -i /usr/share/arcen/selinux/arcen.cil`) or rerun the installer. Never `setenforce 0`. |
| `native_seat_unavailable` | `wayland.session_mode` is `native_seat` and this desktop cannot have its own seat. | See [Native Wayland seat](#native-wayland-seat) for the reason in the log. |
| `polkit_no_rules` | polkit is older than 0.106 and cannot load Arcen's rule. | Upgrade polkit. |
| `polkit_rule_missing` | Arcen's polkit rule is not installed. | `arcen-pier polkit-rule install` (or rerun the installer) and restart the Pier. |
| `polkit_grants_remote_session` | A rule numbered below `05-` grants an administrator action to the remote session. | Narrow that rule; check with `arcen-pier polkit-rule status`. |
| `polkit_unverified` | polkit did not answer (`pkaction`/`pkcheck` failed). | Start polkit (`systemctl status polkit`) and sign in again. |
| `console_other_user` | Another account is signed in at the workstation (active, or waiting for its Deck to resume). Arcen never takes another account's session over. | Ask that person to sign out (or to lock and switch user), or sign in as the account that holds the workstation. |
| `console_other_user_other_product` | Another account holds the workstation through another remote-desktop product (a `seat0` session the display manager did not start, with its own X server), even while it is not in the foreground. Arcen never stops or reconfigures the other product. The Deck shows the service as the host reports it, for example `another remote-desktop service (<pam service>, <unit>.service) uses this workstation.`; the Pier log carries the session, its PAM service, the system service (`unit`) and process that started it. Names come from the host at run time and only short identifiers are shown. | Ask that person to sign out of the other product. Your own session in it is joined, not refused. |
| `console_wayland_session` | The login screen's next session is GNOME on Wayland (Arcen does not yet sign in through a Wayland login screen: GDM 47 offers third-party products no route to complete a sign-in or hand a session over through it), or this Pier was built without the Wayland adapter and the account's own session is GNOME on Wayland. A Pier with the adapter joins the account's own Wayland session instead. | Set `WaylandEnable=false` in `/etc/gdm/custom.conf` and restart GDM while nobody is signed in, or sign in at the workstation first: the Pier then joins that session. |
| `console_no_session` | Nobody is signed in, a display manager is configured, and its login screen is not running on the console (it failed), or no virtual terminal 2–12 is free for a session of Arcen's own. A host without any display manager is not refused: Arcen starts the account's login session there. | Start the display manager (`systemctl status gdm`), or disable it (`systemctl disable --now gdm`) if the host should have none. |
| `console_sessions_unreadable` | The Pier could not read the host's sessions from logind completely: `loginctl` failed, timed out or printed something that is not a session list, logind listed a session it would not describe, or its description contradicted the list. Whether the account already has a session is unknown, so the Pier neither joins one nor starts a second one. The Pier log names what failed (`logind` field: `list_failed`, `list_garbled`, `session_undescribed` or `contradictory`). | Check that logind answers: `systemctl status systemd-logind` and `loginctl list-sessions`. Sign in again once it does. |
| `console_sign_in_unavailable` | The login screen cannot take a remote sign-in: Arcen's `gdm-ovirtcred` stack or `pam_arcen_greeter.so` is missing, another product owns that stack or the login screen's credential name, or the login screen's shell is not running (also after the Pier brought a login screen that lost its terminal switch to its terminal and waited 15 s). | Rerun the installer; read the warning it prints about `/etc/pam.d/gdm-ovirtcred`. Sign in at the workstation once, then connect again. |
| `console_sign_in_failed` | The login screen did not start the session within 30 seconds, or refused it (account policy, expired password, home directory, a display-manager error). | Read the journal for `gdm-ovirtcred` and `pam_arcen_greeter` at that time; sign in at the workstation to see the display manager's own message. |
| `console_session_unreachable` | The session's X display could not be found or opened, or logind would not bring the session forward. On a Pier that creates its own Wayland desktops (no Xorg server): the account holds an X11 session at the workstation, which that Pier cannot serve, and a second desktop is never created beside it. For a joined GNOME Wayland session: its compositor was not proven to be the session's, the route was not proved (every monitor's capture, the input target, and a shell that locks the session; the Pier log names the `gap`), or a locked session did not unlock. | Check that the session still runs (`loginctl list-sessions`); sign out and in again at the workstation if its X server is gone. On a Pier without an Xorg server, sign out of the workstation's X11 session first. |
| `console_privacy_unavailable` | With `privacy.desk` set to `required`, a Pier refuses or ends an attachment if it cannot confirm protection. With `on` (the default) it warns and continues. `pre_exposure_unproved`: privacy cannot be confirmed before the desk could show the session. `pen_touch_unproved`: keyboard and mouse protection alone does not establish pen and touch coverage. Other screen causes: `desk_monitor_lit` (a monitor or dummy plug would show the session), `desk_monitor_unknown` (unknown output), `desk_outputs_changed` (a monitor came on), `desk_detach_failed` (Windows refused the detach), `displays_not_dark` (a display could not be blanked or confirmed dark). A joined GNOME Wayland desk cannot be blanked without changing the user's compositor. Other input causes: `input_block_unavailable` (a hook or grab failed or was not confirmed), `input_filter_unavailable` (the macOS Agent Helper lacks Accessibility), `virtual_hid_input` (macOS `input_backend` is `virtual_hid`). Independently, a Linux Pier refuses a returning Deck if it cannot confirm muted speakers (`audio.local_playback` is `muted`). | Read the Pier log for the cause. For a lit monitor, see the [GeForce guide](windows-geforce-virtual-display.md). A virtual display does not by itself address exposure during sign-in or local input. On Linux, check for another program holding an exclusive grab; for the speakers, read the session agent's `local_playback_lease` lines. |
| `console_account_denied` | The account check refused the sign-in with "permission denied": an access policy does not let this account sign in at this workstation (for a domain account through SSSD, Group Policy's "Allow log on locally"/"Deny log on locally"; also `pam_access`, IdM HBAC). At authentication the Deck is shown only the generic "wrong user name or password, or this account may not sign in at this workstation" (a refusal never confirms a password) and the code is in the Pier log; the Deck shows the code itself when the Pier's own check passed and the domain's map refuses only the remote-first sign-in. Counted like a failed sign-in. | Ask the domain administrator to allow the account to log on locally to this host; the Pier log names the PAM error and the module's message. If only the remote-first sign-in is refused, rerun the installer (it maps `gdm-ovirtcred` in SSSD) and read [Domain accounts](pier-administration.md#joining-the-users-session-console-mode). |
| `console_session_changed` | A returning Deck (a resume, or a new sign-in while its session was held) found that the account's session at the workstation is no longer the one it had joined: the user signed out, or signed in afresh at the desk. | Sign in again: the new sign-in joins the session the workstation has now. |
| `console_in_use_other_product` | The account's own desktop belongs to another remote-desktop product (a session that product, not the display manager, started), and that product's client is connected to it now: a keyboard or pointer that product made in user space (through `/dev/uinput` or `/dev/uhid`) exists. A firmware device such as a laptop's or workstation's hotkeys, or a Bluetooth keyboard or mouse, never counts. Nor does a device of a driver for hardware at the desk, when root runs it from a file only root can change: a colour-grading panel's service (`TangentHub`), the Bluetooth service (`bluetoothd`), a mouse configuration service (`logid`) or a key remapper (`xremap`). A tool other programs can type through (an input-automation daemon, a remapper with a command that types text) always counts, as does any program named like a driver that a user runs or installed. Only a holder of the interface that made the device counts. One remote product at a time, because two products streaming one session compete for the GPU's hardware encoder (NVENC) sessions: Arcen does not join it until that client leaves, and an Arcen attachment to such a desktop ends with this code when that product's client connects. The Deck names the product's service as the host reports it, with the same checks as `console_other_user_other_product`, for example `another remote-desktop service (<pam service>, <unit>.service) is using your desktop.` (a Windows Pier: `(RDP-Tcp, rdp)`); the Pier log names the device and its creator (`created through uinput by <name>[<pid>]`). | Disconnect the other product's client, then sign in again. If no other product's client is connected, the Pier log's creator is a local program: run a driver for hardware at the desk as a system service from its package, or stop the program. |
| `console_sign_in_other_product` | Nobody is signed in, and another remote-desktop product runs the workstation's sign-in: it is `display-manager.service` and runs GDM with its local login screen off (GDM 49 and earlier: `[xdmcp]` `Enable=true` with `ShowLocalGreeter=false`; GDM 51 and later: `[daemon]` `ShowLocalGreeter=false`; in GDM's runtime or administrator settings, `/run/gdm/custom.conf` over `/etc/gdm/custom.conf`). No GDM login screen exists on the console to complete a remote-first sign-in, Arcen does not sign in through one left there, and Arcen's own login session could not be started beside the product: logind lists a graphical session (on `seat0`, or one with no seat such as the product's own), an X server runs or the Pier could not tell, GDM does not answer on the system bus, Arcen's login service (`/etc/pam.d/arcen-login`) is missing, or a client of the product is connected or could not be ruled out. The Pier's log names the missing fact at every logging profile (field `login_session_proof`: `gdm_silent`, `login_service_missing`, `x_server_running`, `product_client_connected` or `product_client_unknown`; `qualified` when only a graphical session stood in the way). The Deck names the product as its system service describes itself (`Description=`), or by its unit (`<unit>.service runs this workstation's sign-in`). | Sign in with that product once, disconnect its client, then connect with Arcen: Arcen joins that desktop and locks it when the Deck leaves. |
| `console_other_product_started` | While a Deck was attached to the console, another remote-desktop product started a desktop of its own there (typically because it is the host's display manager and was started again). Arcen steps aside instead of fighting it for the GPU and the virtual terminal. The account's Arcen desktop is not ended; it stays private until the account signs in through Arcen again or signs out. | Use one remote-desktop product at a time; see [Switching between Arcen and another remote-desktop product](pier-administration.md#switching-between-arcen-and-another-remote-desktop-product). |
| `console_remote_state_unknown` | Another account is signed in at the workstation, and the Pier could not prove whether a remote client (an Arcen Deck or another remote-desktop product's client) is attached to that account's session. Arcen never reads that as "nobody is connected", so it offers no sign-out and changes nothing. It only ever blocks a change of account: a sign-in as the account that holds the session joins it, and leaves its layout as it is while another product's client may be attached. The Pier log records `SESSION_HANDOVER` with `reason_class` `state_unknown`. On the Linux Pier this includes a running relay-based remote-support tool (`anydesk`, `teamviewerd`, `rustdesk`): nothing on the host tells whether anyone is connected through it, and the log says "cannot tell whether someone is connected through" that tool. | Sign in as the account that is signed in, or try again in a moment. If it persists, read the Pier log around the sign-in for the fact it could not read; if it names a remote-support tool, stop that tool or have the signed-in user sign out. |
| `console_switch_in_progress` | A change of account that another Deck asked for is in progress on the workstation: waiting for its user's answer, for the earlier account's logout, or for the new account's sign-in. One change of account at a time. The Pier log records `SESSION_HANDOVER` with `reason_class` `switch_in_progress`. | Wait, then sign in again. Each stage is bounded: the question stands for the offer's lifetime (2 minutes by default, at most 10), the logout for at most 2.5 minutes after it was confirmed, and the new account's sign-in for at most 2 minutes after the logout, so at most 6.5 minutes by default and 14.5 at the longest. |
| `console_signing_out` | The account's own session is being signed out because another account's user confirmed a change of account on the workstation while no remote client was attached to it. The Deck is not attached to a session that is ending. The Pier log records `SESSION_HANDOVER` with `reason_class` `switch_in_progress`. | Try again in a moment. If an application refused the logout, the session stays and the next sign-in joins it; otherwise sign in again to start a new session. |
| `auth_unavailable` | Since 0.23.1, PAM could not check the password: `pam_authenticate` answered that its account data or its own stack failed (`PAM_AUTHINFO_UNAVAIL`, for example SSSD unable to reach the directory; `PAM_SYSTEM_ERR`, `PAM_ABORT`, a module that would not load, a failed conversation). Nothing was learned about the password, so the attempt is not counted against the sign-in throttle. The Deck is told "The host could not check the password: its sign-in service did not answer. The password may be right; …" (the shared `arcen_session::credential_check` words, which every Pier sends when its sign-in service fails or does not answer in time; the Linux Pier logs `timeout` for the latter). A wrong password, an unknown account and too many tries still read as "wrong user name or password". | Check the host's sign-in service: `systemctl status sssd`, `sssctl domain-status <domain>`, and the journal around the sign-in (the launcher logs the PAM error). The user's password may be right: retrying it does not count against the throttle. |

A returning Deck is told the same codes as a first sign-in: the Pier waits
for the console to be made private again before it streams, and when it
cannot be (another account took the workstation, the session changed, the
desk could not be made private) the Deck is shown the code and reason
instead of a capture error or a timeout.

A sign-in whose password was right while another Deck is attached to the
desktop is refused with "shared display is busy: another Deck is attached to
this desktop" (one attachment at a time). The Pier records it at every
logging level as `SESSION_AUTH_FAIL` (stage `desktop`, `reason_class`
`session_busy`) and `SESSION_HANDOVER` (`reason_class` `remote_busy`,
`remote_client` `arcen`). Disconnect the other Deck, or wait until it
leaves, then sign in again.

**A Windows Pier** leads its console refusals with the same codes:
`console_other_user` (another account at the console, locked or not),
`console_other_user_other_product` (another account's session has an RDP or
ICA client attached; the Deck is shown the session's WinStation listener and
client protocol, for example `(RDP-Tcp, rdp)`, and the Pier log carries them
as `win_station` and `protocol`), `console_in_use_other_product` (the
account's own desktop has such a client attached, named the same way) and
`console_session_changed` (a returning Deck whose session was signed out,
locked or moved at the desk meanwhile). Its `local_playback_refused` means an
output device refused to mute; set `audio.local_playback` to `audible` or
read the Pier log's `local playback` lines. Its `owner_guard_unarmed` means the
broker could start neither its session guard nor its attachment record, so
nothing would lock the session if the service stopped: the session is
refused (and locked again if the sign-in unlocked it); the Pier log names
what failed (`session guard`, `attachment could not be recorded`).

**A macOS Pier** refuses another account's sign-in with
`console_other_user` and names the account signed in at the Mac (said only
after the password was proved). A Match My Layout request it cannot build is
refused before the Deck is told it signed in, with `multi_monitor_refused`
and the reason; a display capture or encoder that does not start closes the
session with `capture_start_failed` (so does a shown desk that could be
neither arranged nor given back while its displays' places are unreadable: the
Pier log says "the displays' places could not be read for input"), and a
display of its own that stays a
mirror of another display with `display_mirrored`. "The host's sound system restarted;
reconnect in a few seconds" means the desktop agent found its Core Audio
connection stale (Core Audio was restarted, for example by an install) and
is restarting itself; reconnect.

**The Deck's layout on a console.** When a console cannot take a matched layout, the sign-in ends with "Match My Layout could not be negotiated with this host: its console cannot take this layout." The Deck then offers Primary Display Only, which serves one picture. The Pier log (`the console cannot take the Deck's layout; it is left as it is`) names why: `console_outputs_insufficient` (fewer connected outputs than the Deck has monitors: connect monitors, or on a headless host install with `--console-outputs 4` and restart the display manager while nobody is signed in), `console_screen_too_large` (the monitors together need a larger X screen than the console's X server can show; NVIDIA's limit is reported by `xrandr` as the screen's maximum, 30720x17280 on the lab's V100D; Arcen's own login session grows its screen to each Deck's layout up to that limit, other consoles keep theirs), `console_layout_refused` (the NVIDIA driver refused the MetaMode), `console_layout_unproven` (RandR did not show it afterwards, or a monitor reached past the X screen) or `console_layout_unavailable` (the console's own layout could not be read or journalled). The console's own layout is put back in every case; `nvidia-settings -q CurrentMetaMode` on the console display shows the current one.

## Sign-in failure names, the same on every Pier

From this release a failed sign-in's `SESSION_AUTH_FAIL` (1101) carries the
same `stage` and `reason_class` for the same fact on the Linux, Windows and
macOS Piers (`arcen_telemetry::session_failure`). The event id, severity and
fields are unchanged; some names and counts change on purpose. A dashboard or
query that counts sign-in failures should read the old names for older logs
and the new ones from this release. A failure only one Pier can observe keeps
that Pier's own name.

| Fact | New `stage` / `reason_class` | Was (Linux) | Was (Windows) | Was (macOS) |
| --- | --- | --- | --- | --- |
| Wrong user name or password | `credential_verification` / `invalid_credentials` | `pam_authenticate` / `rejected` | unchanged | `authenticate` / `rejected` |
| The sign-in service could not check it, or did not answer in time | `credential_verification` / `sign_in_service_unavailable` | `pam_authenticate` / `timeout` or `auth_unavailable` | unchanged | `authenticate` / `rejected` |
| Too many attempts; the password was not checked | `throttle` / `too_many_attempts` | unchanged | unchanged | `authenticate` / `rejected` |
| No answer to the sign-in prompt in time | `await_auth_response` / `timeout` | unchanged | not logged as 1101 | `handshake` / `rejected` |
| Another message instead of the sign-in answer | `await_auth_response` / `protocol_error` | unchanged | not logged as 1101 | `handshake` / `rejected` |
| A sign-in answer that cannot be read | `parse_auth_response` / `protocol_error` | unchanged | not logged as 1101 | `handshake` / `rejected` |
| The whole handshake's own deadline passed (not a slow password check) | `application_handshake_timeout` / `timeout` | not observed | not observed | `application_handshake_timeout` / `rejected` |
| Signed in; the video request cannot be served | `validate_video_request` / `setup_refused` | unchanged | unchanged | unchanged |
| Signed in; the Match My Layout request cannot be admitted | `validate_multi_monitor_request` / `setup_refused` | unchanged | not logged as 1101 | unchanged |

Also from this release:

- The Windows Pier no longer puts the user name a Deck typed into a failed
  sign-in's record before the password is proved (wrong password, sign-in
  service unavailable, too many attempts), as the Linux Pier already did;
  neither Pier writes it to the log line of a failed password check either
  (`LogonUser failed`, `PAM authentication rejected`, `timed out`, `error`).
  Records and lines after the password is proved keep the account.
- A message of another type where the sign-in answer was expected is
  `await_auth_response` / `protocol_error` on every Pier; an answer that is
  not a message, or cannot be read, is `parse_auth_response` /
  `protocol_error`. A binary frame there is also `await_auth_response` /
  `protocol_error` on the Linux Pier, while the macOS Pier's relay and the
  Windows Pier's broker skip binary frames and keep waiting for the answer
  (until the prompt's deadline). The Windows Pier logs these three as
  `SESSION_AUTH_FAIL` from this release; before, its broker wrote only a
  warning.
- A Match My Layout request the Windows Pier's session agent cannot admit
  (no output to show it on, or a layout the IddCx or physical outputs cannot
  plan) is `SESSION_AUTH_FAIL` `validate_multi_monitor_request` /
  `setup_refused` from this release, recorded by the broker when the agent
  refuses it, as the Linux and macOS Piers record it; before, the Deck was
  told but nothing was recorded. A refusal on the planned providers now also
  reaches the Deck with the `multi_monitor_refused` code, so the Deck words
  it and offers Primary Display Only as it does for attached outputs.
- The macOS Pier's own failures keep reviewed names: `authenticate` /
  `not_console_owner`, `account_not_permitted` or `malformed_input`;
  `session_admission` / `host_busy`, `host_lock_refused` or
  `host_still_ending`; `handshake` / `peer_closed` or `transport_error`;
  `await_client_hello` / `protocol_error`; `offer` / `no_displays` or
  `encoder_unavailable`; `validate_video_request` / `invalid_request`.
  Before, all of these read `handshake` / `rejected` or `authenticate` /
  `rejected`. It also no longer prints the message type a Deck sent in
  place of its sign-in answer.
- A client that leaves before signing in (a Deck's connection test, a
  client that closed, a lost connection) is `SESSION_PREAUTH_END` (1110),
  not a failed sign-in, on every Pier: the Linux Pier as before, the Windows
  Pier from its broker and the macOS Pier from its service, each classified
  from the QUIC connection's own close. A control lane that carried no
  session record (a partial, oversized or malformed frame, another
  transport layout) is a failed sign-in, `await_auth_response` /
  `protocol_error`, and one that failed while the connection stayed up is
  `await_auth_response` / `transport_error`, on every Pier (the shared
  `arcen_transport::quic::control_lane_end`). The macOS Pier's `handshake` /
  `peer_closed` above is no longer logged; a sign-in its service refuses
  for too many attempts is logged by the service as `throttle` /
  `too_many_attempts`.

## Taking over a disconnected desktop

A user who signs in while their own desktop waits disconnected gets it back.
These are the cases where the Pier refuses instead.

| Code | Meaning | What to do |
| --- | --- | --- |
| `another_users_desktop` | The waiting desktop belongs to another user. | Wait until it idles out or that user signs out; the Pier keeps it for `auth.reconnect_window_secs`. |
| `owner_did_not_answer` | The waiting desktop did not answer the hand-over in time. | Sign in again; if it keeps failing, restart the Pier to clear the stuck desktop. |

## Deskside privacy refusals

`platform.deskside` (Linux) and `platform.desktop.deskside` (Windows) refuse to
stream a physical workstation unless the evidence proves the pinned console.

| Code | Meaning | What to do |
| --- | --- | --- |
| `stale_evidence` | The evidence was not collected for this attempt. | Sign in again. |
| `missing_evidence` | A required fact or operator pin is absent. | Fill in every pin in the deskside section (firmware hash, outputs or monitors, input devices). |
| `unknown_evidence` | A required fact could not be classified. | Read the Pier log for the fact; update the pins after a hardware change. |
| `virtual_evidence` | A virtual machine or virtual resource was seen. | Deskside protection is for physical workstations; turn it off on virtual hosts. |
| `remote_evidence` | A remote session or resource was seen. | End the other remote session. |
| `paravirtual_evidence` | A paravirtual device or host was seen. | As for `virtual_evidence`. |
| `conflicting_evidence` | What the host sees contradicts the operator's pins. | Re-pin after an intended hardware change; otherwise investigate the change. |
| `missing_input_fingerprint` | The input pin set has no usable fingerprint. | Set `input_devices` (Linux) to the console's keyboard and pointer. |
| `missing_display_fingerprint` | The display pin set has no usable fingerprint. | Set the outputs (Linux) or monitors (Windows) pins. |

## Native Wayland seat

With `wayland.session_mode` `auto` a desktop falls back to headless and logs
one of these; with `native_seat` the sign-in is refused with it.

| Code | Meaning | What to do |
| --- | --- | --- |
| `configured_headless` | `wayland.session_mode` is `headless`. | Nothing, unless you want a native seat (and a real pen): set `auto`. |
| `not_qualified` | The qualification record has no native-seat proof. | `arcen-pier wayland qualify --write` and restart. |
| `qualification_failed` | Qualification tried a native seat and it failed. | Read the qualification output; fix the reason it names and requalify. |
| `no_gpu_card` | No NVIDIA DRM card node. | Load `nvidia_drm` with `modeset=1`. |
| `gpu_has_connectors` | The GPU has display connectors and may drive the console. | Use a GPU without connectors for native seats, or keep headless. |
| `gpu_in_use` | The GPU's card node is open (an X server or display manager on `seat0`). | Stop the display manager on that GPU, or keep headless. |
| `vkms_missing` | The `vkms` kernel module is not installed. | Install the kernel's extra modules package. |
| `vkms_in_use` | `vkms` is already loaded by another desktop. | One native desktop per host; wait for it to end. |
| `greeter_on_seat` | A display manager's greeter was on the seat first. | Disable the display manager on that seat. |
| `seat_setup_failed` | Building the seat failed (udev, logind or the module). | Read the Pier log for the failing step. |
| `polkit_no_rules` | polkit is older than 0.106, so a desktop on its own seat would keep the console's polkit rights. | Upgrade polkit, or keep `wayland.session_mode` on `headless`. |
| `polkit_rule_missing` | Arcen's polkit rule is not installed, so a native seat cannot be kept from local administrator rights. | `arcen-pier polkit-rule install` and restart the Pier. |
| `polkit_grants_remote_session` | A process in the desktop's session was still granted an action polkit gives only local users. | Narrow the rule numbered below `05-` that grants it; `arcen-pier polkit-rule status`. |
| `polkit_unverified` | polkit did not answer, so the session could not be proven remote. | Start polkit (`systemctl status polkit`) and sign in again. |

## Wayland provider blockers

Why a Linux Pier cannot serve headless Wayland (`DESKTOP_PROVIDER_UNAVAILABLE`,
2005, and `arcen-pier wayland qualify`).

| Code | Meaning | What to do |
| --- | --- | --- |
| `compositor` | No usable headless compositor (GNOME Shell or Mutter with `--headless`). | Install a supported GNOME (see "Upgrading the GNOME session on EL10"). |
| `session_service` | No session service (systemd-logind, D-Bus). | Install and enable them. |
| `pipewire` | No PipeWire screencast. | Install PipeWire and WirePlumber. |
| `render_node_access` | No DRM render node the session can open. | Install the GPU driver; make `/dev/dri/renderD*` openable by session users. |
| `capture_route` | No capture route delivered an encoded frame. | Requalify after fixing the driver; read the qualification output. |
| `input_injection` | No session-bound input injection. | Requalify; check the compositor version against the administration guide. |

## Wayland qualification

The qualification record proves the host's Wayland stack. A record goes stale
when the host changes; with `capture.wayland_auto_requalify` (the default) the
Pier requalifies itself at start.

| Code | Meaning | What to do |
| --- | --- | --- |
| `pier_version` | The record was written by another Pier version. | Requalify (`arcen-pier wayland qualify --write`), or let auto-requalify run. |
| `pier_revision` | Another source revision. | As above. |
| `pier_executable` | Another Pier executable. | As above. |
| `compositor` | Another compositor. | As above. |
| `compositor_version` | Another compositor version (a GNOME update). | As above. |
| `compositor_prefix` | The compositor runs from another prefix. | As above; check `capture.wayland_compositor_prefix`. |
| `pipewire_version` | Another PipeWire version. | As above. |
| `gpu_driver` | The GPU driver or its DRM module changed. | As above, after the driver update finishes. |
| `missing` | No record at the path. | `arcen-pier wayland qualify --write`. |
| `unreadable` | The record could not be read, or is not a root-owned file only root can change. | Make it owned and writable only by root, or requalify. |
| `malformed` | The record is not valid JSON of this schema. | Requalify. |
| `unsupported_schema` | The record was written for another schema. | Requalify. |
| `stale` | The host changed since qualification (one of the reasons above). | Requalify. |

## X11 applications in Wayland sessions

Why a Linux Wayland Pier serves its desktops without X11 applications
(Xwayland). The Pier logs the reason at start (`X11 applications in Wayland
sessions: not served (<code>): <remedy>`), and `arcen-pier wayland qualify`
prints it as `X11 apps at start-up`.

| Code | Meaning | What to do |
| --- | --- | --- |
| `operator_off` | `platform.session.wayland_x11_apps` is `off`. | Set it to `auto` or `on`. |
| `xwayland_not_installed` | No `/usr/bin/Xwayland`. | Install the distribution's Xwayland package, then requalify. |
| `not_qualified` | The record has no Xwayland proof. | Requalify. |
| `qualification_failed` | Qualification tried Xwayland and it failed. | Read the qualification's `x11_apps` failure, fix it, requalify. |
| `x11_unix_dir_foreign_owner` | `/tmp/.X11-unix` is owned by a user, not root (usually: systemd's daily `/tmp` clean removed it on an idle host and that user's compositor recreated it). GNOME Shell aborts at start for every other user if it runs Xwayland. Logged as an error at start, checked before every desktop; qualification skips X11 and records it as a host precondition. | As root, `arcen-pier repair-x11-unix-dir` (runs `systemd-tmpfiles --boot --create --prefix=/tmp/.X11-unix`); then remove the user's stale `X<n>` sockets once none of their X servers runs. If the record skipped X11, the Pier re-proves it at its next start (`--requalify` restarts it now). |
| `x11_unix_dir_not_shared` | `/tmp/.X11-unix` is not `1777` (not sticky or not world-writable). | As above. |
| `x11_unix_dir_not_a_directory` | Something other than a directory (for example a symlink) is at `/tmp/.X11-unix`. | `rm /tmp/.X11-unix` (does not follow a symlink), then `arcen-pier repair-x11-unix-dir`. |
| `x11_unix_dir_missing` | `/tmp/.X11-unix` is gone and could not be recreated (the Pier recreates it itself as root). | `arcen-pier repair-x11-unix-dir`, or reboot. |
| `ice_unix_dir_*` | The same four for `/tmp/.ICE-unix` (X session management). Reported only; desktops keep X11 applications. | The same commands; the repair command fixes both. |
| `x11_precondition_cleared` | Qualification skipped X11 for one of the faults above, which is fixed now; nothing has proved Xwayland yet. With `capture.wayland_auto_requalify` (the default) the Pier re-proves X11 applications itself at start, once per boot (outcomes below). | Restart the Pier (or `arcen-pier repair-x11-unix-dir --requalify`), or requalify (`arcen-pier wayland qualify --write`). |

The automatic re-proof after `x11_precondition_cleared` logs a typed outcome
(`x11_requalify_outcome`) and records it in its attempt marker
(`<record stem>-x11-requalify.json`) and, when it wrote a record, in the
record's `automatic_requalification` section. When it does not run it logs
why (`x11_requalify`).

| Code | Meaning | What to do |
| --- | --- | --- |
| `x11_apps_proven` | Xwayland proven; desktops serve X11 applications. | Nothing. |
| `x11_apps_failed` | Xwayland was tried and failed; only the record's X11 proof is replaced, and it says why (`qualification_failed` from now on). | Read the record's `x11_apps` failure, fix it, requalify. |
| `x11_apps_not_tried` | X11 was not tried (the setting is `off` or Xwayland is not installed now). | As `operator_off` / `xwayland_not_installed`. |
| `precondition_returned` | The socket directory was unsafe again during the run; the record is left unchanged (it keeps the precondition). | Find what changes `/tmp/.X11-unix`, then `arcen-pier repair-x11-unix-dir`. |
| `not_recorded` | The re-qualification did not pass; no record was written and Wayland is served on the previous one. | Read the logged failing steps; not retried for 6 h, nor again in this boot. |
| `held_this_boot` (`x11_requalify`) | An attempt already finished in this boot; not repeated until the host reboots. | `arcen-pier repair-x11-unix-dir` re-arms it, or requalify by hand. |
| `held_recent_failure` (`x11_requalify`) | An attempt on this stack failed less than 6 h ago (or three were interrupted in a row). | Fix the failing step, requalify by hand. |
| `disabled` (`x11_requalify`) | `capture.wayland_auto_requalify` is `false`. | Requalify by hand. |
| `after_record_version` (`x11_requalify`) | This start already re-qualified the host after an update. | Nothing; the next start re-proves X11. |

## Grading and HDR refusals

Grading, HDR and colour-fidelity requests need a hardware ten-bit encoder; the
software fallback is H.264 8-bit 4:2:0 only, so a Pier that cannot use its GPU
encoder refuses these requests instead of serving eight bits under a ten-bit
name (Auto and Speed degrade visibly to Software instead). The refusal names
why the GPU encoder was not used. A Windows Pier leads the Deck's sign-in error
with the code (`gpu_sessions_in_use: Grading refused: every GPU encoder session
is in use; …`); a Linux Pier closes the connection with the same sentence
(the close reason has no room for the code). The Deck's **Colour check** shows
it under Session as "last connection ended". The Pier logs the GPU's own
`UNAVAILABLE` line with it.

| Code | Meaning | What to do |
| --- | --- | --- |
| `software_encoder_only` | The host only has the software encoder: `video.encoder` is `software-h264`, or no GPU encoder was tried for this display. As the reason of a served Auto or Speed request (the Deck shows it beside Software), it also covers a Windows Pier whose GPU encoder was unavailable for the session and fell back to OpenH264. | Set `video.encoder` to `auto` on a host with a supported NVIDIA GPU, or connect with Auto or Speed. |
| `gpu_display_unsupported` | The GPU path cannot capture this desktop at its size or depth: on Windows the display cannot give a ten-bit (FP16 scRGB) capture surface; on Linux the desktop is over the ten-bit capture budget or eight-bit. | Use a smaller Deck size (turn off Retina streaming for this connection) or a single display; on Windows check that the session display is the Arcen virtual display. |
| `gpu_sessions_in_use` | Every GPU encoder session is in use — a consumer GPU's concurrent-session limit, or other encoders on the same GPU. | Close other encoding sessions (other Arcen sessions, recorders, streaming software), or use a GPU without a session limit. |
| `gpu_encoder_unavailable` | No usable GPU encoder for this display: no NVIDIA adapter owns it, the driver failed to open the encoder, or a vGPU is unlicensed. | Check `nvidia-smi` (licence state on a vGPU, driver loaded) and that the configured adapter is the NVIDIA one. |
| `gpu_runtime_missing` | The GPU encoder's runtime library (`nvEncodeAPI64.dll`, `libnvidia-encode`) is not installed. | Install or repair the NVIDIA driver. |
| `gpu_format_unsupported` | The GPU encoder cannot encode the ten-bit format the request needs (HEVC Main 4:4:4 10 for Grading, Main10 for HDR). A Windows host on the Media Foundation hardware encoder (Alpha, Intel/AMD) is 8-bit 4:2:0 only and always answers this. | Use a GPU generation that encodes HEVC 4:4:4 10-bit (NVIDIA Turing or later), or connect with Auto or Speed. |
| `gpu_encoder_not_built` | This Pier build has no GPU encoder. | Install the release build, which includes NVENC. |

## Windows HDR session refusals

A Windows Pier sets up an HDR session's display before it answers the Deck,
inside the broker's 30-second readiness wait. When HDR cannot be shown it
tries to restore the display and its HDR state and refuses with one of these
codes, instead of being stopped by the broker (which the Deck saw as
"connection timed out" and the Pier logged as `WATCHDOG_RESTORE`, 1204).

When Windows reports that a session display has no HDR of its own (an SDR
monitor, or a dummy plug whose EDID claims none), the session is not refused
for that: it is served as Grading (10-bit SDR), and the Deck shows that it
asked for HDR and got Grading, with the reason `hdr_display_unsupported`.
Grading needs a GPU encoder that can encode it; without one the session is
refused.

| Code | Meaning | What to do |
| --- | --- | --- |
| `hdr_not_activated` | Windows did not activate HDR on a session display that reports HDR support, or one Arcen created or wrote an HDR EDID for, within the setup budget (25 s from the agent's start, 5 s short of the broker's wait). The Pier tries to restore the display and its HDR state; a failed restore is named in the error. | Connect with Grading, or try HDR again. If it persists, check that Windows HDR can be switched on for the display (Settings › Display) and read the agent log at `logging.level` 3 for `advanced colour state verification`. |
| `hdr_link_exceeded` | The requested display size cannot carry ten-bit HDR10 at or above the HDR stream rate over the virtual display's link (550 MHz). Each display is created at a lower refresh when that fits; this refusal is for sizes no such refresh fits — at sign-in or on a live resize, which keeps the current size. | Use a smaller Deck size (turn off Retina streaming for this connection), a single display, or Grading. |

## Display restore and served displays

Every Pier reads its displays before a Deck changes anything and again after
it leaves: each output's presence, place, mode and refresh, rotation, primary,
EDID, colour mode, HDR switch and bit depth, as far as the operating system
reports them. `arcen-pier diagnose displays --json` prints the same reading
(on Windows and macOS, run it on the desktop; on Linux, as root).

| Code | Meaning | What to do |
| --- | --- | --- |
| `display_restore_pending` | Windows: an earlier session's displays could not be put back from its recovery journal. The journal is set aside untouched as `display-recovery.unrestorable.<time>.json`, the session starts from the displays as they are, and the Deck shows "The displays could not be put back after an earlier session." This session's own restore is exact against its start. | Connect, and set the displays as they should be in Windows display settings. To replay the set-aside journal, run `arcen-pier restore-display --journal <file>` on the Pier's desktop. `arcen-pier restore-display --set-aside` sets a pending journal aside by hand (it works over SSH). |
| `display_restore_incomplete` | After a Deck left, the displays read back differently from before it attached. The Pier log names each difference (`output field: before -> after`). Linux keeps the console's layout journal as the record, and the next Deck's layout is restored to it, not to what was left. | Compare `arcen-pier diagnose displays` with the `displays before the session` log line, set the display back in the system's display settings, and report it with a support bundle. |
| `display_mode_unavailable` | The display offers no mode of the requested size, so the Pier serves the nearest one it offers, or the one it had. The log names the requested and served size and refresh. | Choose a Deck size the display offers, or use a display (or virtual display) that offers it. |
| `display_not_created` | The macOS Pier could not create a virtual display of the requested size, so it serves its own display at the size that display has. | Read the reason in the Pier log next to this code. |
| `display_mirrored` | The macOS Pier: the display it created for the Deck stayed a mirror of another display after it took it out of the mirror set three times, so there is nothing of its own to capture. macOS applies a Mirror chosen earlier in Displays settings to every display Arcen creates. The session is refused before anything is shown (a Match My Layout sign-in as `multi_monitor_refused` with this reason); at the capture start it ends with this reason and is locked, as every departure is. During a session the Pier undoes a Mirror and the session goes on; one it cannot undo is logged once. | In System Settings › Displays on the host, set the Arcen display to Extended (not Mirror), then reconnect. The Pier log names the display and the one it mirrors. |
| `host_displays_left_on` | Windows Pier: one or more of the host's own displays could not be turned off, so they are part of the desktop beside the Deck's. The session goes on, and the Deck names them. A window may open where the Deck does not show it. | The Pier log gives the names and Windows' reason. Disconnect or disable that display on the host (a virtual machine's extra display adapter, for example), then reconnect. |
| `host_layout_kept` | Linux Pier: the joined desktop could not take the Deck's one display, so it is shown as it is and the Deck says so. The `why` field is the layout's reason (`guest_layout_keep`: the operator's setting; `foreign_client_…`: another product's client; `console_…`: the layout was not applied), and the Deck shows it. `console_layout_unavailable` means the host's own layout could not be read or saved (also on an X server without the NVIDIA driver). | Read `why` in the Pier log. Disconnect the other product's client, or use a Deck size the host's outputs can show, then reconnect. |

## Linux installer refusals

The Linux installer chooses Xorg or Wayland from the host's facts and refuses
when it cannot serve either.

| Code | Meaning | What to do |
| --- | --- | --- |
| `xorg_override_without_xorg` | `capture.provider` is `xorg` and no X server is installed. | Install Xorg, or remove the override. |
| `wayland_not_built` | Wayland is needed and the embedded Pier was built without it. | Use the Wayland-enabled installer. |
| `no_display_stack` | No X server and no usable DRM render node. | Install the NVIDIA driver and either Xorg or GNOME. |
| `render_node_restricted` | Render nodes exist but only a group can open them. | Make `/dev/dri/renderD*` world-accessible (the distribution default) or install Xorg. |
| `wayland_incomplete` | Wayland is needed and a prerequisite is missing. | Install what the installer lists. |

## Transport lane refusals

A Pier and Deck carry one session over several QUIC streams ("lanes"). These
refusals mean one side opened a lane the other would not accept; the session
usually carries on. Persistent refusals mean mismatched builds.

| Code | Meaning | What to do |
| --- | --- | --- |
| `attachment_ended` | The session attachment had already ended. | Nothing; a late lane after a disconnect. |
| `control_not_first` | A lane arrived before the control lane. | Update the Deck and Pier to the same release. |
| `pre_authorization` | A lane arrived before sign-in authorised it. | As above; repeated from one address, treat as hostile. |
| `wrong_shape` | The stream shape does not match its role. | Update both sides to the same release. |
| `wrong_direction` | The lane was opened by the side that may not open it. | Update both sides to the same release. |
| `role_not_granted` | The attachment did not grant this role. | Update both sides; check that the feature (for example audio) is enabled on the Pier. |
| `stale_attachment` | The lane names an older attachment. | Nothing; a reconnect raced a late lane. |
| `attachment_mismatch` | The lane names another attachment. | Nothing if rare; otherwise update both sides. |
| `duplicate_lane` | The role already had an open lane. | Update both sides to the same release. |
| `stale_lane_generation` | The lane generation is not newer than the last. | Nothing if rare. |
| `lane_disabled` | The role was disabled for this attachment. | Check the Pier's policy for that feature. |

## Log events that need attention

Warning and error events from the JSON Lines log. Alerting should key on
`event_id`; see [Monitoring](monitoring.md) for the schema, profile levels and
recipes. Informational events are listed there.

| Event | Meaning | What to do |
| --- | --- | --- |
| 1002 `SERVICE_FAILED` | **Error.** The Pier service failed to start or stopped on an error (`stage`, `reason_class`). | Run `arcen-pier validate-config --config <path>`; read the start-up log. |
| 1101 `SESSION_AUTH_FAIL` | **Warning.** A sign-in was refused, or a client held the connection without signing in until the Pier's limit (`stage` `await_auth_response`, `reason_class` `timeout`). A client that leaves before signing in, such as a Deck's connection test, is not a failed sign-in: every Pier records it as `SESSION_PREAUTH_END` (1110, information), with `reason_class` `connection_test`, `client_closed` or `connection_lost`. | See [Linux sign-in refusals](#linux-sign-in-refusals); on Windows, the credential-provider or `LogonUser` stage. |
| 1104 `SESSION_INTERRUPTED` | **Warning.** A session dropped without an orderly close. | Check the network path; the Deck reconnects within `auth.reconnect_window_secs`. |
| 1202 `DISPLAY_RESTORE_DEGRADED` | **Warning.** The host's displays were restored, but not exactly. | Check the host's display layout. |
| 1203 `DISPLAY_RESTORE_FAILED` | **Error.** The host's displays could not be restored after a session. | Restore the layout by hand; read the display-restore log; report it. |
| 1204 `WATCHDOG_RESTORE` | **Warning.** The watchdog restored displays after a crashed session. | Read the session log for the crash. |
| 1301 `CP_LOGON_FAIL` | **Warning.** The Windows credential provider could not sign the user in. | Check the account; see "Reading the log when a sign-in is refused" in the administration guide. |
| 1401 `TLS_CERTIFICATE_EXPIRING` | **Warning.** The Pier's certificate expires within `tls.expiry_warning_days`. | Renew it; keep the key to keep the SPKI fingerprint Decks remember. |
| 1403 `TLS_CERTIFICATE_RELOAD_FAILED` | **Error.** A reloaded certificate was refused; the old one stays active. | Fix the new PEM (key match, SANs, key type) and reload again. |
| 1404 `TLS_CERTIFICATE_EXPIRED` | **Error.** The Pier's certificate has expired; Decks will refuse it. | Renew it now (rerun the installer, or `arcen-pier new-host-cert` on Linux and macOS). |
| 1504 `CLIENT_CONNECT_FAIL` | **Error** (Deck log). A connection failed; `reason_class` says how. | Run **Test connection** for the same address. |
| 1506 `CLIENT_RECONNECT` | **Warning** (Deck log). The Deck is reconnecting. | Nothing if it recovers; otherwise check the path. |
| 1604 `HID_PASSTHROUGH_ERROR` | **Error.** USB/HID passthrough failed for a device. | See the USB section of [Troubleshooting](troubleshooting.md#usb-devices). |
| 1702 `NETWORK_PATH_LOST` | **Warning.** The network path to the peer was lost. | Check the network; the Deck reconnects. |
| 1801 `HEALTH_DEGRADED` | **Warning.** Frame rate, round trip, drops or input latency passed the degraded threshold (`logging.qos_targets`). | See "Laggy" in [Troubleshooting](troubleshooting.md#laggy-or-stuttering). |
| 1802 `HEALTH_CRITICAL` | **Error.** A QoS measure passed its critical threshold. | As for 1801; check host GPU load and the link. |
| 1803 `HEARTBEAT_LOST` | **Error.** The peer stopped answering heartbeats. | Check the network; the session ends or resumes. |
| 1804 `TELEMETRY_DROPPED` | **Warning.** Log records were dropped under load. | Lower `logging.level` or give the log volume more space. |
| 1901 `PERMISSION_DENIED` | **Warning.** An operating-system permission is missing (macOS: Screen Recording, Accessibility, Local Network, microphone). | Grant it in System Settings › Privacy & Security and restart the app. |
| 1902 `PERMISSION_REVOKED` | **Warning.** A permission was withdrawn while running. | Grant it again. |
| 2000 `LANE_REFUSED` | **Warning.** A lane was refused (`reason_class`). | See [Transport lane refusals](#transport-lane-refusals). |
| 2001 `LANE_FAILED` | **Warning.** A lane failed mid-session. | Check the network; the session usually carries on. |
| 2002 `LANE_STARVED` | **Warning.** A lane could not keep up. | Check bandwidth and host load; choose Speed. |
| 2005 `DESKTOP_PROVIDER_UNAVAILABLE` | **Error.** The Linux Pier has no desktop provider it can serve. | See [Wayland provider blockers](#wayland-provider-blockers) and the start-up log. |
| 2006 `SHELL_DESKTOP_BLACK` | **Warning.** The Windows shell drew the session's desktop black after a display change (`phase` `apply` or `restore`), or before one although it is set to draw a wallpaper (`baseline` `stuck`); `outcome` says whether notifying the shell (`recovered_after_notify`) or repainting its background (`recovered_after_refresh`) brought it back (#553). | `still_black`: restart `explorer.exe` in the user's session (Task Manager › Windows Explorer › Restart) and send the Pier and agent logs. |
