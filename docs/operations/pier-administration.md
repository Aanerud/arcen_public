# Arcen Pier administration guide

Audience: sysadmins operating large Linux and Windows Pier deployments (the macOS Pier is a preview; see its notes where they appear). This guide describes the direct QUIC Pier to Deck product scope (macOS Deck and, since 0.20.0, Windows Deck). A Linux Deck does not exist, and there is no accounts portal or licensing service.

Verification note: every command, path, config key, default, and failure string below is tied to source files in this repository. Items marked **target state** describe operations the installer does not support yet.

## 1. What Arcen is

Arcen has two active operator surfaces today:

| Surface | Active product | What it does |
| --- | --- | --- |
| Host | Arcen Pier on Linux and Windows (macOS as a preview) | Listens on direct QUIC UDP 18444, authenticates a user, mutates or owns a desktop, launches a user-session agent, captures and encodes the display, forwards audio and clipboard policy, and injects input. |
| Client | Arcen Deck on macOS, Windows 11 and Windows 10 22H2 | Connects directly to one Pier over QUIC, authenticates, decodes media, renders the desktop, and forwards input. |

Installing Pier changes the blast radius of the workstation. Linux Pier runs as root, uses PAM, creates a dedicated Xorg session or a GNOME Wayland session per sign-in, starts user-context helpers, and can inject input through uinput. Windows Pier runs as LocalSystem, uses `LogonUserW`, can drive an additive Credential Provider at LogonUI for first login, mutates display topology under a recovery journal, launches a user-session agent on `winsta0\default`, and injects input with `SendInput`.

QUIC datagrams, federated identity, MFA, a Linux Deck, and web account management are not part of this repository. (Each session already runs on isolated QUIC lanes; see [ADR 0014](../adr/0014-quic-lanes-and-capture-contracts.md).) The macOS Pier ships as a signed, notarised preview package and its logged-in Aqua path can serve a real Deck, but cold-boot LoginWindow operation and two-display multi-monitor qualification are not production procedures, and it has not completed Release/Security review.

## 2. Installation

### Linux

Install with the Linux installer; see [Install the Pier](../install.md#the-host-pier). From a source checkout, `packaging/linux/deploy-pier.sh` builds on the target and installs the same files, for development:

```sh
HOST=root@host packaging/linux/deploy-pier.sh
```

Both install the runtime files, validate `/etc/arcen/pier.json`, install the systemd unit, enable the service and start it. Both keep an existing `/etc/arcen/pier.json` and `/etc/arcen/xorg.conf`: the installer replaces them only with `--force`, `deploy-pier.sh` only with `--replace-config` (after a copy that keeps owner and mode), and `deploy-pier.sh` installs nothing when the kept configuration does not validate with the new build. A file the installer edits in place (a QUIC migration, the login-display move) keeps its owner and never becomes more readable; neither does `/etc/arcen`.

| Item | Path |
| --- | --- |
| Pier binary | `/opt/arcen/bin/arcen-pier` |
| Helper model | **One binary.** `arcen-pier` is multi-call: `capenc`, `audiocap`, `input-helper`, `session-agent`, `session-launcher` and `new-host-cert` are subcommands of the same executable. There are no separate helper files. |
| Helper isolation | Unchanged. Helpers still run as separate **processes**, spawned via `current_exe()` plus the subcommand. Only the file count dropped, not the process boundary. |
| Config | `/etc/arcen/pier.json` |
| TLS | `/etc/arcen/host.crt`, `/etc/arcen/host.key` |
| Logs | `/var/log/arcen/arcen-pier.log` |
| Log rotation | `/etc/logrotate.d/arcen-pier` |
| X11 socket directory kept out of `/tmp` ageing | `/etc/tmpfiles.d/arcen-pier.conf` |
| Support bundles | `/var/lib/arcen/support` |

They create `/opt/arcen/bin`, `/usr/share/doc/arcen`, `/etc/arcen`, `/var/log/arcen`, and `/var/lib/arcen/support`. It installs `/etc/systemd/system/arcen-pier.service` with `User=root`, `Restart=on-failure` bounded by `StartLimitBurst=10` over ten minutes, ordering after `time-sync.target`, and `ExecReload=/bin/kill -HUP $MAINPID`.

#### SELinux

On a host with SELinux enabled the installer (and `deploy-pier.sh`) loads
Arcen's policy module `arcen` from `/usr/share/arcen/selinux/arcen.cil`;
uninstall unloads it. It adds one rule, which lets the Pier's session
launcher start the user's desktop in the SELinux context `pam_selinux`
assigns. Without it an enforcing host refuses every session with
`selinux_context_refused`. Check it with `semodule -l | grep -x arcen`.
Users mapped to confined SELinux users (`user_u`, `staff_u`) are refused.
See [Linux Pier under SELinux](../security/linux-selinux.md).

#### polkit

A remote desktop must not get the rights polkit gives the person at the
console. polkit counts a session as local when it has a seat, and ignores
that logind recorded it as remote; every X11 desktop is a session on
`seat0`, so without help its remote user could power off or reboot the host,
change its networking, or mount disks without a password. The installer
therefore installs Arcen's rule
`/etc/polkit-1/rules.d/05-arcen-remote-session.rules` (`arcen-pier
polkit-rule install`), and the Pier rewrites it at every start for the
actions installed then; uninstall removes it.

- **What it does.** For a subject in a seated session that logind records as
  remote (`Remote=yes`), or that an Arcen launcher opened (`TTY=arcen`), or
  that sits on an Arcen desktop seat (`seat-arcen-pen-…`), it answers each
  action's own `allow_any` default — what polkit answers for an ssh or
  headless Wayland session — and `auth_admin` for an action installed after
  the rule was written. An action whose `allow_any` is `yes` is left to the
  later rules. Every other subject, including a person signed in at the
  console, is left to the other rules. The rule reads the session's logind
  record (`/run/systemd/sessions/<id>`) with `cat`, once per remote session;
  a record it cannot read counts as remote (logged once by polkitd as
  `arcen: … unreadable`, unless polkitd runs with `--log-level=err`, as
  on Rocky/RHEL 10, which drops rule messages; the console self-test below
  still reports it). It names no session: sign-ins never rewrite it.
- **Programs outside a session.** GNOME 40 and later run the shell and the
  settings daemons as systemd user services, outside every logind session.
  The rule counts such a program as remote while any of its user's sessions
  is an Arcen desktop or a seated remote session (`id -u` for the uid, then
  `SESSIONS=` in `/run/systemd/users/<uid>`), and otherwise leaves it to
  polkit, which judges it by the user's display session. Up to 0.20.1 the
  rule counted every such program as remote, so desk users and sessions
  signed in from a Deck were asked for an administrator password by GNOME's
  colour plugin ("create a color managed device") and for Power Off.
- **Colour management in Arcen desktops.** The user of an Arcen desktop
  (`TTY=arcen` or an Arcen seat) may create and delete colord devices and
  profiles (`org.freedesktop.color-manager.create-device`, `create-profile`,
  `delete-device`, `delete-profile`, the calls GNOME's colour plugin makes)
  without a password, for their own processes only. As for a user at the
  desk, colord lets such a user delete any colour device or profile, not
  only their own. Every other action, including colord's
  `install-system-wide`, keeps its remote answer. Deny them with a site rule
  numbered `00`–`04` if needed.
- **Order, and site restrictions.** `05-` runs before the rules
  distributions ship (`20-gnome-initial-setup`, `49-polkit-pkla-compat`,
  `50-default`, `org.freedesktop.*.rules`), so a distribution rule that
  trusts "local and active" cannot hand a remote desktop the console's
  rights. The same order means that for a remote seated desktop Arcen's rule
  also answers before your own later rules: a site rule numbered after `05-`
  (or a `.pkla` file) that *denies* or demands an administrator for an
  action whose `allow_any` is an authentication (`auth_self`, `auth_admin`
  and their `_keep` forms) no longer reaches those desktops. Number site
  restrictions and deliberate grants for remote desktop users `00`–`04`.
  `arcen-pier polkit-rule status` (and the Pier at start) lists later rules
  in `/etc/polkit-1/rules.d` returning `NO`/`AUTH_ADMIN` and `.pkla` files
  restricting active sessions (a best-effort text match); the rules your
  distribution ships in `/usr/share/polkit-1/rules.d` are not listed.
- **Before launch.** A seated desktop is refused before any session is
  opened while the rule is not installed (`polkit_rule_missing`). Seated
  means an X11 desktop (`seat0`) or a native Wayland desktop (its own
  `seat-arcen-pen-…` seat; `wayland.session_mode`, below); a native desktop
  that cannot be protected is made headless instead under `auto`, before
  its seat is built.
- **Proof at every sign-in.** After the desktop's session is active and
  before it is handed over, the Pier asks polkit (`pkcheck`) about a process
  in its session for power off, reboot, suspend, NetworkManager network
  control, udisks2 mount and setting the clock (those installed, as read
  from the `.policy` files). For a seated desktop (X11, or native Wayland)
  any grant, or no answer, refuses it, and its processes are killed at once:
  the Deck shows *"The host refused this desktop: it could not keep it from
  local administrator rights (polkit)."* and the Pier log names the reason
  (`polkit_grants_remote_session`, `polkit_unverified`). The desktop is
  judged on the seat logind recorded for its session when that is stricter
  than the launch plan's. A headless Wayland desktop is seatless, so polkit
  already treats it as remote; it is refused only for an actual grant,
  never because polkit's tools did not answer. The checks
  run in parallel; the log line gives `elapsed_ms`. Between the session's
  activation and the answer (the desktop's start-up) the session's own
  programs run with whatever polkit gives them — with the rule installed,
  the remote answers.
- **Console self-test.** At start (and in `polkit-rule status`) the Pier
  asks polkit about a local console session, when one exists, for an action
  its defaults grant it. A refusal is logged as a warning: the rule may be
  failing closed (polkitd cannot run `cat` or read the session record) and
  taking the console's own rights, or a site rule denies it.
- **polkit older than 0.106** (no JavaScript rules, for example Ubuntu
  22.04) cannot be given the rule. The Pier logs a `SECURITY:` error at start
  and at every X11 sign-in (`polkit_no_rules`) and still serves X11 desktops,
  whose remote users then keep the console's polkit rights. Upgrade polkit,
  or restrict who may sign in, on such a host. Native Wayland desktops are
  never served there: they are headless (`polkit_no_rules`).
- `arcen-pier polkit-rule status` reports the state, later site
  restrictions and the console self-test; `check <pid>` shows the admission
  a desktop whose session holds that process would get now (the same checks
  the Pier makes at sign-in); `print` shows the rule the Pier would write;
  `remove` removes Arcen's rule. `install` (which the installer runs) says
  `wrote` for a new rule, `updated` when it replaced an earlier Arcen rule
  (an upgrade), and `is current` when nothing changed.

#### The NVIDIA GPU in `/etc/arcen/xorg.conf`

Every Linux session runs its own X server from the template
`/etc/arcen/xorg.conf`, and that template's NVIDIA `Device` section must name
this machine's GPU with a `BusID` line. The address is a fact about one machine
— it differs between hosts, hypervisor slots, and cloned VMs — so the packaged
template ships without one, and the single-file installer `install-arcen-pier`
fills it in:

1. It writes the stock template when `/etc/arcen/xorg.conf` is absent (or with
   `--force`), and otherwise keeps the existing file.
2. It lists the PCI devices in `/sys/bus/pci/devices` and picks the NVIDIA
   display controllers (vendor `0x10de`, class VGA `0x0300` or 3D `0x0302`).
   Devices bound to another kernel driver, such as `vfio-pci` for a GPU passed
   through to a guest, are not usable. QXL, virtio-gpu and BMC VGA devices are
   ignored.
3. If the file's `BusID` already names one of those GPUs, it is kept:

   ```text
   xorg: /etc/arcen/xorg.conf uses the NVIDIA GPU at PCI 0000:00:10.0 (BusID PCI:0:16:0)
   ```

4. If the `BusID` is missing or names a device the host does not have, the
   installer sets it, after copying an existing file to
   `/etc/arcen/xorg.conf.before-<version>` (not needed when it has just written
   the stock template). A later repair never overwrites an earlier copy; it
   takes the next free name, `.before-<version>.1`, `.2`, and so on. The file
   is replaced atomically, mode `0644`:

   ```text
   xorg: /etc/arcen/xorg.conf named BusID "PCI:6:16:0", but the NVIDIA GPU is at 0000:00:10.0; setting BusID "PCI:0:16:0" so headless sessions can start
   xorg: previous file kept as /etc/arcen/xorg.conf.before-<version>
   ```

   With several NVIDIA GPUs it chooses one already bound to the `nvidia`
   driver, lowest PCI address first, and lists the others.
5. With no usable NVIDIA GPU it changes nothing and prints a warning. Headless
   sessions need an NVIDIA GPU with the `nvidia` driver loaded; install the
   driver and run the installer again.

This step never fails an install, and it is skipped for a staging `--prefix`;
`--dry-run` prints what it would do.

The installer repairs only a file the Pier would trust: a regular file (not a
symbolic link) owned by root that group and other users cannot write. Anything
else is left untouched with a warning such as `xorg: /etc/arcen/xorg.conf is not
safe to repair: its mode 0664 lets group or other users write it`. The template
configures a root X server, so a file another user can edit could make it load
their code; rewriting it as root `0644` would hide that. The Pier refuses such a
file as well, so fix its owner and mode (`chown root:root`, `chmod 0644`) and run
the installer again.

`lspci` and sysfs print addresses in **hexadecimal** (`0000:00:10.0`), while
Xorg's `BusID` is **decimal** (`PCI:0:16:0`); a domain other than `0000` is
written `PCI:<bus>@<domain>:<device>:<function>`. To choose a different NVIDIA
GPU, edit the `BusID` line in `/etc/arcen/xorg.conf`; no restart is needed,
the next session reads it. A `BusID` that names an NVIDIA GPU the host has is always
kept, by the installer and by the Pier.

The Pier checks the same thing before every X server it starts, including the
startup head-discovery probe, and corrects a stale `BusID` **in memory only**;
it never writes `/etc`. Look for `Xorg GPU:` in
`/var/log/arcen/arcen-pier.log`: `outcome="kept"`, `outcome="corrected"` (the
file is stale — rerun the installer), or `outcome="no_nvidia_gpu"`.

Capture follows the same GPU. The launcher reports the address its X server
uses, the Pier hands it to capture as `ARCEN_CAPTURE_GPU_PCI`, and capture opens
CUDA on that PCI device rather than CUDA's device 0, so NvFBC, CUDA and NVENC
run on the GPU that owns the screen even when the host's GPUs differ. Capture
children also run with `CUDA_DEVICE_ORDER=PCI_BUS_ID`. The capture log line
`CUDA ready: ... capture_gpu_pci=0000:00:10.0` names the GPU in use. If CUDA
cannot open that GPU, the NVIDIA path reports itself unavailable and Auto falls
back to software encoding rather than capturing on a different GPU.

`install_arcen_pier --uninstall` stops and disables the service, proves it
stopped (inactive, no main process left), and only then removes
the binary, the `PATH` link, the systemd unit, the documentation, the
logrotate rule and the tmpfiles rule. It also removes what the installer's Wayland and firewall
steps added: the qualification record
`/var/lib/arcen/wayland-qualification.json`, a leftover temporary
qualification account `arcen-wlq` (only the one whose GECOS is `Arcen Wayland
qualification (temporary)`; an interrupted qualification is the only way one
survives), and the UDP 18444 firewall opening when the installer recorded
that it opened it (`/var/lib/arcen/installer-opened-firewall`; a port an
administrator or an earlier installer opened is left open, with the command
to close it). Closing does not reload firewalld, and a runtime rule for the
port that existed before the install is kept. It never removes system packages or touches driver
configuration. `/etc/arcen`, other contents of `/var/lib/arcen` and the logs
(including `/var/log/arcen/install.log`) stay unless `--purge` is given. A
service that does not stop, or whose state cannot be read, refuses the
uninstall with nothing removed and says how to stop it. The
manual equivalent, for hosts installed before the installer existed, is:

```sh
sudo systemctl stop arcen-pier
sudo systemctl disable arcen-pier
sudo rm -f /etc/systemd/system/arcen-pier.service
sudo systemctl daemon-reload
sudo rm -f /opt/arcen/bin/arcen-pier
```

Leave `/etc/arcen`, `/var/lib/arcen/support`, and `/var/log/arcen` in place unless a decommission procedure explicitly preserves and then deletes operational data.

#### Joining the user's session (console mode)

A Linux Pier with an Xorg server serves the session the account already
holds at the workstation (`platform.session.mode`, default `console`;
[ADR 0025](../adr/0025-arcen-joins-the-users-session.md)). It never builds a
private desktop for a user who has one, and a disconnect never ends the
session.

| At the workstation | A Deck sign-in of that account |
| --- | --- |
| The account is signed in (GDM, X11) | joins that session: the same desktop and applications; unlocks it if it was locked |
| The account's session waits behind the login screen (switch user) | brings it forward, then joins it |
| Nobody is signed in, GDM's login screen shows | the login screen signs the account in (a one-time token, below); GDM owns the session, so a later sign-in at the desk resumes it |
| The account's own session in another remote-desktop product (its own X server on `seat0`) | joins it as a guest: the desktop takes the Deck's monitors and keeps them after the Deck leaves, as that product does for its own client (below); the other product is never stopped or reconfigured |
| The same, while that product's own client is connected | refused, `console_in_use_other_product`: one remote-desktop product at a time |
| Another account is signed in, and a remote client (a Deck, or another product's client) is connected to it | refused, `console_other_user` or `console_other_user_other_product` |
| Another account is signed in with no remote client connected, and the Deck offers the choice | after the password is checked, the Deck asks whether to sign that account out; Cancel changes nothing. A remote client counts as connected when it is a Deck, when another product's virtual keyboard or pointer exists, when a VNC server (`x11vnc`, `x0vncserver`, TigerVNC's `x0tigervncserver` and `Xtigervnc`, `Xvnc`, `vncserver`), GNOME Remote Desktop, `xrdp` or an NX server holds any established network connection (a reverse or tunnelled one included), or when GNOME is sharing or remote-controlling the screen. While a remote-support tool that connects through its own relay (`anydesk`, `teamviewerd`, `rustdesk`) runs, the Pier cannot tell whether anyone is connected through it: the change of account is refused with `console_remote_state_unknown`, and the log names the tool. Anything the Pier cannot read is refused the same way. A remote-access tool not in this list, with no virtual input device, is not detected. "Sign out and continue" asks GNOME to log that account out as its own Log Out does: an application that blocks logout stops it, and nothing is forced. Once that session has ended, the account signs in through the login screen as above |
| The same, with an older Deck, or when that account's GNOME session manager does not answer | refused, `console_other_user` or `console_other_user_other_product` |
| The account is signed in to GNOME on Wayland | joins that session: its own monitors and applications, nothing of it changed; locked when the Deck leaves. A session that shows on a monitor at the desk cannot be blanked (a Wayland desk cannot be): with desk privacy `on` it is served with the desk's input disabled and the Deck is told its screens are visible; refused `console_privacy_unavailable` when desk privacy is `required`. A disconnected Deck signs in again rather than resuming |
| GDM's login screen is Wayland, nobody signed in | refused, `console_wayland_session`: set `WaylandEnable=false` in `/etc/gdm/custom.conf` and restart GDM while nobody is signed in |
| No display manager on the host, nobody signed in | starts the account's real login session (below), then joins it |
| The account's session that Arcen started | joins it (same desktop, same applications) |
| Another account's session that Arcen started | refused, `console_other_user` (one account at a time without a display manager) |
| A display manager is configured but its login screen is not running | refused, `console_no_session` |
| Another remote-desktop product is the running display manager and keeps GDM's login screen off the console (GDM 49 and earlier: `[xdmcp]` `Enable=true` with `ShowLocalGreeter=false`; GDM 51 and later: `[daemon]` `ShowLocalGreeter=false`; GDM 50 always shows it), nobody signed in | starts the account's real login session (below), then joins it, when logind lists no graphical session (on `seat0` or with no seat), no X server runs, GDM answers on the system bus (its lock screen and desk unlock serve that session), Arcen's login service is installed and no client of the product is connected. Otherwise refused, `console_sign_in_other_product`: sign in with that product once and disconnect it; Arcen then joins that desktop. Arcen never signs in through a login screen left on such a console |
| logind's sessions cannot be read (`loginctl` fails, times out, or answers incompletely) | refused, `console_sessions_unreadable`: whether the account already has a session is unknown, so Arcen neither joins nor starts one |
| `display-manager.service` points at another remote-desktop product's unit, and that unit is stopped | nothing will show a login screen: served like a host without a display manager (Arcen's real login session) |

While a Deck is attached the workstation is private: its monitors are
blanked (zero gamma ramps; the Deck's picture is unaffected), its real
keyboards, mice and tablets are disabled (Arcen's own virtual devices keep
working) and its speakers are muted. When the Deck leaves, the Pier locks the
session first, then gives the monitors and input back: the person at the
desk sees the lock screen and unlocks it with their password. The session
keeps running until the user logs out. Desk privacy is the Deck user's
choice unless the administrator requires it or turned it off; see
[Desk privacy](#desk-privacy).

**Monitors: the Deck's layout while it is attached.** A Deck that matches its
layout (Match my layout, two or more displays) gets one stream per monitor
and one window per monitor, presented in step on one timeline
([ADR 0026](../adr/0026-one-timeline-for-every-monitor.md)). While it is
attached the console takes the Deck's monitors: the i-th Deck display on the
console's i-th connected output, at the Deck display's size, position
(left of or below the primary included), rotation and primary, applied as
one NVIDIA MetaMode. An output that lists the Deck's size drives it exactly;
otherwise it keeps a mode it offers (a desk monitor's own panel timing) and
scales (`ViewPortIn`), so no monitor is driven with a timing it did not
offer. Outputs the layout does not use are switched off. Before anything
changes the Pier journals the console's own layout
(`/run/arcen/console-layout.json`: MetaMode, primary, hidden outputs); when
the Deck leaves the session is locked first and then exactly that layout
comes back, then the monitors and input. A Pier or launcher that is killed
leaves the journal, and the service restores the layout (after locking the
session) when it cleans up and at its next start.

| Console | A Deck matching a two-monitor layout |
| --- | --- |
| Two or more connected outputs (desk monitors, or `--console-outputs`) | two outputs, two streams, two windows |
| One connected output (a headless host without `--console-outputs`) | the sign-in ends with "its console cannot take this layout", and the Deck offers Primary Display Only (one picture); the Pier logs `console_outputs_insufficient` |
| A single-display Deck (or Primary display only) | one output at the Deck display's size, the others off, and the console's own layout back when the Deck leaves; a console that cannot take it is shown as one picture and the Deck says so (`host_layout_kept`) |

The Pier reads the console's outputs from the console's own X server each
time a Deck connects (the login screen's, the user's, or another product's
server), so outputs that changed after the Pier started, or a display
manager restarted since, are offered as they are now. It never starts a
probe X server while another X server holds the GPU; the start-time probe
runs only on a host where no X server runs yet.

**Another product's desktop takes the Deck's monitors.** On a session
another remote-desktop product started (its own X server, a logind session
whose PAM service is not the display manager's), a Deck that matches its
layout lays the desktop out to its own monitors when it attaches, as that
product does for its own client when the client connects: the same MetaMode,
primary and journal as above, but never scaled. Each monitor drives a mode
of exactly the Deck display's size: one the output lists, or one the Pier
adds (a standard reduced-blanking timing at the Deck's refresh, at most
60 Hz, named like `2560x1600_60_arcen`, left on the X server as the product
leaves its own modes), and every monitor's transform is reset to none. Just
before, the Pier checks again that the
product's own client is not connected; it changes nothing while that client
is connected or when it cannot tell. When the Deck leaves, the session is
locked as on every disconnect and the Deck's layout stays, as the product
leaves its own: the product lays the desktop out again when its client next
connects. The layout the desktop had before is recorded in
`/run/arcen/console-layout-before-deck.json` (MetaMode and primary), and the
Pier logs the join with `layout` `applied`; it is not put back. Monitors the
Deck does not use are switched off and stay off until the product lays the
desktop out again. A desktop that cannot take the layout (too few outputs, an
output that refuses a mode of the Deck's size, a MetaMode refused or not
proved) is put back as it was and shown as it is; the Pier log says why
("another product's desktop cannot take the Deck's layout", with the reason
`console_layout_no_native_mode`, `console_outputs_insufficient` or
`console_layout_unproven`). To
keep the product's layout always, set `platform.session.guest_layout` to
`keep`.

**Shown as it is.** With `platform.session.guest_layout` `keep`, on a
desktop that cannot take the Deck's layout, and for a Deck that asks for one
display, Arcen changes nothing on another product's X server: no MetaMode,
no RandR change, no hidden outputs. A Deck that matches its layout then gets
one window per monitor that desktop shows, mapped by arrangement: the Deck's primary display shows the
desktop's primary monitor, and each further display the monitor in the same
direction from it (left, right, above, below). Each monitor is captured, by
name, at its own size and fitted into the Deck's window: 1:1 when the sizes
match, scaled otherwise, letterboxed only when the shapes differ. A monitor
that desktop scales (a mode larger than the area it shows) is captured as the
area it shows; the Pier logs "an output of this desktop is scaled". A desktop
with more monitors than the Deck has displays shows the nearest ones; with
fewer, the Deck's other displays get no window. A Deck that asks for one
display (Primary Display Only, Windowed) is shown the monitor its primary
maps to the same way, by name and at its own size, with its pointer and pen
placed on that monitor; the whole desktop squeezed into one picture is
served only when the desktop shows a single monitor (the Pier logs "a
single-display Deck is shown the one its primary maps to"). Native tablet is
not offered on such a desktop, nor on any desktop of the machine's own
monitors: Arcen did not start its X server, so a bridged tablet could not
be kept to the session (Tablet support works). The Pier log line "another
product's desktop is laid out differently…" names the mapping and every
difference (size, scale, rotation, refresh), and so does the Deck command
line (`multi-monitor layout note`). Only a desktop that shows no monitor at
all is answered "its console cannot take this layout" (the Pier logs
`console_layout_differs`) and offered Primary Display Only. Heads the
product forces connected without a picture are ignored. The desk's physical monitors are
blanked and its physical keyboards and mice disabled as on any console; the
product's own virtual keyboards and mice are never touched. One remote
product encodes a desktop at a time: two products streaming the same session
would compete for the GPU's hardware encoder (NVENC) sessions and degrade or
fail each other. So Arcen refuses while that product's client is connected,
and joins as soon as it leaves. While Arcen is
attached, that product's client connecting (its virtual keyboard or pointer
appears) ends Arcen's attachment with `console_in_use_other_product`, and
the session is locked as on every disconnect. Arcen recognises that client
by a keyboard or pointer made in user space (through `/dev/uinput` or
`/dev/uhid`) while a process that is not Arcen's holds that interface; the
machine's own firmware devices, such as HP's WMI hotkeys, and Bluetooth
keyboards and mice never count. The
Pier log names the device, its bus and the processes holding the interface.

GNOME on X11 has one integer scale for the whole screen and it belongs to
the user: the console keeps it (a Retina Deck display shows the desktop at
the console's scale; set GNOME's scale at the desk or from the Deck if you
want it larger). The refresh follows the output's mode for that size
(NVIDIA's MetaMode names a size, not a rate).

**A headless console: `--console-outputs`.** A host without monitors (a
virtual GPU, a rack workstation) has one connected output. Install with
`--console-outputs 4` (or a head list, `--console-outputs DFP-0,DFP-1`) to
make the console's X server see those NVIDIA heads as connected monitors,
the first one lit. The installer writes
`/etc/X11/xorg.conf.d/10-arcen-console-outputs.conf` (first line
`# Arcen console virtual outputs …`), an `OutputClass` matched on the NVIDIA
kernel driver that merges into any existing `/etc/X11/xorg.conf`; the X
server reads it when it starts, so reboot or restart the display manager
while nobody is signed in. Unused forced outputs are hidden from the desktop
(RandR `non-desktop`) while a Deck is attached. `--no-console-outputs` and
`--uninstall` remove the file (only Arcen's); nothing else in the host's
display configuration is changed. This changes what the host's X server
sees, so it is never done without the flag. `--uninstall` without `--purge`
remembers the heads in `/var/lib/arcen/console-outputs`, and the next
install forces them again and says so, unless it is given
`--console-outputs` or `--no-console-outputs`; `--purge` forgets them.

`--console-outputs` next to another remote-desktop product: the file is an
`OutputClass`, so every X server on the GPU reads it, the other product's
too. NVIDIA takes `ConnectedMonitor` and `MetaModes` from a server's own
`Device` section first: a product that sets its own heads (as such products
do) keeps them, and the file changes nothing there (observed: the product's
server logs "Applying OutputClass "arcen-console-outputs"" and still runs its
own heads and layout). A product that sets no heads of its own would get
these. Use the GPU's real head names (`--console-outputs DFP-0,DFP-2,DFP-4,DFP-6`
on a board whose outputs are those heads) so the display manager's server
and the product's agree.

**Remote-first sign-in.** GDM resumes only sessions it started, so a Deck
sign-in while nobody is signed in is completed by GDM's login screen. After
the Pier has checked the password, it hands the login screen a one-time
token over the system bus; the login screen's `gdm-ovirtcred` PAM stack runs
`pam_arcen_greeter.so`, which spends the token (once, within 30 seconds, for
that one account) and names the user; the rest of the stack is the host's
own `gdm-password` account and session lines. The installer writes three
files and removes them on uninstall:

| File | Purpose |
| --- | --- |
| `/usr/lib64/security/pam_arcen_greeter.so` | the login screen's token module |
| `/etc/pam.d/gdm-ovirtcred` | the login screen's pre-authenticated stack, built from `/etc/pam.d/gdm-password` (first line `# arcen-greeter-login v1`) |
| `/etc/dbus-1/system.d/arcen-greeter-login.conf` | lets root own the login screen's credential name, `org.ovirt.vdsm.Credentials` |

An existing `gdm-ovirtcred` stack or bus policy that is not Arcen's (oVirt's
guest agent) is kept; the remote-first sign-in is then refused
`console_sign_in_unavailable`. Every token accepted or refused is in the
journal (`journalctl | grep pam_arcen_greeter`). The token carries no
password, so the Pier unlocks the user's login keyring itself once GDM has
started the session, with the password it just checked (creating the login
keyring with it when there is none), exactly as a password sign-in at the
login screen would; a password that does not open it leaves it locked and
GNOME asks for it on first use.

GDM 40 sometimes loses the switch to its new login screen when a session
ends (the login screen is then `online` in `loginctl list-sessions`, with no
X server, and the monitor shows an empty text console). A Pier in console
mode brings that login screen to its terminal itself, within about
10 seconds, and before any remote-first sign-in; its log says "the login
screen was waiting for its terminal". It never switches away from a
session in front or from a text console somebody switched to.

A dedicated desktop (`platform.session.mode = "dedicated"`) runs on the
login screen's terminal. When it ends, GDM's login screen is left on that
terminal but not active, with its input paused (`loginctl list-sessions`
shows it `online`, and the desk shows no login screen). The Pier, in either
mode, ends that login screen within about 10 seconds and switches the
console to terminal 63 for a moment and back, so GDM starts a new one with
its keyboard and mouse; its log says "it is replaced by a new one". If GDM
does not, the Pier asks GDM for a login screen itself (once, until somebody
signs in), and logs an error if none comes; after three replacements in a
row that bring none back it stops and says so. It never does so while a
session is in front, after somebody switched to another terminal, for a
login screen that is not GDM's, or where another product runs the
workstation's sign-in. A Pier stopped during that replacement (a restart,
reinstall or crash) puts the console back as it stops, and the next start
finishes the replacement from `/run/arcen/login-screen-replacement.json`.

**Domain accounts (SSSD with Active Directory Group Policy).** On a host
joined to Active Directory through SSSD with GPO access control
(`access_provider = ad`, `ad_gpo_access_control` `enforcing` (the default)
or `permissive`), SSSD decides each PAM service's logon right by name and
denies a service it does not know (`ad_gpo_default_right`, default `deny`).
The remote-first sign-in is the same interactive logon as a sign-in at the
desk, so the installer writes `/etc/sssd/conf.d/90-arcen-interactive-logon.conf`
(root, `0600`, first line `# arcen-interactive-logon v1`) adding
`gdm-ovirtcred` to `ad_gpo_map_interactive` in each such domain, keeping the
domain's own list (`+site-login` stays `+site-login, +gdm-ovirtcred`), then
checks it with `sssctl config-check` and restarts SSSD. Group Policy then
weighs the sign-in by "Allow log on locally" and "Deny log on locally",
exactly as at the desk, and by nothing broader. A domain whose
administrator removed the service (`-gdm-ovirtcred`) keeps that choice. The
uninstaller removes the file. The Pier's own service (`platform.auth.pam_service`,
`login` by default) is in SSSD's default interactive set already.

A sign-in the account check refuses (Group Policy's logon right through
SSSD, `pam_access`, an IdM HBAC rule) reads on the Deck like any failed
sign-in ("wrong user name or password, or this account may not sign in at
this workstation"): the Deck is never told that a password was right. The
Pier log records it as `console_account_denied` with the PAM error and what
the modules said. A domain account whose password and account check passed
but whose remote-first sign-in the domain's map refuses (the administrator
removed `gdm-ovirtcred`, or put it in `ad_gpo_map_deny`) is shown
`console_account_denied`; on a host whose SSSD would not weigh
`gdm-ovirtcred` as an interactive logon at all (installed before the host
joined the domain: rerun the installer) it is refused
`console_sign_in_unavailable` at once instead of timing out. The snippet
holds a copy of each domain's `ad_gpo_map_interactive` list (SSSD keeps one
value per option): after changing that list in `sssd.conf`, rerun the
installer; the Pier warns at start while the snippet is stale. A service an
administrator mapped to another right (`ad_gpo_map_permit`, `…_deny`) is
left to that map.

**Hosts without a display manager.** When `display-manager.service` is not
configured (GDM disabled or not installed), a Deck sign-in while nobody is
signed in starts the account's own login session, as a display manager
would, and joins it ([ADR 0025 §10](../adr/0025-arcen-joins-the-users-session.md#10-hosts-without-a-display-manager-a-real-login-session)):

- systemd runs `arcen-pier login-session` as `arcen-login-<uid>.service`;
  it opens a PAM session with `arcen-login`, on `seat0` at the first free
  virtual terminal from 7, starts the X server there from
  `/etc/arcen/xorg.conf`, and runs the account's X session
  (`/usr/share/xsessions/gnome-xorg.desktop`, through
  `/etc/X11/xinit/Xsession`): `gnome-session`, its settings daemons,
  autostart, desktop icons, "Log Out".
- The session belongs to logind, not to the connection or the Pier: a
  disconnect leaves it private (below), a Pier restart or upgrade leaves
  it running, and the next sign-in of that account joins it. Only the
  user's logout, an administrator (`loginctl terminate-session <id>`) or a
  shutdown ends it. The exception is a session that has just started and
  cannot be made private: the Pier ends it before anyone sees it.
- One account at a time: while it exists another account is refused
  `console_other_user`. To free the workstation, the user logs out, or
  `loginctl terminate-user <name>`.
- After a disconnect the session stays private, not locked: GNOME Shell
  has no lock screen without GDM. Its monitors stay blank and the desk's
  keyboard and mouse stay disabled in its X server until the owner signs in
  through Arcen again or logs out. The Pier logs "the login session stays
  private". Nobody can use the session at the desk. The login keyring is
  unlocked with the sign-in's password, and the session's monitor is
  created at the size of the first Deck display that signs in.

The installer writes `/etc/pam.d/arcen-login` from the host's own
`/etc/pam.d/login` (first line `# arcen-login v1`; `auth pam_deny`, the host's
`account` and `session` lines) and removes it on uninstall; a file that is
not Arcen's is kept and the sign-in is refused `console_sign_in_unavailable`.
Its log: `journalctl -u 'arcen-login-*'` and the Pier log.

**Keeping a private desktop per sign-in.** `platform.session.mode` set to
`dedicated` is an explicit opt-in, never a default: a dedicated Xorg on VT 1
per sign-in whose heads are created to the Deck's displays (`match_layout`
multi-monitor), ended with its connection after the reconnect window. It is
kept only for that Deck-shaped layout; on a host with a display manager it
starts a desktop GDM cannot resume, and it refuses while any account's
console session (or another product's, or Arcen's own login session) holds
the display.

#### Switching between Arcen and another remote-desktop product

Arcen and another remote-desktop product can be installed on one Linux
workstation; one of them serves the console at a time.

| Situation | What Arcen does |
| --- | --- |
| The product runs, and the account's desktop in it exists, nobody connected through the product | joins that desktop as a guest; the desktop takes the Deck's monitors (see [Joining the user's session](#joining-the-users-session-console-mode)) |
| The product's client is connected | refuses `console_in_use_other_product` |
| The product's client connects while a Deck is attached to that desktop | ends the Deck's attachment with `console_in_use_other_product`; the session is locked as on every disconnect |
| The product is the host's display manager (`display-manager.service` points at its unit) and is stopped; GDM is not running | starts the account's real login session (a host without a display manager); a reconnect joins the same session |
| The product starts again while a Deck is attached to Arcen's session | ends the attachment with `console_other_product_started`; Arcen's session is not ended by Arcen |
| The product is the running display manager and keeps GDM's login screen off the console; nobody is signed in | starts the account's real login session when the seat, the GPU and GDM are free for it and the product's client is not connected (see [Joining the user's session](#joining-the-users-session-console-mode)); otherwise refuses `console_sign_in_other_product`, naming the product as its system service describes itself (else by its unit) |
| The same, and the joined desktop does not lock when the Deck leaves | keeps the desk private (monitors blank, its input disabled) and retries the lock; it never asks GDM for a login screen there |

**The workstation's own monitors beside Arcen's login session.** Arcen
follows one rule here: it sets things back after a connection and takes
precedence while it owns one. Before the login session's X server takes
the GPU, `login-session` reads which monitors are plugged into the
workstation (a short X server on the session's terminal with no output
forced) and records them in `/run/arcen/desk-before-<session>.json`: each
monitor's head, mode, place, rotation and the primary. Those heads join the
session's X server with the monitors' own EDIDs, switched off. While a Deck is
attached, its layout uses only the Deck's heads, and desk privacy
(`privacy.desk`) applies as on any console. When the Deck leaves and the
session is locked, the desk's monitors are switched back on as recorded and
the Deck's heads are switched off, so the lock screen is shown and can be
unlocked at the desk. The Pier logs "the desk's monitors are set back". The
next Deck takes precedence again, and when it leaves the desk gets back what
it showed as that Deck attached. A monitor plugged in after the session
started is not known to it. When a Deck needs every head the GPU has, it
takes the head of a desk monitor, and that monitor is not set back. On a
host without a display manager the session stays private when the Deck
leaves, so its monitors stay dark (above).

GNOME runs one graphical session per account: two desktops of the same
account (Arcen's login session and the product's) share the account's
systemd user manager and its GNOME services. When measured, the account's
Arcen login session ended when the product's desktop of the same account
ended. Treat the account's desktop as belonging to one product at a time.

With and without the other product, a Deck user sees the same things: the
first sign-in starts their desktop, a later sign-in from any Deck joins it,
it locks when the Deck leaves, it unlocks at the desk with the password,
it takes the Deck's displays, and with nobody connected to it another
account can sign it out from the Deck. Three things differ beside the product.
Arcen starts the desktop itself (PAM service `arcen-login`) because no GDM
login screen is there. The first sign-in is refused
(`console_sign_in_other_product`) while the product's client is
connected, its X server runs or any graphical session exists. A desktop
the product started is refused (`console_in_use_other_product`) while the
product's client is connected to it.

To move a workstation from the other product to Arcen:

1. Ask the user to save their work and sign out of the product's desktop.
2. Stop the product's service. If it is the display manager and starts GDM
   itself, either leave GDM stopped (Arcen then starts the account's real
   login session at the next Deck sign-in) or enable GDM as the display
   manager (`systemctl enable --force gdm`, then start it while nobody is
   signed in) so Arcen signs in through GDM's login screen.
3. On a host without monitors, install with `--console-outputs` and the
   GPU's real head names before GDM's X server starts.

To move back, sign out of the Arcen desktop from a Deck (or end it with
`loginctl terminate-session`), then start the product. Restart the Arcen
Pier only while no Arcen session is attached.

#### Which desktop a sign-in from a Deck starts

GDM starts the desktop an account's settings name (AccountsService
`Session`). An account that never chose one carries its distribution's
template value — `gnome` (standard GNOME) on Enterprise Linux — so a sign-in
from a Deck while nobody is at the desk starts standard GNOME, which can
look like a blank desktop to users who know GNOME Classic (no desktop icons,
no Applications menu). Set the desktop such accounts get:

```json
"platform": { "session": { "default_desktop": "gnome-classic" } }
```

The value is the name of an entry in `/usr/share/xsessions` without
`.desktop` (`gnome`, `gnome-xorg`, `gnome-classic`, `gnome-classic-xorg`
on Rocky 9). Before the login screen takes a remote-first sign-in, the Pier
records it in the account's settings through AccountsService's own D-Bus
interface (`SetXSession` and `SetSession`), as choosing it from the login
screen's gear menu would. It does so only when the account has no choice of
its own: no AccountsService record, no session in it, or the value of the
distribution's template (`/etc/accountsservice/user-templates` or
`/usr/share/accountsservice/user-templates`, `standard` and
`administrator`). Arcen remembers what it applied in
`/var/lib/arcen/default-desktop/<uid>` (root only), so an account that later
chooses another desktop at the login screen, even the template's, keeps its
choice; an account still on the value Arcen applied gets a changed setting.
Joining an existing session never changes anything. On a host without a
display manager, Arcen's own login session starts the account's choice,
else this setting, else `platform.session.desktop`.

On a workstation where another remote-desktop product is installed, a
sign-in from Arcen should start the same desktop that product starts. Name
that product's agent configuration file, and leave `default_desktop` unset:

```json
"platform": { "session": { "default_desktop_from": "/etc/<agent>/<agent>.conf" } }
```

Arcen ships no other product's name or file locations, so the path comes
from you. At each sign-in the Pier reads the file and takes the desktop that
agent starts: the entry its `desktop_session` setting names (the key alone
or after a prefix, such as `agent.desktop_session`; `gnome-classic`,
`gnome-classic.desktop` or the full path in `/usr/share/xsessions`), or,
when that setting is empty or absent, the default such an agent documents:
`kde-plasma` if installed, otherwise the first entry in `/usr/share/xsessions`
by file name. On Rocky 9 with GNOME Classic installed, that is
`gnome-classic-xorg`, GNOME Classic on X11. The desktop is used only when it
is an installed entry, and is applied exactly as `default_desktop` would be:
only to accounts with no choice of their own. If the file does not exist,
or names a desktop that is not installed, nothing changes. Setting
`default_desktop` always wins. The Pier logs the desktop it found at start.

Every joined session's Pier log line `joined the user's console session`
names the desktop it runs (`desktop=gnome-classic`, from logind or the
session's own environment) and what the setting did for a sign-in that
started it (`default_desktop=` `default_applied`, `other_product_default`
when the desktop came from `default_desktop_from`, `account_choice`,
`already_default`, `default_desktop_not_installed`, `no_default_desktop`, or
`default_not_applied` when AccountsService refused or did not answer within
5 seconds; `not_applicable` for a session that already existed). The
launcher's `default desktop for this sign-in` line names the default desktop
(`default_desktop=gnome-classic-xorg`) and where it came from
(`default_source=setting`, `other_product` or `none`) and what the agent's
setting says (`other_product_desktop_session=`, empty when unset, or
`not_configured`, `not_installed`, `not_read`). A name that is not installed is logged once at start.
Uninstalling removes the records; a user's AccountsService setting stays, as
the user's own setting.

#### Matching the site's X display number

When Arcen starts the account's login session itself (a host without a
display manager, or beside a product that keeps GDM's login screen off),
its X server takes the lowest free display number, usually `:1`. Another
remote-access product may run its sessions on a fixed number instead, such
as `:100`, and site scripts and application launchers written for it may
pin `DISPLAY` to that number (`DISPLAY=:100` in an environment file read at
start). In an Arcen session on `:1`, such an application finds no X server
and fails at start (for a Qt application, "no Qt platform plugin could be
initialized"). Arcen's login sessions can take the same number. The
installer usually finds it and records it for you (below); to choose it
yourself, set it in `/etc/arcen/pier.json`, which comes first:

```json
"platform": { "session": { "login_display": ":100" } }
```

The value is `:N`, with N from 1 to 9999. A new login session takes it when
nothing holds it: no X server listening on it, no `/tmp/.X11-unix/XN`
socket and no `/tmp/.XN-lock` file, and it is not the Pier's own
`platform.session.display`. Otherwise the session takes the lowest free
number, as without the setting, and the Pier logs an error at every log
level naming the reason (`display_choice=preferred_display_in_use` or
`preferred_display_reserved`, `login_display=:100`, `x_display=:1`). The
Pier's `joined the user's console session` line (Info level) names the
display every session runs on (`display=:100`). Unset, nothing changes. Joining a session that already exists never changes
its display, and a sign-in through GDM's login screen takes the number GDM
chooses. If the other product starts its own X server on the same number
while Arcen's session holds it, that product finds the number taken; sign
out of the Arcen session before starting a session in that product, as in
[Switching between Arcen and another remote-desktop product](#switching-between-arcen-and-another-remote-desktop-product).

The installer looks for such a number before it starts the Pier, read-only
and without running anything: X server logs (`/var/log/Xorg.N.log`, and
`~/.local/share/xorg/Xorg.N.log` in home directories), X sockets and lock
files, display-manager settings (LightDM's `minimum-display-number` and
`xserver-command`; GDM's XDMCP is reported), service units and running
processes that start an X server on a fixed `:N`, and files that pin
`DISPLAY`: `/etc/environment`, `/etc/security/pam_env.conf`, the shell
start-up files, `/etc/profile.d`, `/etc/X11/xinit`, and configuration
directories under `/opt` (a `cfg`, `conf`, `config`, `etc` or `env`
directory up to four levels deep, such as `/opt/<vendor>/cfg/env.cfg`).
It never follows a symbolic link, reads at most 256 KiB of any file and
stops after 20 seconds. Numbers below `:10` are ordinary console and
session displays and are not taken as a convention, nor is the Pier's own
display, nor `:97`, which the Pier's NVIDIA head discovery holds for a few
seconds when it starts. It prints what it found, appends it to
`/var/log/arcen/install.log`, and:

- when every finding names the same number and at least one lasting
  finding names it (a log, a display-manager setting, a unit or a pinned
  `DISPLAY`; a socket, lock or running server alone is not enough), on an
  X11 host, and nothing names a login display yet, it records that number
  in its own file, `/var/lib/arcen/login-display`
  (`login_display=:100`). It never writes the number into
  `/etc/arcen/pier.json`;
- when findings name different numbers, it records nothing and prints a
  warning naming each file; choose the number the site's scripts expect
  and set `login_display` yourself;
- it never changes a value you set in `pier.json`, and an upgrade keeps the
  number it recorded. `install-arcen-pier --check` shows the same findings
  without writing anything, and the login display the Pier uses now and
  where it comes from.

The Pier uses `platform.session.login_display` from `pier.json` first; when
that is absent or `null`, it uses the installer's record. Its start-up log
(`effective operator settings`, `login_display=` and
`login_display_source=configured`, `installer`, `declined` or `unset`) and
`arcen-pier validate-config` (`effective login display:`) name the value
and its source. A record it cannot read is ignored with a warning; it never
stops the Pier.

To stop using the number the installer found (for example because the
other product needs it free), run the installer with
`--no-login-display-convention`. The record then says `declined`, and every
later install, upgrade, `--uninstall` and reinstall keeps it; `--purge`
forgets it. `--login-display-convention` takes it back. A value in
`pier.json` comes first either way. `--force` replaces the configuration
with the packaged one and forgets the record, so the installer decides
again.

`--uninstall` removes a number the installer recorded and keeps a decline,
as it keeps `pier.json`. A running Pier reads both when it starts.

The 0.23.1 preview installer wrote the number into `pier.json` itself and
recorded that in `/var/lib/arcen/installer-set-login-display`. The next
install or `--uninstall` moves a value it set out of `pier.json` (the
member is removed) into `/var/lib/arcen/login-display`; a value you
changed since stays yours; and a value you took out after it set one
(`null`, or no member: the preview's opt-out) becomes a decline. It then
removes the preview's record. While `pier.json` does not parse, the
installer reads and changes nothing about the login display, says so, and
keeps the preview's record for the next install or `--uninstall`. A `"login_display": null` you wrote into
`pier.json` stays there, and means no value.

**Before rolling back to 0.23.0**, remove `login_display` (even `null`) and
`default_desktop_from` from `platform.session` in `/etc/arcen/pier.json` if
you set them yourself: a 0.23.0 Pier refuses any key it does not know and
does not start. Installers from 0.23.1 never write either key there; a
`pier.json` that the 0.23.1 preview installed fresh holds both as `null`,
so remove them on such a host too. The installer's record is never read by
0.23.0 and can stay.

#### Which desktop a Linux Pier serves

The Pier chooses at start from what the host has, never from the
distribution's name (`capture.provider`, default `auto`):

| Host | Desktop served |
| --- | --- |
| An Xorg server is installed | the user's own console session (`platform.session.mode` `console`, above), or with `dedicated` a dedicated X11 desktop; an existing installation never moves to Wayland |
| No Xorg server; a GNOME Shell or Mutter with `--headless` and `--virtual-monitor`, systemd-logind, `dbus-daemon`, PipeWire and WirePlumber, a GPU driver with DRM (a `/dev/dri/renderD*` node), and a valid Wayland qualification record | a headless Wayland desktop (Pier built with `wayland-provider`) |
| No Xorg server and no DRM render node | none: the Pier refuses to start and says to install an Xorg server or a GPU driver with DRM/KMS (for NVIDIA, `nvidia-drm` with `modeset=1`). Arcen never changes driver configuration. |
| No Xorg server, Wayland not proven | none: the Pier refuses to start naming what is missing and, for the record, the command below |

`capture.provider` set to `xorg` or `wayland` overrides the choice; an
override the host cannot honour stops the Pier with the reason rather than
serving the other desktop.

**One X11 desktop per host (`dedicated` mode).** A dedicated X11 desktop is a logind session on
`seat0` at VT 1, and logind keeps one such session per host. While one X11
desktop is alive — from this Pier, from a second Pier on another port, or a
desktop that is still closing — a sign-in that needs a new one is refused:
the Deck shows *"Another remote desktop is active on this host (one X11
desktop per host). Sign out of it first."* and the Pier logs
`another remote desktop holds this host's X11 seat` (reason class
`seat_occupied`; with the helpers' log profile raised, the launcher also
names the occupying logind session). Sign
out of that desktop, or wait for its idle timeout, and connect again.
Reattaching to a desktop this Pier already holds is not a new sign-in and is
not affected. Headless Wayland desktops are seatless and do not take this
position.

#### What the Linux installer chooses, and why

`install-arcen-pier` applies the same rules before it writes anything
(`arcen_session::install_provider`), prints what it found, and appends the
same lines, the decision and the qualification output to
`/var/log/arcen/install.log` (mode 0640; only when `/var/log/arcen` exists,
so a refused first install leaves no log):

```text
Desktop provider detection:
  Xorg server:      not installed
  Compositor:       gnome-shell 49.4 (headless, virtual monitors)
  Session services: systemd-logind yes, dbus-daemon yes
  PipeWire:         1.4.11, WirePlumber yes, PulseAudio server /usr/bin/pipewire-pulse
  DRM render node:  /dev/dri/renderD128 (GPU 0000:00:10.0, NVIDIA 0x10de), open to session users
  NVIDIA driver:    580.105.08, nvidia_drm loaded, modeset Y
  Kernel:           6.12.0-211.66.1.el10_2.x86_64 (DRM fb_create takes format info)
  capture.provider: auto (default)
  SELinux:          enforcing; Arcen policy module not loaded
  Pier runtime:     starts on this host; X11 and Wayland providers built in
  Decision:         Wayland: no Xorg server, and the headless GNOME stack and a DRM render node are present; the service starts once `arcen-pier wayland qualify --write` passes
```

| Host | The installer |
| --- | --- |
| An Xorg server is installed (`capture.provider` `auto` or `xorg`) | installs the X11 path exactly as before: `/etc/arcen/xorg.conf` and its `BusID`, enable and start. Nothing Wayland is run. An existing install is never moved. |
| No Xorg server; GNOME Shell or Mutter with `--headless` and `--virtual-monitor`, systemd-logind, `/usr/bin/dbus-daemon`, PipeWire, WirePlumber, and a `/dev/dri/renderD*` node every user can open | installs, then runs `/opt/arcen/bin/arcen-pier wayland qualify --write` (it measures Speed at the previous record's display sizes, those Decks asked for, and 1920x1080, 2560x1600 and 3840x2160 at 60 Hz; `--qualify-output WIDTHxHEIGHT@HZ` adds one, rarely needed; every command the installer prints for a later qualification carries those sizes as `--output`). It enables and starts the service only when that passes. The BusID step is skipped; run the installer again if you later install an Xorg server. |
| The same, but the qualification fails | leaves the Pier installed and **not started**, prints the failing steps (`FAIL …`, `Wayland on this host: refused: …`) and the commands to run once they are fixed, and exits non-zero. Starting it would only make the service refuse to start ten times and give up. |
| No Xorg server, and render nodes exist but only a group can open them (for example mode 0660, group `render`) | stops before writing anything and says why: a headless Wayland session has no seat, so logind grants it no device access, and the Pier accepts a render node only when every session user can open it. Make the nodes readable and writable by every user (the systemd default; for example a udev rule `SUBSYSTEM=="drm", KERNEL=="renderD*", MODE="0666"`), or install an Xorg server. No driver advice: the driver is fine. |
| No Xorg server and no DRM render node | stops before writing anything and names the driver to install. For NVIDIA loaded without `nvidia-drm`: install the driver with `nvidia-drm` and set `options nvidia-drm modeset=1`; when the driver predates 580.82.07 and the kernel's DRM `fb_create` takes a format-info argument (read from the kernel headers when installed, otherwise Linux 6.17 or later), it names 580.82.07 or newer, because older `nvidia-drm` does not build there. |
| No Xorg server and part of the GNOME stack missing | stops before writing anything and lists each missing part. |
| `capture.provider` `xorg` without Xorg, or `wayland` without the stack | stops and says so; an existing operator override is kept on upgrade and decides, as it does at Pier start. |

The one package the installer may install is `kernel-modules-internal` for
the running kernel, which carries the `vhci-hcd` USB/IP controller Native
tablet and device forwarding need. It does so only when USB passthrough is
enabled explicitly (`--usb-passthrough`, or `usb.passthrough` already
`"enabled"`; passthrough on by default installs nothing), the host is in the
Rocky Linux/RHEL family, and the running kernel has no `vhci-hcd` module; it
installs the signed package with `dnf` and GPG checking on, and
`--no-native-tablet-modules` skips it. `--no-usb-passthrough` removes the
package again if the installer installed it.
Apart from that, the installer installs no packages and never changes
driver, kernel, Secure Boot, display-manager (except with `--disable-gdm`,
below), device-permission or group configuration, or the SELinux mode. Where SELinux is enabled it loads Arcen's
own one-rule policy module before the qualification runs (see
[Linux Pier under SELinux](../security/linux-selinux.md)) and unloads it on
uninstall; the summary reports the SELinux mode and whether that module is
loaded. Required commands are checked per desktop before anything is
written: `openssl` and `systemctl` always, `semodule` where SELinux is
enabled, and `useradd`, `userdel`, `chpasswd`, `loginctl`
and `systemd-run` for the Wayland qualification; `pactl` (and on Wayland a PulseAudio server, normally
`pipewire-pulse`) is reported if missing, since sessions then have no audio.

The embedded Pier is also test-run from memory (`arcen-pier --version`)
before anything is written. The Pier is one binary for both desktops and
links the PipeWire client library, so **`libpipewire-0.3.so.0` is a runtime
dependency on every Linux host, X11 included**, as are `libpulse` and
`libpam`; a host without one is refused with the library's name. The C
library is checked the same way: a Pier built against a newer glibc than
the host has is refused naming the missing `GLIBC_` version, so build
release artefacts on the oldest supported host (0.16.1 was built on Rocky
Linux 9, glibc 2.34).

**Upgrades.** An X11 host is upgraded exactly as before. On a Wayland host
the record belongs to the previous build, so the installer qualifies again
before starting the new Pier. Qualification cannot run beside a running
Pier: with the service running, the installer leaves it running and prints
the three commands (stop, qualify, start), or does them itself with
`--restart`. Until then a restart or reboot leaves the service refusing to
start. `--no-service` skips the qualification too.

`install-arcen-pier --check` prints the detection and the decision and exits
(status 1 when the installer would stop). It writes nothing, starts nothing,
and does not need root.

#### Qualifying a host for headless Wayland

On a host without Xorg the Wayland facts that only a real session can prove
come from a qualification record. The installer runs this command for you
(see above); run it yourself after changing the host's stack, or after a
failed qualification is fixed. As root, with the service stopped:

```sh
systemctl stop arcen-pier
/opt/arcen/bin/arcen-pier wayland qualify --write
systemctl start arcen-pier
```

The command runs a short real session as a temporary local account
(`arcen-wlq`, created and removed by the command, no login shell, a random
password that never leaves the host) through PAM and the session launcher;
proves that a frame is captured and encoded and that session input is
accepted; measures the compositor's frame rate for Speed; checks the
session's PulseAudio monitor; tears the session down; writes
`/var/lib/arcen/wayland-qualification.json` (root, 0644); and prints what is
supported and what the Pier will select. Speed is measured, with HEVC and
H.264, at the ladder 1920x1080, 2560x1600 and 3840x2160 at 60 Hz, at up to
four sizes Decks recently asked Speed for that were not yet covered (the
Pier keeps them in `/var/lib/arcen/wayland-qualification-speed-requests.json`),
and at the previous record's sizes that held Speed and are not covered by a
larger one (ten sizes at most; the rest wait for the next run), each at its
own refresh first. A smaller display than a qualified one (no wider, no
taller) is admitted on that measurement, labelled `inferred`, unless this
host measured that size, a size inside it, or one between it and the larger
one failing. `--output WIDTHxHEIGHT@HZ` adds a size (repeatable),
`--replace-outputs` forgets the previous and requested ones,
`--codec` narrows the codecs. Nothing needs repeating after an upgrade. `--user NAME --password-file FILE` runs as a named local
test account instead (never a directory/AD account, never one that is
logged in). Run it from a root shell; it moves itself out of that login
session, as `pam_systemd` requires. Exit status 0 means Wayland is
servable with the record.

The record names exactly the stack it proved. After a Pier upgrade or
rebuild, a GNOME/Mutter or PipeWire update, or a GPU driver update
(including loading or unloading `nvidia-drm` or changing its `modeset`), the
Pier service re-qualifies the host itself when it next starts, before it
listens (a few minutes; each step is in the log as "automatic Wayland
re-qualification"), and refuses to start, naming the failing steps, only if
that fails. A failed automatic attempt is not repeated for six hours on the
same stack; fix the cause and run the command by hand. An attempt that was
interrupted is not a failure: `systemctl stop` (or a shutdown) during it
removes its desktop and temporary account and records nothing, and after a
crash or `kill -9` the next start cleans up and tries again (three such
attempts in a row on one stack count as a failure). `systemctl reload` and
logrotate's reload during it only reopen the log. Set
`capture.wayland_auto_requalify` to `false` to make start-up refuse instead
(the old behaviour). A record that is missing, not root-only or malformed is
never re-qualified automatically.

What a qualified Wayland host serves today: **Auto** (eight-bit SDR, the
compositor's cursor drawn into the video) at the Deck display's refresh where
the qualification measured this output size and refresh holding it (the same
measurement Speed uses), otherwise at 30 fps with
`copy_path_not_rate_qualified`; **Speed** at a Deck display size
the qualification measured holding 60 fps (57 fps or more), or no wider and
no taller than one it did (reported as `inferred`), otherwise a Speed request
is visibly served as Auto and its size is measured by the next qualification
(on Rocky 10.2 / GNOME 49 with the GPU import route every ladder size held
60 fps at 60 Hz with HEVC and H.264);
**Grading and HDR** requests are served as Auto, visibly. Audio, the Deck
microphone and session input work as on Xorg. A Windowed Deck's resize is
followed inside the session where the compositor provides virtual monitors
(GNOME 49 / Mutter `RecordVirtual`); on older GNOME the output keeps its
size. Clipboard sharing works both ways (text and PNG) under the same
`clipboard.*` policy as on Xorg. Multi-monitor and pen/tablet input are not
available in a Wayland session. On SELinux-enforcing hosts (EL10 included)
the packaged service starts the user's session in the context `pam_selinux`
assigns through the installer's `arcen` policy module (see
[SELinux](#selinux) above and
[Linux Pier under SELinux](../security/linux-selinux.md)).

X11 applications need the shared `/tmp/.X11-unix` to be `root:root 1777`.
systemd creates it so only at boot and its daily `/tmp` clean removes it once
no desktop has used it for ten days; the first desktop afterwards would
recreate it as its own user and lock every other user's GNOME Shell out of
X11. The installer therefore adds `/etc/tmpfiles.d/arcen-pier.conf`, which
keeps `/tmp/.X11-unix` and `/tmp/.ICE-unix` out of that clean, and the Pier
checks the directory at start and before every desktop with X11
applications: a missing one it recreates from the system's own tmpfiles
entry; one owned by a user, not sticky or not world-writable it leaves
alone, logs as an error at start (`x11_unix_dir_foreign_owner`,
`x11_unix_dir_not_shared`, `x11_unix_dir_not_a_directory`; `ice_unix_dir_*`
for `/tmp/.ICE-unix`, reported only) and serves that desktop without X11
applications rather than letting GNOME Shell abort. A qualification that
finds `/tmp/.X11-unix` unsafe does not try X11 and records the fault as a
host precondition, not a failed proof; start-up re-checks it and reports
either the fault or, once it is fixed, `x11_precondition_cleared`. To fix
it, as root:

```sh
arcen-pier repair-x11-unix-dir --check        # report only, any user
arcen-pier repair-x11-unix-dir                # root: systemd-tmpfiles --boot --create --prefix=… for both
arcen-pier repair-x11-unix-dir --requalify    # the same, then restart arcen-pier to re-prove X11 now
```

The repair sets owner, mode and SELinux label through the distribution's own
tmpfiles entry and never removes an entry inside; it lists sockets other
users left there for you to remove once none of their X servers runs.

Once the directory is sound, the Pier re-proves X11 applications itself:
when start-up finds `x11_precondition_cleared`, it runs a short automatic
re-qualification (one display, one codec; logged step by step, `systemctl
reload` safe, about 30 s on a GNOME 49 host) before it serves, and
writes only its X11 proof into the record: speeds, Grading/HDR,
multi-monitor, cursor and native-seat facts from your last qualification are
kept, and a precondition that failed again leaves the record as it was. It
then serves X11 applications if Xwayland is proven. Wayland desktops are
served whatever it finds; it never refuses start. It runs once per boot on one stack (a failed attempt also not
again for six hours; an interrupted one is retried, three times at most),
logs `x11_requalify_outcome` (`x11_apps_proven`, `x11_apps_failed`,
`precondition_returned` when the directory went bad again during the run,
`not_recorded`) and records it in `<record stem>-x11-requalify.json` and in
the new record's `automatic_requalification`. A repair re-arms it.
`--requalify` is off by default because restarting the service ends every
running desktop; without it the re-proof waits for the next start (restart
the service when no desktop is in use, or let the next reboot do it).
`capture.wayland_auto_requalify = false` turns it off. See
[error codes](error-codes.md#x11-applications-in-wayland-sessions).


#### Upgrading the GNOME session on EL10

Enterprise Linux 10 ships GNOME 49: Mutter 49.4 on Rocky Linux 10.2, and
CentOS Stream 10 carries the same major. Some Wayland capabilities need a
newer compositor:

- HDR screen sharing arrived in Mutter 50 (GNOME/mutter!4928).
- GNOME 51 reworked screen-cast painting and buffer copies.

No EL10 repository carries GNOME 50 or later, and EPEL may not replace RHEL
packages. Do not install Fedora or COPR GNOME packages into `/usr`: that
replaces glib, gjs, libinput and PipeWire for the whole system and breaks
distribution updates.

Instead, Arcen runs its sessions from a **side-by-side GNOME** that only Arcen
uses. The Pier starts the session compositor itself, so it can start it from
any prefix:

| Key | Default | Meaning |
| --- | --- | --- |
| `capture.wayland_compositor_prefix` | unset (`/usr`) | The prefix holding `bin/gnome-shell` (or `bin/mutter`). It must be absolute and normalised, with no `:` or whitespace. Every directory from `/` to the prefix (along the configured path and its real path) and everything inside the prefix must be owned by root and not writable by its group or by everyone. Links must resolve, and their targets outside the prefix pass the same rule. Otherwise the Pier refuses to start, and the installer stops and runs nothing from the prefix. Probes of the prefix's binaries run as `nobody`. |

System GNOME, GDM, the console and every other program keep `/usr`. Inside an
Arcen session:

- The prefix's `share` comes first in `XDG_DATA_DIRS`, for its schemas, D-Bus
  services and data.
- Its libraries are found through the binaries' own RPATH, so applications
  started in the session keep the system's libraries.

**1. Build the prefix in a container that matches the host.** No development
package is installed on the host. The recipe is in
`packaging/linux/tools/gnome-prefix/`. It pins versions, applies two
GNOME/mutter merge requests and Arcen's fix for GNOME/mutter#5077 (squared
tablet pressure) as patches, and records them in `PROVENANCE.md` inside the
prefix.

```sh
cd packaging/linux/tools/gnome-prefix
podman build -t localhost/arcen-gnome-build:el10 -f Containerfile .
mkdir -p /opt/arcen-build/gnome-src /opt/arcen-gnome/51
cp build-prefix.sh patch-headless-seat-51.py patch-pressure-curve-51.py /opt/arcen-build/gnome-src/
podman run --rm -v /opt/arcen-build/gnome-src:/src:Z \
  -v /opt/arcen-gnome/51:/opt/arcen-gnome/51:Z \
  localhost/arcen-gnome-build:el10 bash /src/build-prefix.sh
```

The build puts these into the prefix:

- glib and gobject-introspection;
- wayland and wayland-protocols;
- libinput and libei;
- PipeWire's client libraries;
- gsettings-desktop-schemas and glycin;
- SpiderMonkey 140 and gjs;
- Mutter and GNOME Shell.

On a 24-vCPU host with 16 build jobs this took about 25 minutes, most of it
glycin's Rust crates.

**2. Finish it on the host, label it like `/usr`, and check that it runs:**

```sh
bash packaging/linux/tools/gnome-prefix/finish-prefix.sh /opt/arcen-gnome/51
semanage fcontext -a -e /usr /opt/arcen-gnome/51
restorecon -RF /opt/arcen-gnome/51
ldd /opt/arcen-gnome/51/bin/gnome-shell | grep 'not found'   # must print nothing
/opt/arcen-gnome/51/bin/gnome-shell --version
bash packaging/linux/tools/gnome-prefix/write-pressure-marker.sh /opt/arcen-gnome/51
```

`write-pressure-marker.sh` records that the prefix's Mutter applies the tablet
pressure curve once, with its library's SHA-256. While that digest matches,
the Pier's Tablet support stops compensating for Mutter's squared pressure;
if the library is replaced, it compensates again by itself.

`finish-prefix.sh` links in the system's typelibs and GIO modules (dconf,
gvfs) that the prefix does not build, so the newer GLib in the prefix finds
them. Re-run it after a system update that adds typelibs or GIO modules.

If `ldd` names a missing library, install the *runtime* package (never
`-devel`). Note its `dnf history` id for the rollback.

**3. Point the Pier at the prefix and restart.** The prefix and its version are
part of the qualification record's identity. The record is now stale, so the
Pier re-qualifies the host before it listens (see automatic re-qualification
above):

```json
"capture": { "wayland_compositor_prefix": "/opt/arcen-gnome/51" }
```

```sh
systemctl restart arcen-pier
journalctl -u arcen-pier | grep -E 're-qualification|compositor prefix'
```

**Roll back** in the reverse order:

1. Remove the key and restart. The Pier re-qualifies on the system GNOME at
   its next start.
2. Remove the prefix with the commands below.

```sh
systemctl restart arcen-pier
semanage fcontext -d -e /usr /opt/arcen-gnome/51
rm -rf /opt/arcen-gnome/51
dnf history undo <id>        # only if step 2 installed a runtime package
podman rmi localhost/arcen-gnome-build:el10
```

What each compositor release adds to a Wayland session. The host's own
qualification proves each capability before a Deck is offered it.

| Compositor | Adds |
| --- | --- |
| GNOME 49 (EL10's own) | Auto and Speed, the GPU import route, remote monitors (Windowed resize, multi-monitor), clipboard, audio |
| GNOME 50 | HDR and wide (10-bit) screen sharing (mutter!4928), so Grading and HDR become qualifiable; fewer screen-cast buffers and damage-limited redraws |
| GNOME 51 | Screen-cast painting without redundant stage paints and with fewer copies (mutter!5046) |
| Prefix patches (not shipped) | 60 Hz screen-cast pacing (mutter!5358, merged after 51.1); libinput in a headless compositor (mutter!5224, open, plus the Arcen seat edit), which lets `wayland.lab_seat_pen` give the session a real pen with pressure and tilt |

GNOME Shell 51.1 from the prefix qualifies on Rocky Linux 10 as the
system's 49.4 does (GPU import, Speed at 60 fps, Xwayland applications,
audio), and also qualifies Grading and HDR, which EL10's GNOME 49 cannot
offer. Pointer motion in a forced-HDR session from the prefix is not yet verified.

The smallest prefix is `/opt/arcen-gnome/49`: the distribution's GNOME
Shell 49 with one rebuilt library (`build-patched-mutter-49.sh`, then
`make-prefix-49.sh`). It gives `wayland.lab_seat_pen` a real pen on EL10's own
GNOME without any GNOME upgrade.

`wayland.lab_seat_pen` (default `false`) is a development key. It works only
with a prefix built with the headless-input patch. Each Wayland desktop gets
its own virtual tablet on its own udev seat (`seat-arcen-pen-<id>`), a
volatile rule for that device alone under `/run/udev/rules.d/`, and an ACL
for that desktop's user alone. When the desktop ends, the grant is revoked,
the tablet destroyed and the rule removed; the Pier sweeps stale rules at
start and exit. A desktop whose pen cannot be set up runs without one.

#### Native desktops and the pen (`wayland.session_mode`)

On stock GNOME a Wayland desktop gets a real pen (pressure, tilt, hover in
Firefox, Chrome and Xwayland applications) only when its compositor runs
natively on its own logind seat. `wayland.session_mode` chooses:

| Value | A new Wayland desktop |
| --- | --- |
| `auto` (default) | native when the host's qualification proved it and the seat can be built; otherwise headless (the Deck's pen then acts as a mouse) and the Pier logs `this Wayland desktop is headless (no real pen)` with the reason |
| `native_seat` | native, or the sign-in is refused (`native_seat_unavailable`) |
| `headless` | always headless |

**What a native desktop needs.**

- An NVIDIA GPU with `nvidia_drm modeset=1` and **no display connectors**
  (a vGPU or a data-centre GPU). A GPU with connectors may drive the
  console and is not used.
- The in-tree `vkms` kernel module, which gives Mutter the display head it
  requires.
- The GPU's card node not open by anything else: no Xorg server and no
  working display manager on it.

**One per host.** One native desktop runs at a time. While it runs, another
Wayland desktop is headless (`auto`) or refused (`native_seat`).

**What the Pier changes while a native desktop runs.** All of it is
volatile and undone when the Pier ends the desktop, when the Pier stops, and
by the sweep at Pier start. A desktop ended from outside the Pier (for
example `loginctl terminate-session`) is noticed by logind's
`SessionRemoved` and its seat taken apart at once, or as soon as a Deck
still attached to it goes; a Pier that cannot reach the system bus logs so
and leaves it to the next sign-in or a Pier restart:

- a rule `/run/udev/rules.d/72-arcen-lab-seat-pen-<id>.rules` puts the GPU's
  card node, the `vkms` card and the desktop's tablet on the desktop's seat
  (`seat-arcen-pen-<id>`);
- `/run/udev/rules.d/61-mutter.rules` overrides the distribution's rule
  that hides `vkms` from Mutter;
- `vkms` is loaded.

No ACL is granted on an input device, and native desktops add no file under
`/etc`: they rely on the polkit rule every remote seated desktop uses.

**polkit.** A native desktop's session has a seat, and polkit counts any
session with a seat as local. Without a rule, the remote user would be
allowed what only a person at the console may do: power off, reboot, network
control, mounting disks. Native desktops use the same rule and checks as X11
desktops ("polkit" under Installation); there is no second rule.

- `/etc/polkit-1/rules.d/05-arcen-remote-session.rules` covers sessions on
  Arcen desktop seats (`seat-arcen-pen-…`) as well as `REMOTE=1` and
  `TTY=arcen`; `arcen-pier polkit-rule status` checks it. A
  `49-arcen-native-seat.rules` left by a development build is removed.
- Without the rule (`polkit_rule_missing`), with polkit older than 0.106
  (`polkit_no_rules`) or with polkit tools that do not answer
  (`polkit_unverified`), the Pier does not build the seat: `auto` makes the
  desktop headless, `native_seat` refuses it.
- Before each native desktop is handed over, the Pier asks polkit about the
  session with `pkcheck`. A desktop polkit still treats as local is refused,
  and until the Pier restarts it builds no further native seat: under
  `auto` later desktops are headless, under `native_seat` they are refused
  (`native_seat_unavailable`).

**Qualification.** `arcen-pier wayland qualify` proves it on the host:

- a `native_seat` step opens one native desktop for the qualification
  account and checks that its compositor announces the desktop's tablet
  and pen with pressure and tilt, and that polkit admitted the desktop's
  session on its seat (`native_seat_polkit`, recorded as
  `polkit_effective`; required for the proof);
- the result is the record's `native_seat` section;
- a host that cannot have a native desktop records why (`gpu_has_connectors`,
  `vkms_missing`, …).

Records written before this release have no such section. Until the next
qualification, `auto` keeps desktops headless.

**GDM.** A display manager starts a login screen on every new seat. The
Pier builds each seat so that login screen fails at once, and refuses a
seat that already holds a session.

A display-manager **restart** while a native desktop runs would put a login
screen on that desktop's seat and freeze it. On a host whose GPU has no
connectors the display manager shows nothing anyway.

The installer explains this and offers:

- `--disable-gdm`: records the display manager's state in
  `/var/lib/arcen/display-manager-disabled.json`, then disables and stops
  it;
- `--restore-gdm`: puts it back as it was. It refuses while a native
  desktop's seat exists; stop the Pier first. `--uninstall` puts it back
  too, after stopping the Pier; a seat still present only defers the start
  to the next boot.

Nothing is disabled without the option.

#### USB passthrough (`usb.passthrough`)

USB passthrough brings a Deck user's own USB devices into their remote
desktop as if they were plugged into this host: their pen tablet (Native
tablet) and their other admitted HID devices (colour panels, game
controllers, 3D mice, button boxes; device forwarding, ADR 0030). The Deck's
privileged helper captures the device and forwards its USB traffic, and the
Pier presents it on the kernel's USB/IP virtual host controller `vhci-hcd`,
where the host's own driver (`wacom`, `hid-uclogic`, `usbhid`) binds it. It is
**on by default on every Pier** (since 0.24.1; before, Native tablet was off
on Linux until enabled). Which devices can be forwarded is never configured:
the shared classifier admits HID devices only, never keyboards, mice, pens,
storage, audio or cameras.

**`usb.passthrough = "disabled"` is the one switch** that turns all of it
off: an administrator of a locked-down workstation sets it, and the Pier
offers neither Native tablet nor device forwarding; every Deck shows the same
administrator's reason on each device's row, keeps its devices, and its pen
uses Tablet support.

```sh
sudo install-arcen-pier --no-usb-passthrough --restart   # disable (and remove vhci-hcd's package if the installer installed it)
sudo install-arcen-pier --usb-passthrough --restart      # enable again (and install that package)
```

A running Pier picks the change up only when it restarts: `--restart` does
that now (it ends the sessions in progress); without it, restart
`arcen-pier` in a maintenance window. On an X11 host, the first time
passthrough is used also needs one display-manager restart while nobody is
signed in at the console (`systemctl restart gdm`), or a reboot, so the X
server reads the bridge's classes.

or set the key yourself and restart the Pier:

```json
"usb": { "passthrough": "disabled" }
```

`sudo arcen-pier validate-config` prints `Native tablet: off: …` or the state
of the controller (`vhci-hcd is loaded for kernel …`, installed but not
loaded, or the exact `dnf` command that installs it), and the device
forwarding line. The choice is read at start; a reload does not change it.
Without `vhci-hcd` the Pier still starts and serves; it logs why passthrough
is unavailable and tells the Deck.

**What this is, in plain words.** A USB HID ("human interface device") is the
kind of USB device that keyboards, mice, game controllers, pen tablets and many
vendor gadgets (colour panels, 3D mice, button boxes) are. Passthrough makes a
Deck user's physical device show up on this host as if it were plugged in
here. A device that can type or point on a host is sensitive, so the Pier
does not forward whatever the Deck offers: the shared classifier admits
only the HID devices listed above and refuses keyboards and mice, and it
refuses a forwarded device again the moment it starts to present itself as
a keyboard. Only the one switch is yours to set. `usb.passthrough` is
`"enabled"` or `"disabled"`; there are no per-device allow or deny rules to
write (an old `allow`, `deny` or `max_devices` restriction in
`usb.hid_devices` only holds passthrough off, as described below).

**Before you install or upgrade, run `--check`.**

```sh
install-arcen-pier --check
```

It writes nothing, starts nothing and does not need root. It reads
`/etc/arcen/pier.json` once and shows, from that one reading, the USB
passthrough decision the install would apply, the desktop it would serve and
the login-display decision. If it prints that the installer would stop
(status 1), fix that first. Add `--force` to preview what a replacement with
the packaged defaults would do.

**Do not let another tool write `pier.json` during the install.** The
installer reads the file, decides, and writes the result back. If
configuration management (Ansible, Puppet, Salt, Chef) or another
administrator rewrites `/etc/arcen/pier.json` in that short window while the
installer runs with the deprecated `--native-tablet` flag, a `usb` setting
written in that window, for example a new
`"passthrough": "disabled"`, can be replaced. Pause such tools during the
install, or apply `usb` settings through them after it. Prefer writing
`usb.passthrough` in `pier.json` over the deprecated flag. Afterwards run
`install-arcen-pier --check` or `sudo arcen-pier validate-config` to confirm
the policy is the one you intended.

**Keeping devices off.** To stop every device from being forwarded on a
host, write the one switch and restart the Pier:

```json
{
  "usb": { "passthrough": "disabled" }
}
```

(Merge it into your existing `pier.json`; do not replace the file with it.)
`sudo install-arcen-pier --no-usb-passthrough --restart` does the same.

**Upgrading from 0.24.0 or earlier.** An upgrade never turns passthrough
on, or widens it, over a setting that may be yours. `usb.native_tablet` and
`usb.hid_devices` are deprecated but still read, so an upgraded
configuration loads: `usb.native_tablet = "disabled"` or
`usb.hid_devices.enabled = false` now turns **all** passthrough off, device
forwarding included. An `allow`, `deny` or `max_devices` restriction in
`usb.hid_devices` cannot be expressed by the one switch, so it also keeps
passthrough off, and the Pier names the restrictions it no longer applies;
write `usb.passthrough = "enabled"` to accept forwarding every device the
shared classifier admits (at most 16). Every Linux installer from 0.19.0 to
0.24.0 wrote `usb.native_tablet = "disabled"` into a new `pier.json`, and
0.24.0's `--no-native-tablet` left that file unchanged, so the installer
cannot tell whether you chose it: passthrough stays off, and the installer
says so in one line. Turn it on with `--usb-passthrough` (or
`usb.passthrough = "enabled"` and a Pier restart); `--no-usb-passthrough`
replaces the old key with `"disabled"`. A new install has passthrough on. The 0.24.0 option `--native-tablet` still
enables passthrough, but never over a restriction: where `pier.json` has a
`usb.hid_devices` restriction, `usb.hid_devices.enabled = false` or
`usb.passthrough = "disabled"`, it leaves the file as it is and says so;
only `--usb-passthrough` accepts the broader policy.

**The kernel module (ADR 0020).** Rocky Linux and RHEL build `vhci-hcd` but
ship it only in `kernel-modules-internal`, from the distribution's `devel`
repository, one package per kernel release; Red Hat labels the package
internal and unsupported. When you enable passthrough explicitly
(`--usb-passthrough`, or `usb.passthrough = "enabled"` already written), the
installer installs it for the running kernel with GPG checking on, checks that the module is
signed by the same key as the kernel's own modules (so Secure Boot is
unaffected and no machine owner key is enrolled), and records that it did so;
`--uninstall` and `--no-usb-passthrough` remove only a package it installed.
Nothing is loaded at install time: the Pier runs `modprobe vhci-hcd`
once when it starts. `--no-native-tablet-modules` installs nothing (you
provide the module). Passthrough on by default installs nothing: without the
module the installer, the Pier and the Deck say it is unavailable and name
the package. Other distributions are told where the module would come
from, and passthrough stays unavailable until it exists. After a kernel
update see [Native tablet after a kernel update](#8-upgrade-and-rollback).

**Security model (ADR 0021).** What you enable is bounded:

- Only a device whose HID report descriptors classify it as a pen tablet is
  attached, and the Pier classifies it again itself; vendor ids are logged,
  never trusted. Joysticks, gamepads and keyboards-only devices are refused;
  on X11, so are tablets with keyboard keys.
- Only a signed-in user's own desktop receives it, never the login screen or
  the console: on X11 the device is tagged for that desktop's X server alone
  and every other X server ignores it
  (`/etc/X11/xorg.conf.d/90-arcen-bridged-usb.conf`; restart the display
  manager once after installing); on a native-seat Wayland desktop it joins
  that desktop's own seat. Headless Wayland desktops refuse it.
- No user ACL (`uaccess`) is granted on its nodes, and every descriptor the
  attached device serves must match what was authorized, or the session ends
  with `usb_hard_device_refused`.
- The bridge ends with the attachment; a starting Pier removes rules a
  crashed one left.

**Arcen's pen on X11 uses libinput.** Arcen's virtual tablet pen is a
libinput tablet on every X server. Arcen 0.24.0's installer bound it to the
Wacom X driver (`/etc/X11/xorg.conf.d/95-arcen-virtual-pen-wacom.conf`) when
that driver was installed, and under it the pen lost tap, barrel buttons and
pressure. The installer now removes that file on upgrade, only when it is
exactly what 0.24.0 wrote; a file of that name you wrote yourself is kept and
reported. A running desktop picks the change up after its user signs out and
in.

**Upgrading from 0.18.** The 0.18 switch, `Environment=ARCEN_USB_HARD_LAB=1`
in a service drop-in, is no longer read (since 0.19.0): `usb.passthrough`
is the only switch. Remove the drop-in and `systemctl daemon-reload`.

**What users see.** While the bridged pen is near the tablet the Deck draws
a white pen dot where it points, on X11 and Wayland alike; the Pier reads the
pen's own evdev node for it (read-only, never grabbed) and sends each
position as it arrives. On X11 the Pier checks the pen's `xf86-input-wacom`
properties once a second; a tablet the user remapped (tablet area, rotation,
"Coordinate Transformation Matrix", mouse mode) makes the dot follow the X
pointer instead. A user who reports "pressure but no ink" on X11 usually has
the pen's upper side switch held: it acts as a held right button. Lifting the
pen out of range and back, or remapping the switch, fixes it. Browsers on a
Mac Deck are not involved, but Safari on a macOS Pier reports every pen as a
mouse; use Chrome there. Details:
[pen and tablet guide](pen-tablet-input.md#native-tablet-one-path).

**What is proven, and known limits (0.19.0).** X11 and native-seat Wayland
desktops were proven with an emulated Wacom Intuos5 drawing with pressure in
Firefox and Chrome; on X11 a real Wacom proved first-connection hot-plug,
the Deck-drawn cursor and hand-back, and drawing with a real pen is not
confirmed yet. On GNOME Wayland, Mutter squares stylus pressure on its
default curve (thinner lines: raise the stylus pressure curve in the user's
Settings › Wacom Tablet); a tablet remapped there offsets the Deck's cursor
(the Pier reports the pen where GNOME's default mapping puts it); and a
desktop with several outputs reports no cursor positions. The Linux Pier
also accepts typed pen events from a Deck that negotiated mouse
compatibility; tightening that is a follow-up.

The Deck side, the pairing with Local cursor rendering, and the verification
steps are in [the pen and tablet guide](pen-tablet-input.md#5c-native-tablet-usb-bridged-with-any-tablet).

**On a Windows Pier there is nothing to enable or install.** The Pier
attaches no device to Windows and installs no driver: it reads the bridged
pen's reports itself, with the same shared readers as a macOS Pier (the
Intuos family by a dedicated reader, any standard HID pen by its own report
descriptor), and injects each sample through the session's synthetic Windows
Ink pen, the device Tablet support uses. Unless USB passthrough is disabled
it offers Native tablet exactly when that pen device exists (Windows 10 version 1809 or later). The
pen reaches only the signed-in session it serves:
Windows delivers synthetic pointer input to the calling session's input
desktop, a locked session's secure desktop refuses it, and the Pier ends the
attachment when the session locks or disconnects. The tablet's touch,
ExpressKeys and its maker's driver settings are not used; applications must
use Windows Ink (not Wintab), as with Tablet support.

**Turning USB passthrough off on Windows and macOS.** Both Piers offer
Native tablet and device forwarding by default where they can (Windows: the
session's Windows Ink pen device, and a qualified usbip-win2 for devices;
macOS: the virtual-HID entitlement, ADR 0022). An administrator of a
locked-down workstation turns both off in `pier.json` and restarts the
Pier:

```json
"usb": { "passthrough": "disabled" }
```

`disabled` means the same on every Pier: the hello offers neither Native
tablet nor device forwarding, a Deck shows the administrator's reason on
each device's row (`usb.passthrough is "disabled"`), keeps its devices, and
its pen uses Tablet support. Neither installer has an option for it; both
keep `pier.json` on upgrade (Windows: `%ProgramData%\Arcen\pier.json`; macOS:
`/Library/Application Support/Arcen/pier.json`). The deprecated
`usb.native_tablet` and `usb.hid_devices` are still read as on Linux, with
a warning each at start; an explicit `"enabled"` on a Pier that cannot
provide passthrough is logged as a warning with the reason.

### Windows

Installation is a single `install-arcen-pier.exe`, which embeds both the Pier
and the credential-provider DLL. It creates the ProgramData layout, applies and
then **verifies** the ACLs, provisions TLS, registers the service and the
credential provider, registers the owned `ArcenPier` Application event source,
and keeps a rollback copy.

On upgrade, both platform installers preserve unrelated operator settings while
atomically normalizing the direct listener to QUIC/UDP 18444, removing the
legacy `listen.quic_port` alias, and raising the TLS floor to TLS 1.3. Linux
keeps `/etc/arcen/pier.json.pre-quic`; Windows retains the previous file under
`%ProgramData%\Arcen\rollback`.

Fresh packaged templates keep the common listener, media, audio,
microphone, clipboard, timezone and multi-monitor sections on. The config file
is the operator surface for turning capabilities off or narrowing them. Existing
configurations are preserved on upgrade; the listener/TLS schema migration
described above does not replace `platform.multi_monitor` or any other unrelated
operator policy.

The switch, the monitor ceiling, the encoder session ceiling and software
fallback are common keys (`multi_monitor.enabled`, `max_monitors`,
`encoder_session_limit`, `allow_software_fallback`; see the
[configuration reference](config-reference.md)). Each Pier still reads its
earlier `platform.multi_monitor` names for them; a key set under both names
with different values stops the Pier from starting, so an operator's `false`
is never overridden. At start each Pier records every value and where it came
from in its `EFFECTIVE_PROFILE` record (fields `multi_monitor` and
`log_policy`, at every logging level), logs the same as `effective operator
settings`, and warns about earlier keys still in use (both at level 2 and
above). `validate-config` prints the same lines on every Pier.

`multi_monitor.enabled` permits the feature; advertisement still fails closed at
runtime when the host cannot prove it can serve the requested topology:

- Linux starts with `multi_monitor.enabled: true` and an
  empty `heads` list. Empty means Pier runs a short Xorg probe at service start,
  discovers NVIDIA `DFP-N` heads, and advertises only if usable heads are found.
  A non-empty `heads` list is an administrator override.
- Windows starts with `multi_monitor.enabled: true` and an
  empty `allowed_adapters` list. Empty means any live NVIDIA/NVENC adapter that
  remains after `excluded_adapters`; startup resolves one eligible streaming
  adapter before the host advertises. `nvidia_headless_enabled: null` lets that
  startup selection enable native NVIDIA headless mode for a GRID/Quadro-class
  adapter.
- macOS Pier packages set `multi_monitor.enabled: true` (off when absent).
  The development host creates one session-owned virtual display per Deck
  display when its native capture, input routing and virtual-display checks
  pass.

Both installers register, enable and start the Pier service and report
whether it is running (the service manager is asked, not the start command's
exit status). Arcen has no licence step: nothing has to be installed before
the service starts. `--no-service` (Linux) installs without enabling the
unit.

The ACL verification asserts the exact expected principal set for each
directory class and fails closed on empty or malformed `icacls` output. Secret
directories (`tls`, `licenses`), `pier.json` and `host.key` are restricted to
`BUILTIN\Administrators` and `NT AUTHORITY\SYSTEM` with no `Users` entry.

| Item | Verified current path or name |
| --- | --- |
| Pier binary | `%ProgramFiles%\Arcen\Pier\arcen-pier.exe` |
| Helper model | **One binary plus one DLL.** `arcen-pier.exe` is multi-call; `capenc` is a subcommand of it. |
| Credential Provider DLL | `arcen_credential_provider.dll`, alongside the exe. This cannot be folded into the exe: Windows must load a credential provider as a registered COM in-proc server, so it has to exist as its own file. |
| Config | `%ProgramData%\Arcen\pier.json` |
| TLS | `%ProgramData%\Arcen\tls\host.crt`, `%ProgramData%\Arcen\tls\host.key` |
| Logs | `%ProgramData%\Arcen\logs\arcen-pier.log`, `%ProgramData%\Arcen\logs\sessions\arcen-session-agent-<sid>.log` |
| Service | `ArcenPier`, display name `Arcen Pier`, LocalSystem, Automatic |
| Event source | `ArcenPier` under Windows Application log. The single-file installer embeds and invokes `%ProgramData%\Arcen\eventlog-source.ps1`; the source is changed or removed only when `ArcenOwned=arcen-pier-windows` matches. Registration/removal failure is a visible warning, not a service-install failure; protected JSONL remains authoritative. |
| Support bundles | `%ProgramData%\Arcen\Support` |

### Reinstalling, and what each flag does not do

Reinstalling over an existing host preserves state on purpose, which is
occasionally the opposite of what an operator expects:

| Command | Replaces | Leaves alone |
| --- | --- | --- |
| `install-arcen-pier.exe` | binaries, ACLs, service registration | `pier.json`, TLS material |
| `install-arcen-pier.exe --force` | additionally the TLS certificate and key | **`pier.json`** |
| `install-arcen-pier.exe --uninstall` | binaries, service, event source | all of `%ProgramData%\Arcen` |
| `install-arcen-pier.exe --uninstall --purge` | the above plus the Pier's own entries in `%ProgramData%\Arcen` | a dated copy of `pier.json`; anything else in the directory, and the directory while it is not empty |

`--purge` copies `pier.json` to `C:\ProgramData\arcen-pier.json.purged-<epoch>`
before it deletes the Pier's entries (it refuses a drive root, `%ProgramData%`
itself, or a `--programdata` neither named `Arcen` nor holding `pier.json` or
`pier-administration.md`), and the Linux installer copies `/etc/arcen/pier.json`
to `/etc/arcen-pier.json.purged-<epoch>`. The configuration is the one thing on
a Pier the installer cannot reconstruct — GPU pinning, monitor layout and
transport tuning are site decisions, and `safe_auto` deliberately refuses to
pin an adapter on an ambiguous multi-GPU host. Purging and reinstalling such a
host therefore moves streaming onto whichever adapter enumerates first unless
the pin is restored. Copy the preserved file back before starting the service,
or re-apply the pin by hand. A failed copy warns but does not stop the purge.

Uninstalling removes the install prefix once it is empty, and then
`C:\Program Files\Arcen` too when nothing else is left in it. A custom
`--prefix` outside an `Arcen` directory never has its parent removed.

A custom `--prefix` or `--programdata` must sit under folders that only
SYSTEM and Administrators can change. The service and the sign-in DLL
run as SYSTEM from the prefix, so whoever can rename a folder above it
can put a folder of their own in its place. The installer therefore:

- makes every missing folder above them owned by Administrators, with
  only SYSTEM and Administrators able to change it (users may read it);
- refuses an existing folder above them that another account owns, or
  that a non-administrator may rename, delete, re-permission or take
  ownership of, or rename the folders in, and one that another process
  still holds open with the right to rename it. A folder made under a
  drive root by hand, such as `C:\Tools`, usually inherits
  "Authenticated Users: Modify" from `C:\` and is refused for that
  reason. A drive's root itself cannot be renamed, so a data drive's
  root (`D:\`), which lets users Modify it, is accepted.
- refuses a `--prefix` or `--programdata` on a network share (a UNC
  path, or a drive letter mapped to a share): the service and the
  sign-in DLL must be on a local drive.
- keeps every one of those folders open, so that none can be renamed,
  until the binaries are written and registered, and checks them again
  before each file it writes.

When a folder above the install folder is refused, install into a
separate location instead: a new folder under `C:\Program Files`, or the
default `C:\ProgramData\Arcen`. Leave the refused folder as it is. It may
be Windows' own or shared with other software, so do not delete it on
the installer's word. Do not repair it in place with `icacls` either:
Windows checks access when a folder is opened, so a program that opened
it while it was replaceable may keep the right to change its permissions
afterwards. The default locations under `C:\Program Files` and
`C:\ProgramData` pass as they are.

The installer also refuses a location reached through a link or junction
anywhere in its path, and a drive letter that is not a local disk volume
(a mapped share, a remote desktop's drive, or a `subst` mapping). It
judges these without following the link or opening the drive, so it never
contacts a share.

`--force` is about TLS, typically after `--extra-san`. It does **not** rewrite
the configuration, so it cannot be used to escape a bad `pier.json`.

To reset only the configuration, delete it and reinstall; the installer writes a
fresh default whenever the file is absent, and no reboot is involved:

```powershell
Remove-Item 'C:\ProgramData\Arcen\pier.json' -Force
.\install-arcen-pier-windows-x86_64.exe
```

`--purge` can report that the Credential Provider DLL is still loaded by LogonUI
and needs a reboot. Installers built before that behaviour was corrected stopped
at that point *without* removing `%ProgramData%\Arcen`, so a configuration the
operator was purging in order to escape survived into the next install. If the
uninstall mentions a reboot, confirm the directory is actually gone before
trusting that the machine is clean. Current installers purge the directory and
keep only `pier-administration.md` for a `--programdata` not named `Arcen`;
rerun the same `--uninstall --purge` after the reboot to finish, including when
the directory is already gone.

The manual service command is:

```powershell
$pierExe = Join-Path $pierRoot 'arcen-pier.exe'
$binaryPath = "`"$pierExe`" service --config `"$configPath`""
New-Service -Name ArcenPier `
  -BinaryPathName $binaryPath `
  -DisplayName 'Arcen Pier' `
  -Description 'Arcen direct remote-workstation host' `
  -StartupType Automatic
sc.exe failure ArcenPier reset= 86400 actions= restart/5000/restart/15000/none/0
New-NetFirewallRule -DisplayName 'Arcen Pier QUIC 18444' `
  -Direction Inbound -Action Allow -Protocol UDP -LocalPort 18444
```

Windows uninstall and rollback are manual and must avoid other Credential Providers:

```powershell
Stop-Service ArcenPier -ErrorAction SilentlyContinue
sc.exe delete ArcenPier
Remove-NetFirewallRule -DisplayName 'Arcen Pier QUIC 18444' -ErrorAction SilentlyContinue
..\..\packaging\windows\host\eventlog-source.ps1 -Uninstall
```

Credential Provider uninstall uses the generated CP `uninstall.ps1` from the signed or test artifact set. Reboot after removing a loaded CP DLL.

## 3. Configuration reference

Every Pier (Linux, Windows, macOS) uses strict JSON with `deny_unknown_fields`. Unknown keys fail parsing. `audio`, `microphone_input`, and `platform` are required. Paths may be absolute. Relative `tls`, `capture`, and disclaimer paths resolve relative to `pier.json`; Linux also resolves Linux platform paths relative to `pier.json`.

Packaged services pass only `--config`, so the JSON file is the operator surface. CLI overrides exist for diagnostics and validation.

### Every key

The complete key-by-key table — type, default, meaning, when a change takes
effect and the release that introduced it, for the common keys and the Linux,
Windows and macOS `platform` sections — is the
[Pier configuration reference](config-reference.md). It is checked against the
configuration types on every change, so it is never behind the Pier. This
section explains the policies behind the keys.

### Desk privacy

`privacy.desk` decides what the desk at the host shows while a Deck is
attached to a desktop its monitors show (ADR 0025 §5). Every installer ships
`"desk": "on"`.

| `privacy.desk` | The Deck's **Keep the host's desk private** | What the Pier does | When part of the desk cannot be made private |
| --- | --- | --- | --- |
| `on`, or absent | on (the default) | blanks the desk's monitors and blocks its keyboard and mouse, as far as it can | keeps every measure it could apply, logs one warning, tells the Deck which part is not private (for example a dummy plug or a monitor Windows cannot darken), and keeps the session; also when a check during the session fails, and the Deck hears when the desk is private again |
| `on`, or absent | off | leaves the desk live; the Deck is told | not applicable |
| `required` | either | blanks the desk and blocks its input, whatever the Deck asks | refuses the session, or ends it, with `console_privacy_unavailable` and a reason that names the requirement; for sites whose security rules demand it |
| `off` | either | leaves the desk live; a warning at every start and on the Deck | not applicable |

The start line says which applies (`desk privacy: on`, `REQUIRED` or `OFF`),
and `validate-config` refuses any other value. How each Pier keeps the desk
dark, and what it reports when it cannot:

- **Windows** serves the session on a display no monitor at the desk shows
  and detaches the others. It never detaches an output the session is
  served from: with Match My Layout every Deck display's output (each dummy
  plug carrying a stream) stays. A dummy plug or a monitor behind a served
  output is reported as screens visible (`desk_monitor_lit`); hooks that do
  not install, or stop proving live, as input live. Detaching monitors after
  sign-in cannot rule out an earlier view of the desktop. The Deck keeps
  that warning for the whole attachment. Even working keyboard and mouse
  hooks do not establish that pen and touch input is blocked. With `required`,
  the Windows Pier therefore refuses every new sign-in before changing the
  console (`pre_exposure_unproved`). Pinned deskside follows the same rule
  regardless of the Deck's choice. With the default settings the Deck
  reports `not_private` even if a later check finds the desk dark.
- **Linux** refuses a remote-first GDM or new Xorg login with `required`
  when there is no desktop yet on which to prove isolation. Best effort
  keeps the warning even if the desktop can be blanked after sign-in.
  The Pier zeroes each monitor's gamma ramp and grabs the desk's input
  devices on a joined X11 console; a joined GNOME Wayland session shown at
  the desk cannot be blanked and is reported as screens visible. A Linux
  Pier re-blanks and re-grabs every second and tells the Deck when part of
  the desk stops being, or is again, private (with `required` the session
  ends instead, the console handed back locked); one input device it cannot
  grab never stops it grabbing the others.
- **macOS** zeroes each display's transfer table and filters input with an
  event tap. Even a working filter does not prove that it covers local pen
  and touch input. The preview warns about local input by default and
  refuses `required` connections. At the login window it cannot confirm
  screen protection through sign-in either. Without the Accessibility grant, or with
  `input_backend` `virtual_hid`, the input is reported live; a display that
  stays lit for two seconds is reported, and reported again once it is dark.
  When desk privacy is off, while the Deck is attached its primary display
  is the Mac's main display for that login session only, and the desk's own
  displays mirror it and stay lit, so people at the desk see the session
  itself. A private desk is not mirrored: the Deck's primary display is the
  main display, and the desk's own displays sit beside it, kept dark, with
  the windows already on them. The displays get their own arrangement back
  when the Deck leaves. At the lock screen and the login window nothing is
  rearranged.

On Windows a resumed session keeps the choice its sign-in made, and a
changed Deck setting applies from the next sign-in; on Linux each returning
Deck's own choice applies, also to a session held for its resume.

On a virtual machine, desk privacy cannot cover the hypervisor's or VDI
platform's console: it can always show the guest's screen, and nothing inside
the guest can stop it. Arcen does not claim that console is private: desk
privacy covers the monitors and input at a physical desk only, and the pinned
deskside policy refuses on a virtual machine (see
[Deskside privacy boundary](../security/trust-boundaries.md#deskside-privacy-boundary)).
Protect that console on the platform,
with its console access permissions, or with a virtual GPU profile that has no
console display.

### Shared clock and encoder-to-decode latency (`time.ntp_server`)

Every frame a Pier sends carries the Pier's wall-clock time in its header
(`timestamp_ms`, [ADR 0026](../adr/0026-one-timeline-for-every-monitor.md)).
Against a Deck's own clock that is a latency only if the two clocks agree. A
Deck already estimates the difference from the health ping, which is good
enough for the multi-monitor timeline but assumes a symmetric path and holds
for one connection only. Naming one NTP server on both ends replaces the
estimate with a stated fact: both clocks agree with the same reference.

```json
{ "time": { "ntp_server": "time.example.internal" } }
```

- **Off by default.** Without `time.ntp_server` nothing is checked, the hello
  carries no `clock`, and the session behaves as it always did.
- **The Pier never sets its clock.** Keep the machine's own time service
  (chrony, `systemd-timesyncd`, Windows Time, `timed`) pointed at the same
  server; Arcen only checks the result. The check is one SNTP exchange on UDP
  123 to the named server every minute, so that port must be reachable from the
  Pier. It works the same on Linux, Windows and macOS.
- **What "synced" means.** The last check got a valid reply from a server that
  reports itself synchronised (stratum 1 to 15, not an alarm or a
  kiss-o'-death reply), the Pier's clock was within 50 ms of it, and the check
  is under three minutes old. A server that goes quiet makes the Pier report
  `synced: false` within three minutes. `offset_ms` is the server's time minus
  the Pier's at the last check.
- **On the Deck.** Add `"ntp_server": "time.example.internal"` to the Deck's
  `settings.json` (read when the Deck starts). When the Pier and the Deck both
  report `synced` against the same server (names compare without case, a
  trailing dot or the default port), Stream Statistics shows
  `Encoder output to decode: 41 ms (estimate; clock offsets 4 ms; shared clock
  time.example.internal)`. It is an estimate: the offsets are the two ends'
  measured distances from the server, added, and are not an error bound,
  because each came from a round trip that assumes the two directions take
  equally long. Otherwise it shows
  `Encoder output to decode: clock not shared` and the reason: the Pier names no
  server, a clock is not synchronised, or the servers differ. A Deck that names
  no server shows no such row. An older Pier says nothing about its clock and
  reads as "names no time server". The Pier restates its clock state in every
  health window (about every five seconds), so a server that becomes
  unreachable turns the row to "not shared" within the Pier's three-minute
  validity, not at the end of the session.
- **What the figure measures.** From the moment the Pier stamps the frame (when
  it receives it from its encoder) to the moment this Deck's decoder finishes
  it. It is not capture-to-display: the time the encoder spent before the stamp,
  and the presenter and the display after the decoder, are not in it, so a
  camera reading at the glass will be higher. A claim, and the figure, expire:
  a Pier claim older than three minutes (from the hello, or from the last health
  window) reads as out of date, and if decoding stops the figure disappears
  after three seconds instead of staying on screen.

### Sharing a display (Linux Pier)

The rules of sharing (one share per display, the `sharing` key, what the Deck
shows, what a broker may do, the log events) are
[the same on every Pier](#sharing-a-display-through-the-paired-broker-every-pier)
and are not repeated here. What is particular to the Linux Pier:

```json
{ "sharing": "allowed" }
```

- **The key is read by the Pier's own loader.** Every two seconds a thread of its
  own loads `pier.json` through the loader the Pier starts with, so a document the
  Pier would refuse (not JSON, an unknown key, an unknown `sharing` token) leaves
  the last valid policy in force. Nothing on the session's lanes reads a file.
- **The lock is logind's.** The Pier reads `LockedHint` of the logind session the
  Deck is bound to (a joined console, or a desktop Arcen created through logind;
  X11 or Wayland), from two sources on tasks of their own. The first subscribes
  to the session object's `org.freedesktop.DBus.Properties.PropertiesChanged`
  signals before it reads `LockedHint` once, and takes the value from each
  signal's own payload (rereading it only when a signal merely invalidates it),
  so a lock and an unlock between two reads are both seen, in order. When that
  stream ends or logind cannot be reached the shares end with `locked` (a lock
  may have come and gone unheard), starts are refused, and it is tried again
  after five seconds; only a reading taken after the new subscription re-arms.
  The second reads `LockedHint` every two seconds; a read that an event
  overtook is dropped, never applied over it, and while the first source is
  configured a poll alone never opens the start gate. This runs whether or not a
  share is live. No share starts until logind has answered once (no answer is
  unknown, never unlocked), and the Deck's own stream never waits for it. A lock
  ends the shares with `locked`, the session goes on, and nothing starts until
  the desktop is unlocked. A sign-out of the joined
  session ends them with `signed_out`; the Deck leaving ends them with
  `disconnected` (the console is then locked as always); a display whose capture
  ends ends its share with `monitor_left`.
- **A single stream without `multi_monitor_v1` is display 1.**
- **Key frames.** A share's need for a key frame is asked of the display's
  encoder through the same arbitration as the Deck's own requests: a request
  already waiting for its key frame serves the other, so one request reaches the
  encoder whichever came first. The Deck's own request is never held back: one
  that finds a share's older than a quarter of a second is sent.

### Automatic Deck policy and administrator overrides

Production Deck users choose one complete streaming preset: **Auto**, **Speed**,
**Grading**, or **HDR**. They never select codecs or combine frame-rate and
colour switches independently. Auto and Speed authorize the host to rank AV1,
HEVC, then H.264 on the approved adapter before OpenH264. Both follow the Deck
display's refresh (Speed never below 60 fps), under `video.fps` when it is set,
the encoder's limit and what the capture proves; every Pier resolves the rate
with the shared `arcen_media::video::resolve_session_frame_rate` and states it
with its reason (`fps_basis`) in `SESSION_STREAM_START` and the hello's
`stream_rate`. At run time a frame-rate governor lowers the rate to an even
divisor of the display's (60 → 30 → 20) when the host encodes below it while
the capture delivers it, and probes back up; the link's Detail shedding still
lowers Auto's rate before its sharpness. A capture loop that grabs only
between its own encodes cannot show what it never grabbed, so each Pier counts
what the source produced meanwhile (NvFBC `capture_behind`, Desktop
Duplication's accumulated presents and Windows.Graphics.Capture's superseded
frames as `capture_behind`), and the Xorg XShm loops, software H.264 among
them, state their pacing (`ticks_due`, `fresh_frames`): deadlines they
skipped while encoding count at the share of reached deadlines that found new
content (`arcen_media::video::SourceEvidence`). Every software loop counts
only pictures Keel found changed (plus frames the source produced while it was
busy), so a still screen is never read as a slow CPU. The software contract
follows the Deck display like Auto, up to OpenH264's own 60 fps, and the
governor steps it down to what the CPU encodes (as low as 5 fps); Grading and
HDR keep their fixed 30. Grading requests HEVC 4:4:4 10-bit
BT.709 at 30 fps. HDR requests
HEVC 4:4:4 10-bit BT.2020/PQ at 30 fps and remains active only when the host
proves a real HDR desktop source.

The preset also selects a capture pipeline; it is not only an encoder setting:

| Host | Auto / Speed | Grading | HDR |
| --- | --- | --- | --- |
| Linux Xorg | NvFBC/CUDA/NVENC, 8-bit device-to-device | Depth-30 XShm RGB10, host conversion and CUDA upload (a depth-30 desktop; see "Linux desktop depth"); the desktop's sRGB codes, stated `srgb` to 0.18.0+ Decks | Resolves to Grading BT.709 and reports transfer/primaries/matrix degradation |
| Windows | DDA after real-frame proof or WGC BGRA8 | Mandatory WGC FP16 scRGB converted to ten-bit SDR that keeps the desktop's sRGB code values (`srgb`; BT.709 OETF for Decks before 0.18.0) | Final HDR EDID/topology, exact-target HDR proof, WGC FP16 scRGB converted to BT.2020/PQ |

On Linux Xorg the ten-bit path copies and converts every frame on the CPU, so
it has a pixel budget: one 3840×2160 frame (8,294,400 pixels; edges up to
8192). A Deck display within it — a 3600×2262 Retina size included — is served
at its own size; a larger one (5K, Pro Display XDR) is served at the largest
size with the same shape that fits, and the session log says `session display
fitted to the encoder's and capture path's limits`. The eight-bit NvFBC path
has no such budget.

When the GPU encoder is unavailable, Grading and HDR are refused (software
encodes only H.264 8-bit 4:2:0), and the refusal names the GPU encoder's
reason: the desktop's size or depth, every encoder session in use, no usable
device, driver or vGPU licence, a missing runtime, or an unsupported ten-bit
format. Auto and Speed fall back to software instead.

On Windows an HDR session's virtual display must carry ten bits per colour
over the link its HDR EDID declares (550 MHz). Large Retina sizes do not fit
at 60 Hz, so the Pier creates them at a lower refresh that is a multiple of
the HDR stream's 30 fps — 3600×2260 runs at 30 Hz — and logs `HDR10 display
refresh lowered to fit the 10-bit link`. The stream rate does not change.
With Match my layout this applies to each display on its own. A size that no
such refresh carries (5120×2880, for example) is refused with that reason.

Operators should diagnose the capture backend from capenc READY
(`capture=nvfbc|xshm|dda|wgc`) and `capture_zero_copy`, not infer it from the
codec alone.

### Linux desktop depth

X11 has one colour depth per server, fixed when it starts and shared by every
application. A depth-30 desktop is what lets Grading and HDR capture genuine
ten-bit pixels, but at depth 30 many GPU applications lose the GPU:

- **Firefox** renders in software (`about:support` shows *WebRender
  (Software)*, `FEATURE_FAILURE_GLXTEST_FAILED`). Its GPU test refuses EGL on
  any depth but 24 (Mozilla bug 1667621) and leaves that EGL context current,
  so its GLX fallback fails with `X error 10/151/5` under libglvnd.
- **Chrome, Chromium and Electron applications** find no 8-bit-alpha GL
  configuration (a depth-30 visual has two alpha bits) and composite in
  software.
- GNOME Shell, `glxgears`, and GTK3/GTK4 OpenGL views work.

So under `video.x11_desktop_depth: auto` (the default) each desktop gets its
depth when it is created, from the session that creates it: 30 for Grading,
HDR, other ten-bit requests, or a declared `rec2100-pq` desktop; 24 for every
other session, where those applications use the GPU. A desktop keeps its depth
until the user signs out of it:

| Desktop | Auto / Speed attaches | Grading / HDR attaches |
| --- | --- | --- |
| Depth 30 | Served normally (NvFBC) | Served normally (XShm) |
| Depth 24 | Served normally (NvFBC) | Served visibly as **Auto** (`served_pipeline` reason `eight_bit_source`); on a dedicated desktop the Deck says to sign out and reconnect with Grading or HDR, or to pin the host; on a joined console it says the existing desktop runs at 8-bit depth, and only the administrator can change that, by configuring the display server at depth 30 |

The Pier never replaces a desktop to change its depth, because that would close
the user's applications. The session log names each decision: `a new Xorg
desktop for this sign-in is created at this depth` (with `depth` and
`reason`), `attached to a dedicated Xorg desktop` (`desktop_depth`, read from
the running server), and, for a downgrade, `served visibly as Auto` with the
remedy.

**Grading hosts.** Set `"video": { "x11_desktop_depth": "30" }` on hosts where
users grade in Flame or DaVinci Resolve, or switch to Grading during their work:
every desktop is then ten-bit, as before this setting existed, and the
application limits above apply to every session. On such hosts users can
restore GPU rendering per application:

- Firefox: start it with `__EGL_VENDOR_LIBRARY_FILENAMES` naming a file that
  lists no EGL vendor (its GPU test then uses GLX and passes), or set
  `gfx.webrender.all` and `layers.acceleration.force-enabled` to `true` in
  `about:config` (WebGL stays blocked). `MOZ_X11_EGL=1` does not help.
- Chrome, Chromium and Electron: start with `--use-angle=vulkan`.

These are application settings; the Pier does not change them.

The template's `Virtual 3840 2160` is the screen's headroom: a single-head
desktop keeps it and only raises it, per axis, for a served display larger than
that, so later resizes and reattachments from a larger display still fit. While
a Deck is attached the X screen is the served size. A multi-head desktop's
screen is sized to its layout. Arcen's own login session with one head per
Deck monitor is started without the template's `Virtual`: NVIDIA clamps every
MetaMode to a configured `Virtual`, and this screen follows each later Deck's
layout instead (#531). When the Deck that created it leaves, the session gets
back the layout it was created with, every head as created, on its lock
screen, even when GNOME rearranged the monitors as it started (#540).

Packaged Piers leave `video.codec` and `video.chroma` absent so this automatic
policy is active. Advanced administrators may set:

```json
{
  "video": {
    "codec": "h265",
    "encoder": "nvenc"
  }
}
```

Those values are exact pins, not preference hints. A codec pin retains the
Deck's requested colour axes; an incompatible combination (for example AV1
with Grading Reference 4:4:4) is rejected instead of silently choosing another
codec. Backend loss cannot bypass a pin: a pinned AV1/HEVC request is rejected
instead of becoming HEVC/H.264/OpenH264. A pinned H.264 request may use
OpenH264 because the codec remains H.264. `video.variant` pins the complete
format and is stronger than `video.codec`; an exact OpenH264 variant must also
fit its 30 fps ceiling at config-validation time. Every change requires a Pier
restart.

### Colour fidelity policy (`video.color_policy`)

`video.bit_depth`, `video.color_range`, and `video.color_matrix` set a
**ceiling and default**, not by themselves an absolute value: the actual
per-session bit depth, colour range, and matrix are resolved against what a
negotiating Deck client asks for, and `video.color_policy` governs exactly how
much say the client gets. This mirrors Amazon DCV's
`display/enable-yuv444-encoding` parameter (`always-on` / `always-off` /
`default-on` / `default-off`), adapted to Arcen's negotiate-best model, where
config is normally a ceiling rather than a forced value:

Current Decks send `AuthResponse.initial_video` with the selected complete
streaming preset and measured decode capabilities before the Pier creates its
display/encoder. Auto and Speed rank AV1, HEVC, and H.264 on the
operator-approved adapter. Grading and HDR request HEVC 4:4:4 10-bit. The
first `ServerHello` is therefore the final plan; the subsequent
`quality_settings` message is a consistency echo. Legacy clients that omit
`initial_video` retain the single-monitor late-request path.
A legacy multi-monitor request that would change codec, colour, or encoder
intent is rejected with an explicit reconnect/upgrade reason; it is never
silently served with a stale Interactive contract.

Matrix negotiation is capability-gated just like depth and range. Current
Decks advertise BT.601 and BT.2020 NCL support independently. Older Decks
advertise neither, so a Pier caps them to BT.709 instead of applying an
unrecognised matrix.

| `video.color_policy` value | Behaviour |
| --- | --- |
| `always-on` | Forces the configured `bit_depth`/`color_range`/`color_matrix` ceiling for every session. A client asking for less is ignored. |
| `always-off` | Forces the conservative baseline (8-bit, limited range, BT.709) for every session, regardless of `bit_depth`/`color_range`/`color_matrix`. A client asking for more is ignored. |
| `default-on` | Defaults to the configured ceiling, but an explicit client request is honoured up to that ceiling (a client asking for less gets less). |
| `default-off` (default) | Defaults to the conservative baseline, but an explicit client request is honoured up to the configured ceiling (a client asking for more gets more, capped at the ceiling). This is the only value that keeps an existing deployment's behaviour unchanged when the other three keys are left at their own defaults. |

Only `always-on` and `always-off` are absolute overrides of the client. Under
either `default-*` value, the configured keys bound how far a session can go;
they never force a client that asked for less to receive more, or the reverse.

`video.variant` is the fast path for pinning one exact row of the coded-format
probe matrix (codec, chroma, bit depth, range, and matrix together), for
example on a colour-grading test host. Setting it overrides `video.codec`,
`video.chroma`, `video.bit_depth`, `video.color_range`, and
`video.color_matrix` regardless of what those keys are also set to, forces the
session to exact selection, and applies the pinned contract from the first
`ServerHello`. A variant row that is internally coherent but selects a format
this host does not run (for example AV1 4:4:4 or a 4:2:2 row) is rejected with
a clear error at config-validation time rather than accepted and left to fail
later at session start.

**12-bit is unavailable on NVENC.** No NVIDIA GPU encodes 12-bit at any chroma
subsampling, so `video.bit_depth: "12"` combined with `video.encoder: "nvenc"`
fails config validation outright rather than silently falling back, whether
`bit_depth` reached `12` through the key directly or through a `video.variant`
that resolves to a 12-bit row (currently only offered for AV1; no supported
codec offers a 12-bit path on NVENC at all). 12-bit requires the software
encoder tier.

### Linux `platform.*` keys

Listed in the [configuration reference](config-reference.md#linux-platform-keys).
`platform.capture.monitor` is **1-based** and not interchangeable with Windows
`platform.desktop.output_index`, which is 0-based.

### Windows `platform.*` keys

Listed in the [configuration reference](config-reference.md#windows-platform-keys).

Do not enable `platform.iddcx` on a supported installation. No Arcen IddCx
binary is shipped or installed; the existing unsigned source/build material is
research evidence only. If an administrator independently installs a signed
virtual-display driver, configure Pier's ordinary physical/multi-monitor
inventory against the Windows display paths that driver exposes rather than
enabling this research gate.

#### Reserving a GPU on a multi-GPU host

Use `excluded_adapters` first when a card must stay available for non-Arcen
work. Capture and encode are bound together — a monitor is encoded on the
adapter that owns its output — and startup chooses one eligible live
NVIDIA/NVENC streaming adapter after applying the exclude list. Empty
`allowed_adapters` means any eligible non-excluded adapter:

```json
"platform": {
  "multi_monitor": {
    "excluded_adapters": ["NVIDIA GRID RTX6000-8Q"],
    "nvidia_headless_enabled": null
  }
}
```

Use `allowed_adapters` only when the streaming GPU itself must be positively
restricted. Pier warns at startup when a non-empty allow-list permits an adapter
other than `platform.desktop.adapter`, naming the borrowed GPU. It is a warning
and not a rejection, because genuinely multi-GPU streaming hosts are supported;
the point is that the choice is visible rather than silent.

Pinning to one selected adapter does not cost monitors. Native NVIDIA headless
provisioning uses that adapter's own unused NVIDIA display IDs — a GRID vGPU
typically exposes four output slots with only one connected — so a single card
can still serve a multi-monitor session. Leave `nvidia_headless_enabled` unset
for startup auto-selection, set it to `false` as an off switch, or set it to
`true` to force the provider.

An administrator is not expected to know an older GPU's NVENC session count.
Leave `multi_monitor.encoder_session_limit` unset for automatic measured
admission: Pier opens the complete planned encoder set and accepts it only when
every region meets the QoS thresholds. Set the field only when policy/licensing
requires a lower hard ceiling. With `multi_monitor.allow_software_fallback`
(on by default on Windows), eligible non-4:4:4 monitors
can then move to OpenH264 after same-GPU hardware candidates are exhausted.

At startup the `resolved Windows Pier settings` record reports
`multi_monitor_streaming_adapter`, `multi_monitor_excluded_adapters` and
`nvidia_headless` after adapter selection. At Level 2/3, every Windows
connection logs one `effective Windows multi-monitor admission policy` record
containing configured and effective monitor ceilings, `runtime_probe` versus
`operator_ceiling_then_runtime_probe`, the fallback policy, and allowed
adapters. Measured candidate results are logged separately as aggregate and
per-region encoder-admission measurements.

#### Display scale

Match My Layout defaults to the client's presentable logical workspace. A Mac
display measured as 6016x3384 backing pixels over 3008x1692 logical points is
therefore applied as a 3008x1692 Windows output at 100%, regardless of whether
the panel is Apple, Philips, Dell, or another brand. Applying 200-250% to that
point-sized surface would scale the same HiDPI choice twice.

The explicit per-display HiDPI option instead requests backing pixels and the
matching measured host scale (6016x3384 at 200% in that example), preserving
the same logical workspace with additional pixel density.

Pier carries the requested scale in its synthetic EDID, then applies and
verifies the exact Windows source DPI after topology activation. Windows can
still reject an unsupported step or cap a scale that would make the logical
desktop unusably small. Pier logs requested and effective scale for every
monitor and fails the topology transaction if an explicitly applied scale
cannot be verified.

### Validation errors operators will see

| Error text | Cause |
| --- | --- |
| `Pier config does not exist: <path>` | Required `--config` path missing. |
| `parse Pier config <path>: ...` | Strict JSON parse or unknown key failure. |
| `Pier config tls.mode supports only "pem"` | Unsupported TLS source. |
| `Pier config tls.minimum_version must be TLS1.3` | Bad TLS floor. |
| `Pier config tls.disabled_cipher_suites contains ...` | Bad cipher suite. |
| `Pier config TLS posture leaves no usable cipher suite` | Disabled every suite usable at the version floor. |
| `Pier config tls.expiry_warning_days must be between 0 and 3650` | Bad expiry warning window. |
| `--tls-expected-san may be supplied at most 64 times` | Too many expected SANs. |
| `--tls-expected-san must be a bounded DNS name or IP address without whitespace` | Bad Linux expected SAN. |
| `Pier config tls.expected_sans must contain at most 64 bounded DNS/IP names` | Bad Windows expected SAN list. |
| `logging.level and legacy logging.verbosity are mutually exclusive` | Both logging forms in one file. |
| `legacy logging.verbosity is outside 0..=3` | Bad legacy verbosity. |
| `Pier config auth.reconnect_window_secs: ...` | Shared reconnect window rejected. |
| `clipboard direction must be both, client_to_host, host_to_client, or disabled` | Bad clipboard direction. |
| `clipboard content must be all, text, or image` | Bad clipboard content. |
| `clipboard max_bytes must be from 1 MiB through 20 MiB` or `--clipboard-max-bytes must be from 1 MiB through 20 MiB` | Clipboard cap out of range. |
| `refusing to disable authentication: this build has no unauthenticated mode...` | SEC-001 release build was asked for no-auth by flag or config. |
| `invalid auth mode: <value> (expected pam)` | Linux auth mode not `pam` in release build. |
| `PAM service must contain only ASCII letters, digits, '-' or '_'` | Bad Linux PAM service. |
| `--input-mode uinput requires --auth-mode pam` | Linux input backend needs PAM. |
| `--session-display must be :1 through :99` | Bad Linux dedicated display. |
| `--session-gpu-head must be DFP-0, DFP-1, DFP-2, or DFP-3` | Bad Linux GPU head. |
| `invalid desktop session: <value> (expected gnome|gnome-classic)` | Bad Linux desktop. |
| `invalid input mode: <value> (expected none|uinput)` | Bad Linux input mode. |
| `invalid audio user: <value> (expected session|host)` | Bad Linux audio user. |
| `software-h264 requires --codec h264 --chroma yuv420` | Linux software H.264 incompatible codec/chroma. |
| `OpenH264 software encoding requires h264 + yuv420` | Software backend incompatible codec/chroma. |
| `yuv444 requires --codec h265 (clients HW-decode 4:4:4 only via HEVC)` | Linux H.264 plus YUV444. |
| `yuv444 requires h265 on the macOS VideoToolbox path` | Windows H.264 plus YUV444. |
| `Pier config video.bit_depth: unsupported bit depth ... (expected/want 8\|10\|12)` | Bad `bit_depth` value. |
| `Pier config video.color_range: unsupported colour range ... (expected/want limited\|full)` | Bad `color_range` value. |
| `Pier config video.color_matrix: unsupported colour matrix ... (expected/want identity\|bt709\|bt601\|bt2020ncl)` | Bad `color_matrix` value. |
| `Pier config video.color_policy: unsupported colour policy ... (expected/want always-on\|always-off\|default-on\|default-off)` | Bad `color_policy` value. |
| `Pier config video.variant: unsupported variant ...` | Unknown or incoherent `variant` id (also rejects a syntactically valid id the probe matrix does not offer, for example a 12-bit HEVC row). |
| `Pier config video.variant: variant ... selects a codec/chroma this host cannot run: ...` | The variant id is a real, coherent probe-matrix row, but names a format this host does not run (for example AV1 4:4:4, or 4:2:2). |
| `video.bit_depth 12 cannot work with --encoder nvenc: NVENC has no 12-bit mode at any subsampling; use the software tier for 12-bit` | 12-bit requested (directly or via `variant`) while `encoder` is pinned to `nvenc`. |
| `direct QUIC requires a nonzero UDP port` | Port zero. |
| `direct QUIC requires --tls-cert and --tls-key` or `--tls-cert and --tls-key are required` | Missing TLS material. |
| `Pier config desktop.adapter and desktop.output_index are mutually exclusive` | Windows adapter and global index mixed. |
| `Pier config desktop.adapter must not be empty` | Empty adapter string. |
| `Pier config desktop.output is valid only with desktop.adapter` | Windows output with global index. |
| `Pier config desktop.output requires desktop.adapter` | Windows adapter-local output without adapter. |
| `platform.multi_monitor.excluded_adapters contains a duplicate adapter` | Duplicate Windows multi-monitor exclude entry. |
| `platform.multi_monitor.allowed_adapters and excluded_adapters overlap` | The same Windows adapter was both allowed and excluded. |
| `platform.multi_monitor.allowed_adapters contains a duplicate adapter` | Duplicate Windows multi-monitor allow entry. |
| `platform.multi_monitor.nvidia_headless_enabled requires exactly one allowed display/stream adapter` | Forced native NVIDIA headless provisioning named more than one allowed adapter. Leave the allow-list empty for startup resolution, or name exactly one adapter. |
| `NVIDIA headless provisioning and platform.iddcx.enabled are mutually exclusive` | Two different dynamic-output providers were enabled at once. |
| `--first-login-timeout-secs must be between 30 and 1800` | Bad Windows first-login timeout. |

## 4. Running and managing the service

### Linux systemd

```sh
sudo systemctl start arcen-pier
sudo systemctl stop arcen-pier
sudo systemctl restart arcen-pier
sudo systemctl reload arcen-pier
sudo systemctl enable arcen-pier
sudo systemctl disable arcen-pier
systemctl is-active arcen-pier
systemctl status arcen-pier --no-pager
journalctl -u arcen-pier -n 200 --no-pager
```

The authoritative JSONL log is `/var/log/arcen/arcen-pier.log`. The logrotate rule rotates daily, at 32 MiB max, keeps up to 100 rotations, compresses old files, creates `0640 root root`, and sends SIGHUP. SIGHUP reopens the managed log, re-resolves logging profile and QoS thresholds, and attempts TLS reload.

Set log level in `/etc/arcen/pier.json`:

```json
{"logging":{"level":2}}
```

Then run:

```sh
sudo systemctl reload arcen-pier
```

`ARCEN_LOG` is still accepted as a fine-grained EnvFilter override. The systemd unit does not set it by default.

### Windows SCM

```powershell
Start-Service ArcenPier
Stop-Service ArcenPier
Restart-Service ArcenPier
Get-Service ArcenPier
sc.exe query ArcenPier
```

Runtime controls:

```powershell
sc.exe control ArcenPier 200  # temporary Level 3 Debug
sc.exe control ArcenPier 201  # reload configured profile and QoS
sc.exe control ArcenPier 202  # reload TLS PEM only
```

Primary logs are `%ProgramData%\Arcen\logs\arcen-pier.log` and `%ProgramData%\Arcen\logs\sessions\arcen-session-agent-<sid>.log`. Windows rotates recognized broker and session logs under `logs\archive`, with `platform.logging.rotate_mb` defaulting to 32 MiB and `logging.retention_days` defaulting to 30 normalized days. If registered, lifecycle mirrors also appear in the Application log:

```powershell
Get-WinEvent -LogName Application -FilterXPath "*[System[Provider[@Name='ArcenPier']]]" |
  Select-Object -First 20 TimeCreated, Id, LevelDisplayName, Message
```

### Reading the logs

Current builds write the broker and session logs as JSONL — one JSON object per
line. Hosts still running an older Pier write a plain tracing line instead
(`2026-08-21T14:10:44.000140Z  INFO arcen::cppipe: ...`), so the commands below
fall back to printing the raw line rather than failing.

```powershell
# Recent activity, raw.
Get-Content 'C:\ProgramData\Arcen\logs\arcen-pier.log' -Tail 30

# Follow live while reproducing a problem.
Get-Content 'C:\ProgramData\Arcen\logs\arcen-pier.log' -Wait -Tail 5

# Readable. `-ErrorAction Stop` is required: ConvertFrom-Json raises a
# NON-TERMINATING error, so without it `catch` never runs and a log line that
# is not JSON floods the console with red instead of printing.
Get-Content 'C:\ProgramData\Arcen\logs\arcen-pier.log' -Tail 30 | ForEach-Object {
  try { $j = $_ | ConvertFrom-Json -ErrorAction Stop
        '{0} {1,-6} {2}' -f $j.timestamp.Substring(11,8), $j.severity, $j.message }
  catch { $_ } }

# Failures only.
Select-String -Path 'C:\ProgramData\Arcen\logs\arcen-pier.log' -Pattern '"severity":"(error|warn)"' |
  Select-Object -Last 20 -ExpandProperty Line

# The newest per-session log. Check this when a session drops but the service
# is healthy: the broker reports only that the connection reset, while the
# session agent names the cause.
Get-ChildItem 'C:\ProgramData\Arcen\logs\sessions' | Sort-Object LastWriteTime -Descending |
  Select-Object -First 1 | Get-Content -Tail 30

# Everything, collected for support.
& "$env:ProgramFiles\Arcen\Pier\arcen-pier.exe" support-bundle --out $env:USERPROFILE\Desktop
```

**If the service will not start, the log may not contain the reason.** Startup
can fail before logging is established, so the newest line in the file can
predate the failed attempt entirely and belong to a previous build. All the
operator sees is `STOPPED` and a service control manager code. Run the Pier in
the foreground instead; it prints the error the service swallows:

```powershell
& "$env:ProgramFiles\Arcen\Pier\arcen-pier.exe" --config 'C:\ProgramData\Arcen\pier.json'
```

That is what identified a configuration written before a later schema field was
added, which reported only `1066/4` from the service control manager.

## 5. TLS

Pier uses an operator-managed PEM for direct QUIC. It never issues, fetches, renews, or rotates certificates at runtime. QUIC always uses TLS 1.3. The shared rustls/aws-lc-rs posture offers two 256-bit TLS 1.3 suites and the X25519MLKEM768 key exchange (ADR 0032); the configuration section lists the nine names `tls.disabled_cipher_suites` still accepts. Disabling every usable suite fails startup.

Certificate requirements: current validity, not a CA leaf, DNS or IP SAN present, `digitalSignature` key usage when key usage is present, `serverAuth` EKU when EKU is present, matching private key, RSA 2048-bit or stronger, P-256, P-384, or Ed25519. SAN-less CN-only leaves are refused.

Linux permissions: key `0600` root-owned, certificate `0644` or stricter. The current package paths are `/etc/arcen/host.crt` and `/etc/arcen/host.key`.

Windows permissions: `%ProgramData%\Arcen\tls\host.key` must have a protected DACL granting full control only to SYSTEM and Administrators. The Windows TLS loader checks this before loading and refuses weak ACLs. Windows certificate store and CNG keys are unsupported.

Rotate by staging both PEM files and reloading:

```sh
sudo systemctl reload arcen-pier
```

```powershell
sc.exe control ArcenPier 202
```

```sh
# macOS Pier (preview)
sudo launchctl kill HUP system/pier.arcen.tech.service
```

A failed reload keeps the last good certificate while it remains valid. Once the active certificate expires, new TLS handshakes are refused. Existing QUIC sessions keep the already negotiated key. There is no plaintext or WSS fallback. On Deck, a certificate trust or name mismatch appears as a connection failure or trust prompt depending on the macOS trust path and Deck security mode.

## 6. Observability

All Pier and Deck canonical logs are JSON Lines schema version 1. Important top-level keys are `schema_version`, `timestamp`, `sequence`, `profile_level`, `profile_name`, `severity`, `role`, `component`, `platform`, `target`, optional `event_id`, optional `event_name`, optional `category`, optional `outcome`, `sid`, `user`, `host`, `peer_addr`, `health_state`, `message`, and `fields`.

Operational profiles are cumulative: 0 Critical, 1 Error, 2 Info, 3 Debug. `HEALTH_SNAPSHOT` event 1806 is emitted at Level 0 every 60 seconds as proof of life.

Level 3 (Debug) records input: on a Windows Pier every key typed in a remote
session (and on a macOS Deck every key it sends), and on every Pier and Deck
every pen button edge and, with Native tablet, every report the forwarded
device sends ([Monitoring § 8](monitoring.md#8-usb-forwarding-records)). It is off by
default; raise it only while testing and lower it afterwards. To check that a
device's traffic crossed one for one, see
[Testing USB forwarding](testing-usb-forwarding.md).

Canonical targets from `shared/telemetry/src/names.rs` are `arcen::auth`, `arcen::display`, `arcen::hid`, `arcen::health`, `arcen::media`, `arcen::net`, `arcen::session`, and `arcen::telemetry`. Additional verified product targets include `arcen::tls`, `arcen::capenc`, `arcen::eventlog`, `arcen::cppipe`, `arcen::ui`, and `arcen::audio` in existing monitoring docs and host modules.

Key lifecycle event IDs:

| ID | Name | Meaning |
| --- | --- | --- |
| 1000 | `SERVICE_START` | Pier process running. |
| 1001 | `SERVICE_STOP` | Clean stop; `reason_class` `host_shutdown` when the host confirms shutdown or restart, `clean_shutdown` otherwise. The Mac service receives the same signal for both and reports `clean_shutdown`. |
| 1002 | `SERVICE_FAILED` | Startup or runtime failure. |
| 1100 | `SESSION_AUTH_OK` | OS authentication and identity binding succeeded. |
| 1101 | `SESSION_AUTH_FAIL` | Authentication failed. |
| 1102 | `SESSION_STREAM_START` | Media/input streaming active. |
| 1103 | `SESSION_END` | End of an attachment. Windows reports `signed_out` or `host_shutdown` when Windows ends a session under a live Deck. Linux reports `signed_out` when the launcher confirms the joined login session ended, `host_shutdown` when the host is shutting down, or `service_stop` on a service stop without shutdown evidence. A Mac desktop agent stopped during streaming records `failed`: the signal alone cannot distinguish sign-out from shutdown. |
| 1104 | `SESSION_INTERRUPTED` | Transport or component failure. |
| 1108 | `RESUME_HOLD_ENDED` | A desktop held for its Deck's resume was let go without a resume; `reason_class` says why (`resume_window_expired`, `resume_refused`, `native_session_ended`, `same_user_reattached`, `fresh_sign_in`, `pier_stopping`, `owner_failed`, `other_product_client`, `other_product_started`, `desk_took_over`), `held_ms` for how long. |
| 1109 | `SESSION_HANDOVER` | What became of a sign-in to a desktop that another connection or account held, and of a confirmed change of account; `reason_class` says which (`reused_desktop`, `remote_busy`, `state_unknown`, `switch_unsupported`, `switch_offered`, `switch_in_progress`, `switch_cancelled`, `switch_stale`, `switch_expired`, `switch_rejected`, `logout_requested`, `logout_vetoed`, `logout_timed_out`, `logout_failed`, `logout_completed`, `new_login_failed`), `attachment` how the Deck came (`connect`, `transport_resume`, `account_switch`, `login_handover`) and `remote_client` which client a refusal names (`arcen`, `foreign`, or `owning_product` for the client of the product that holds the desktop). A logout request is never logged as a completed logout. |
| 1110 | `SESSION_PREAUTH_END` | A connection ended before its client sent a sign-in; not a failed sign-in. `reason_class` `connection_test` (a Deck's connection test), `client_closed` or `connection_lost`. Linux Pier. |
| 1200-1204 | Display events | Display arm, restore, degraded restore, failed restore, watchdog restore. |
| 1300-1301 | CP events | Windows Credential Provider logon outcome. |
| 1400-1404 | TLS events | Active, expiring, reloaded, reload failed, expired. |
| 1805 | `EFFECTIVE_PROFILE` | Active log profile selected or changed. |
| 1806 | `HEALTH_SNAPSHOT` | 60-second proof of life. |

Healthy successful login trace, simplified:

```json
{"event_id":1000,"event_name":"SERVICE_START","target":"arcen::health","fields":{"component":"pier"}}
{"event_id":1400,"event_name":"TLS_CERTIFICATE_ACTIVE","target":"arcen::tls","fields":{"source":"pem"}}
{"event_id":1100,"event_name":"SESSION_AUTH_OK","target":"arcen::auth","fields":{"auth_method":"password","identity_binding":"pam_or_sid"}}
{"event_id":1200,"event_name":"DISPLAY_ARMED","target":"arcen::display","fields":{"display_backend":"...","policy":"...","changed":true}}
{"event_id":1102,"event_name":"SESSION_STREAM_START","target":"arcen::session","fields":{"encoder":"native-nvenc","codec":"h264","chroma":"yuv420","width":1920,"height":1080}}
```

Interpretation: service started, TLS material loaded, OS authentication succeeded, display ownership was armed if needed, and the encoder produced a media plan. Compare `sid` across records to follow one session.

## 7. Troubleshooting

Symptoms, causes and fixes — cannot connect, sign-in refused, black screen,
lag, colours, pen, keyboard, audio, clipboard, USB, displays, and a Pier that
will not start — are in [Troubleshooting](troubleshooting.md). Its
[macOS Pier section](troubleshooting.md#macos-pier-preview) says where each
macOS Pier log is and how to read it. Every code the
Pier logs or sends a Deck is explained in [Error codes](error-codes.md).

The fastest first step for any connection problem needs no password: on the
Deck, **Test connection** in a connection's **⋮** menu or the connection form, or
`arcen-deck diagnose <host>` from a terminal. It checks name resolution, UDP
18444 with a real QUIC handshake, the certificate against the identity the
Deck remembers, the Pier's greeting before sign-in, the path MTU and the round
trip. It sends no user name or password, so it never counts towards sign-in
throttling or an account lockout, and it is not a failed sign-in: the Linux
Pier logs `SESSION_PREAUTH_END` (1110) with `stage` `await_auth_response` and
`reason_class` `connection_test` (older Decks are recognised too). Any
other client that leaves before signing in is `client_closed` or
`connection_lost`. A burst of those from an unknown address is someone probing
the port.

## 8. Upgrade and rollback

### Linux

Back up before upgrade:

```sh
sudo cp /etc/arcen/pier.json /etc/arcen/pier.json.before-upgrade
sudo cp -a /etc/arcen/host.crt /etc/arcen/host.crt.before-upgrade
sudo cp -a /etc/arcen/host.key /etc/arcen/host.key.before-upgrade
```

Upgrade with the current deployment script or replace binaries only while stopped. Deploy Pier and helpers together. Old capenc binaries can fail the READY protocol.

```sh
sudo systemctl stop arcen-pier
# install new files
sudo arcen-pier validate-config --config /etc/arcen/pier.json
sudo systemctl start arcen-pier
```

Rollback by stopping the service, restoring the previous binary set and config, validating, and starting. Preserve TLS material, logs, and support bundles unless decommissioning.

A Pier refuses a `pier.json` key it does not know. Before going back to an
earlier release, remove the keys you added that it does not know; for
0.23.0 those are `platform.session.login_display` and
`platform.session.default_desktop_from` (see
[Matching the site's X display number](#matching-the-sites-x-display-number)),
then run `arcen-pier validate-config` with the earlier binary.

**Host speakers go silent by default after this upgrade.** Earlier Linux
Piers ignored `audio.local_playback`. From this release the Linux Pier
honours it, and its default is `muted`, including in an existing
`/etc/arcen/pier.json` that does not name it: during a session every sink of
the session user's audio server except Arcen's own is muted, so nobody beside
the host hears the remote user. A host that cannot prove that silence
refuses the session and the Deck is told "The host could not mute its own
speakers". The installer prints a NOTE saying so when it replaces a Pier
older than 0.17.0 and the configuration does not name the key. To keep the
host's speakers playing, opt out before or after the upgrade:

```json
"audio": { "enabled": true, "compressed": true, "local_playback": "audible" }
```

then `sudo arcen-pier validate-config --config /etc/arcen/pier.json` and
restart the service. See [Local playback](pier-configuration.md#local-playback).

**Native tablet after a kernel update (Rocky Linux/RHEL).** USB passthrough
(Native tablet and device forwarding, unless disabled) uses the distribution's in-tree USB/IP controller `vhci-hcd`,
which Rocky Linux and RHEL ship only in `kernel-modules-internal`, one package
per kernel release ([ADR 0020](../adr/0020-linux-native-tablet-in-tree-vhci-hcd.md);
Red Hat labels the package internal and unsupported). With
`--usb-passthrough`, the installer installs it for the kernel running at install time, with GPG checking on, and checks
that the module is signed by the kernel's own key; `--no-native-tablet-modules`
skips it. dnf does not install it for a new kernel, so after a kernel update
and reboot install the matching package:

```sh
sudo dnf --enablerepo=devel install kernel-modules-internal-$(uname -r)
```

For a Rocky kernel whose point release has moved on, the package is in the
vault (`https://dl.rockylinux.org/vault/rocky/<release>/devel/<arch>/os/Packages/k/`);
running the installer again finds it. The Pier logs the exact command at
start, and `arcen-pier validate-config` prints it. The Pier loads `vhci-hcd`
once, when it starts: after installing the package on a host whose Pier is
already running, restart the Pier (or run `modprobe vhci-hcd`).
`validate-config` says whether the module is loaded, or installed but not
loaded.
`--uninstall` and `--no-usb-passthrough` remove the package only if the
installer installed it.

### Windows

Back up `%ProgramData%\Arcen\pier.json`, `%ProgramData%\Arcen\tls`, and any display/timezone recovery journal before replacing Windows binaries. Stop the service first:

```powershell
Stop-Service ArcenPier
```

Credential Provider DLL replacement may require unregistering and rebooting because LogonUI can keep the DLL loaded. Use the owned CP uninstall script for the installed mode. Do not edit unrelated Credential Provider registrations.

Rollback service and firewall:

```powershell
Stop-Service ArcenPier -ErrorAction SilentlyContinue
sc.exe delete ArcenPier
Remove-NetFirewallRule -DisplayName 'Arcen Pier QUIC 18444' -ErrorAction SilentlyContinue
```

Preserve `%ProgramData%\Arcen\tls` and logs unless the host is being decommissioned.

**Host speakers go silent by default, and the session locks when the Deck
leaves (Windows, from the next release after 0.20.2).** Earlier Windows Piers
ignored `audio.local_playback`. The Windows Pier now honours it, and its
default is `muted`, including in an existing `pier.json` that does not name
it: during a session every output device is muted, so nobody beside the host
hears the remote user, and a host that cannot prove it refuses the session
("The host could not mute its own speakers"). To keep the speakers playing,
set `"local_playback": "audible"` in the `audio` section and restart the
service (see [Local playback](pier-configuration.md#local-playback)). When a
Deck leaves for good, the Pier now locks the session it joined instead of
leaving it unlocked at the desk; the session itself keeps running (see
[Windows console policy](../architecture/windows-console-policy.md#when-the-deck-leaves)).

### macOS (preview)

Upgrade and roll back by installing the other version's package
(`ArcenPier-<version>.pkg`) with Installer.app, or from Terminal as in
[Installation](../install.md). The package stops the running Pier first and
keeps `/Library/Application Support/Arcen` (`pier.json` and the host
identity), the logs and the privacy approvals.

From 0.23.1 a package installs its own version over a newer one too, and an
install that could not lay down its own files fails, naming them, instead of
reporting success. Packages up to and including 0.23.0 skip every component
when a newer Pier is installed: the installer exits 0 and the receipt names
the older version, but the newer Pier keeps running. To go back to one of
those, remove the newer Pier first (without `--purge`, which would also
delete the identity Decks have pinned), then install the older package:

```sh
sudo "/Applications/Arcen Pier.app/Contents/Resources/uninstall.sh"
sudo ARCEN_ALLOW_COMMAND_LINE_INSTALL=1 installer -pkg ArcenPier-0.23.0.pkg -target /
```

Confirm the version on disk, not only the receipt:

```sh
pkgutil --pkg-info pier.arcen.tech | grep version
defaults read "/Applications/Arcen Pier.app/Contents/Info" CFBundleShortVersionString
```

## 9. Security posture for admins

| Area | Current posture |
| --- | --- |
| Network | Direct QUIC UDP 18444 inbound to Pier. No mTLS, OIDC, or MFA in current product scope. Restrict it to trusted client networks. Legacy TCP 18443 must remain closed. |
| Linux privilege | `arcen-pier.service` runs as root for PAM/logind/session launch, Xorg ownership, uinput, and helper supervision. User desktop work moves into the authenticated user session. |
| Linux polkit | A remote desktop gets polkit's remote (`allow_any`) answers, never the console's (`allow_active`): Arcen's rule `/etc/polkit-1/rules.d/05-arcen-remote-session.rules`, checked with `pkcheck` before every desktop is handed over. polkit older than 0.106 cannot be given the rule; X11 desktops there keep the console's polkit rights (logged as `SECURITY:`). |
| Linux SELinux | The Pier and its launcher run as `unconfined_service_t`; the session user's desktop runs in the context `pam_selinux` assigns (by default `unconfined_t`). The installer's `arcen` module adds the one transition that needs; see [Linux Pier under SELinux](../security/linux-selinux.md). |
| Windows privilege | `ArcenPier` runs as LocalSystem for service control, `LogonUserW`, Credential Provider coordination, display mutation, recovery, and user-session process creation. |
| Credential Provider | Additive provider for remote first login and unlock. It must be signed for production. It does not disable Microsoft's password provider. Autologon must remain disabled. |
| Session agent | Runs in the authenticated user session. It handles clipboard APIs and per-session capture/control IPC. LocalSystem brokers TLS/auth and relays bounded frames. |
| TLS keys | Operator-managed PEM. Windows refuses private keys without restrictive DACL. Linux requires root-owned restrictive files. Self-signed certificates issued by either installer are valid for 825 days; ordinary installer upgrades reissue only positively classified unmarked legacy-Arcen pairs over the existing key, preserving SANs, and leave operator self-signed or CA-issued material alone. Same-key renewal uses the host-cert helpers (`new-host-cert.ps1 -Renew`, `arcen-pier new-host-cert --renew`, or `arcen-new-host-cert --renew`); installer `--force` is a trust-changing key replacement. |
| Password attempts | Every Pier (Linux, Windows, macOS) applies the shared `arcen_session::auth_throttle` back-off: three free failures per source address (IPv6 by /64) and per account name (case- and `DOMAIN\`/`@realm`-insensitive), then a refusal without checking the password, with a wait doubling from 2 s to 5 min; a success clears the address's count, an account's failures expire after 15 min without another; at most two checks in flight per address or account; state is per Pier process and in memory (up to 65,536 keys; a key that is backing off is never dropped to make room, so a flood that fills the table delays new sign-ins instead). Only a credential or account the OS refused counts (PAM `authenticate`/`acct_mgmt`, `LogonUserW`); a verifier timeout or outage does not, and the Deck is told that the host could not check the password and that it may be right (the shared `arcen_session::credential_check` words), never that it was wrong. The Deck is told "too many failed sign-ins; wait a few minutes before trying again", and the Pier logs `SESSION_AUTH_FAIL` with `reason_class=too_many_attempts`. The back-off also lets anyone who can reach the port delay one account's sign-in by failing on purpose; it is not a lockout. Configure `pam_faillock` (Linux) or the account-lockout policy (Windows) for one. The Deck has 15 s to send each handshake message and 60 s to answer the sign-in prompt on every Pier (10 min when a disclaimer is shown); the OS has 30 s to check the password, after which the attempt fails without counting against anyone. At most 16 connections wait at the prompt at once on Linux and Windows (on macOS, one per agent sign-in slot, three), and at most two of them from one source address (IPv6 by /64); a third connection from that address is refused before TLS. On macOS the TLS handshakes themselves take those limits (16 at once, two per address, side by side) before a Deck reaches one of the three slots. Because a UDP source address can be forged, every Pier first sends a QUIC Retry (one extra round trip, which a forger cannot answer) to a connection from an address that already holds a place, and to every new connection once half the places are held. |
| Logs and support bundles | Sensitive operational data. Bundles pseudonymize selected identities but are not anonymous. Protect them in storage and transit. |
| Known gaps | SEC-364 arbitrary live resize still depends on a retarget-capable display backend; Windows headless multi-monitor requires display paths supplied by hardware, the hypervisor, or a separately installed signed virtual-display driver; Linux Wayland serves Speed, Grading and HDR only where qualification proves them (see [Which desktop a Linux Pier serves](#which-desktop-a-linux-pier-serves)). |

## Proving a host actually streams

Service state and a healthy log together still do
not prove a host delivers video. To prove that end to end, run a real Deck
session from a Mac with the macOS Deck's command-line smoke (it speaks the
product's QUIC transport and the full handshake, without a window):

```sh
"/Applications/Arcen Deck.app/Contents/MacOS/arcen-deck" media-smoke <host-ip> \
  --username <account> --credentials-stdin --pipeline auto
```

It prints the host's hello (`codec`, `encoder`, `active_pipeline`, the
session colour) and the frames it decodes, and exits non-zero if the session
fails or no frame arrives. Check `encoder` rather than assuming: `native-nvenc`
is the hardware path, and a fallback to software encode shows here rather than
silently.

A low frame count against a long collection window is not by itself a fault —
an idle desktop legitimately produces few frames. Drive some screen motion
before reading anything into the rate.

## Sessions, RDP and account switching (Windows)

Windows shows one interactive desktop on the physical display at a time, and
the capture pipeline can only duplicate that display's adapter. Everything
below follows from those two facts.

### What the Pier does with an existing session

When an account authenticates, the Pier looks at every WTS session on the
machine and picks one of four outcomes:

| what it finds | what it does |
| --- | --- |
| the console is already this account's, unlocked | attaches to it |
| the console is already this account's, locked | unlocks it through the credential provider |
| the console is at the sign-in screen and the account has no session | signs it in through the credential provider |
| the console is at the sign-in screen and the account has a session **elsewhere** | **moves that session onto the console**, then attaches |

The last row is the case an administrator meets first, because installing the
Pier usually means signing in over RDP. Closing an RDP client does not end the
session: Windows parks it as *disconnected* and puts the physical console back
at the sign-in screen, in a different session. The account's desktop is still
there, just not on the display Arcen can capture.

The Pier moves it, using `WTSConnectSessionW` — the same operation as
`tscon <id> /dest:console`. The session id does not change; only the station it
is displayed on. Applications keep running and nothing is signed out.

Two things make this safe rather than a free-for-all:

- **It never displaces anyone.** The console must be at the sign-in screen with
  no user on it. An account signed in *and attached* somewhere is left alone.
- **It only ever moves a session the account owns**, proved by matching the
  session's user token to the authenticated account before the move.

A session that is merely *disconnected* is treated as holding no display,
whoever it belongs to, which is why a machine two people share keeps working
after both have signed in once. Windows takes the same view — RDP will sign a
second user in over a disconnected session.

A session that cannot be attributed to an account always blocks, in any state.

### After a move, expect a lock screen

Windows locks a session when it is disconnected, so a moved session usually
arrives at the console **locked** and is unlocked through the Arcen Credential
Provider. That needs the provider to be installed and the machine to have
rebooted since. If the log says `no Arcen Credential Provider became ready at
the console`, the move worked and the unlock did not — check the provider, not
the session logic.

### Reading the log when a sign-in is refused

Every bind decision records the whole topology, so the shape of the machine
does not have to be reconstructed afterwards:

```
moving the account's existing session onto the physical console
  source_session=1 console_session=2
  topology=console=2 glass=2 sessions=[0:disconnected/locked/proto0
  1:disconnected/user/locked/proto0 2:connected/locked/proto0 ...]
```

- `console` is `WTSGetActiveConsoleSessionId()`.
- `glass` is the `GlassSessionId` registry value. Microsoft documents this as
  the correct way to find the physical display when RemoteFX/vGPU is in use,
  because the ordinary checks report a remote session as local. On an NVIDIA
  vGPU host the two disagreeing is worth investigating.
- each session reads `id:state[/user][/locked|/unlocked]/protoN`.

`protoN` is `WTSClientProtocolType`. Do not read it as "this session is
remote": it describes the client currently attached, so a disconnected RDP
session reports `proto0` exactly like the console does. Whether a session is on
the physical display is decided by its id matching `console`, and nothing else.

### How long a disconnected session holds the display

The host keeps display authority for `auth.reconnect_window_secs` after a
client drops, so the same client can resume without signing in again. Until it
expires, another user is told the display is owned. The default is 180 seconds;
raise it if unreliable networks matter more than fast switching, lower it to 0
to disable resume entirely.

On a Linux Pier the **same user** does not have to wait: signing in again
with the account's password (from the same or another Deck) takes the
detached session over at once and reattaches to the same desktop; the
dropped Deck can then no longer resume it and is told why. If the dropped
Deck has not timed out yet (its connection is silent but open), the new
sign-in proves it silent within about 3 s and takes over the same way; a
Deck that is still connected and answering keeps the session. Another user
is still refused until the window ends. With a sign-in disclaimer
configured, the sign-in is shown it and must acknowledge it first; a 0.23.x or
older Deck cannot read it during a hold and is refused until the window
ends.

A Windows Pier does the same for its signed-in Windows session: the same
account signing in again takes over a detached session at once, and proves a
silent but still open Deck connection gone within about 3 s (the Deck process
was killed, or its network vanished) instead of waiting out the resume
window. The new sign-in then starts its own session agent on the same Windows
desktop; on a measured host the first picture arrives about 18 s after the old
Deck died, against about 11.5 s for an ordinary sign-in. A still-connected
Deck of the same account keeps the display, and another account is refused.

## Display modes

Deck has three Settings → Displays choices. They are client preferences, not
separate host products. Match My Layout negotiates one independently tagged
region stream per display (up to four) when the host can prove the complete
requested topology. Admission is atomic: a host either serves the whole layout
or fails with an actionable reason; it never silently falls back to one display.

| Deck mode | What Deck asks for | Linux + NVIDIA display guard | Windows + NVAPI-capable NVIDIA | Windows without the NVAPI retarget path |
| --- | --- | --- | --- | --- |
| Match my layout | Every active Mac display, up to four, with fixed topology for the attachment. | Available when `multi_monitor.enabled` is true, an NVENC-capable path is selected, and startup discovery or an explicit `platform.multi_monitor.heads` override supplies usable NVIDIA heads. The host provisions the first N heads headlessly. | Available from already-active Windows paths after startup selects an eligible NVIDIA/NVENC adapter, or from unused native NVIDIA display IDs when `nvidia_headless_enabled` resolves true. NVIDIA provisioning is journalled before the first EDID write, re-probed before planning, and committed or rolled back with the physical output transaction. Fixed-mode non-NVIDIA outputs may use OpenH264 at h264/yuv420; full-color 4:4:4 still requires NVENC. A fixed-mode output (a GeForce, a dummy plug) whose own mode is one row or column short of the Deck's display at the same refresh (2560×1439 for 2560×1440) is applied exactly: the desktop runs at that mode, unscaled, and its stream adds one black row or column (the media plan says `stream_padded_to_even`). | Older or disabled hosts fail the complete Match My Layout request; display changes require reconnect. |
| Primary display only | The primary client display at its fullscreen presentation size. | Works. The stream does not follow the Deck window. | Works. The stream does not follow the Deck window. | Works. The stream does not follow the Deck window. |
| Windowed | One stream that follows the Deck app window. | Works only when the session holds a display guard and ServerHello reports `supports_display_update:true`. | Works when ServerHello reports `supports_display_update:true` and `device_capabilities.display_resolution.resize.available:true`. | Does not resize the remote desktop. The session starts at the initial primary-display size, then Deck cannot retarget it as the window changes. |

The **fullscreen presentation size** is the client display's logical size minus
the macOS safe-area insets, encoder-aligned. It is not the raw panel size. A
fullscreen window on a notched Mac is laid out below the notch, so a 14"
MacBook Pro reporting a 1800x1169 mode presents 1800x1130. Pinning to the panel
size instead made the Deck aspect-fit the stream into the shorter viewport,
which downscaled the remote desktop by about 3% and added letterbox bars either
side — a visible break of Arcen's 1:1 pixel-accuracy promise. Deck logs the
decision in `macOS display mapped to stream resolution` (`presentable`,
`safe_area_*`), in `pinned session sized to the fullscreen presentation area`,
and in `deck viewport geometry`; those three lines together show whether a
session is 1:1. With HiDPI streaming enabled the pinned request is the
backing-pixel presentation size instead.

Settings → Displays → Notch area lets the user take the whole panel instead of
the safe area. macOS gives a *standard* fullscreen window only the safe area and
offers no public API to change that, so Arcen hides the menu bar and Dock and
places a borderless window over the full screen frame
(`covering the main screen for notch fullscreen` logs the requested and applied
frames). Both settings are 1:1; the choice is whether the notch strip is black
or shows remote pixels that the notch itself partly covers. In notch mode the
menu bar and Dock auto-hide rather than disappear, so the pointer at the top
edge still reveals the menu — otherwise a user in a pinned session would have no
way to reach Connection → Disconnect (`Ctrl`+`Option`+`F12`).

Settings → Displays → Remote UI scale controls how large the remote desktop's
own interface is. Windows derives its recommended scaling from the display's
DPI, and the host takes that from the physical size in the EDID it synthesises,
which comes from the client's reported millimetres. Automatic reports the real
panel, so a Retina client asks for a very large remote UI; a fixed percentage
advertises `pixels * 25.4 / (96 * percent / 100)` millimetres instead. The
percentage is *apparent* size: a HiDPI request carries twice as many pixels per
point, so the Deck doubles the advertised percentage to keep the same physical
result. This changes the remote desktop's layout only — the stream stays 1:1.
Windows offers each display only fixed steps (100, 125, 150, 175, 200, 225,
250, 300, 350, 400, 450 and 500%) and caps them by the display's size, so the
Windows Pier sets each display, found by its stable adapter and target rather
than its `\\.\DISPLAYn` name (Windows renumbers those while it applies a
layout), to the nearest step that display offers, verifies it with
`GetDpiForMonitor`, and reports the requested and applied scale in its hello:
125% on a 1.5× Retina display asks for 187.5% and gets 175%; 250% asks for
375% and gets 300%, the most Windows offers a 2880×1800 display. The Deck
names a display shown at another scale than asked.
A Linux Pier serving a headless Wayland desktop reads the same rule back for
each virtual output (96 DPI is 100%) and sets the nearest scale GNOME offers for
that output's mode — 100% or 200% unless fractional scaling is available,
halfway taking the smaller. On Xorg the millimetres only reach the synthesised
EDID of a single-head session, and GNOME there applies its own 200% threshold,
so the working lever on Xorg remains HiDPI streaming — off gives roughly twice
the apparent interface size of on.

A host that cannot set the requested mode serves what it can, and Deck now says
so inside the spare black area rather than leaving a small desktop unexplained:

```text
Host could not set 1792x1120; it is serving 1280x800
(change-display-settings-ex-temporary-fallback).
Windowed resize is unavailable: live resize requires an exact display lease.
```

That is the SEC-364 / DISPLAY-380 capability limit, not a client bug: without
the NVAPI custom-timing path the host can only pick from the modes the display
driver already offers. The stream is still presented 1:1 — centred rather than
bottom-anchored once the gap is bigger than a notch strip.

**Remote UI scale applies to Windows hosts and Linux Wayland hosts.** It works
by advertising a physical size: Windows derives its recommended scaling from the
resulting DPI, and a Linux Pier on a headless Wayland desktop sets each virtual
output to the nearest scale GNOME supports for it. A GNOME session on Xorg
exposes just 100% and 200% and decides between them itself, so on Xorg the
working lever is HiDPI streaming: off gives roughly twice the apparent interface
size of on.

### Headless and virtual display prerequisites

Arcen does not bundle, install, or maintain a Windows virtual-display driver.
Pier consumes display paths that the operating system already exposes.

- **Linux with NVIDIA:** the dedicated Xorg provider can create headless
  NVIDIA heads through the driver's `ConnectedMonitor` and `MetaModes`
  configuration. Empty `platform.multi_monitor.heads` lets Pier discover and
  rank the NVIDIA head roster at service start; a non-empty list is an
  administrator override, not an already-active display count — see "Linux
  multi-head capacity" below. The selected Quadro/datacenter/vGPU profile and
  its NVIDIA license must permit the requested heads and encoder workload.
- **Windows with native NVIDIA outputs:** on supported Quadro/datacenter/vGPU
  profiles, Pier can turn unused NVIDIA display IDs into monitors by writing a
  bounded Arcen EDID. This is not IddCx and installs no driver. Startup selects
  one eligible streaming adapter from `allowed_adapters`/`excluded_adapters`;
  that adapter owns the remote displays, capture, and NVENC. A recovery journal
  and watchdog are armed before the first EDID write.
- **macOS Pier development host:** when enabled and native checks pass, the host
  creates one session-owned virtual display per Deck display and arranges those
  displays to match the Deck request.

Inspect that capacity from the interactive console before enabling it:

```powershell
& "C:\Program Files\Arcen\Pier\arcen-pier.exe" nvapi-inventory --json
```

The report must show inactive `spare_display_ids` with one-bit `output_id`
values on the selected adapter. An output-mask bit without a display ID is not
provisionable. `targetAvailable=false` before the EDID is expected; the
transaction requires it to become available and active before planning.
- **Windows with physical or hypervisor outputs:** Pier can use attached paths
  reported by CCD/DXGI, including outputs supplied by a hypervisor display
  device and its signed guest driver. `QueryDisplayConfig(QDC_ALL_PATHS)` must
  expose at least as many targets as Deck requests.
- **Windows with an external virtual-display driver:** an administrator may
  separately install a reputable, appropriately signed IddCx/indirect-display
  driver. Arcen can consume the resulting Windows display paths, but it does
  not distribute, endorse, configure, service, or roll back that driver. Driver
  trust, Secure-Boot compatibility, updates, and recovery remain the
  administrator's responsibility.

Microsoft Basic Display Adapter cannot invent another target. It can drive only
the paths supplied by the underlying device/hypervisor. Likewise, RDP's
Microsoft Remote Display Adapter belongs to the RDP session and is not a
general display provider that Arcen can reuse for its console/direct session.

Set `multi_monitor.max_monitors` only when policy or attached-output
truth requires a lower ceiling. A one-output software host may advertise one
monitor and work in Primary Display Only mode, but it must not claim two-monitor
Match My Layout. Windows native NVIDIA headless mode is clamped to the
hardware-validated safe provider maximum, currently two monitors.

### Linux multi-head capacity

A headless NVIDIA GPU has no attached displays, so there is no "currently
active head" count for Pier to read. `nvidia-xconfig --query-gpu-info` reporting

```text
Number of Display Devices: 0
```

is the expected, healthy state on such a host, and it says nothing about how
many heads a session can provision. The driver still owns a fixed set of output
heads, which the dedicated Xorg server's `Option "ConnectedMonitor"` synthesizes
as connected. The X log states that capacity directly:

```text
(--) NVIDIA(0): Valid display device(s) on GPU-0 at PCI:6:16:0
(--) NVIDIA(0):     DFP-0
(--) NVIDIA(0):     DFP-1
(--) NVIDIA(0):     DFP-2
(--) NVIDIA(0):     DFP-3
```

Pier therefore treats `platform.multi_monitor.heads` as an administrator
override over that capacity. Empty means discover automatically: Pier starts a
short Xorg probe, ranks clocked outputs first by maximum pixel clock, then
connected outputs without a clock in index order, and caches the result at
`/run/arcen/sessions/discovery/nvidia-heads.json`. The cache records the boot
and a key of the Pier build, the Xorg binary and the probe configuration; a
Pier restarted in the same boot with the same key reuses it and starts no
probe. The probe runs on the first free virtual terminal (an Xorg server on
`seat0` always activates its terminal), is stopped with `SIGTERM` so it hands
that terminal back in text mode, and the Pier then brings back the terminal
that was in front before it, unless another terminal than the probe's is in
front by then. A non-empty list skips
startup discovery and becomes the ordered ceiling, for example
`["DFP-0","DFP-1","DFP-2","DFP-3"]`. Pier provisions the first N heads for
an N-monitor request. Deck always sends a complete 1..=4 active layout; the
host does not need the heads to exist beforehand. Narrow the list only to
reserve heads for another workload on the same GPU.

Each provisioned head becomes its own RandR output. NVIDIA names RandR outputs
after the connector, not after the `DFP-N` token used in
`ConnectedMonitor`/`MetaModes`: `DVI-D-N` on a GRID vGPU, `DP-N` or `HDMI-N`
on a physical board, where a DisplayPort++ connector also carries a TMDS
`DFP`, so the indices need not line up. `session::randr_verify` therefore
matches an output to a head only by the names the driver itself gives each
display device, read over NV-CONTROL from the session's X server (the
`DFP-N` and RandR names `nvidia-settings --query dpys` lists); an output or
head the driver did not name refuses the session. Verified on a
`GRID V100D-16Q` vGPU (driver `570.172.08`) for one, two, three, and four
simultaneous heads, including a real three-display Mac layout:

```text
Screen 0: minimum 8 x 8, current 7024 x 2560, maximum 30720 x 17280
DVI-D-0 connected primary 3024x1964+0+0 ...
DVI-D-1 connected 2560x1440+3024+0 ...
DVI-D-2 connected 1440x2560+5584+0 ...
```

Two driver behaviours make verification mandatory rather than optional, and
`session::randr_verify` fails a session closed on both:

- A per-head mode the driver cannot honour is dropped **silently**. The
  remaining heads are then re-centred inside the `Virtual` framebuffer, so the
  server comes up "successfully" with a different layout than was planned. Pier
  avoids the mode-pool problem entirely by driving every head at
  `nvidia-auto-select` and stating the exact client raster as `ViewPortIn`; no
  EDID override or synthetic EDID blob is used, required, or shipped.
- `ViewPortIn` is the head's extent *in the X screen*, so under a `Rotation=`
  clause it is post-rotation. A layout whose bounding box exceeds the `Virtual`
  size is clamped and re-centred instead of refused.

If a requested head count cannot be applied exactly, setup fails atomically
rather than serving a layout the client did not ask for.

For Windowed complaints, check display resize capability, not encoder capability.
Live resize is gated by the display backend. On Windows, the host publishes the
decision in `ServerHello.device_capabilities.display_resolution.resize`:

```json
{
  "available": false,
  "reason": "display_backend_cannot_retarget",
  "explanation": "display backend cannot retarget because it did not prove NVAPI custom timings with verified rollback capability",
  "mechanism": "none",
  "scope": "none"
}
```

If `available` is `false`, Windowed cannot resize that remote desktop. A host
using Microsoft Basic Display Adapter or another backend without the NVIDIA
NVAPI custom-timing path is expected to land here for arbitrary window sizes.
This is the same operational condition tracked as **SEC-364** for GRID vGPU:
resize is unavailable and the visible symptom is black bars rather than a
refused session. Do not treat `native-nvenc` in `encoder_backend` as proof that
Windowed resize will work; live resize is reported by `supports_display_update`
and the `display_resolution.resize` capability.

The Windows display code sets `retarget_capable` only after an exact display
lease with an `nvidia-nvapi-*` backend and
`nvapi-purge-plus-set-display-config-exact` (`hosts/windows/src/display.rs:941-943`).
The Windows resize capability reports `nvapi_custom_timing` and
`arbitrary_custom_timing` only when that NVAPI retarget path is available
(`hosts/windows/src/session.rs:2585-2590`, `hosts/windows/src/session.rs:2603-2616`).
If a live resize is attempted without that proof, `retarget_exact` fails with
`live display backend did not prove NVAPI retarget and rollback capability`
(`hosts/windows/src/display.rs:625-628`).

## Sharing a display (Windows)

What is specific to the Windows Pier; the rules every Pier follows are in
[Sharing a display through the paired broker (every Pier)](#sharing-a-display-through-the-paired-broker-every-pier).

- **Where it runs.** In the broker service, in session 0. It never captures,
  converts or encodes for a share: a share is the operator's own encoded records
  (access units, canvas operations, refinement, the cursor and the session's
  audio), taken from the operator connection's own lanes after the operator's
  record is queued, and sent a second time to the paired broker. The operator's
  stream is unchanged and never waits for a share.
- **The key.** `sharing` is in `%ProgramData%\Arcen\pier.json`. The service reads
  the file and the paired-broker file for the identity it serves now, from a
  thread of its own; a replaced key is followed without a restart.
- **A single display** (no Match My Layout) is shared as display 1.
- **Ends.** A lock or a sign-out of the Windows session, the agent ending and the
  service stopping end the shares, and the Deck is told why before its terminal
  Close.
- **Pairing.** A broker that paired before this version pairs again: the pairing
  now records the address it came from.

## Choosing which GPU encodes (Windows)

On a host with more than one GPU, which card streams is an explicit operator
decision. Capture and NVENC stay on the selected adapter; Arcen does not
cross-copy a desktop from one GPU merely to encode it on another. Use
`excluded_adapters` to reserve GPUs for non-Arcen work; use `allowed_adapters`
only when the streaming set must be positively restricted.

### 1. List what the host actually has

Run this **in an interactive session on the host** — an RDP or console logon, not
a service or a remote shell. Windows only enumerates display outputs inside a
session with a desktop, so a run from SSH or a scheduled task without
`/IT` reports no outputs and is misleading:

```
"C:\Program Files\Arcen\Pier\arcen-pier.exe" diagnose-host
```

```
[0] Microsoft Basic Render Driver kind=MicrosoftBasic pci=1414:008c vram=0 MiB ... nvenc_candidate=no
  output 0 global=Some(0) device=\\.\DISPLAY1 attached=true primary=true rect=1280x800@0,0

[1] NVIDIA GRID RTX6000-8Q kind=Hardware pci=10de:1e30 vram=9530 MiB ... nvenc_candidate=yes
  output 0 global=Some(1) device=\\.\DISPLAY6 attached=true primary=false rect=1800x1168@1280,0

[2] NVIDIA GRID V100D-16Q kind=Hardware pci=10de:1db6 vram=15270 MiB ... nvenc_candidate=yes
  output 0 global=Some(2) device=\\.\DISPLAY2 attached=true primary=false rect=1800x1168@3080,0

Recommended: NVIDIA GRID RTX6000-8Q output 0 (\\.\DISPLAY6) - same-adapter direct
NVENC candidate; non-primary/lower-tier adapters are preferred
```

What matters per adapter:

| Field | Meaning |
| --- | --- |
| `nvenc_candidate=yes` | This adapter can encode in hardware. `no` means the session uses OpenH264 if software limits permit. |
| `attached=true` | It owns a desktop output. An adapter with `outputs: none` cannot be captured. |
| `vram` | Used to rank candidates: **less VRAM ranks first**, so the recommendation prefers the weaker card. |
| `primary=false` | Non-primary outputs rank ahead of the primary. |

`Recommended:` is a generic display/VRAM ranking, not an application compute
policy. Override it whenever the workstation role disagrees. For example, on
a host where another local workload owns the stronger `GRID RTX6000-8Q`,
Arcen uses `GRID V100D-16Q` for headless displays, capture, and NVENC. The DXGI config name includes the vendor prefix even though NVAPI's
diagnostic name does not.

### 2. Name the adapter in the config

`%ProgramData%\Arcen\pier.json`, under `platform.desktop`:

```json
"platform": {
  "desktop": {
    "adapter": "NVIDIA GRID V100D-16Q",
    "output": 0,
    "deskside": { "enabled": false, "monitors": [] }
  },
  "multi_monitor": {
    "excluded_adapters": ["NVIDIA GRID RTX6000-8Q"],
    "nvidia_headless_enabled": null
  }
},
"multi_monitor": {
  "enabled": true,
  "max_monitors": 2,
  "encoder_session_limit": 4,
  "allow_software_fallback": true
}
```

- `adapter` — the adapter description **exactly as `diagnose-host` prints it**,
  matched case-insensitively. It must be unambiguous; two adapters with the same
  description are rejected rather than guessed between.
- `output` — the output ordinal **on that adapter**, almost always `0`. This is
  not the global index.
- `excluded_adapters` — exact case-insensitive DXGI descriptions that the
  multi-monitor startup selector must not use. Empty `allowed_adapters` means
  any remaining eligible adapter.
- `nvidia_headless_enabled` — `null` lets startup enable native NVIDIA headless
  mode for a GRID/Quadro-class adapter, `false` disables it, and `true` forces
  it. If it is forced while `allowed_adapters` is non-empty, the allow-list must
  name exactly one adapter.

`adapter`/`output` and the legacy `output_index` are mutually exclusive; set one
or the other, never both.

### 3. Confirm before trusting it

From SSH, WinRM, session 0, or another non-interactive shell, validate only the
strict JSON/schema contract:

```
"C:\Program Files\Arcen\Pier\arcen-pier.exe" validate-config --schema-only --config C:\ProgramData\Arcen\pier.json
```

That mode deliberately does not claim a usable DXGI output. Hardware-aware
validation requires an interactive desktop and is the command below. A
non-interactive run that reports `available outputs: []` is not evidence that
the configured adapter disappeared.

```
"C:\Program Files\Arcen\Pier\arcen-pier.exe" validate-config --config C:\ProgramData\Arcen\pier.json
```

again **in an interactive session**. It echoes the resolved selection:

```
config=C:\ProgramData\Arcen\pier.json adapter=NVIDIA GRID V100D-16Q
adapter_output=0 global_output=2 device=\\.\DISPLAY2
```

Then `Restart-Service ArcenPier` and connect once. The startup log records the
resolved Windows Pier settings, including `multi_monitor_streaming_adapter`,
`multi_monitor_excluded_adapters` and `nvidia_headless`; the session log records
every attached output it saw and which one it took.

### Why not just use `output_index`

The shipped default is `"output_index": 0`, a **global ordinal across every
attached output on the machine**. It moves whenever the set of attached displays
changes — a hypervisor console appearing, or another agent plugging a virtual
monitor, is enough to slide index 0 off the GPU and onto an emulated adapter.

That is not cosmetic. Losing the GPU loses NVENC, and losing NVENC downgrades the
display policy from exact to negotiated, so the client's requested resolution is
attempted, rejected and abandoned — every Deck display mode stops working while
the host still streams. Arcen now moves to an attached NVIDIA output rather than
silently accepting an adapter that cannot encode, and warns when it does, but a
named `adapter` is deterministic and is what a production host should use.

## Encoder selection and software fallback

Both hosts select their encoder at runtime from `"encoder": "auto"` and report
what they chose. Check `encoder_backend` rather than assuming; a fallback shows
up there rather than silently.

| Host | Hardware | Software fallback | Automatic? |
| --- | --- | --- | --- |
| Linux | NVENC (`native-nvenc`) | OpenH264 (`openh264-sw-h264`), statically linked | Yes, on typed NVENC unavailability |
| Windows | NVENC (`native-nvenc`) | OpenH264 (`openh264-sw-h264`), source-built | Yes, but only for h264/yuv420 |

Fallback is a runtime condition, not just a missing GPU. `SessionLimit` covers
NVENC refusing a session because it is already serving its maximum concurrent
streams, so a host with a working NVIDIA card can still fall back under load.

**The software contract is narrower than hardware.** OpenH264 is H.264
Baseline, 4:2:0, at most 3840x2160 at 60 fps (OpenH264's own limits; Arcen
sets no smaller size or rate). The frame rate a CPU sustains is found at run
time: the Pier's governor lowers it to what the encoder keeps up with, and
each picture is cut into up to four slices encoded on parallel threads. A
Linux Pier configured for H.265 4:4:4 on a larger display will therefore be
degraded, not refused, and will log exactly what it changed:

```json
"software encode selected and the plan was degraded to fit it",
 {"backend":"openh264-sw-h264",
  "requested":"h265 yuv444 1800x1168@60",
  "served":"h264 yuv420 1800x1168@30",
  "codec_changed":true,"chroma_changed":true,
  "fps_clamped":true,"geometry_clamped":false}
```

Deck shows the same truth: `h264 - 1800x1168 - Fallback media path:
openh264-sw-h264`. If a user reports that a session looks worse than usual,
this line is the first thing to read.

Before any software fallback, an Auto request whose codec NVENC cannot
serve (AV1 on a GPU without AV1 encode) is retried on NVENC with the next
hardware codec (HEVC); that step logs `requested codec unavailable on the
hardware encoder; trying another hardware codec` with `backend:
native-nvenc` and the requested and served plans, not the software line.

Geometry is fitted with the aspect ratio preserved rather than each axis being
clipped, and the session display is set to the fitted size, because the display
is mutated exactly once per session and there is no second modeset.

To force software encode for testing, set `"encoder": "software-h264"` in
`video`. Leave `codec` and `chroma` alone; they will be degraded automatically
and the host will warn at startup naming what it will serve. A configured
`video.qp_map` does not apply to software encode (OpenH264 has no QP-map API);
the session runs with `qp-map=off` and logs it. On a headless Wayland host the
same setting, or `auto` on a host whose qualification found no native encoder,
creates each session's output at a size OpenH264 encodes (at most 3840×2160)
before the session exists.

No NVIDIA GPU encodes 12-bit at any chroma subsampling, so `video.bit_depth:
"12"` requires the software encoder tier and is rejected at config-validation
time if `video.encoder` is pinned to `nvenc`. See "Colour fidelity policy"
above for the full `video.bit_depth`/`video.color_range`/`video.color_matrix`/
`video.color_policy` picture.

### Third-party notices

The Linux installer writes `/usr/share/doc/arcen/THIRD_PARTY_NOTICES.md`. The
Pier statically incorporates the Cisco OpenH264 source, and BSD-2-Clause
requires a binary distribution to reproduce that notice. No OpenH264 shared
object is shipped or linked; verify with `ldd` on the installed binary.

## Client distribution

`Arcen Deck.app` is a self-contained bundle: the user copies it and
double-clicks it. There is nothing to install and no runtime to provision.

**Before distributing it to anyone**, build it with
`packaging/macos/build-deck-app.sh --release`, which signs with an external
Apple identity, applies the hardened runtime, and notarises. A development
build is unsigned and macOS Gatekeeper will refuse it on any machine that did
not build it, because a copy that arrives by download or AirDrop carries a
quarantine attribute. Verify a candidate build with:

```sh
spctl -a -t exec -vvv "Arcen Deck.app"    # must exit 0
```

Do this on a machine that did not build the bundle. On the build host the check
passes for the wrong reason. Released Decks are built this way for both
architectures: `Arcen Deck` (Apple silicon) and `Arcen Deck Intel`
(`--arch x86_64`).

## Known operational gaps

These are open findings, listed so an administrator is not surprised by them.

- **SEC-364** — on GRID vGPU, client-driven resize is silently unavailable.
  `NvAPI_DISP_EnumCustomDisplay` fails, the host falls back to a topology
  backend, and the capability is reported as unsupported, so the client
  correctly stops asking. The visible symptom is black bars either side of the
  desktop. The logic is right; Deck does not show an operator-facing notice, so
  inspect `supports_display_update` and
  `device_capabilities.display_resolution.resize`.
- **DISPLAY-380, validation remaining** — Linux automatic NVIDIA head discovery
  and Windows native-NVIDIA EDID provisioning are implemented. Release closure
  still requires authenticated physical pointer, keyboard, Wacom, mixed-DPI,
  encoder-load, and reconnect evidence across the complete 1–4 display matrix.
- **DISPLAY-381, Windows: up to four outputs qualified (#968)** — the
  native-NVIDIA source writes an EDID on each spare head and plans each Deck
  screen onto the display whose EDID was written for it. On a V100D-16Q vGPU
  guest, whose profile gives four virtual heads, every three- and
  four-screen layout passed end to end three times (portraits included).
  Setup takes up to 43 s for three screens (60 s budget) and up to 65 s for
  four with two portrait screens (90 s budget). Windows applied every plan
  exactly, and the `SetDisplayConfig` block seen before pairing was fixed
  did not recur. The Pier offers at most four; `max_monitors` lowers it.
  On a vGPU guest every head without an EDID of its own is a spare, even
  one the GRID driver reports physically connected; on a GPU with real
  connectors a physically connected head is left alone.
- **SEC-367** — after a clean disconnect, the session launcher, `Xorg` and the
  session agent have been observed still running well beyond the reconnect
  window. Check for orphaned `Xorg` processes when decommissioning a host.
- **BUILD-375, partly open** — on a Linux host with *no* usable NVENC, the
  `auto` path arms the session display at the client's requested geometry
  before the NVENC probe result is known. Clients at or below 3840x2160 fall
  back cleanly; a client asking for more will fail to start a session. Forcing
  `"encoder": "software-h264"` works at any client size. Windows resolves a
  non-NVIDIA output to OpenH264 before display creation, fits the desktop to
  OpenH264's own 3840x2160, and degrades the codec to h264/yuv420 visibly.

## Sharing a display through the paired broker (every Pier)

[ADR 0037](../adr/0037-share-a-display-through-a-paired-broker.md). A Deck user in
a session that came through this Pier's paired broker may share displays with
the people that broker serves. The rules are the shared driver's, the same on
every Pier:

- **One share per display, several at once.** Each display is its own share with
  its own indicator and Stop on the Deck; a session may share every display it is
  served. A share never outlives its session, a lock, a sign-out or its display.
- **The key.** `sharing = "blocked"` in `pier.json` (see the
  [configuration reference](config-reference.md)) shows the Deck's Share button
  disabled with a reason and ends every live share; `allowed`, the default, offers
  it. A running Pier re-reads the key every few seconds, off the session path; a
  file it cannot read keeps the last valid value. Without a paired broker the
  button is hidden whatever the key says.
- **What the Deck shows.** The Pier sends the Deck one `share_stats` per live
  share per second, from the moment the share exists (zeros until a broker
  attaches). The Deck never receives an initial "hidden" notice; it receives one
  only when an offer or a block is withdrawn.
- **What a broker may do.** Attach with its status token from the address it paired
  from; receive the display's own records on media lanes; ask for a key frame (at
  most once every two seconds per share); detach. Any other record, a ping or a
  pong included, ends the connection.
- **Log events.** One line per start, start refusal, attach, attach refusal, end
  (also for a share that never attached) and connection end, with a reason token
  and the first characters of the share id, never a token or a whole id.
