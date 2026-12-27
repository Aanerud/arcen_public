# Changelog

All notable changes to Arcen are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Arcen uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.25.2] — 2026-12-27

On Windows and Xorg hosts your displays are the desktop, whatever is plugged
into the host. Every connection now rebuilds the host's desktop as the
connecting Deck's displays, for one display as well as several, and puts the
host's own displays back when the Deck leaves.

Decks and Piers from 0.25.1 and 0.25.2 work together, so you can update them in
any order. Holding a key on a Windows host repeats it once both are 0.25.2.

### Windows Pier

- You can sign in to a host that has an extra display, such as a second
  monitor or a virtual machine's own display.
- When the graphics card cannot encode every display of your layout at full
  speed, you now get them all at a lower frame rate, down to 15 pictures a
  second, and the Deck says so.
- A Deck with one display is now the host's only display while you are
  connected, so windows no longer open where you cannot see them.
- Windows permission prompts now reach the Deck on very large desktops, such as
  four 4K displays.
- When a resize fails and the desktop cannot be put back, the session ends
  instead of carrying on with the wrong displays.
- Match my layout now works in HDR with 4K and large Retina displays instead of
  refusing the connection.
- When a host display cannot be turned off, you are connected anyway and the
  Deck names that display.
- Match my layout can now be wider than 8192 pixels, such as three 4K displays
  side by side.
- Holding a key such as Backspace or an arrow key now repeats it. Update both the
  Deck and the host.
- The Pier's programs are signed by TUTTIFRUTTI AS, not only its installer.

### Linux Pier

- An Xorg desktop now takes the size of your Deck's one display while you are
  connected.
- When the desktop cannot change size, you see it as it is and the Deck says
  why.
- Reconnecting to a desktop that cannot change size now shows it as it is
  instead of ending the session.
- A Deck whose display is too large for the host now gets the closest size
  that works instead of being refused.

### macOS Pier (preview)

- The Deck now tells you when the Mac's own display is still the main one, so
  windows and menus may open where you cannot see them.
- When the Mac's displays cannot be put back at once, the Mac tries again
  after you disconnect.
- When the Mac cannot tell where its displays are, the connection ends and the
  Mac is locked, so a click cannot land in the wrong place.
- With desk privacy on, your Deck's screen becomes the main display, so menus
  and new windows open where you can see them. After a sign-in at the lock
  screen the Mac's own display can still stay the main one.

### Windows Deck

- The Deck's programs are signed by TUTTIFRUTTI AS, not only its installer.

### macOS Deck and Windows Deck

- When the host serves a display of your layout more slowly because its encoder
  cannot keep up, the Deck names the display and its rate.

## [0.25.1] — 2026-12-21

A fixes release for the display share. A share now ends with the right
reason when the desktop is signed out, locked or ended, a share is offered
only for a signed-in desktop, and a Deck wipes the sign-in secrets it sends as
soon as they are on their way. 0.25.1 makes no protocol change, so a 0.25.0
Deck and a 0.25.1 Pier work together.

### Windows Pier

- Signing out of Windows ends a display share with "signed out", before the share closes.
- The Pier keeps a bounded record of sign-outs, so a long-running Pier no longer grows it.

### Linux Pier

- When the desktop behind a display share is signed out or ended, the people watching are told why before the share closes.
- A share that is ending while the desktop locks is ended once, with one reason.
- A lab build that runs without sign-in never offers a display share.

### macOS Pier (preview)

- A display share is offered only for a signed-in desktop, never for the login window.

### macOS Deck and Windows Deck

- The Deck wipes the sign-in, broker and pairing secrets it sends from memory once the connection has taken them.

## [0.25.0] — 2026-12-20

0.25.0 breaks compatibility. Update every Deck and Pier together. Every
session's keys are now agreed with a post-quantum hybrid key exchange, and a
Deck and a Pier from before 0.25.0 refuse each other and say why. This release
also adds broker connections, display sharing through a paired broker, paired
status with automatic pairing, an optional shared clock for frame age, and one
C crypto library in a Deck.

### Every Pier

- Paired status: a Pier tells a peer it already trusts whether it is ready or in use, without a sign-in and without disturbing a running session. A peer pairs once, and `arcen-pier paired-peers` lists and revokes paired peers ([ADR 0033](docs/adr/0033-paired-peer-status.md)).
- Automatic pairing: a Pier and a broker pair on the first sign-in through that broker, with no administrator step. One Pier pairs with one broker, and `paired-peers revoke-all` frees it ([ADR 0036](docs/adr/0036-pair-on-first-sign-in-through-a-broker.md)).

### Every Pier and Deck

- An optional shared clock: name an NTP server in `pier.json` (`time.ntp_server`) and in the Deck's `settings.json` (`ntp_server`), and Stream Statistics shows an encoder-output-to-decode latency estimate with its clock offsets. Without it, or with different servers, it says the clock is not shared. Neither side sets its clock. Off by default ([ADR 0035](docs/adr/0035-optional-ntp-server-and-a-shared-frame-clock.md)).
- Post-quantum encrypted sessions: every session's keys are agreed with hybrid ML-KEM (X25519MLKEM768), and every stream is encrypted with 256-bit AES-GCM or ChaCha20. There is no classical-only fallback: a Deck and a Pier from before 0.25.0 refuse each other with a plain message, and Stream Statistics shows the negotiated key exchange ([ADR 0032](docs/adr/0032-post-quantum-key-exchange.md)).
- A Deck and a Pier now build one C crypto library (aws-lc), except the Windows Pier's sign-in screen component.
- Share a display: in a session opened through a paired broker, the Deck can share one display read-only with people the broker lets watch, and you approve each one. Nothing is re-encoded ([ADR 0037](docs/adr/0037-share-a-display-through-a-paired-broker.md)).

### macOS Deck and Windows Deck

- Broker connections: a Deck can connect to a broker you name, sign in once and list the machines it offers, then open a Pier through it. The Deck still pins each Pier's own certificate ([ADR 0034](docs/adr/0034-deck-broker-connections.md)).
- Share Display…: when you opened a computer through your broker and it is paired with that computer, Connection ▸ Share Display… lets you pick one display to share. A note stays on screen while it is shared, with Stop sharing, and you allow or decline each person who asks to watch and can remove them. If an administrator has turned sharing off, the item is greyed and says so.

## [0.24.2] — 2026-12-17

A fixes release. Scrolling, gestures and display colour now agree across every
Pier and Deck, the first key of a connection reaches a GNOME Wayland desktop,
a Mac signed in remotely lands in its desktop instead of Home, and a Pier's
log says which side ended each connection.

### Windows Pier

- Small scroll movements add up instead of rounding up on every event, and lifting your fingers no longer adds a vertical step.
- A Windows host with required or pinned desk privacy now refuses new sign-ins because it cannot confirm protection before sign-in or block local pen and touch input.
- With the default privacy setting you can still connect, but the Deck warns that someone at the desk may see or control the session.
- Match My Layout with HDR on a wide-plus-portrait arrangement starts several seconds sooner.
- An image copied in Paint or another Windows app reaches the Deck with its pixels in place.

### Linux Pier

- A small trackpad movement no longer turns into a large jump in Match My Layout.
- On a joined GNOME Wayland desktop the host compares the displays before and after your connection without changing the layout.
- The host distinguishes a confirmed sign-out from a service stop or shutdown in the session log.
- With required desk privacy, the host refuses to start a new desktop through the login screen if it cannot confirm protection before sign-in.
- `install-arcen-pier --check` reads `pier.json` once, so its desktop decision and USB preview always describe the same file.
- The first key of a connection now reaches the focused app on a GNOME Wayland desktop.
- Pinch and Control-scroll zoom reach Wayland apps as zoom instead of plain scrolling.
- With Match My Layout on a shared Xorg desktop, a sign-in that arrives while the previous layout is still being restored counts every display. When the layout does not settle, the Deck shows the host's reason and you can retry.
- The note about an eight-bit shared desktop no longer tells you to sign out.

### macOS Pier

- Match My Layout tells you when a display's required colour format cannot be served.
- The service reports the worst health recorded by its active sessions.
- Update the service and desktop agent together so they can exchange health reports.
- The preview refuses connections that require desk privacy because it cannot confirm that every local input device is blocked.
- A restarted host leaves a time zone you set after an interrupted session alone.
- The host records when its service stops and when a stopped desktop agent interrupts a stream.
- Fast user switching is not supported. When the Mac's console records still disagree after a switch, the preview refuses every connection with a clear reason instead of unlocking a session without a Deck; sign the other account out or restart the Mac.
- After you sign out of the Mac, the preview accepts connections again without a restart.
- A remote-first sign-in lands in your desktop instead of Home.
- A Deck that crashes or loses its connection is logged as a lost connection, not a completed session.

### Every Pier

- The Pier's log names which side began closing a connection.

### All Piers and Decks

- Update both ends together: a Deck and Pier that handle scrolling differently now refuse to connect and tell you why.
- Trackpad gesture support and mouse back and forward buttons now follow what the remote computer can handle.
- A stalled connection stops accepting input before it can build up a long queue of old actions.
- A slow optional USB device no longer holds up the desktop while it waits to send a reply.
- A pending clipboard copy continues as soon as space returns, without waiting for another event.

### Windows Deck

- The picture and pointer now follow the same pixel boundaries when a window is scaled.
- Stream Statistics shows whether the display preserves ten-bit colour or the output is still unverified.
- Test Connection and Colour Check help diagnose connection and display problems.
- Paste as Keystrokes can type clipboard text into a session when the host allows it.

### macOS Deck

- Scrolling follows your Mac's scroll direction, including in secondary windows in Match My Layout.
- Stream Statistics distinguishes a ten-bit picture from a verified ten-bit display path.

### macOS Deck and Windows Deck

- When a locked Mac cannot match your layout, the Deck says the host is showing its sign-in screen on its existing display.

### Documentation

- The pen guide covers the Flame pointer margin and the Resolve tablet note.

### Known limits

- Linux Pier: with Match My Layout on a shared Xorg desktop, two sign-ins in quick succession can still be served fewer displays than you asked for. Connect again if the Deck shows fewer.
- Windows Pier: two NVIDIA headless displays take 27–29 seconds to connect, close to the 30-second setup limit, so a slower host may refuse them.

## [0.24.1] — 2026-12-12

A pen and USB release. The pen works fully again on a Linux desktop with the
Wacom X driver, one setting turns all USB passthrough on or off on every Pier,
a Pier's log says how each connection ended without recording what a Deck
sent, and a Windows Pier on an NVIDIA GPU serves up to four headless displays.

### Windows Pier

- On a host with an NVIDIA GPU and no monitors attached, Match My Layout
  serves three or four displays, each in its place in your arrangement (#969).

### Linux Pier

- The pen has tap, barrel buttons and pressure again on an X11 desktop with
  the Wacom X driver installed; the installer removes 0.24.0's pen setting and
  keeps a file of that name an administrator wrote (#967).
- USB passthrough is on by default; the installer adds the kernel package for
  it only with `--usb-passthrough` (#964).
- An upgrade keeps passthrough off where `pier.json` turned Native tablet off
  or restricts devices, and says how to turn it on (#964, #979).
- The installer's options are `--usb-passthrough` and `--no-usb-passthrough`;
  `--native-tablet` still works and never lifts a restriction in `pier.json`
  (#964, #979).
- `--check` shows what the install will do, and the installer refuses a
  `pier.json` the Pier would refuse before it changes anything (#979).

### Every Pier

- `usb.passthrough = "disabled"` in `pier.json` turns off Native tablet and
  every forwarded USB device together (#964).
- `usb.native_tablet` and `usb.hid_devices` still load, with a warning;
  replace them with `usb.passthrough` (#964).
- The Pier's log names how each connection ended, such as `idle_timeout` or
  `peer_closed` (#974).
- The Pier's log records only a known reason when a Deck resets its keys,
  never text the Deck sent (#975, #978).

### macOS Deck and Windows Deck

- A USB device the host is using keeps its name and shows that it is on the
  host, instead of "Not plugged in" (#973).
- When the host has turned USB passthrough off, every device row and the
  Devices menu give the administrator's reason (#964, #978).

### Known limits

- Linux installer: another root process that edits `pier.json` during an
  install can change it between the installer's USB check and its write
  (#980).
- Linux installer: a wrong type outside the `usb` section of `pier.json`
  passes the installer, and the Pier then refuses to start with the reason
  (#981).
- Windows Pier: two NVIDIA headless displays take 27–29 seconds to connect,
  close to the 30-second setup limit, so a slower host may refuse them (#969).

## [0.24.0] — 2026-12-11

A hardening release. Match My Layout serves your primary display and as
many of the others as the host can show, on every Pier, and names the
displays left out. Sign-ins share the host's display read instead of
queuing, and a Deck can resume a held session with a disclaimer set. The
Linux Pier ends several displays together instead of freezing and its
installer keeps the configuration and removes nothing while the service
runs; a failed Windows Pier upgrade puts the previous version back; the
macOS Pier serves Match My Layout again, passes double-clicks and gives
the desk its arrangement back. Both Decks release held keys after a
stall and bound what a Pier can make them allocate.
The pen behaves the same from either Deck, light strokes register on a
joined desktop, the Linux installer presents the pen as a Wacom stylus
when the Wacom X driver is installed, and Native tablet can be turned off
on any Pier.

### Windows Pier

- `usb.native_tablet = "disabled"` in `pier.json` now turns Native tablet
  off: a Deck that forwards its tablet is told the administrator turned it
  off and uses Tablet support. Before, the setting was accepted and ignored.
- `--uninstall --purge` reads the service's configuration from the
  arguments the Pier itself receives, split by Windows' quoting rules. A
  quoted `"--config"` switch no longer blocks the purge, and a path that
  only contains `--config` is no longer taken for the switch. A service
  with `--config` twice, `--no-config`, or both is still refused.
- `--uninstall --purge` splits the service's whole command line once, as the
  Pier receives it. An executable followed by a tab is recognised, and a
  purge is refused unless `service` is the first argument (missing, another
  command, `SERVICE` or anything before it), since only then does the Pier
  run as the service and read that configuration (A3-10).
- `--uninstall --purge` no longer treats a Pier service started with
  `--no-config` as reading the default `pier.json`: it refuses to purge for it.
- `--uninstall --purge` now also removes a data directory that held the install
  prefix, and no longer reads a data directory that was absent when it began.
- `--uninstall --purge` now removes a data directory that also holds the install
  prefix, and stops with a rerun instruction when the data directory appears
  during the uninstall instead of reporting it purged.
- `--uninstall --purge` holds the data directory from its first check to the
  end of the purge, and removes only archived logs named exactly as the Pier
  writes them.
- `--purge` deletes an entry only when its type and name format match what
  the Pier writes, keeps non-Pier files in `recovery` and `rollback` in every
  data directory, and resolves `%ProgramData%` from HKLM, as the Pier does.
- `--uninstall --purge` takes only the Pier's files from `logs`, `Support`
  and `disclaimers`, refuses a `--programdata` through a junction and holds
  it while deleting, checks a service's default `pier.json` when it names no
  `--config`, and completes on the rerun after a credential-provider reboot.
- `install-arcen-pier --uninstall` removes only the service that starts the
  Pier in its own `--prefix`, and `--purge` deletes only the Pier's own files
  in the data directory, keeps the directory while anything else is in it,
  and refuses a drive root, `C:\ProgramData` itself or a folder that is not
  the Pier's before it removes anything.
- `install-arcen-pier` reads a service's state only from the `sc query`
  state field (number and name agreeing), never from its name; an upgrade
  replaces files only once the service reads stopped or absent, stopping one
  found starting, stopping or paused, and refusing one whose state cannot be
  read; and uninstall refuses to stop or delete a service under the Pier's
  name that is not the Arcen Pier.
- Desk input hooks enter their message loop only after the Pier accepts
  them; a hook thread whose start timed out unhooks and exits instead of
  swallowing local input with no owner.
- `install-arcen-pier` treats only `ERROR_SERVICE_DOES_NOT_EXIST` (1060) as
  "no service": any other failed `sc query` stops the install before the
  foreign-service check is skipped, and a service whose state cannot be read
  is no longer taken as stopped, so a failed upgrade swaps no files back
  under a Pier that may still run.
- `install-arcen-pier` no longer reports success when the service could not
  be set to start automatically after the install. It leaves the healthy
  running service alone, prints that it is installed but will not start at
  the next reboot with the `sc config` command to fix it, and exits with
  status 3 instead of 0. Before, it printed a warning and exited 0, so an
  unattended install or upgrade could pass and the Pier not return after a
  reboot (a regression against 0.23.2, where `start= auto` was part of the
  checked registration).
- A failed upgrade whose new service registration could not be read back
  now treats it as unverified, like one that read back wrong: the service
  stays at demand start and is not started again. Before, a readback error
  let recovery restore automatic start and restart the service.
- The Pier service writes an NVIDIA display's EDID for the session agent
  only as a clear, an Arcen display it generates itself from the size,
  refresh and identity the agent asks for, or exactly the display's own EDID
  back. Before, it wrote whatever bytes the agent sent once their header,
  checksums and manufacturer looked like Arcen's. The agent and the service
  change their channel together (version 2).
- An Arcen EDID no longer states range limits below its own preferred mode.
  A refresh whose line rate passes 255 kHz (1920x1080 at 240 Hz) now uses
  the EDID 1.4 range offsets. A mode past anything a range descriptor can
  state (5120x2880 at 240 Hz) gets an EDID with no range limits, which is
  valid because Arcen's displays are not continuous-frequency. Before, its
  stated maxima were below its own preferred mode.
- A monitor removed or a capture failing under Windows.Graphics.Capture now
  ends capture with the cause logged, instead of streaming the last frame or
  black as if the desktop were idle.
- The Media Foundation hardware path rewrites a pooled NV12 texture only
  after the encoder has released every sample of it, and waits (draining the
  encoder, at most two seconds) when none is free, instead of overwriting a
  picture the encoder might still read.
- A GPU-input NVENC stream no longer allocates an unused host copy of the
  latest frame (about 50 MB per encoder for 4K Grading or HDR).
- The optional IddCx virtual-display driver releases every surface it drains
  and deletes each swapchain it accepted; asks the OS for a fresh swapchain
  after a recoverable bring-up failure (up to three in a row) instead of
  failing the driver; and never waits while holding its device lock.
- Support bundles made by a Windows Pier now record their entries as
  private (`0600`), as on every other Pier. Before, each entry was written
  with MS-DOS attributes, so extracting the bundle on Linux or macOS left
  its files group-writable and world-readable (`0664`).
- A connection that ends abnormally while it holds a resumable session (its
  task fails before its cleanup finishes) no longer leaves that desktop
  refusing every later resumable sign-in until the Pier restarts: its
  registration is released when the connection's task ends.
- Deciding whether to keep or renew the Pier's certificate now reads the
  certificate, its ownership marker and its pin files only up to a size
  limit, and only when each is a regular file. An oversized or unexpected
  file stops the install or `new-host-cert` with that file named, instead
  of being read whole or taken as a lost ownership claim.
- A forwarded USB device no longer waits forever for a transfer the Pier
  could not pass to the Deck (its queue full, or the Deck's bulk lane not
  back within five seconds): the Pier answers that transfer as failed, so
  the device's driver tries again instead of the device going silent. The
  answer waits until the queue has room, so a driver that retries at once
  is paced by the queue instead of spinning against it.
- A USB device forwarded from a Deck now reports how many bytes each write
  to it took. Before, every write was reported as zero bytes, which some
  device drivers treat as a failed write. It needs a Deck of this release.
- Exact still image: the record of what changed on screen, kept for the
  Deck while video frames are dropped, now has a hard size limit. A damaged
  record, or more than the limit can hold, makes the Pier start the exact
  image over instead of growing the record or passing on an incomplete one.
- A repair or upgrade now checks the existing Pier service before it
  changes anything. A service under the Pier's name that is not the Arcen
  Pier is left alone and the install stops with that reason; a Pier service
  set to run as another account is set back to LocalSystem, which it needs
  to serve the signed-in users. The installer reads the service back
  afterwards and fails if its command line or account is not what it set.
- The Pier no longer offers token sign-in, which it never supported: it
  offers the account's password (and resuming a held session) only, as
  the Linux and macOS Piers do, and refuses any other sign-in method before
  it checks a password or counts a failed sign-in.
- Grading and HDR sessions no longer convert every frame the desktop draws.
  A captured frame is now converted only when it is due to be sent, and
  only the newest one, so a desktop that redraws faster than the stream's
  frame rate no longer costs a full colour conversion per redraw. Auto and
  Speed are unchanged.
- An upgrade that fails part-way now puts the previous version's files
  back (the Pier, the credential provider, the configuration and the
  documents it had replaced) and removes the files it added, before it
  starts the service again, so the Pier that comes back is the one that was
  serving rather than a mix of two releases. While an upgrade runs, the
  service starts only on demand, and only a successful install sets it to
  start automatically again. When the installer cannot stop the service or
  put every file back, it does not start the service, and the service will
  not start at the next reboot either until an install succeeds.
- When a session the Deck left will not lock, the Pier takes it off the
  console only while it is still the same sign-in: it reads the session's
  sign-in again right before disconnecting it, and leaves alone a session
  another sign-in took over meanwhile, or one it cannot read.
- A Pier without hardware encode that refuses a display needing full
  colour now says it encodes with OpenH264 and cannot serve a full-colour
  display. Before, it reported the display as exceeding an "operator
  hardware ceiling 0".
- A forwarded USB device whose hand-back could not be confirmed, because
  the Pier could not read usbip-win2's list of imported devices, is no
  longer taken as gone: the Pier keeps it and retries the release, as it
  does for a device still listed.
- A Match My Layout request the Pier cannot serve on the displays it
  creates (NVIDIA headless, IddCx) is now refused before any display is
  created, with the same reason the Linux Pier gives. An exact H.264
  session with a 5K display is refused because H.264 on NVENC stops at
  4096x4096, and a display larger than an NVIDIA headless display can be
  described (at most 4095 pixels a side) is refused with that limit,
  rather than signing the Deck in and then failing while the displays were
  prepared. The Deck offers Primary Display Only, as for any refused
  layout.
- A Deck with more displays than a Windows Pier serving Match My Layout
  on NVIDIA headless or IddCx displays can offer is now told the host's
  limit for the display left out (`host_max_monitors=2`), not that the
  host kept its own layout. The Pier now says it keeps its layout only when
  the layout is shown on the host's own attached outputs, and IddCx
  displays are named virtual outputs.
- A sign-in that asks for a display mode the Pier does not know is refused
  with a fixed message; the Pier no longer repeats what the Deck sent in
  its reply or its log.
- A sign-in that lists more than 16 of the Deck's displays is refused as
  malformed while it is read, and only the first 16 display refresh rates
  are read. A Deck with up to 16 displays signs in as before.
- A large image pasted from the Deck no longer holds up the session while
  the Pier checks it, and the PC's clipboard is no longer held open while
  the image is converted: the Pier checks and converts the picture in one
  pass beside the session, then writes it to the clipboard at once.
- Many connections ending or refused at once no longer each keep a closing
  task waiting for the Deck: past a limit they close at once, and a Deck
  that keeps sending while its session closes is cut off after 1 MiB.
- The sign-in screen can no longer hang when it lets go of Arcen's
  credential provider (UnAdvise). The provider's pipe worker is now
  stopped by an event its overlapped pipe I/O also waits on, at any moment
  (before, a worker still opening the pipe missed the stop and blocked
  until the broker gave up), and UnAdvise no longer waits for a worker
  that may be calling back into the sign-in screen. The worker alone owns
  its pipe handle, arms and notifies nothing once stopped, and keeps the
  provider loaded until it has exited.
- The Pier service no longer applies display settings that another
  account could have written. The display journal and window record the
  session agent writes are now created so that only their own account,
  the service and administrators can change them, and the service, which
  restores displays behind the lock screen or when the console changes
  hands, replays them only when they are the account's own that the
  service started the agent for, in that account's session or on the
  sign-in screen. Any other journal is left for its own account's next
  session, which restores it as before. A journal written before this
  update is restored by its account's next session, not by the service.
- The service no longer removes or rewrites anything by path in the
  runtime directory when it restores displays: it opens the display
  journal and window record without following links, checks they are the
  very files it expects, and deletes them through that handle; a journal
  it refuses is left where it is. The installer now lets signed-in
  accounts only add files and folders to `%ProgramData%\Arcen\runtime`,
  not delete, rename or re-permission the directory itself; an upgrade
  replaces the earlier rule.
- A connection that has not started its session when the Pier's admission
  deadline passes is now closed. Before, it could stay open, kept alive by
  the Deck, after its place had been given up.
- A session is refused, and a session the sign-in unlocked is locked
  again, when the broker could arm neither of the two things that lock it
  if the broker dies: its session guard and its attachment record. Before,
  such a session was served unprotected. The Deck is told the host could
  not make sure the session locks if its service stops; the Pier logs
  `SESSION_AUTH_FAIL` with `owner_guard_unarmed`. Every served session now
  logs what covers it (`cover`: `guard_and_record`, `guard_only` or
  `record_only`).
- A credential provider that stops answering after a remote sign-in's
  password was pushed to it no longer blocks every later remote sign-in
  and unlock. The provider now has 30 seconds to acknowledge the push;
  past that the Pier stops waiting and treats the push as unconfirmed (the
  late sign-in protection still runs), and the next sign-in can proceed. The password
  is also dropped as soon as it is sealed, not after the acknowledgement,
  and a provider takes only the one push it was given.
- A sign-in disclaimer with a line break, including a final newline, or
  another control character is refused, with the reason, when the Pier
  starts and by `validate-config`. Every Deck refused such a disclaimer, so
  no one could sign in.
- With a sign-in disclaimer configured, a Deck that lost its connection can
  resume its held session again: the Pier no longer sends the disclaimer to
  a returning Deck, which refused to resume. A password sign-in, including
  the one a locked held session asks for, is still shown the current
  disclaimer and must acknowledge it.
- On a Windows Pier without a mouse, the Deck's pointer no longer
  disappears after the first click. Windows shows no cursor on such a host
  and names one only while a button is held; the Pier took the release for
  an application hiding the pointer. Where Windows cannot tell its own
  hiding from an application's (no mouse, or after pen or touch input) the
  Deck now keeps its pointer; with a mouse an application that hides the
  pointer still hides it on the Deck.
- A Deck that returns to a held session with a different "Keep the host's
  desk private" setting is asked to sign in again, and that sign-in
  applies the new setting. Before, the session resumed with the desk as the
  Deck had left it, which could leave the desk showing the session after
  the Deck had asked to keep it private.
- A sign-in whose request to resume the session later is malformed is
  refused, as on the Linux Pier, instead of signing in without a way to
  resume.
- When the Deck's microphone audio arrives badly out of order, the Pier
  stops the microphone for the rest of the session and the Deck turns its
  microphone off, instead of carrying on from the out-of-order audio.
- Text copied on the PC that is larger than the clipboard limit is no
  longer sent to the Deck cut short: like the Linux and macOS Piers, the
  Pier now leaves it out and logs `clipboard_host_item_refused` with reason
  `too_large`, and the session goes on. Text with many non-Latin
  characters, such as Chinese or Japanese, reaches the limit sooner than
  its length suggests. Raise `clipboard.max_bytes` to send larger copies.

- Match My Layout on the PC's own monitors no longer refuses the whole
  layout when one monitor cannot show one of your displays (for example a
  dummy plug that lists only an odd-sized mode). The Pier shows your
  primary display and as many of the others as its monitors can, tries
  another monitor for a display before leaving it out, and your Deck names
  every display left out.
- With a sign-in disclaimer configured, a password sign-in is possible
  while the Pier holds a session for its Deck's resume: the sign-in is
  shown the current disclaimer and must acknowledge it, and may take the
  held session over. Before, every sign-in was refused until the resume
  window ended (180 s by default). A Deck older than this release is still
  refused until then.
- On several displays, a codec the host was asked to use that cannot
  encode a display's size (for example H.264 on a 5K display, which NVENC
  stops at 4096 pixels) is refused before the session starts, naming the
  codec and the size, as on the Linux Pier. Before, the Pier tried it and
  reported that the encoder could not keep up.
- The log lines about measuring the encoders of several displays
  (`aggregate encoder admission ...`) now use the `arcen::media` target and
  carry an `event` field (for example `encoder_admission_decision`), as on
  the Linux Pier. A failed probe is logged one line per display, with the
  failure's kind and detail, instead of one line listing every failure.
  The encode and queue latencies (`p50_encode_ms`, `p95_encode_ms`,
  `p50_queue_ms`, `p95_queue_ms`) are now numbers in the JSON log, not
  strings.
- A Pier that encodes a session in software only (`video.encoder:
  "software-h264"`, Auto on a host with no GPU encoder, or a GPU encoder
  that was unavailable for the session) now tells the Deck why an Auto or
  Speed request is served as Software (`software_encoder_only`), as the
  Linux Pier does. Before, the Deck saw the downgrade with no reason. A
  session on several displays where only some fell back keeps naming each
  of those displays' own reason.
- Sign-ins no longer each read the GPUs and displays before their password
  prompt. The read the multi-monitor offer needs now skips the Media
  Foundation encoder inventory and the firmware fingerprint, runs one at a
  time off the connection's thread, and is shared by every sign-in that
  arrives meanwhile. A sign-in waits for it at most three seconds, then is
  offered the last reading from the past minute, or the offer stands and
  the signed-in session reads the displays itself. The IddCx readiness
  check is shared the same way and, when it does not answer in time,
  withholds the offer for that sign-in instead of holding its prompt.

### Linux Pier

- The installer drives Arcen's virtual tablet pen with the Wacom X driver
  when that driver is installed (`/etc/X11/xorg.conf.d/95-arcen-virtual-pen-wacom.conf`,
  matched by Arcen's pen name, press threshold at the pen's contact floor),
  so on X11 the pen appears as a Wacom stylus and eraser, as a local tablet
  does. Without the driver nothing is written; a file of that name that is
  not Arcen's is kept; uninstall removes Arcen's. In Autodesk Flame set the
  tablet's pointer margins to 0 (#946).
- On a joined console's X server, which reads none of Arcen's pen
  settings, a light pen stroke now makes contact: the Pier raises pressure
  below libinput's default threshold to just above it, and firmer pressure
  passes through unchanged. A pen whose in-front check fails gets the same
  5-second grace as keyboard and mouse; still failing after it, the pen is
  withdrawn, its device made anew behind the shut gate, and Tablet support
  resumes once the new device passes its own check (at most three times an
  attachment). Before, one failed check withdrew the pen for the session
  (#949).
- A joined console whose Deck leaves without a resume hold (a closed Deck,
  a displaced one, the end of an attachment that is not held) is handed
  back locked as the Deck leaves, before the Pier waits for its encoders to
  stop; the console stays this attachment's, and no new attachment can
  start, until they have. Before, the lock waited for that stop, with no
  limit for a multi-monitor set (A3-04).
- A monitor replacement refused before it is served (another contract, no
  frame stream, another binding, no keyframe) whose capture does not stop
  within the retirement bound now ends every monitor together at that
  bound, its stop going on, on its own. Before, the attachment waited for
  that stop with no limit, and while it waited neither monitor's end was
  seen, so both Deck windows froze (A3-03).
- No new attachment can start encoders while a child of the previous
  multi-monitor attachment may still hold its slot, on every way that
  attachment ends: a Deck gone during the hello, a setup refused after the
  set started, a set whose second monitor failed to start, and a monitor
  taken out for its restart whose old capture outlived the restart's bound
  or whose restart a disconnect cancelled. Every child of the set now
  carries the attachment's evidence until it is seen to exit, and the
  attachment gives back the display and the session only then. A child
  whose exit cannot be seen is reported as such. Before, these ends gave
  everything back after five seconds, or at once (A3-01, A3-02).
- A monitor restart whose ended capture is still not reaped after the
  retirement bound now ends every monitor together, its stop going on, on
  its own, instead of waiting for it with no limit. Before, such a wait left
  the other monitor's end unreported and both windows frozen (A1-05).
- After a monitor replacement refused at adoption, the monitor's next try
  starts only once that replacement was seen to exit; one not seen to exit
  within the retirement bound ends every monitor together (F-04).
- A multi-monitor attachment whose encoders are still stopping when it ends
  now waits for them, once the desktop is locked, before it gives back the
  display and the session, also when the Deck's connection is held for a
  resume. Before, after five seconds a returning Deck could start its
  encoders while the old ones still held the GPU's encoder slots, and its
  set failed to start (A1-02).
- A Wayland output resize whose old capture, or refused replacement, was not
  seen to exit now ends the attachment (the desktop is kept) instead of
  restoring the previous size beside it (F-04).
- A monitor replacement refused after it started (another binding, no frame
  stream, no keyframe) whose capture was not seen to exit now ends every
  monitor together instead of retrying beside it (F-04).
- A monitor restart whose ended capture, or refused replacement, was not seen
  to exit now ends every monitor together instead of starting another
  encoder on the same output (F-04).
- A multi-monitor start that fails stops every monitor already started at
  once and waits for them within one bound, and a restart or Speed-fallback
  replacement that is not served is retired within the same bound; one
  capture that does not stop no longer holds back the others or the hand-back.
- A capenc that fails or misses READY is waited for within the same bound,
  then reaped on its own, so a multi-monitor start's rollback is not held.
- A capenc that fails its start and is not seen to exit within that bound
  now ends the start: Auto's codec fallback and the resize retry no longer
  start a second encoder beside it.
- A Wayland output resize whose capenc fails that way now ends the
  attachment instead of restoring the previous size and starting another.
- A quality change whose colour capenc has no conversion for (BT.709 with
  Display-P3 primaries on a ten-bit SDR desktop) keeps the current plan
  instead of ending the stream; an automatic capture restart or Speed
  fallback ends the attachment when the old capture was not seen to exit,
  and an attachment that ends before streaming stops its capture within
  the teardown bound.
- A Deck's later quality change now reaches capenc with the transfer and
  primaries the desktop serves it (an HDR ask on a declared PQ desktop is
  PQ/BT.2020, not BT.709) and only after the old capture was seen to exit,
  within its bound; one that does not exit ends the attachment instead of
  running beside its replacement.
- A single display's capture that is replaced (after its capenc ended,
  after Speed fell below its floor, or for a resize) now starts and waits
  for its first keyframe beside the attachment. A disconnect, a lost desk
  privacy or a service stop is handled at once and stops the half-started
  capture. Before, the attachment waited for capenc, up to its READY and
  keyframe timeouts, before it noticed.
- An X11 resize now also stops the old capture and retargets the screen
  beside the attachment. A disconnect, a lost desk privacy or a service
  stop during them is handled at once. The old capture gets at most 5
  seconds to stop; the screen is never retargeted under a capture that has
  not stopped, and the Deck is told why. A retarget that was interrupted
  is still restored at the end of the session, and a resumed attachment
  first puts the screen back at the size it was served at. Before, the
  attachment waited up to about 7 seconds for these, longer if the old
  capture's process did not go away after it was killed.
- An X11 resize also waits for the writer to send the old size's last
  frames beside the attachment, so a disconnect, a lost desk privacy or a
  service stop no longer waits up to 10 seconds behind it. When the
  attachment ends during a resize, the desk's screen is restored, or handed
  to the next attachment, only once the old capture has stopped (at most 5
  seconds). A resumed attachment whose screen cannot be put back at the
  size it was served at captures the size the screen reads back at, and is
  refused when that cannot be read; before, it captured the old size
  regardless.
- When the old capture of a resize outlives its 5-second bound, the desk's
  screen is restored only once that capture has actually exited (within a
  minute), and is left as it is when it never does; before, the screen
  was restored at the bound while the killed capture might still hold it.
  The same holds when an attachment's display is dropped instead of handed
  over. A screen read back after an unfinished resize counts only when it
  shows one head; a second head makes the resumed attachment refused
  rather than captured at the wrong size. A Wayland output resize also
  waits for the writer beside the attachment, as the X11 resize does.
- The screen is also not restored under the capture a resize had just
  started: a resize cancelled while that capture waited for READY restores
  only once it has exited. A capture that was killed but never seen to exit
  no longer counts as exited, and a deferred restore cancelled with its
  runtime is given up instead of written.
- That capture stays fenced once it serves: the screen is restored after a
  disconnect, a service stop or an aborted attachment only once it has
  exited, and is left as it is when its exit is not seen. Before, the
  restore no longer waited for it once its first keyframe was served.
  An attachment's first capture is fenced the same way from its start, so
  the screen is no longer restored while that capture is still being
  reaped either. A disconnect whose capture does not stop within 5 seconds
  now ends the attachment anyway, and the screen is restored once that
  capture has exited (within a minute); before, the attachment waited for
  it and held the session's slot. A session that holds no display guard
  (Wayland, or an X11 session that was not resized) no longer fences its
  first capture, so its resume is not refused because of it.
- The screen is no longer restored under a capture that replaced the first
  one: a capture restarted after it ended, the Auto capture that follows a
  Speed shortfall, and the capture respawned for a client's codec request
  are fenced like the first, so a disconnect that does not stop them
  within 5 seconds restores the screen only once they have exited. Before,
  only the capture they replaced counted.
- A multi-monitor Wayland desktop whose compositor replaced its streams
  while one monitor's capture was restarted now moves input to the new
  streams too, as a single display already did.
- A session that asked for Auto or Speed and is served as Software because
  NVENC was unavailable at start now tells the Deck why
  (`software_encoder_only`), as a Pier configured for the software encoder
  already did.
- Deciding whether to keep or renew the Pier's certificate now reads the
  certificate, its ownership marker and its pin files only up to a size
  limit, and only when each is a regular file. An oversized or unexpected
  file stops the install or `new-host-cert` with that file named, instead
  of being read whole or taken as a lost ownership claim.
- A certificate or key path that names a FIFO is now refused as "not a
  regular file" at once. Before, loading or reloading the TLS material
  could wait forever for a writer.
- A GNOME (Wayland) desktop: a captured frame whose producer marks only part
  of it as the picture (a crop) is now refused rather than encoded whole, so
  padding or content outside that part can never reach the Deck. Monitor
  streams, which carry no crop, are unchanged.
- The Wayland software encoder accepts a frame whose last row has no
  padding, as PipeWire allows; before, such a frame ended the stream. It
  also copies only the parts of the screen the desktop reported changed,
  instead of every pixel of every frame.
- Each encoded video frame is no longer copied a second time to put its
  header in front of it.
- The audio helper is restarted when it is still connecting to the sound
  service after ten seconds; a connected but silent desktop is still left
  alone.
- Xorg Grading and software sessions no longer wake every millisecond on a
  still desktop; they sleep until the next frame is due.
- An XShm segment the X server hands over is checked to be as large as the
  picture before it is mapped; a short one falls back to `XGetImage`
  instead of crashing the encoder. The experimental ten-bit capture pipe
  refuses a frame header whose row stride or size is out of bounds.
- `install_arcen_pier --uninstall` and `deploy-pier.sh --uninstall` now
  remove nothing until the Pier service is proven stopped (no main process
  left). A stop that fails, or a state systemd cannot report, stops the
  uninstall with nothing removed and says how to stop the service; before,
  the files, unit and (with `--purge`) state went while the service could
  still run, and the uninstall reported success.
- `deploy-pier.sh` keeps an existing `/etc/arcen/pier.json` and
  `/etc/arcen/xorg.conf` on update, and installs nothing if the kept
  configuration does not validate with the new build. `--replace-config`
  restores the packaged defaults after a copy that keeps owner and mode.
- The installer no longer makes a hardened configuration world-readable:
  a QUIC migration, its rollback copy, the login-display move and
  `--force` keep `pier.json`'s owner and never widen its mode, a linked
  `pier.json` is refused instead of being followed, and `/etc/arcen` is
  never widened. Every file the installer writes has its final mode from
  creation.
- After a password sign-in to a dedicated desktop, the sign-in's PAM
  conversation forgets the password once the account checks are done,
  instead of keeping it for the desktop's whole life.
- A joined console's sign-in no longer waits past its 15-second display
  deadline for an X server that accepts the connection but never answers:
  the handshake is bounded by the deadline and the sign-in is refused with
  the desk given back.
- A connection that ends abnormally while it holds a resumable session no
  longer leaves that desktop refusing every later resumable sign-in until
  the Pier restarts, as on the Windows Pier.
- A connection attempt the Pier answers with an address check (a QUIC
  Retry) or refuses before TLS no longer starts a connection task first;
  the decision is made where the attempt is accepted, as on the Windows
  and macOS Piers.
- On a GNOME Wayland desktop, a one-display session that the capture
  itself serves as another pipeline now tells the Deck why, whatever the
  reason. Before, the Deck saw such a downgrade with no reason. Examples:
  Speed at a size the host has not measured Speed for, served as Auto
  (`copy_path_not_rate_qualified`); HDR on an output whose HDR state is not
  proven, served as Grading (`hdr_output_not_proven`). A reason the plan
  already gave still comes first, and a Match My Layout session is
  unchanged. Speed that falls below its floor mid-session is still
  reported by the runtime guard (`speed_runtime_below_floor`), as before. A display resized mid-session to a size with no
  Speed rate now reports the shared `copy_path_not_rate_qualified`.
- A USB device forwarded from a Deck now reports how many bytes each write
  to it took. Before, every write was reported as zero bytes, which some
  device drivers treat as a failed write. It needs a Deck of this release.
- Exact still image: the record of what changed on screen, kept for the
  Deck while video frames are dropped, now has a hard size limit. A damaged
  record, or more than the limit can hold, makes the Pier start the exact
  image over instead of growing the record or passing on an incomplete one.
- A Pier set to the software encoder (`video.encoder: "software-h264"`)
  now serves Match My Layout on two or more displays for an Auto or Speed
  request: every display gets OpenH264's H.264 4:2:0, eight-bit, at up to
  60 FPS. Before, it tried to encode the session's H.265 on OpenH264 and the
  session was refused (`encoder capacity admission rejected`). A display
  that needs full colour is now refused on such a Pier, as on Windows,
  instead of being served 4:2:0, with a reason that says the Pier encodes
  with OpenH264 and cannot serve a full-colour display. The NVENC session
  limit and software fallback setting no longer apply to a Pier that has
  no NVENC.
- A Pier set to the software encoder now tells the Deck why an Auto or
  Speed request is served as Software (`software_encoder_only`). Before,
  the Deck saw the downgrade with no reason.
- Sign-ins no longer queue behind each other for the read of the console's
  displays that the multi-monitor offer needs. One read runs at a time and
  every sign-in that arrives meanwhile shares it; a sign-in waits for it at
  most three seconds, then is offered the last reading from the past
  minute, or the configured displays. A read that hangs (a directory
  service that does not answer) is given up after fifteen seconds. A slow
  directory service or a busy multi-session host could hold every sign-in
  before.
- On a GNOME Wayland desktop, a Deck that asks for Speed on two or more
  displays is now told why it gets Auto: the reason
  `speed_multi_output_unqualified` arrives with the stream and on each
  display's media plan, as `fidelity_multi_output_unqualified` already did
  for Grading and HDR. Before, the Deck saw the downgrade with no reason.
  Speed stays a one-display contract on Wayland until the host's
  qualification proves Speed rates for several displays at once.
- A sign-in that asks for a display mode the Pier does not know is refused
  with a fixed message; the Pier no longer repeats what the Deck sent in
  its reply or its log.
- A sign-in answer the Pier cannot read is logged by the kind of error and
  where it occurred only. Before, the log line quoted the value the Deck
  sent, which could be any text and, in a malformed answer, the password.
- Many connections ending or refused at once no longer each keep a closing
  task waiting for the Deck: past a limit they close at once, and a Deck
  that keeps sending while its session closes is cut off after 1 MiB.
- A sign-in that lists more than 16 of the Deck's displays is refused as
  malformed while it is read, and only the first 16 display refresh rates
  are read. A Deck with up to 16 displays signs in as before.
- A connection that has not started its session when the Pier's admission
  deadline passes is now closed. Before, it could stay open, kept alive by
  the Deck, after its place had been given up.
- Typed text and the input clean-up at the end of a session open an X11
  desktop's X server the way the rest of the Pier does: only with the
  session's own authority file, checked when it is opened, and only to an
  X server proved to be the session's. A session without an authority
  file types by key position only.
- A large image copied either way no longer holds up the session while
  the Pier checks it: the check (a full decode of the picture) runs beside
  the session, and a copy that repeats the one just sent is not decoded
  again.
- On several displays in a ten-bit full-colour session (Grading or HDR), a
  display marked to save bandwidth is now served full colour, and its
  media plan says why (`chroma_420_outside_full_color_contract`), as on
  the Windows Pier. Before, it was served 4:2:0. A display moved to the
  software encoder beside NVENC displays now says why on its own media
  plan (for example `hardware_encoder_ceiling`), as on the Windows Pier.
- When the hardware encoder limit leaves one display without an NVENC
  session, the display that the software encoder cannot take (for
  example a portrait 2160x3840 one) keeps NVENC and the others move to
  software, as on the Windows Pier. Before, the primary display kept
  NVENC and the session was refused. Among displays the software encoder
  can take, a larger secondary display now keeps NVENC ahead of a
  secondary listed earlier; the primary still comes first. So on a session
  that was already served a different display may now be the one on the
  software encoder, at up to 30 FPS. A requested codec
  that cannot encode the display kept on NVENC (for example H.264 on a
  5K display) is refused at sign-in, naming the codec and the size.
- The log lines about measuring the encoders of several displays
  (`aggregate encoder admission ...`) now use the `arcen::media` target
  instead of `arcen::capenc` and carry an `event` field (for example
  `encoder_admission_decision`), as on the Windows Pier. A candidate that
  did not keep up is now also logged as a warning naming the thresholds it
  missed.
  The encode and queue latencies (`p50_encode_ms`, `p95_encode_ms`,
  `p50_queue_ms`, `p95_queue_ms`) are now numbers in the JSON log, not
  strings.
- The cookie of the private X server the Pier starts for a sign-in no
  longer appears on a command line, where other accounts on the host
  could read it while the desktop started. The Pier writes the authority
  file itself, and the installer no longer requires `xauth`.
- When a Deck asks for Native tablet without offering a captured tablet,
  the Linux and macOS Piers now say so, as the Windows Pier already did,
  instead of blaming the host's USB support. The modes served are
  unchanged. The macOS Pier's refusal of Tablet support to a Deck without
  a pen now reads "local termination unavailable", as on the other Piers,
  instead of "local tablet termination unavailable".
- Typed text (an input method, Characters or Paste as Keystrokes) on an
  X11 desktop stops at once when someone at the desk switches to a text
  console while it is being typed, instead of typing the rest at that
  console's login prompt.
- A sign-in disclaimer with a line break, including a final newline, or
  another control character is refused when the Pier starts, with the
  reason. Every Deck refused such a disclaimer, so no one could sign in.
- With a sign-in disclaimer configured, a password sign-in is possible
  while the Pier holds a session for its Deck's resume: the sign-in is
  shown the current disclaimer and must acknowledge it, and may take the
  held session over. Before, every sign-in was refused until the resume
  window ended (180 s by default). A Deck older than this release is still
  refused until then.

- Match My Layout on an Xorg desktop no longer falls back to one picture
  when the whole layout does not fit, for example four 2560-pixel-wide
  displays on a desktop limited to 8192 pixels. The Pier serves your
  primary display and as many of the others as fit, in your order, and
  your Deck names every display left out. Wayland desktops are unchanged.
- When the microphone helper fails or the microphone stream cannot recover,
  the Deck now turns its microphone off. Before, the Deck ignored the
  Pier's request and kept capturing until the session ended.
- `arcen-pier probe-microphone` records the Deck's microphone as the
  signed-in user's applications hear it and checks it for the headless
  Deck smoke's test tone, as the Windows and macOS Piers already do. It
  needs `parec` (PulseAudio utilities) and changes no device or default.

### macOS Pier

- `usb.native_tablet = "disabled"` in `pier.json` now turns Native tablet
  off: a Deck that forwards its tablet is told the administrator turned it
  off and uses Tablet support. Before, the setting was accepted and ignored.
- When a Deck leaves a shown desk, giving the desk displays their own mirror
  sets back is read back and made again up to three times. A give-back that
  still fails no longer throws away the mirror sets kept for it: the lock
  guard gives them back, as after an agent that died, before another Deck
  can be served, and that recovery now also restores a desk display that
  the Deck's departed display left mirroring nothing. Before, one failed
  transaction (seen in the lab as `CGCompleteDisplayConfiguration` 1014)
  was logged and the mirror sets were lost (A3-07).
- A shown desk is arranged only once the mirror sets its displays had are
  kept beside the attachment record, written whole; when they cannot be
  written, the desk is left as it is and the Deck is still served. Before,
  the write failure was only logged, and a recovery after the agent died
  had no mirror set to give back (A3-06). The mirror sets kept and given
  back are read when the desk is arranged, not before the Deck's hello: a
  desk display a person took out of a mirror set during the sign-in is no
  longer put back into it when the Deck leaves (A3-08).
- Two user-activity declarations at the same moment (two passwords
  submitted at the lock screen at once) renew one power assertion. Each
  could read that none was held yet and ask for a new one, and only the
  last one's id was renewed after that (A3-11).
- With Match My Layout on a shown desk, input takes the displays' new places
  after the desk is arranged only when every one of them reads back, read
  again for up to a second. A display whose place did not read kept its place
  from before the arrangement while the others moved, so its clicks landed on
  the wrong screen; now the desk is given back to the places proved before
  instead (A3-09).
- A shown desk is arranged around the Deck only after the last step that
  may still refuse the session (desk privacy, sound, the results the Deck is
  sent). A refusal in between let the lock guard and the attachment record go
  while the desk's displays still mirrored the Deck's primary, so an agent
  that died before giving them back left nothing to restore a person's own
  mirror set (A3-05).
- A display removal that never finishes after a Deck leaves (the mirror watch
  stuck in a display transaction) no longer keeps every later Deck out. After
  30 s the agent is replaced as for any stuck hand-back step, its lock guard
  still armed, and launchd starts a fresh one; a removal that finishes late
  still holds the session slot until it does (A1-01).
- A shown desk is arranged around the Deck (its displays mirroring the Deck's
  primary) only once the lock guard is armed and the attachment recorded, not
  during the sign-in. An agent that died between the two left a desk display
  that mirrored another desk display with no recovery to give its mirror set
  back; now nothing at the desk has changed by then. Without a record the
  desk is left as it is (A1-03).
- Match My Layout is served again. Its displays were refused before the hello
  as "not read back as planned: … has no current mode", because macOS gives
  the long-running agent no mode for a display made after it started. The
  mode is now only logged, as v0.23.2 never read it; the displays' places
  and extents are still read back and proved (#920).
- Declaring user activity (a Deck arriving at sleeping displays, a password
  submitted at the lock screen) now renews one power assertion instead of
  adding one each time. With display sleep off, every one of them stayed
  listed in `pmset -g assertions` for as long as the Pier ran (LF-708-07).
- A sign-in refused before its password is proved, because it names another
  account or no account, no longer tells the Deck who is signed in at the Mac:
  it says only that another account is, the same for an account that does not
  exist. The console owner is named only after the password is proved, as in
  v0.23.2 (#921).
- Match My Layout at the lock screen is served on the Mac's main display as it
  is once the session slot is held, not looked up by the display ID read
  before the sign-in. A Deck that reconnected while the leaving attachment's
  panel was still main was refused with "the session's main display could not
  be read" (A1-04).
- A Deck that reconnects at once is served the Mac's main display as it is
  once its session slot is held, not the leaving attachment's display read
  before the sign-in, which failed with `capture_start_failed` (LF-M02).
- A private desk is left as it is again, as in v0.23.2: it stays the main
  display and dark, and the Pier no longer tries to make the Deck's display
  main, which failed every private attachment after 3 s with an error
  (LF-M01).
- After an agent that arranged the desk dies, a desk display goes back into
  the mirror set it had before the attachment (another desk display), not to
  none: the arrangement keeps those mirror sets beside the attachment record
  until it gives them back (F-03).
- A display tear-down still running after the hand-back's 20 s wait now
  keeps the session's admission until it finishes. Before, the next Deck could
  be admitted and the late give-back overwrote its desk arrangement (F-02).
- A shown desk whose attachment record cannot be written or read is served
  again, as in v0.23.2: its lock guard arms and only locks, without reading
  the record path. Every sign-in was refused as uncovered while the record
  folder stayed unreadable. A private desk's guard still has to identify the
  record before it arms (A1-06).
- A lock guard started after its agent could not write the attachment record
  now only locks: it no longer adopts a record already at that path, so it
  never removes another attachment's record or releases a mirror set (F-06).
- A private desk is no longer mirrored to the Deck's primary display when the
  Deck's displays are arranged. The arrangement comes before desk privacy is
  armed, so the mirror showed the session on the lit desk until then (F-01).
  The Deck's primary is still the main display.
- `remove_record` is `#[must_use]`, so the shared strict lint gate passes again.
- A lock guard reads the record again right before removing it, never replaces a
  held record it cannot read, is marked fired before its pipe closes, takes no
  directory for a record. A desk whose ownership stays unknown is left dark: a
  session that reads locked after Fast User Switching may not hold the console.
- A lock guard notes its record's file when armed and reads nothing after its
  agent dies before the first lock attempt, and a record it cannot read is
  not taken for a newer attachment's: the desk's tables are kept and retried.
- A required desk whose sidecar cannot be written is not recorded, a lock
  guard gives nothing back to (and removes no record of) a newer attachment,
  and a Deck leaving before its hello is reported locked only when confirmed.
- After an agent dies, a `privacy.desk = "required"` desk stays dark through
  an inconclusive console reading, a restarted agent keeps it required from
  a sidecar beside the attachment record rather than the configuration it
  reads now, and the
  lock guard retries a give-back that left a display dark before it exits.
- An agent whose watchdog thread cannot start now exits for launchd to
  replace it before admitting a Deck, and a Deck that leaves before its
  hello is locked out before anything is written to stdout.
- A dead agent's lock guard (and a restarted agent) keeps a
  `privacy.desk = "required"` desk dark until the session locks instead of
  giving it back unlocked after 60 s, and a desk display whose darkened
  table could not be read back is still verified, or keeps its saved
  tables, on hand-back.
- A hand-back step stuck for 30 s now replaces the agent with its lock
  guard armed, which locks the session and gives the desk back; a failed
  sound or microphone result is logged only after the hand-back.
- A driver that binds later to one interface of a bridged HID device now
  revokes every interface of it at once, before the session is told
  (within 250 ms), and the child exits. Before, sibling interfaces kept
  taking reports and a stalled session kept them alive.

- A Match My Layout display that stays mirrored now refuses the layout by name (`display_mirrored`, also at capture start) instead of serving a smaller one, the mirror watch is stopped and joined before the desk is given back, and an unreadable display list refuses the desk arrangement instead of proving it empty (#842, #843).
- A HID child no longer reports ready without its driver recheck and console
  watch running, leaves on console loss without blocking on its notice, and
  refuses a forwarded device whose drivers it could not read whole instead of
  reading that as "no driver".
- A Mac where someone once set the Arcen display to Mirror serves sessions
  again: the Pier sets its own display back to Extended before capture and
  whenever it is mirrored during a session, and a display it cannot set
  back is named to the Deck (`display_mirrored`) instead of the generic
  capture failure (#842).
- With a physical display attached, the Deck's primary display is now the
  Mac's main display while the Deck is connected (menu bar, Dock and new
  windows appear on the Deck), and the physical display mirrors it: dark
  with desk privacy on, lit with it off. The Mac's own arrangement comes
  back when the Deck leaves (#843).
- Double- and triple-clicks from a Deck reach applications as such. Each
  posted press and release, and each drag, carries its click count, counted
  with the Mac's own double-click speed; moving the pointer away or
  changing modifier keys between presses starts a new click, as on a Mac,
  and a drag with any button, a side button included, carries that
  button's count. Before, every press reached applications as a single
  click (#845).
- Deciding whether to keep or renew the Pier's certificate now reads the
  certificate, its ownership marker and its pin files only up to a size
  limit, and only when each is a regular file. An oversized or unexpected
  file stops the install or `new-host-cert` with that file named, instead
  of being read whole or taken as a lost ownership claim.
- A certificate or key path that names a FIFO is now refused as "not a
  regular file" at once. Before, loading or reloading the TLS material
  could wait forever for a writer.
- The process that publishes a bridged tablet's or forwarded device's HID
  devices now checks each device itself before it exists: only the kinds
  the Pier publishes (pens and the tablet's own interfaces; game
  controllers and vendor interfaces for a forwarded device), with the
  usage its report descriptor declares, and only while the account it runs
  as holds the console. It removes the devices if that account leaves the
  console. Before, it published whatever the Pier's session handed it. A
  tablet interface that holds a mouse inside its pen or vendor collection,
  reports relative motion, or has pointer axes, a wheel or buttons outside
  its pen collection, is no longer published either.
- The process that publishes the Pier's virtual keyboard, pointer, tablet
  and forwarded devices now publishes them only for a Deck the Pier service
  handed to that desktop: a signed Pier's process started any other way
  publishes nothing, and so does one that cannot verify its own signature.
  The virtual keyboard and pointer also exist only while their desktop is
  on the Mac's screen.
- A Pier service that cannot verify its own signature now refuses to start.
  Before, it read the failed check as a developer build and accepted any
  agent started from the installed Agent Helper's path.
- After publishing a tablet's or forwarded device's HID devices, the Pier
  reads back what macOS made of each one and removes them all, before any
  input reaches them, if macOS treats one as a mouse, keyboard or anything
  else the Pier does not publish.
- A Deck that connects while the Mac's displays are asleep is asked for its
  password first; the displays wake only once the account is proved. Before,
  any connection woke them, password or not. A Mac with no display that
  wakes now refuses the Deck after its sign-in, saying it has no display it
  can serve.
- A session is refused, with a reason the Deck shows, when the Pier could
  neither start the process that locks the session if the Pier stops nor
  record the attachment for the next start. Before, the session was served
  with nothing to lock it. The Windows Pier already refused it.
- When the Pier cannot read whether the Mac's session is locked, it now
  asks again and, if it still cannot tell, serves the Deck the lock screen
  on the existing display instead of making new displays, which a locked
  session would keep until it is unlocked. Once the session reads as
  unlocked, the Deck moves to the desktop with its whole layout, as after a
  sign-in at the lock screen.
- A Deck connecting no longer makes the Pier check its microphone driver
  on the thread that serves the other sessions: nothing is checked when the
  microphone is turned off, the check runs beside the sessions, its answer
  is reused for a few seconds, and a check that hangs counts as "no
  microphone" after half a second.
- A sign-in that lists more than 16 of the Deck's displays is refused as
  malformed while it is read, and only the first 16 display refresh rates
  are read. A Deck with up to 16 displays signs in as before.
- When the Mac's Arcen microphone fails during a session, only the
  microphone stops and the Deck turns it off; the session goes on. Before,
  the whole session ended.
- When the Deck's microphone fails or loses its permission during a
  session, the Arcen microphone on the Mac now stops at once, as it does on
  the other Piers.
- When the Deck's microphone audio arrives badly out of order, the Pier
  stops the microphone for the rest of the session, as the Linux Pier
  already did, instead of carrying on from the out-of-order audio.
- The Pier reads from the Mac's clipboard only what the session may send.
  With images only, a copy that holds both text and an image is sent as
  the image without its text being read; with clipboard set to receive
  only, the Mac's clipboard is not read at all. An image copied on the Mac
  is checked as a PNG before it is sent, as on the other Piers.
- The installer replaces the Pier's TLS key when a person could once have
  read it (a Mac an earlier build gave the support folder to). Each Deck
  must then pin the Pier again, after checking that the certificate
  SHA-256 it shows matches the one the installer printed.
- An operator's own key and certificate are never replaced. If such a pair
  could have been read, the install stops until it is removed, or replaced
  and accepted with `arcen_accept_identity` (see `hosts/macos/PACKAGING.md`).
- A password for another account than the one signed in at the Mac no
  longer reaches that account's Arcen agent. The Pier refuses it before
  checking it, with the same "someone else is signed in" message as
  before, so the Deck now sees that message even when the password was
  wrong. A Deck signing in as the account at the Mac, by its short name,
  full name or another name the directory gives it, signs in as before.

### macOS Pier (preview)

- Desk privacy reads its input filter back every 100 ms and ends a `required` session (reports live input otherwise) when the window server keeps it disabled; a timed-out filter start is never joined and blocks further starts until it returns; a filter whose run-loop source cannot be made is refused instead of crashing; hand-back joins run off the agent's shared executor; kept display tables survive an unproved give-back; and the owner-death lock guard writes nothing to stderr until its lock is decided.
- A Deck that leaves while its sound or microphone result is sent now locks
  the session through the ordinary hand-back before desk privacy and the lock
  guard are given up, the mirror watch starts only once nothing before the
  stream can return, and a finished native job no longer waits for an
  unrelated job that took its slot.
- Desk privacy whose input filter does not start within two seconds is now
  refused at once (`required`) instead of waiting for the stuck filter, and
  a filter that starts late is removed at once (within about a quarter of a
  second).
- The process that publishes a bridged device's HID devices exits promptly
  once the console leaves its account, even when the session has stopped
  reading it, and no longer announces its devices ready when it could not
  start that console watch. Before, a stalled session could keep the
  devices alive, and a failed watch went unnoticed.
- A forwarded USB device no longer waits forever for a transfer the Pier
  could not pass to the Deck (its queue full, or the Deck's bulk lane not
  back within five seconds): the Pier answers that transfer as failed, so
  the device's driver tries again instead of the device going silent. The
  answer waits until the queue has room, and a bridged tablet does not
  count it as a tablet error, so a stalled lane no longer ends the tablet.
- Match My Layout no longer refuses the session when macOS will not
  create one of its displays. Once the failed displays are proved gone,
  the Pier tries one smaller layout: all your displays except the one
  macOS refused, or your primary display alone when macOS does not say
  which one failed. Your Deck names every display left out. A display
  whose HDR could not be proved still refuses the layout.
- Match My Layout's displays are now read back from macOS before the
  session starts: each must be on, at its planned size, and placed beside
  your primary as your Deck will show it. A layout macOS does not keep is
  not reported as served; the Pier tries your primary display alone, and
  your Deck names the displays left out. Displays for a Deck monitor with
  a scale other than 1x are now placed side by side at their full pixel
  size, as the Deck is told, instead of at the Deck's own point positions,
  where a scaled neighbour overlapped them.
- If the helper that holds Match My Layout's displays reports a different
  number of displays than were asked for, or the same display twice, the
  Pier now treats that set as failed instead of serving a layout with
  displays missing or repeated.

### macOS Deck and Windows Deck

- Both Decks now send the pen through one shared path, so the same pen
  input reaches the Pier as the same messages from either Deck. While a pen
  is in range, no window's mouse moves or presses the pointer; on a
  two-display Mac Deck the second window's mouse used to slip between pen
  samples and break pressure. A right or middle click that the tablet driver
  sends as a plain mouse click is now the pen's button on the Mac, where it
  was lost. When the Pier takes the pen as a mouse, the pen's right and
  middle clicks work on both Decks and mean the same buttons on an older
  Linux Pier. A pen mode change while the pen is in range releases it first,
  and while the pen is held as a pen the wheel no longer scrolls (#948).
- A Deck that reconnects to another host reads a local copy again when
  another application held the clipboard at its first read. The look-again
  budget spent on the previous host was carried over, so that copy was given
  up at once and never sent (A1-08).
- Neither Deck sends a read the clipboard changed under, however long it
  keeps changing (it looks at it at most every two seconds, and sends it once
  it holds still), and the Windows Deck no longer sends a host image back
  when only its auxiliary `CF_DIBV5` copy failed to publish.
- The Windows Deck, like the macOS Deck, no longer sends a copy mixed with
  one made while it was reading it, and neither Deck skips a local copy made
  just after it pasted a host item: the item is recognised by Arcen's origin
  marker, not by the clipboard's change count after the write.
- The macOS Deck no longer sends a copied image mixed with a copy made
  while it was reading it, and no longer copies a whole large PNG or
  converted TIFF before checking its size.
- The Windows Deck's video decoder reuses its compressed-picture buffer
  from picture to picture instead of allocating new ones for every
  picture and slice, and an idle presenter no longer wakes 125 times a
  second when it has nothing to report.
- The Windows Deck's USB component runs forwarded-device transfers on a
  few reused worker threads instead of starting a thread for each
  transfer, and a waiting read no longer wakes 20 times a second; a
  cancelled transfer is woken at once. Connecting to the component no
  longer blocks one of the Deck's async workers while the pipe is busy.
- A USB device you forward now reports how many bytes each write to it
  took. Before, every write was reported as zero bytes, which some device
  drivers on the Pier treat as a failed write. It needs a Pier of this
  release; an older Pier gets the report it always did.
- The macOS Deck's privileged USB helper no longer captures anything for a
  connection that stays silent. Before, such a connection was given the
  first attached tablet, the behaviour kept for Decks from before device
  requests. The current Deck always names the device it wants; an older
  Deck is now refused with a message to update it, unless the helper is
  started with `--allow-unnamed-capture`. A program of the person at the
  console that sends an explicit device request is still served: binding a
  capture to the signed Deck is the next step.
- The macOS Deck's privileged USB helper now captures a device only for
  the signed Arcen Deck. Before, any program of the signed-in user could ask
  it for a tablet. The Deck now proves itself to the helper through the
  operating system's code signing. This helper refuses a Deck from before
  this release; the Deck and its helper install together. A helper that
  cannot verify its own signature captures nothing.
- The macOS Deck's USB helper now releases the port rights and memory of an
  identity proof the system delivered only in part, and never takes such a
  message as a proof. Before, they stayed held by the helper.
- The Windows Deck's USB service no longer treats a claim journal it
  cannot read as an empty one. Before, giving a tablet back with such a
  journal reported success and overwrote the only record of the driver to
  put back. Now the journal is kept as it is, nothing is claimed or given
  back against it, and the service says so until it is repaired or
  removed. The journal is also written to disk before each driver change.
- The Windows Deck's USB service no longer captures anything for a
  connection that names no device; an older Deck is refused with a message
  to update it, unless an administrator puts the file
  `allow-unnamed-capture` in the component's folder. A signed service now
  also serves only a Deck signed by the same publisher; Arcen's own
  Windows builds are unsigned, so they still check the user and the
  installed path only.
- The Windows Deck's USB service no longer waits without limit for a Deck
  that stalls while asking for a device, and a session that loses its
  permission while the device is being taken gives it back at once. A Deck
  that went away before asking is no longer treated as one that asked for
  nothing.
- A Deck makes no decoder for a picture larger than the one the Pier
  negotiated for that display (beyond one block of alignment), and the
  Windows Deck checks a stream against its colour contract before it
  allocates anything for it. A faulty or hostile Pier can no longer make a
  Deck reserve video memory for pictures it never agreed to.
- A video stream whose header states an impossible bit depth or picture
  order size is refused as malformed. Before, such a value could wrap
  around and be read as a plausible one.
- A host that keeps changing its audio stream while the Deck's audio
  playback is busy no longer makes the Deck queue every change: only the
  latest waits, with the audio that belongs to it.
- When the connection stalls for more than two seconds, or more than 512
  inputs wait, the Deck no longer replays the old keys and clicks once it
  recovers: it drops them and releases every key and button held on the
  host instead. The pointer keeps working on every display afterwards:
  the Deck enters the display it is on again, so the host does not ignore
  the next move or click.
- A large image copied either way no longer holds up the session or the
  Deck's window while it is checked: the check (a full decode of the
  picture) runs beside them. An image copied on the Deck was decoded three
  times on the macOS Deck's main thread and twice on the Windows Deck's
  window; now it is decoded once, beside the window. The Windows Deck no
  longer keeps the PC's clipboard open while it converts a copied bitmap.
- An image pasted from the host is decoded once on the Windows Deck, beside
  its window: the bitmap Windows applications read is made from the same
  decode that checks the picture, instead of again on the Deck's window.
- The Windows Deck no longer frees a session window's input while one of
  its own calls is still using it. A window torn down from inside an input
  call (a nested message, or a shell action run on the input) could
  corrupt the Deck's memory and skipped releasing the keys held on the
  host; now the input releases them exactly once, when that call ends.
- The Deck refuses video for a display the host did not set up for the
  session, and keeps the video waiting for all displays together within
  one memory limit. Before, a host could make the Deck keep video in
  memory for any number of displays while decoding fell behind.
- A Deck whose connection could not open its session lane closes that
  connection at once. Before, it could stay open, kept alive in the
  background, after the Deck had reported the failure.
- While video decoding falls behind, the Deck keeps only the host's newest
  pointer position and holds back the host's cursor images and messages
  within a limit, instead of queuing all of them in memory. A host that
  keeps sending session messages the Deck cannot take in ends the session
  with a message that says so.
- Paste as Keystrokes on the macOS Deck no longer reads the Mac's
  clipboard when the host's administrator does not allow its text, and a
  host clipboard policy the Deck does not understand now refuses typed
  paste instead of allowing it. A host that announces no policy (an older
  Pier) still allows it.
- When the host turns the clipboard off for the session, a copy that was
  still being sent to it is dropped at once.
- A Deck signing in to a Pier that holds a session for a resume shows the
  Pier's sign-in disclaimer and acknowledges it, so it can sign in and take
  the held session over (Linux and Windows Piers from this release).
- Match My Layout no longer stops when a host offers fewer displays than
  the Deck has. The Deck asks for its primary and then its other displays
  in order, up to the host's limit, and the session's display note names
  every display left out. A host that offers one display gets your primary
  display as a one-display layout. The display note also no longer calls a
  turned display "scaled" when the host serves it at exactly the size you
  see. A strict smoke still fails a layout with displays left out unless
  it is run with `--accept-host-layout`.
- When a Linux Pier from 0.23.2 or earlier stops the microphone during a
  session, the Deck now turns its microphone off instead of capturing until
  the session ends.

## [0.23.2] — 2026-12-06

A fix release. On a Windows Pier, Match My Layout works on two or more
virtual displays, on a monitor that offers a size one line short and on a
display Windows shows scaled, serves the size Windows sets, is ready sooner
on several displays, and recovers when a virtual display driver restarts
while it checks the displays. A Linux Pier serves two-display Grading on an
8-bit X11 desktop as Auto, signs you in through GDM after a dedicated
desktop ended, and gives the desk a working login screen back, also when
the Pier is restarted meanwhile. A macOS Pier keeps its login window
reachable when the Mac's sound system is stuck. The Windows Deck offers USB
forwarding and Native tablet on Windows 10 22H2.

### Windows Pier

- Match My Layout works on two or more virtual displays from a virtual
  display driver, as it already did on one.
- Match My Layout works when a monitor or dummy plug offers your display's
  size only one line short, such as 1920x1079, instead of failing to start.
- Match My Layout no longer fails with "SetDisplayConfig … returned 87"
  when Windows was showing a display at a lower resolution than the
  display's own, such as a virtual display left at 1280x720.
- When Windows sets a display to another size than the Pier asked for, the
  session is served at the size Windows set and the Deck says so, instead
  of failing.
- Changing a display's resolution on the host during a Match My Layout
  session no longer leaves the Deck showing the wrong picture: the session's
  layout is put back.
- On a PC with an NVIDIA Quadro, RTX Pro or GRID GPU whose displays are
  virtual displays, the displays are put back after a session instead of
  being left as the session set them.
- Match My Layout starts the capture of every display at once, so a
  session on two or more displays is ready sooner: about 5 s sooner per
  display on a GRID vGPU host.
- When the displays do not take the session's layout and the Pier plans
  them again, the session gets 15 s more to set up, once, instead of being
  refused or cut off just before it was ready. If setup still runs out of
  time, the Deck is told why instead of seeing the connection close.
- On an NVIDIA virtual GPU, a mix of a virtual display and the virtual
  GPU's own display is served at the modes they offer, instead of failing
  on a timing the virtual GPU refuses.
- When a virtual display driver restarts while the Pier checks a Match My
  Layout session's displays, the displays are put back and planned again,
  and the session starts, instead of being refused.

### Linux Pier

- Grading on two or more displays of an X11 desktop that was started for
  8-bit presets is now served as Auto (8-bit 4:2:0) on every display, as
  on one display, and the Deck is told `auto`. Before, each display was
  sent 8-bit 4:4:4 and the Deck was told `custom`, which no preset names.
  Each display still says why (`eight_bit_source`). (#596)
- An Arcen-first sign-in through GDM's login screen no longer fails after
  60 s with "session launcher timed out" when the login screen was not in
  front, as after a desktop on its terminal ended (a dedicated desktop that
  was signed out). GNOME's login screen restarts its sign-in when it comes
  to the front, which stopped the session it was starting. The Pier now
  sees that the login screen dropped the sign-in and hands it over once
  more with a new one-time token, and you are signed in. (#599)
- After a dedicated desktop is signed out or ends, the desk gets GDM's
  login screen back with a working keyboard and mouse. Before, the login
  screen was left behind its terminal with its input paused, so the desk
  showed no login screen and its keyboard and mouse did nothing until the
  next sign-in. The Pier now replaces that login screen with a new one
  within about 10 seconds. (#616)
- A Pier stopped while it replaces that login screen (a restart, an
  upgrade or reinstall, or a crash) no longer leaves the desk on an empty
  text terminal with no login screen, where every sign-in was refused until
  someone switched terminals. A stopping Pier puts the console back, and
  the next Pier start finishes the replacement. (#622)

### macOS Pier

- When the Mac's sound system is stuck, for example after several installs
  in a row, the login window stays reachable: a Deck is told within seconds
  that the host's video encoder is not answering, instead of being told that
  nobody is logged in, and the Pier serves again by itself once the sound
  system answers.

### Windows Deck

- USB forwarding and Native tablet are now offered on Windows 10 22H2;
  first field qualification pending. The installer includes USB support
  there as on Windows 11. A Windows 10 PC updated from 0.23.x, which left
  it out, shows **Install USB support…** in Settings › USB forwarding.
  (#607)

## [0.23.1] — 2026-12-04

A fix release. A Pier that cannot check a password no longer tells the Deck
that it is wrong. A Deck that leaves during sign-in is handled as a Deck
that left on the macOS and Windows Piers. When a host serves less than you
asked for, every display says why, and the macOS Deck's badge wraps its
text. On a Linux Pier, quitting a Deck app locks a GNOME (Wayland) desktop
instead of ending it, a remote-first sign-in keeps a rotated monitor,
gives the desk its monitors back with the lock screen, and can use another
product's desktop and display number, and going back to 0.23.0 works. On a
Windows Pier, signing in works while Ctrl+Alt+Del or a User Account Control
prompt is up. A macOS Pier locks a session signed in from a Deck that left
before reaching it, keeps a still desktop healthy, serves a new account
while its sound prompt waits, and changes Space on a trackpad swipe. Auto
starts at once on NVIDIA GPUs without AV1. The macOS Deck loses fewer
frames on scaled displays.

### Windows Pier

- Signing in from a Deck while the Ctrl+Alt+Del screen, a User Account
  Control prompt or Windows' sign-in screen is up on your unlocked session
  no longer fails after a long wait with the session left unlocked. The
  Pier locks the session at once, which closes that screen, and then
  unlocks it with your password, so the Deck reaches your own desktop. If
  the session cannot be locked, the sign-in is refused and the Deck says
  why. (#543)
- A test now proves the order the session agent follows when a Deck's
  session ends on the Ctrl+Alt+Del screen or a User Account Control prompt:
  it locks the session first, then hands the displays to the Pier service,
  and only then gives the desk its keyboard and mouse back; a lock that
  fails is logged before anything is released. No change in behaviour.
  (#545)
- On an NVIDIA GPU without an AV1 encoder (anything before the RTX 40
  series, such as an RTX A6000 or a V100), an Auto session from a Deck that
  decodes AV1 now starts with H.265 straight away. The Pier asks the GPU
  which codecs it can encode before it picks one, once per GPU, instead of
  first failing to start AV1 and retrying. This saves about 4.5 seconds on
  every connect. GPUs that can encode AV1 still get it. (#533)
- A session on several displays no longer writes a desk privacy warning
  as it ends: the Pier stops proving the desk dark once the Deck has gone,
  before it gives the desk its own displays back. It also no longer logs
  "lost AU" warnings while it starts the displays one after another:
  frames that wait before the stream has begun are not lost, and the
  stream starts at a fresh keyframe. Both warnings still appear when a
  desk lights up, or a frame is lost, while a Deck is watching. (#542)
- When a Deck connects, the Pier now checks that Windows actually shows the
  desktop once it has set up the displays. If a desktop that showed before
  the change turns black and stays black while Explorer is running, the Pier
  tells Windows' shell that the displays changed and writes an error to its
  log, even at the default log level, saying whether that brought the
  desktop back. A desktop that is dark or black by choice (a black
  wallpaper, a hidden or vertical taskbar, a dark full-screen app, on one
  monitor or several) is left alone and adds no wait. This was seen once
  after a Deck quit and another connected straight away: the desktop stayed
  black, remotely and at the desk, until Explorer was restarted. The cause
  is not known yet. (#553)
- A Deck that leaves while its session is still being set up, before the
  session has heard from it, no longer ends the session with "session
  agent failed: expected client_hello during handshake, received
  arcen_private_agent_attachment" (or "received key_reset_modifiers").
  For example, a Deck that reconnects and drops again at once, or one that
  is closed under `privacy.desk = "required"`. The Pier now handles that
  departure as it handles a Deck that leaves while streaming: the session
  is held for the Deck's return, or locked, as the Pier's settings say.
  (#578)
- With `privacy.desk = "required"`, a session that will not lock (its
  lock screen turned off by policy) no longer gets its desk back unlocked
  after about 25 seconds when the session's attachment ends on an error.
  Before, the Pier waited 15 seconds for the session agent, which was
  keeping the desk dark, to answer, then ended it, and the desk's
  monitors came back on the unlocked desktop. The agent now tells the Pier
  that it is holding the desk. The Pier keeps it and keeps asking for the
  lock, every 5 seconds and then every 30 seconds. It lets the desk go only
  once the session locks or the console leaves the account; a Pier that
  stops or a Windows that shuts down locks the session after the monitors
  come back, as before. (#585)
- A session on several displays that asks for HDR on displays that offer
  none now names the downgrade on each display, as the Linux Pier does.
  The hello's media plan for every display says degraded, with
  `hdr_display_unsupported`. Before, only the `served_pipeline` notice
  after the hello said so, and each display read not degraded. The order
  is the one the Linux and Windows Piers now share: the session's served
  downgrade first, then a lowered frame rate. (#583)

### Linux Pier

- When you sign in with Arcen first from a Deck with a rotated monitor,
  the desktop now keeps all of its monitors after the Deck leaves.
  Before, only one monitor stayed on, because GNOME rearranged the new
  desktop's monitors as it started and could not keep the rotated one;
  the Pier now restores the layout the desktop was created with. (#540)
- An HDR request on an X11 desktop is served as Grading, as before, and
  the Deck now says why: "requested hdr, host served grading
  (sdr_source)", with what an administrator can do about it. The same
  reason reaches the Deck when a GNOME (Wayland) desktop serves Grading or
  HDR as another preset. The Pier logs the HDR downgrade once. (#532)
- A sign-in refused because another account's desktop is in use through
  another remote-desktop product names that product's service again, on
  the Deck and in the Pier's log. A sign-in refused because another Deck is
  attached is now recorded at every log level (`SESSION_HANDOVER`
  `remote_busy` and `SESSION_AUTH_FAIL` `session_busy`). (#536)
- On an NVIDIA GPU without an AV1 encoder (anything before the RTX 40
  series, such as an RTX A6000 or a V100), an Auto session from a Deck that
  decodes AV1 now starts with H.265 straight away. Once the desktop is
  chosen, the Pier asks the GPU that captures it which codecs it can
  encode, once per GPU. Before, it started AV1 first and logged "trying
  another hardware codec". A multi-display session no longer fails an AV1
  probe either. If the GPU does not answer, the Pier behaves as before.
  GPUs that can encode AV1 still get it. (#555)
- When you sign in with Arcen first on a workstation where another
  remote-desktop product keeps the login screen off, the monitors plugged
  into the workstation now come back on with the lock screen when the Deck
  leaves, as they were before you signed in. Before, they stayed dark for
  the whole session. While a Deck is connected they stay off and desk
  privacy applies as before. A Deck with one display whose size the
  session's monitor does not list is now laid out and put back again;
  before, neither worked. (#520)
- On a workstation where another remote-desktop product is installed,
  signing in with Arcen first can now start the same desktop that product
  starts, such as GNOME Classic, for an account that never chose one.
  Name that product's agent configuration file in the new
  `platform.session.default_desktop_from` setting. The Pier then uses the
  desktop set there, or the one that product starts by default, but only
  when that desktop is installed. `platform.session.default_desktop` and
  the account's own choice still win. (#565)
- A login screen that a process outlives after a sign-in is now ended.
  GDM leaves such a process (an `ibus-daemon` of the login screen) running
  after a sign-in at the desk as well as after Arcen's, and one left over
  keeps every later login screen's input method from starting, so each
  later sign-in left one more. The Pier tried to end them already, but its
  request was one that logind ignores for a session that is closing. It
  now signals that login screen's own processes, and only those, and its
  watch between sign-ins does the same for one any sign-in left. (#569)
- When you sign in with Arcen first and the Deck asks for no layout of
  its own, the Deck's departure now gives the workstation's monitors back
  itself, after the session is locked. Before, the Pier's recovery did it
  after the launcher had left, and logged a launcher that did not hand the
  session back. A launcher that really crashes is still recovered.
  (#570)
- A multi-display session served as another preset now says so on every
  display too. When Grading or HDR is asked for across several displays
  of a GNOME (Wayland) desktop, the Pier serves Auto, and each display's
  media plan in the hello now reads degraded, with the reason
  `fidelity_multi_output_unqualified`; before, each display read not
  degraded, with no reason, and only the later `served_pipeline` message
  named it. X11 multi-display sessions served as Auto (`eight_bit_source`)
  or as Grading (`sdr_source`) name their reason per display the same
  way. (#577)
- Signing in with Grading or HDR to a GNOME (Wayland) desktop you left
  running no longer fails during setup with "capture/encoder initialization
  failed" when that desktop was started for 8-bit presets: by an Auto or
  Speed sign-in, or by a sign-in with several displays. Its colour cannot
  change while it runs, so the Pier now serves it as Auto, keeps your
  desktop and applications, and tells the Deck why
  (`desktop_composed_sdr`) and how to get a 10-bit desktop: sign out and
  reconnect with Grading or HDR on one display. A desktop started for
  Grading or HDR still serves them. (#582)
- When you sign in with Arcen first on a workstation whose scripts and
  application launchers expect another remote-access product's fixed X
  display number, such as `:100`, Arcen's session can now use that number,
  so those applications start instead of failing to find a display. Set it
  with the new `platform.session.login_display` setting. The installer
  looks for such a number on the host, uses it when it finds exactly one,
  warns when it finds several, and never changes a value you set. If the number is in use, the session
  takes the lowest free one, as before, and the Pier logs why. (#581)
- Quitting a Deck app no longer signs you out of a GNOME (Wayland) desktop
  the Pier started for you. The desktop is locked and kept, with your
  applications, and your next sign-in returns to it, as it already did for
  a Deck that does not offer to resume. The same holds when a Deck that
  lost its connection does not come back before the reconnect window
  closes: the desktop stays locked instead of ending. Only stopping the
  Pier, or signing out inside the desktop, ends it. (#594)
- Going back to 0.23.0 after installing 0.23.1 no longer leaves a Pier that
  will not start. The installer used to write the X display number it found
  for Arcen's login sessions (such as `:100`) into
  `/etc/arcen/pier.json`, and 0.23.0 refuses that setting. The installer now
  keeps the number in its own file, `/var/lib/arcen/login-display`, which
  0.23.0 never reads, and leaves `pier.json` as it is. A number the 0.23.1
  preview wrote into `pier.json` is moved there by the next install. A
  `platform.session.login_display` you set in `pier.json` yourself still
  comes first; **remove it** (and `default_desktop_from`, if you set it)
  before you roll back to 0.23.0. A freshly installed `pier.json` no longer
  names either setting. (#600)
- To stop using the number the installer found, run it with
  `--no-login-display-convention`. That choice is now kept by upgrades and by
  an uninstall and reinstall, which once set the number again; `--purge`
  forgets it and `--login-display-convention` takes it back. (#598)

### macOS Pier

- Installing an older macOS Pier package over a newer one now really
  installs the older version. If the installer ever keeps another version's
  files, it now fails and says so, instead of reporting success. Packages up
  to 0.23.0 still need `uninstall.sh` run first to go back to them. (#544)
- A new account whose System Audio Recording prompt is still waiting for an
  answer is no longer refused about four times in ten, and the agent no
  longer stops answering for a minute and a half (the Deck read "no Arcen
  agent running yet"). Every session while the prompt waits is served
  without sound, and the Deck says the host is asking for permission to
  record its sound and that the prompt can be answered on the streamed
  screen, instead of sending the user to the host. A refused unlock no
  longer leaves the session locked for this reason. (#534)
- A still desktop no longer reports `HEALTH_CRITICAL` (fps) about once a
  minute, and a still display beside a moving one no longer keeps a
  multi-monitor session critical. `ScreenCaptureKit` says once that the
  screen stopped changing and then goes quiet; the Pier now keeps that proof
  until the screen changes again, and judges each display on its own
  content, as the Linux and Windows Piers do. A window with no keepalive, a
  capture that stops in the middle of motion and a display that falls
  behind its changes are still critical. (#541)
- A trackpad swipe from a Deck now changes Space and opens Mission Control
  as the keyboard's Control + arrow does. The Pier posted the swipe's
  Control + arrow without the Fn and numeric-pad flags a Mac keyboard puts
  on its arrow keys, so macOS did not match it to its own Spaces and
  Mission Control shortcuts. (#574)
- A Deck that is quit, cancelled or loses its connection after it has
  signed in but before its session has started is now treated as a Deck
  that left, not as a failed sign-in: the session is locked, as whenever a
  Deck leaves, and the next Deck is served as usual. Before, the agent
  logged a failed sign-in, whichever it met first of the service's own
  "release held keys" message ("expected client_hello, received
  'key_reset_modifiers'"), the closed connection ("the client closed before
  replying") or a greeting it could no longer send (a broken pipe), and
  left a session that was unlocked unlocked. The same as the Windows Pier
  fix for #578. (#589)
- When you sign in at a Mac's login window from a Deck, and that Deck
  closes or loses its connection before it reaches your desktop, the Pier
  now locks the session, about 20 seconds after the sign-in or as soon as
  a new account's first desktop is ready, instead of leaving it unlocked
  with nobody attached. (#595)

### Every Pier

- When the host's sign-in service cannot check a password, the Deck is no
  longer told the user name or password is wrong. A Linux Pier whose
  directory service (such as SSSD) is unreachable or hangs, a Windows Pier
  that finds no logon server, and a macOS Pier whose directory fails now
  say that the host could not check the password, that it may be right,
  and to try again in a minute or ask the host's administrator. Such an
  attempt no longer counts towards the sign-in back-off. A wrong password
  or an unknown account still reads as wrong, and still never says which.
  (#562)
- When your own desktop is refused, or your Arcen session ends, because
  another remote-desktop product's client is using that desktop, the Deck
  now names that product's service as the host reports it (for example
  `another remote-desktop service (RDP-Tcp, rdp) is using your desktop.`),
  as it already did when another account's desktop was in use. The code
  `console_in_use_other_product` still comes first, so older Decks read
  it as before. This applies to the Linux and Windows Piers; the macOS
  Pier never gives this refusal. (#567)

### macOS Deck

- Auto and Speed on a scaled or windowed 60 Hz display no longer drop up
  to one frame in ten unseen. A full-screen picture there takes two
  refreshes or a little more to reach the screen, and with two pictures on
  their way, one that took a third refresh made the next frame be replaced
  (Linux Pier health: `unpresented`, 7-11 %). The Deck now keeps a third
  picture on its way once a picture measurably takes more than two
  refreshes: replayed from a Linux Pier's real frame timing, 55 of 60 fps
  shown become 59.6, and a window's 40 fps become 59.5. A frame can wait up
  to a refresh behind a slow one instead of replacing it (1-6 ms more on
  average full screen; where frames were being lost, the slowest 1 % arrive
  2-6 ms sooner). The Deck goes back to
  two if the drawable pool makes it wait, or when the stream is faster
  than the display, and it now reports pictures still on their way to
  session health, as the Windows Deck does. (#497)

- The badge at the top of the picture that says the host served less than
  you asked for (for example HDR shown as Grading because the host's
  displays offer no HDR) now wraps its text inside its box, instead of
  running far past both sides of it. The badge grows to fit, stays inside
  the picture and always shows the host's reason; only on a very small
  window is the rest of a long explanation shortened to "…". (#575)

### macOS Deck and Windows Deck

- When the host could not check your password, the Deck now says so, that
  your password may be right, and to try again in a minute or ask the
  host's administrator, instead of saying the password is wrong. (#562)

## [0.23.0] — 2026-12-03

Multi-monitor and log settings are now the same keys on every Pier, and
each Pier records every setting it runs with. The Windows Deck runs on
Windows 10 22H2. Signing in with Arcen first works beside another
remote-desktop product, and from several monitors on a workstation with a
physical NVIDIA card. Frame rate no longer halves when capture is uneven,
and health warnings no longer fire on a still desktop. On a Windows Pier,
Match My Layout takes a desk monitor one line short of the Deck's size, and
Windows' welcome screen is no longer reported as a prompt. A macOS Pier
gives a 16:10 Deck a display of its own size.

### Windows Pier

- A sign-in the Pier gives up on after handing your password to Windows
  (it timed out waiting for the session, or could not check it) no longer
  risks leaving the session unlocked with no Deck attached. For 30 seconds,
  or until you sign in again, the Pier locks the session once if Windows
  completes the sign-in or unlock after all.

- A session that starts right after the Pier changes the desktop's display
  mode no longer falls back to the slower capture when the first frames are
  black: the Pier tries the faster capture once more before it gives up.
  (#498)
- Match My Layout now takes a desk monitor whose mode is one line short of
  the Deck's display, such as 2560×1439 for 2560×1440. The Pier keeps the
  monitor's own mode and adds one black line, instead of refusing the
  layout. (#499)
- During a first sign-in from the Deck, Windows' welcome screen is no
  longer reported on the Deck as a prompt to answer at the host. (#502)
- A Deck that leaves while the Ctrl+Alt+Del screen or a User Account
  Control prompt is up now has the session locked within seconds, before
  the desk gets its monitors and keyboard back. Before, the lock came
  28–39 seconds later. For part of that time the session was unlocked and
  the desk's keyboard and mouse were free, so a person at the desk could
  press Cancel and reach the desktop. The Pier now locks first, keeping the
  desk dark and its input blocked until the lock is up, and then restores
  the desk's monitors behind the lock screen. Such a departure no longer
  logs a false `DISPLAY_RESTORE_FAILED` or "session agent failed" error.
  (#529)

### Linux Pier

- A Deck's connection test, or a client that leaves before signing in, is
  no longer logged as a failed sign-in. The Pier records it as
  `SESSION_PREAUTH_END` and says whether it was a connection test, the
  client leaving, or a lost connection.
- On a workstation where another remote-desktop product runs the
  sign-in, signing in with Arcen first after someone had
  used and left that product no longer fails with "another remote-desktop
  product runs this workstation's sign-in". The product's screen was still
  in front, so Arcen's new desktop counted as started before its own
  display was ready, and the Pier took the missing display for the other
  product. The Pier now waits for its own display, within the usual start
  time, before it checks that nothing else is there. Another product's
  display that is running still refuses the sign-in, as before. (#486)
- Connecting with Arcen just after closing another remote-desktop
  product's client on the same desktop no longer makes that product's
  server crash. Until the product has let go of the desktop, Arcen shows it
  as it is instead of laying it out for your Deck's monitors, and your next
  connection lays it out; a Deck returning to it in that time is refused,
  naming the product. (#496)
- Signing in with Arcen first from a Deck with several monitors now works
  on a workstation with a physical NVIDIA graphics card. The desktop
  started correctly, but the Pier did not recognise the card's
  DisplayPort outputs as the screens it had asked for and refused the
  sign-in. It now asks the NVIDIA driver which output is which. (#492)
- Starting, restarting or upgrading the Pier on a host with no X server
  running no longer moves the desk to another virtual terminal: the Pier's
  short check of the NVIDIA card's outputs brings back the terminal that was
  in front, unless someone switched terminals meanwhile. (#519)
- On a host where Arcen starts the login session itself, a later Deck with
  the same number of monitors but larger or rotated screens now gets its
  own layout. Before, the session's screen kept the size of the first
  Deck's layout: a larger layout was refused with "Match My Layout could
  not be negotiated with this host", and a layout with a portrait monitor
  was accepted and then failed with a capture/encoder error. The session's
  screen now follows each Deck's layout, up to the largest screen the GPU
  takes. On any console, a layout that still cannot fit is refused before
  capture starts, and the Deck offers Primary Display Only. (#531)
- Copy and paste between the Mac and the host now work when the Deck joins
  your own desktop session on Xorg, whether you were already signed in at
  the desk or signed in through Arcen; until now the clipboard silently
  stayed off there. It follows the same clipboard settings as before. A
  desktop that another remote-desktop product runs still has no Arcen
  clipboard, and the Pier log now says why when a session has none. (#535)

### macOS Pier

- A Deck now gets a display of its own size whenever it asks for any
  size other than the one the Pier's desk monitor runs at now. Before,
  a size the monitor merely listed among its modes was taken as a match,
  but the Pier never changes a desk monitor's mode, so it served the
  monitor as it was, scaled into the request: a 16:10 Deck asking for
  1920×1200 of a 2560×1440 monitor was sent 1920×1080 and shown
  letterboxed. This includes smaller sizes of the same shape: 1920×1080
  asked of a 2560×1440 monitor used to be a scaled-down capture of it,
  and is now a 1920×1080 display of its own. On a Retina display the
  size compared is the one it looks like. (#504)
- Uninstalling at the login window, with nobody signed in, now stops the
  login window's own desktop agent and exits 0. Before, it removed every
  file but reported "removal is incomplete" (exit 1), because the agent
  was still loaded in the login window's session and was started again
  from the deleted app. Upgrades stop that agent before replacing the
  files too, and load the new one into the login window without
  restarting it when the system allows that (#518).
- A Deck that connects within seconds of another leaving is no longer
  refused with "another session is already using this Mac". If the Deck
  that left is still being cleaned up, the new connection now waits up to
  5 seconds for it. If the Deck vanished without closing its connection
  (it quit or crashed while connected, or lost its network), a sign-in as
  the same account has the Pier check whether that Deck is still there.
  When nothing has been heard from it for 3 seconds, its connection is
  closed and the new Deck is let in. A Deck that is still connected keeps
  the Mac, and so does another account's. If cleanup takes longer than
  5 seconds, the Deck is told that the Mac is still finishing its last
  connection, not that another session is using it. (#528)

### Every Pier

- An Auto or Software session no longer drops to half its frame rate, or
  less, when the host's capture delivers frames unevenly: the Pier lowers
  the rate only when its encoder is busy for the whole of each second.
  (#498)
- Health warnings about frame rate no longer fire on a still or slowly
  changing desktop for being one or two frames a second short, and a
  warning about a monitor that stopped sending names that monitor and its
  own frame rate. (#500)
- Multi-monitor and log settings are now the same keys on every Pier. In
  `pier.json`, `multi_monitor.enabled`, `multi_monitor.max_monitors`,
  `multi_monitor.encoder_session_limit` and
  `multi_monitor.allow_software_fallback` replace the keys under
  `platform.multi_monitor`; `logging.rotate_mb` and `logging.managed_log`
  replace `platform.logging.rotate_mb` and `platform.logging.managed_log`.
  Existing configurations keep working: the earlier keys are still read and
  logged as earlier keys at start. If a setting appears under both names
  with different values, the Pier refuses to start instead of picking one.
  Each Pier now records every effective setting and where it came from
  when it starts, in its `EFFECTIVE_PROFILE` record at every logging level,
  and `validate-config` prints them.
- A Linux Pier can now cap the monitors it offers
  (`multi_monitor.max_monitors`), and rotates its log file itself at
  `logging.rotate_mb`; logrotate still rotates it daily and compresses the
  files it rotates. A macOS Pier refuses settings it cannot apply
  (`encoder_session_limit`, software fallback, `rotate_mb`, and with
  multi-monitor on a common `max_monitors` of 0 or above 4) instead of
  ignoring them, reports them as unsupported, and says that its log
  retention is newsyslog's. Its earlier
  `platform.multi_monitor.max_monitors` keeps its meaning: 0 offers no
  Match My Layout and a value above 4 is capped at 4, with a warning.
- `HEALTH_DEGRADED` and `HEALTH_CRITICAL` with cause `unpresented` now carry
  the Deck's frame counts they were judged on (`frames_decoded`,
  `frames_presented`, `frames_superseded`, `frames_submitted_untimed`), on
  the Pier and in the Deck's log, so a log says whether frames were replaced
  by newer ones or lost. The Deck's five-second QoS line also names
  `frames_submitted_untimed` and the frames a hidden window left out. (#497)

### Windows Deck

- The Windows Deck installs and runs on Windows 10 version 22H2 (64-bit),
  as well as Windows 11. Arcen supports Windows 10 until 12 October 2027.
- On Windows 10, USB forwarding and Native tablet are greyed out, as not
  yet qualified there, and the installer leaves USB support out; your pen
  works through Tablet support.
- On Windows 10, when Grading and HDR are unavailable because the graphics
  driver cannot decode them, Settings says Windows 10 is the likely cause.
- On Windows 10, Settings › Logs and the support bundle say how long Arcen
  supports the PC, and that Windows 10 gets security updates only with
  Extended Security Updates.
- With Match My Layout, a monitor's window that is minimised or on another
  virtual desktop now counts as not shown: its frames no longer count as
  presented, so they cannot hide the other window's missed frames from the
  host's health report. (#497)
- On a multi-monitor session, frames still on their way to a window when the
  five-second health window ends (held to keep the monitors in step, or
  waiting for a further window) count in the next window, no longer as not
  presented. (#497)

### macOS Deck

- On a multi-monitor session, a monitor's window that is minimised, hidden
  or covered no longer makes the host report up to half the frames as not
  presented.

- ⌃← and ⌃→ in a session now lead to the same one-time question as ⌘Tab,
  as do ⌃↑ and ⌃↓, when the Deck is not sending system shortcuts. Until then
  these keys switched this Mac's own Spaces and the session lost the
  keyboard with no word why, which looked like a broken remote. The
  question is now **Send system shortcuts to the remote?**; **Allow**
  turns on Settings › Input › *System shortcuts go to the remote
  computer* and asks for the Accessibility permission, as before. With it
  on, ⌃← and ⌃→ change the remote Mac's Space. (#505)

- In Stream Statistics, the host delivery line shows the host's frame rate
  as frames sent on change, up to the session's rate (for example "1.0 fps
  sent on change (up to 60)"), rather than as a fraction of it. (#500)

### macOS Deck and Windows Deck

- In Stream Statistics for a multi-monitor session, the line for each of
  the host's displays shows its frame rate as frames per second, up to the
  display's rate (for example "41 fps (up to 60)"), rather than as a
  fraction of it. The main stream line is unchanged. (#500)

### Known limits

- The Windows Deck has not yet run on a real Windows 10 PC. On Windows 10,
  Native tablet and USB forwarding are greyed out; your pen works through
  Tablet support.
- The Linux Pier's wait for another remote-desktop product to leave its
  desktop has not yet been tried at the exact moment that product shuts
  its server down.
- A Windows Pier monitor one line short of the Deck's size has not yet
  been served on a real monitor.
- On the macOS Deck, ⌃← and ⌃→ reach the remote only after you answer
  **Allow** to **Send system shortcuts to the remote?** and give Arcen Deck
  the Accessibility permission.
- To go back to an earlier macOS Pier, run `uninstall.sh` from the app's
  Resources first: an older package installed over a newer one changes
  nothing.

## [0.22.3] — 2026-12-02

A fix release. A User Account Control prompt on a Windows Pier now shows on
the Deck and takes your answer from it. Closing a Deck during such a prompt
no longer leaves the desk's monitors changed, and connecting again works.
With Caps Lock on, single-letter shortcuts work on Windows hosts and Linux
Xorg desktops. The first sign-in after a Windows host restarts no longer
times out. The Windows Deck has one installer, with USB support as its
feature. Native tablet takes the Wacom Intuos Pro M, and a Deck no longer
offers a refused tablet again on every connect. A click right after the Deck
lets go of the pointer is no longer lost in a multi-monitor session. A macOS
Pier no longer leaves the desk's displays dark after a Deck signed in at the
lock screen and left. Updating the macOS Deck no longer needs a restart of
the Mac for USB forwarding.

### Windows Pier

- A program that asks for administrator approval now shows its User Account
  Control prompt on the Deck, and you can answer it from the Deck with the
  keyboard and mouse. Before, the Deck kept the last picture and its input
  went nowhere until the session was ended and connected again.
- While Windows shows such a prompt, the Deck says so. If the prompt
  cannot be shown on the Deck, the Deck says it must be answered at the
  host, and the picture comes back when it closes.

- Closing the Deck while Windows asked for permission (a UAC prompt) no
  longer leaves the desk's monitors as the Deck had them, and connecting
  again no longer fails. During the prompt Windows refuses display changes
  to the session's own processes, so the Pier's restore failed with "access
  denied". The Pier now restores the monitors as LocalSystem, as it does
  behind the lock screen. The session is still locked when the Deck leaves,
  as always; a Deck that connects while that happens now opens it at the
  lock screen with the password it signed in with, instead of being refused
  with "the session changed".
- The Pier's log `C:\ProgramData\Arcen\logs\arcen-pier.log` is listed at its
  real size. It was always written, but Windows lists a file that a program
  keeps open at the size it had when last flushed, and the Pier never
  flushed it, so `dir`, Explorer and `Get-ChildItem` showed 0 bytes and the
  Pier's start time all day. The Pier now flushes its logs to disk every
  10 seconds while it writes.
- The Pier no longer archives its log at every start. A log created right
  after an archive took the archived file's creation date (a Windows file
  system feature), so each start found it a day old and archived it again.
- Archived Pier logs are kept for the retention period (30 days by default)
  after their last record. An archive was aged by the date its log was
  first created, so on a Pier installed more than 30 days ago each start
  deleted the archive the previous start had made.

### Linux Pier

- A Deck's Caps Lock is now kept in step with the desktop's, also after a
  reconnect to a desktop left with Caps Lock on or a Caps Lock pressed at
  the desk.

- **A service stop with a Deck attached is recorded as one** (#464):
  `SESSION_END` with `reason_class` `host_shutdown`, as on the Windows
  Pier, instead of `SESSION_INTERRUPTED` `transport_error`. The Pier tells
  every attachment of the stop before it closes the connections, and an
  attachment whose transport, writer or capture ends during a stop is the
  stop. The desktop is not held for a resume that cannot come, so the
  error-level "detached resume slot transition failed closed" is gone, and
  the launcher no longer logs an error when the session agent, stopped in
  order by the same stop, cannot confirm giving the desk its sound back
  (it released it as it stopped). An agent that crashed still logs the
  error: the desk may still be silent.

### macOS Pier

- The agent log now says for every session whether host sound is on, on
  while nothing plays (a Mac sends no audio until something plays), or
  unavailable and why, and counts the audio packets each session sent.
  A host that was silent after a restart had looked like a host whose
  sound failed to start.

- A Deck that signed in at the lock screen and left no longer leaves the
  desk's displays dark. macOS does not give a display its colour settings
  back while the session is locked, so the Pier now gives each display the
  settings it had before it was darkened, and checks that it is lit again.
  The log line "a desk display stayed dark after its colour settings were
  restored" was true, and now appears only if that fails too.

### Windows Pier and macOS Pier

- Native tablet takes the Wacom Intuos Pro M (PTH-651, `056a:0315`) with
  pressure, tilt, eraser and barrel buttons. The Pier refused it before ("sends
  its pen in a vendor format this Pier has no reader for yet"), although its
  pen speaks the same packets as the Intuos Pro L Arcen already reads; it now
  has the same reader with the M's own active area. (#461)

### Every Pier

- **A level-0 log now says how each session went** (#467). `SESSION_END`
  and `SESSION_INTERRUPTED` carry a compact session summary at every
  logging level: the Deck's platform and release, the monitors asked for
  and served, how many committed-text messages arrived (a count; their text
  is never logged), whether Caps Lock was ever on, and the worst health the
  session committed with its cause.
- A click right after the Deck lets go of the pointer (for example when a
  pen tap moves focus to another session window) is no longer lost when a
  session has several monitors. The Deck then enters the monitor again
  without leaving it first; the Pier refused that ("pointer is already focused") and then also
  refused the click at its new position ("button or scroll position is not
  the latest pointer position", "pointer button 1 is not held"). The Pier
  now takes the enter as a move. (#462) The macOS Deck now also leaves the
  monitor before it lets go of the pointer, so Piers from 0.22.2 and older
  take the next click too.
- **Health no longer cries wolf on a still desktop** (#463). A window that
  still delivers frames is `critical` only when it falls five frames a
  second or more short on a monitor; a smaller low-motion shortfall (3 of 5
  changed frames) is at most `degraded`. A two-monitor session gets each
  monitor's one-frame window slack and idle floor, so two still monitors
  are judged like two still desktops. A stall and moving content that
  falls behind are still critical, and so is a monitor that sends nothing
  while its screen changes, whatever the other monitors send.
- `HEALTH_SNAPSHOT` now agrees with the `HEALTH_*` events: `overall_state`
  is the committed state the last event reported, with its
  `dominant_cause` while degraded or critical, and the new `window_state`
  is the last window's own assessment. Its `fps_target`, `fps_actual` and
  `fps_content` are per monitor (30, not 60, for two monitors at a 30 fps
  contract), with the new `outputs` field the number of monitors.

### Windows Deck

- **One installer.** USB support (the Arcen USB component behind Native
  tablet and USB forwarding) is now part of the Arcen Deck installer, as its
  feature "USB support". A new install includes it, and so does an update on
  a PC that already has the component. A Deck updated from a version without
  it keeps it off, so an update never adds a system service you did not
  choose: Settings › USB forwarding then shows **Install USB support…**,
  which adds it with one administrator approval.
- The separate `Arcen-USB-Component-<version>-windows-x64.msi` is retired and
  no longer published. Updating the Deck removes an installed separate
  component and keeps your prepared tablets. An old component installer run
  afterwards refuses: "A newer Arcen USB component is already installed".
- The Arcen USB component installs on a PC without a Windows Pier. The 0.22.0
  and 0.22.1 installers created `C:\ProgramData\Arcen` with permissions that
  let every user add to it; the component rightly refused that folder and
  stopped, so the install failed with error 1920 ("failed to start") and
  rolled back. The component now creates its folders itself, protected, and
  checks them after creating them.
- The installer no longer waits for the component to start, so a slow or
  failed start cannot hold or abort the install. It repairs a
  `C:\ProgramData\Arcen` the component cannot trust by moving it aside,
  unchanged, into a protected `C:\ProgramData\Arcen-quarantine-…` folder and
  creating it anew (never a link, never the folder of an installed Pier),
  then starts the component. A folder someone else made is never adopted:
  a program that opened it earlier could still change it.
- While it serves, the component holds its folders open so they cannot be
  renamed or replaced.
- When the component cannot trust its folder it keeps running without
  serving, writes why to the Windows Application event log (source
  `ArcenUsbComponent`), and Settings › USB forwarding says so in plain words
  with the fix.
- With Caps Lock on, a letter now reaches a Windows host or a Linux Xorg
  desktop as that letter's key with the host's Caps Lock on, as from a
  keyboard at the host, so an application's single-letter shortcuts work.
  It used to arrive as Shift and an upper-case character, which those
  shortcuts ignore. This needs a Pier from this release, on a host whose
  Caps Lock key is Caps Lock; otherwise letters arrive as before.

### macOS Deck

- Updating the app now restarts the running Arcen USB component, so
  forwarding a device other than a tablet no longer needs a restart of the
  Mac after an update. If macOS wants the component approved again,
  Settings › USB forwarding says so. If macOS has the component turned on
  but does not start it (a damaged Login Items record), Settings says so
  and how to repair it, instead of "Installed and running".

### macOS Deck and Windows Deck

- A Deck whose tablet a host refused for Native tablet no longer offers it
  again on every connect. It remembers the refusal for that host and its
  Arcen version, keeps the tablet, and asks for Tablet support at once, so
  the host reports the pen path in use. It asks again when the host's Arcen
  or the Deck itself is updated, or after a week. (#461)
- Signing in to a host that has just restarted no longer times out while
  the host is still signing you in: the Deck now waits up to two minutes
  for the sign-in, and says it is signing in. Before, a first sign-in to a
  Windows host that took longer than 30 seconds failed, and connecting
  again worked.
- Settings › Displays now says correctly where Remote UI scale applies:
  on Windows hosts and on Linux hosts with GNOME on Wayland, not yet on
  Linux hosts with GNOME on Xorg.

## [0.22.2] — 2026-12-01

A fix release. A Deck with several monitors that is the first to sign in to
a Linux host without a display manager, as after the host restarts, now
gets every monitor. Devices forwarded to a macOS Pier now stay attached,
and a Windows Pier no longer loses one behind a large clipboard transfer.

### Linux Pier

- On a host without a display manager (no sign-in screen of its own at
  the desk), a Deck with several monitors that signs in while nobody is
  signed in, as after the host restarts, now gets every monitor, instead
  of being offered Primary Display Only.
- On such a host, a Deck with one display now sees the desktop at its own
  size, instead of a larger picture scaled down.
- A Deck that leaves within a moment of connecting no longer crashes the
  host's X server, which could end the user's session. This was seen on a
  host without a display manager.

### macOS Pier

- A Deck that connects to a locked Mac now sees the lock screen on one
  display and leaves no virtual displays behind. After you sign in, the
  Deck reconnects with all its displays. Before, a Deck that left a locked
  Mac without unlocking it left its virtual displays until the Mac was next
  unlocked or signed out.
- A forwarded USB device no longer fails the moment it attaches. In 0.22.1
  the host could send the device's first request ahead of its own answer
  that the device was attached, and the Deck then gave the device back, so
  no forwarded device stayed.
- A device the Deck gives back, or that ends with the session, no longer
  sends the Deck cancellations for requests the Deck has already ended, so
  the Deck's and the host's USB forwarding logs agree.
- The Pier's log counts, at the end of each connection, the USB forwarding
  records it relayed and any it dropped.

### Windows Pier

- A forwarded USB device no longer fails as it attaches when a large
  clipboard transfer is queued at the same moment.
- The Pier's log counts, at the end of each connection, the USB forwarding
  records it relayed and any it dropped.

### macOS Deck and Windows Deck

- A Deck whose settings held Mouse only now says once, under the
  connection list on Home, that the pen works as a pen and Mouse only is
  gone. In 0.22.0 the notice was cleared at start without being shown.

## [0.22.1] — 2026-11-30

USB device forwarding now works end to end: tick a game controller, a colour
panel or another HID device on your Deck, and it appears on the host. Linux,
Windows and macOS Piers all take them, and the Windows Pier installer brings
the driver it needs.

### Linux Pier

- Game controllers and joysticks now stay attached. On hosts with systemd
  247 or later, 0.22.0 gave them back the moment they attached, although its
  notes said they worked.
- A forwarded device and all its nodes, its own USB node
  (`/dev/bus/usb/…`) included, belong to the session's user alone, mode
  `0600`, and are checked before any input reaches the host, so no other
  local user can open the device.

### Windows Pier

- USB device forwarding: game controllers, colour panels, 3D mice and other
  HID devices a Deck forwards reach the host while the session is on its
  console and unlocked, several at once, each given back on its own.
  Locking the session or leaving the console gives them all back at once.
  Keyboards, mice, pens and media keys still come through Arcen's own input,
  and a device Windows would treat as one of them is refused.
- The Pier installer installs usbip-win2 0.9.8.1, the signed open-source
  USB/IP driver forwarding uses, so the host needs nothing else.
  `--without-usbip-win2` leaves it out; the Pier then refuses forwarded
  devices and says why. A usbip-win2 0.9.8.1 or newer that is already
  installed is kept, and `--uninstall` removes usbip-win2 only when Arcen's
  installer installed it.
- Only administrators and the Pier service can attach devices through
  usbip-win2: the installer restricts its controller to administrators, and
  the Pier service makes every attach and checks it.

### macOS Pier

- Colour panels, a DualSense and other vendor HID devices a Deck forwards
  now reach a signed-in Mac, several at once, each attaching and going back
  on its own. A device stays only while macOS gives it no driver that types,
  points or scrolls.

### macOS Deck and Windows Deck

- The Arcen USB component forwards any device you tick that Arcen admits,
  not only your pen tablet: game controllers, colour panels, 3D mice. It
  takes only a device you ticked, matched by its vendor, product and serial
  number, and a composite device shows the host only its HID part.
- A device another app is using shows as "in use" in the Devices menu. A
  forwarded device is held across a reconnect and given back when you untick
  it, disconnect or quit.
- Windows: "Prepare this device…" works for every forwardable device, with
  the same administrator prompt as for a tablet.
- Update the Arcen USB component with the Deck; on Windows, install the
  0.22.1 USB component MSI too. An older component still forwards a tablet,
  and asks to be updated for anything else.

### Known limits

- Forwarding has been tested with emulated devices only: a game pad, a
  colour panel and a tablet, played through the same path a real device
  takes. Tests with real controllers and panels are still to come.
- The macOS Pier refuses generic game pads for now: macOS gives them a
  driver that can move the pointer and type. A DualSense and vendor panels
  work.
- The Linux Pier refuses, for now, pads and devices that need a Linux driver
  other than the generic one: the DualSense and DualShock 4, pads under
  `hid-nintendo`, `hid-steam` or `hid-lg`, and older 3D mice such as the
  SpaceNavigator and SpaceTraveller.
- A connection forwards at most 16 devices at once.
- On a Windows Pier, usbip-win2 adds a filter driver to every USB 3 root hub
  of the host. Installing it restarts those hubs once, so USB 3 devices on
  the host disconnect for a moment; no reboot is needed.
- A tablet still moves to the host only when you connect, not from the
  Devices menu during a session.
- Forward only devices you would plug into that machine.

## [0.22.0] — 2026-11-29

Your Deck now decides which USB devices go to the host: Settings › USB
forwarding keeps the default, and a new Devices menu moves them during a
session. Your pen always works as a pen, and a Linux Pier takes forwarded
devices by default.

### Linux Pier

- USB device forwarding is on by default: colour panels, game controllers,
  3D mice and other HID devices a Deck forwards reach the host with nothing
  to set up, several at once, on any desktop with a signed-in user, the one
  on the host's own monitors included. An administrator turns it off with
  `usb.hid_devices.enabled: false` or refuses devices with
  `usb.hid_devices.deny`. Keyboards, mice and pens still come through
  Arcen's own input.
- Each forwarded device attaches and goes back on its own during a session;
  one that stops leaves the others and the session running.
- A forwarded device's input reaches the host only once the Pier has checked
  what the host made of it, and a device that fails the check, or answers
  requests the host never made, is refused for the rest of the connection.
- Native tablet no longer stops after the host has opened and closed it 128
  times, and a forwarded device's late reply no longer ends a session that
  also bridges a tablet.
- At log level 2, Native tablet and device forwarding record every attach,
  give-back and refusal with its reason, and how many reports crossed each
  way; level 3 records every report.

### Windows Pier

- At log level 2, Native tablet records what kind of device was offered, why
  one is refused and how many reports crossed each way; level 3 records
  every report and pen button press, the barrel button included.

### macOS Pier

- At log level 2, Native tablet records what kind of device was offered, why
  one is refused and how many reports crossed each way; level 3 records
  every report and pen button press.

### macOS Deck

- Settings › USB forwarding replaces Settings › Tablet: install the Arcen
  USB component there, then tick the devices to hand to the host, several
  at once with one tablet among them; two identical devices are told apart
  by their serial numbers. Your earlier choice is kept, and Settings applies
  from the next connection.
- A new Devices menu in the menu bar moves each device to the host or back
  with one tick, for that session only. A device ticked in Settings goes to
  the host when you connect or plug it in, a short notice says what moved or
  why not, and a resumed session gets its own devices back.
- Your pen always works as a pen. Mouse only is gone: settings that held it
  now use Tablet support, and the Deck says so once. A tablet the host
  refuses stays on this computer.
- Settings › Input › Pen says when a host can take only a mouse, and why,
  and pen button choices apply at once.
- At log level 2, Native tablet records what kind of device was offered, why
  one is refused and how many reports crossed each way; level 3 records
  every report and pen button press, to compare with the host's.

### Windows Deck

- Settings › USB forwarding replaces Settings › Tablet: install the Arcen
  USB component there, then tick the devices to hand to the host, several
  at once with one tablet among them. Your earlier choice is kept, and
  Settings applies from the next connection.
- A new Devices menu, in the menu bar and in fullscreen's connection bar,
  moves each device to the host or back with one tick, for that session
  only. A device ticked in Settings goes to the host when you connect or
  plug it in, a short notice says what moved or why not, and a resumed
  session gets its own devices back.
- Your pen always works as a pen. Mouse only is gone: settings that held it
  now use Tablet support, and the Deck says so once. A tablet the host
  refuses stays on this computer.
- Settings › Input › Pen says when a host can take only a mouse, and why,
  and pen button choices apply at once.
- At log level 2, Native tablet records what kind of device was offered, why
  one is refused and how many reports crossed each way; level 3 records
  every report and pen button press, to compare with the host's.

### Known limits

- Forwarding game controllers, panels and other HID devices that are not
  tablets does not work end to end yet: neither Deck's USB component can
  send them, and only the Linux Pier accepts them. Such a device keeps its
  tick and says so, in Settings and in the Devices menu.
- The Linux Pier refuses, for now, devices a vendor HID driver takes: the
  DualSense and DualShock 4, older 3D mice such as the SpaceNavigator and
  SpaceTraveller, and pads under `hid-nintendo`, `hid-steam` or `hid-lg`.
- The macOS and Windows Piers take a forwarded tablet only, for now. When
  a Windows Pier takes other devices, it will need usbip-win2, installed by
  an administrator.
- A tablet moves to the host only when you connect, not from the Devices
  menu during a session.

## [0.21.6] — 2026-11-27

On a Linux or Windows Pier, Arcen again waits while another remote-desktop
product's client is connected to your desktop, and joins as soon as that
client leaves. One product streams a desktop at a time, so the two never
compete for the graphics card's video encoder.

### Linux Pier

- Your own desktop in another remote-desktop product is again refused while
  that product's client is connected, as before 0.21.5; Arcen joins it as
  soon as that client leaves.

### Windows Pier

- Your own desktop in another remote-desktop product is again refused while
  that product's client is connected, as before 0.21.5; Arcen joins it as
  soon as that client leaves. After a Remote Desktop client leaves, joining
  that desktop can stop at the lock screen.

## [0.21.5] — 2026-11-27

Every connection now fits the desktop to the displays your Deck has, and
signing in to an account whose desktop already runs joins that desktop.
On a Linux Pier, your Deck can also sign out another account that nobody
is connected to, once you confirm.

### Linux Pier

- On a workstation where another remote-desktop product runs the sign-in
  and hides GDM's login screen, Arcen now signs you in with nobody signed
  in, as on a workstation without it: your desktop locks when you leave
  and unlocks at the desk with your password. Keep each account's desktop
  in one product: GNOME runs one desktop per account.
- Reconnecting to your own desktop at the workstation with a different
  Deck display, or after your Deck's primary display changed, now lays the
  desktop out for the display you have now instead of the earlier
  connection's, with your applications still open.
- Signing in as the account whose desktop another remote-desktop product
  uses now joins that desktop while the product is connected, and keeps
  its layout, instead of refusing.
- When another account is signed in and nobody is connected to it, your
  Deck can sign that account out and let you in; Cancel changes nothing,
  and an application that blocks logout stops it. GNOME 40 still closes an
  application that objects only during its 60-second logout notice.
  Arcen refuses while a VNC, RDP, NX or GNOME Remote Desktop client is
  connected, and while a relay-based remote-support tool runs; a tool it
  does not list is not detected (see the administration guide).
- When your Deck leaves, the Pier checks that the desk's monitors are back
  as they were and says which one differs; `arcen-pier diagnose displays`
  shows them.

### Windows Pier

- Signing in as the account whose desktop another remote-desktop service
  shows now joins that desktop on the console instead of being refused.
- HDR shows your desktop's white at the HDR standard of 203 nits, as the
  other Piers do, instead of about 240, and Exact still image no longer
  shows lighter blocks in HDR.
- When your Deck leaves, the Pier checks that every display is back as it
  was, refresh and HDR included, and if an earlier session's displays could
  not be put back your Deck says so and connects anyway; `arcen-pier
  diagnose displays` shows them.
- HDR on a display that cannot show it opens as Grading at once, instead of
  waiting 25 seconds and failing.

### macOS Pier

- A Deck that asks to sign another account out is told plainly whether
  another remote client is using the Mac; signing that account out from a
  Deck is not available on a Mac yet.
- When your Deck leaves, the Pier puts the Mac's displays back in their
  places and checks that they are as they were; `arcen-pier-macos diagnose
  displays` shows them.

### macOS Deck and Windows Deck

- When your displays change while the Deck reconnects, it asks you to sign
  in again and then shows the same desktop on the displays you have now.
- The Deck says when a host serves a different set, size or arrangement of
  displays from the one you asked for, instead of showing it as a match.
- When another user is still signed in at a host that offers it, the Deck
  asks whether to sign them out and continue, Cancel being the default,
  and says plainly why a sign-out stopped.

## [0.21.4] — 2026-11-25

Your desktop keeps running while it is locked and locks when your Deck
leaves, and Match My Layout fits every connection to your Deck's monitors,
on a desktop another product owns too. On Windows, HDR on a PC without HDR
displays opens as Grading instead of failing.

### Linux Pier

- Match My Layout on a desktop that another remote-desktop product owns now
  sets it to your monitors' own sizes on every connection, with one monitor
  or several, instead of showing black bars or an earlier connection's
  layout (to keep its layout, set `platform.session.guest_layout` to
  `"keep"`).
- Match My Layout and Primary Display Only now connect to a desktop whose
  monitor another tool scaled, instead of failing.
- A GNOME Wayland desktop that locks, after idle or by hand, keeps running
  with its applications open, and your next connection unlocks it and
  shows it again.
- A desktop the Pier started for you now locks as soon as your Deck
  disconnects, instead of staying open until its idle lock.
- The service's minute health record reads critical only when a session
  was, not for one brief dip as a stream starts or ends, and the log says
  at the default level why capture or encoding could not start.

### Windows Pier

- HDR on a PC whose displays have no HDR, such as dummy plugs, opens as
  Grading and the Deck says why, and HDR with Match My Layout on two
  displays opens too, instead of failing.
- A Grading or HDR display that a Deck leaves at 4:2:0 streams in 4:4:4
  instead of ending the session, and Match My Layout names any display it
  encodes in software, and why.
- The installer waits while the Pier service is still starting, so a slow
  start no longer fails the install, and the service starts sooner on a
  PC with many session logs.
- The logs record the session's end and the Pier's stop when Windows
  restarts or shuts down, and the service's minute health record shows how
  its session is doing instead of always reading unavailable.
- A Deck that drops leaves its session locked, and coming back asks for
  your password; with `privacy.desk = "required"`, the session locks before
  the PC's own monitors come back.

### macOS Pier (preview)

- With `privacy.desk = "required"`, a Mac whose session will not lock
  after your Deck leaves keeps its desk dark and its keyboard and mouse
  blocked until it locks, instead of giving it back unlocked after a minute.

### macOS Deck and Windows Deck

- After **Use Primary Display Only**, the session says it is on one display
  for this session only.
- On the Windows Deck, Stream Statistics shows the frame rate that reaches
  the screen (60 for a 60 fps stream, not 70), and a smooth stream no
  longer reads as degraded or critical in the session's health, on one
  display or several.
- On the macOS Deck, `arcen-deck multi-monitor-smoke --pipeline
  grading|hdr` streams every display in that preset, reports what the host
  serves and why, and names any display the host leaves out.

### Every Deck and Pier

- A frame-rate health warning in the log names the lowest rate that
  passes, so the rate that failed is always below it.

## [0.21.3] — 2026-11-25

Desk privacy is now a Deck setting, and a Pier keeps your session when the
desk cannot be made fully private instead of ending it. On a Windows Pier,
Match My Layout works from the sign-in screen.

### Windows Pier

- Match My Layout works when you sign in remotely at the sign-in or lock
  screen.
- When the PC's monitors cannot take your layout (fewer of them, or sizes
  they do not offer), Match My Layout opens on the monitors it has, each at
  its own size, instead of ending the session.
- With dummy plugs, or a monitor it cannot darken, the Pier now keeps your
  session, blocks the desk's keyboard and mouse, and tells the Deck that
  its screens may show the session, instead of refusing or disconnecting.
- Desk privacy follows each Deck's choice; `privacy.desk = "required"`
  keeps the desk private whatever the Deck asks, and refuses a session that
  cannot be.

### Linux Pier

- A joined desk that cannot be made fully private, such as a GNOME Wayland
  session shown on a desk monitor, now keeps your session and tells the
  Deck, during the session too.
- Desk privacy follows each Deck's choice, including a Deck that returns to
  a session; `privacy.desk = "required"` keeps the desk private whatever the
  Deck asks, and refuses a session that cannot be.

### macOS Pier (preview)

- A desk that cannot be made fully private no longer refuses or ends your
  session; the Deck is told instead.
- Desk privacy follows each Deck's choice; `privacy.desk = "required"`
  keeps the desk private whatever the Deck asks, and refuses a session that
  cannot be.

### macOS Deck and Windows Deck

- Settings › Privacy › Keep the host's desk private: on by default; turn it
  off to let people at the host see your session. It applies from the next
  connection.
- The Deck says when the host's screens could not be blanked or its input
  could not be blocked, and again when that changes during the session.

## [0.21.2] — 2026-11-24

The Linux Pier no longer mistakes a Bluetooth keyboard or a desk driver for
another remote-desktop product, and the Decks say what to do when one runs a
workstation's sign-in. ⌘+ and ⌘− now reach the host.

### Linux Pier

- On a workstation whose sign-in another remote-desktop product runs, a
  sign-in with nobody signed in now names that product and asks you to sign
  in with it first.
- On such a workstation, a desktop that does not lock when you leave stays
  private until it locks.
- Reinstalling after `--uninstall` forces the console outputs that
  `--console-outputs` chose again, so the console keeps its extra displays.
- Arcen no longer mistakes a Bluetooth keyboard, or the driver of a grading
  panel, mouse or key remapper at the desk, for another remote-desktop
  product, so it no longer refuses or ends a session because of one. The
  driver must run as a system service from its package.

### macOS Pier (preview)

- Control+arrow from a Deck switches Spaces on the Mac. Thanks, Taylor-VN.

### macOS Deck and Windows Deck

- When another remote-desktop product runs a workstation's sign-in, the
  Deck names it and says what to do.
- ⌘+ and ⌘− (Ctrl+ and Ctrl− on Windows) reach the host and no longer zoom
  the Deck's window. Thanks, Taylor-VN.
- Connecting names the saved connection and the username you typed.
- Test connection on the connection form shows its verdict beside the
  button and scrolls the report into view.
- In the smallest window, Test connection no longer runs under the
  connection form's Cancel button.
- Use Primary Display Only holds for that session only: the next
  connection asks the host for your whole layout again.
- Signing in at a host's sign-in screen no longer logs an error while the
  Deck moves to your desktop.

## [0.21.1] — 2026-11-24

A security release: every Pier should update, and every Deck too. It updates
the QUIC library (RUSTSEC-2026-0340 and others).

### Linux Pier

- A malformed connection attempt can no longer stop the Pier or exhaust its
  memory.

### Windows Pier

- A malformed connection attempt can no longer stop the Pier or exhaust its
  memory.

### macOS Pier (preview)

- A malformed connection attempt can no longer stop the Pier or exhaust its
  memory.
- Troubleshooting (`docs/operations/troubleshooting.md`) covers the macOS
  Pier: where each log is, and what to do about no sound in a first session,
  a rejected lock-screen password or a 30 fps stream.

### macOS Deck and Windows Deck

- A malformed reply from the network can no longer crash the Deck or exhaust
  its memory.

## [0.21.0] — 2026-11-24

Multi-monitor sessions run smoother on the macOS Pier (preview), and the Deck
draws the Mac's own pointer. On Windows, shortcuts another app claims reach
the host, and desk privacy rides out a brief display re-read.

### macOS Pier (preview)

- In Match My Layout, a busy display is no longer slowed by a still one:
  with two displays, the active one rose from about 38 to about 56 fps.
- The Deck draws the Mac's pointer in the Mac's own shapes, so it moves with
  your hand, hides when the Mac hides it and comes back when you move the
  mouse after typing.
- **Stop Sharing** in the macOS menu bar ends the session, tells the Deck
  "Sharing was stopped on the host." and locks the Mac; the Deck does not
  reconnect.
- If the Mac refuses to lock when a Deck leaves, the Pier asks again for up
  to a minute and reports an error if it never locks.

### Windows Pier

- With desk privacy on, a brief moment when the displays cannot be read, as
  when the NVIDIA Control Panel re-reads its connectors, no longer ends the
  session. A lit monitor still ends it at once.

### Windows Deck

- Alt+G and other shortcuts that another app on the PC claims now reach the
  host while system shortcuts go to the remote computer (the default).
  Ctrl+Alt+Del, Windows+L and characters typed with AltGr work as
  before.

## [0.20.8] — 2026-11-22

When a host turns a Deck away for a reason other than the password, the Deck
now says why, and a saved connection can keep its own system-shortcut
choice. Build 2, re-issued on 23 November, unlocks a Mac host's lock screen,
fixes desk privacy on the Windows Pier and keeps watched GNOME Wayland
desktops alive. Works with every Deck and Pier from 0.17.0.

### macOS Deck and Windows Deck

- A refusal that is not about the password says what happened in plain
  words, keeps the host's own words under **Details**, is not counted as a
  failed sign-in and is not retried.
- When someone else is signed in at the host, the Deck names that account
  and asks you to sign in as that user, or to switch to your account there
  first.
- New and Edit connection › **On this machine** › **System shortcuts go to
  the remote computer** offers **App default**, **On** or **Off** for each
  connection. On a Mac, a connection set to On still needs the
  Accessibility permission.
- Home sums up in one line what a connection keeps differently from
  Settings, with a **Use app defaults** link.
- New and Edit connection keep their buttons in view in a short window, and
  the session screens use the same buttons as Home and Settings.

### macOS Pier (preview)

- With Typing set to **Keys only**, capital letters reach apps that use
  secure input, such as Terminal's Secure Keyboard Entry. Option layers and
  Caps Lock are not covered yet.
- Choosing another account at the streamed lock screen ends the session
  with a message that names that account, not as a privacy failure.
- A restarted Pier locks the session its Deck was attached to.
- The session log counts the frames of a session that desk privacy ended.
- Known issue: on a Mac host's lock screen, a password with capital letters
  typed from a Deck may be rejected; signing in at the login window works.
  Fixed in build 2.

### Re-issued 2026-11-23 (build 2)

Every 0.20.8 download was rebuilt as build 2. The version stays 0.20.8, and
the first build stays available under its own tag.

#### macOS Pier (preview)

- A password typed from a Deck unlocks a Mac that has gone idle at its lock
  screen. The first key typed while the password field is hidden brings the
  field up; it and the keys after it arrive about 1.5 seconds late, in
  order.
- Known issue: a password typed straight into the lock screen can still be
  rejected when macOS has kept the hidden password field active, as after a
  Deck session ends and the Mac locks. Click the password field first, then
  type.

#### Windows Pier

- With desk privacy on, the Deck's mouse reaches the desktop and the pointer
  shows again; input from anywhere else is still blocked.
- With desk privacy on, moving content no longer freezes for about a second
  every two seconds. A desk monitor that lights up still ends the session at
  once.
- A single-display session gives the display's scale back when it ends.
- A busy host makes the Deck say *Another session is already using ‹host›*,
  not that the connection dropped.

#### Linux Pier

- On GNOME Wayland, a desktop a Deck is watching no longer locks and ends
  after five idle minutes; locking by hand still works. A desktop with no
  Deck attached can still lock and end when idle.
- On GNOME Wayland, resizing a Windowed Deck no longer ends the desktop. A
  size the host cannot serve keeps the old size, and the Deck says why.
- A failed attachment no longer ends a desktop the host created; the next
  sign-in rejoins it.
- A busy host makes the Deck say *Another session is already using ‹host›*,
  not that the connection dropped.

#### macOS Deck

- In a window, the picture sits below the toolbar and clicks land where the
  pointer is.

#### Every Deck and Pier

- A still desktop no longer reads as a Critical session. A presenter or host
  that stops, or video that falls behind moving content, is still reported.

## [0.20.7] — 2026-11-22

Both Decks have a calm new Home that follows your system's light or dark
appearance. A connection can be shared as a file and can keep its own
typing, keys and displays. Works with every Deck and Pier from 0.17.0.

### macOS Deck and Windows Deck

- Home lists your connections on the left and the selected machine on the
  right, with one **Connect**. The Deck turns light or dark with your
  system, and the user guide lists every menu and shortcut.
- A sign-in problem shows under its field in plain words, and you stay on
  your connections. Only an ended session or a changed host identity opens a
  box, and a changed identity shows both fingerprints before you trust it.
- **Export…** and **Import…** share a connection as an `.arcen` file. The
  file never holds a password, and an identity in it is trusted only when
  you tick it.
- A saved connection can keep its own Typing, Option key, ⌘ key and
  Displays; Settings hold the rest, with Tablet on a page of its own. The
  first start moves your settings over once: the tablet mode starts on
  **Tablet support** for every connection, and the Option keys go back to
  **Automatic**.
- The cursor is automatic: the Deck draws the host's pointer in the host's
  shapes, and shows none when the host draws it into the video.
- Also: **Low** certificate checking is offered only when the Deck starts
  with `ARCEN_ACCEPT_INSECURE=1`, and a saved Low without it checks as
  Medium.

### Windows Deck

- An idle Deck no longer keeps a CPU core busy.
- A session that ends while a menu is open no longer freezes the window; the
  Deck reconnects, or returns to your connections and says why.

### macOS Pier (preview)

- The Pier draws the pointer into the video for a 0.20.7 Deck, which shows
  no pointer of its own.

### Known limitations

- The macOS Pier's automatic pointer is not yet qualified on Mac hardware,
  and the Windows Deck's dark appearance has not yet had the Mac Deck's
  visual review.

## [0.20.6] — 2026-11-20

A Windows Pier on a GeForce serves the display it has, and its installer
protects a custom install folder. Works with every Deck and Pier from
0.17.0.

### Windows Pier

- On a GeForce, the session starts on the attached display at the mode
  nearest the Deck's size, and the Deck says why when it differs. An exact
  display size needs a Quadro, RTX Pro or GRID card. A GeForce with no
  display is refused: add a monitor, a dummy plug or a virtual display
  driver. The GeForce path has not yet run on a GeForce.
- If your host showed *exact display apply failed … NVAPI_NOT_SUPPORTED*,
  upgrade and connect once; leave any `display-recovery.unrestorable.*.json`
  files in `C:\ProgramData\Arcen\runtime`. A PC whose only display is a
  dummy plug also needs `"privacy": {"desk": "off"}` in `pier.json`, or the
  virtual display driver of the
  [GeForce guide](docs/operations/windows-geforce-virtual-display.md).
- The Pier leaves a GeForce display's Windows scale alone, and serves HDR
  only when Windows shows HDR on that display.
- The installer refuses a custom install folder that another user could
  rename or replace, and one on a network share, a mapped or `subst` drive
  or behind a link. The default folders and a data drive's root are not
  affected.
- Host audio from an output device at another rate than 48 kHz no longer
  carries audible artefacts. Not yet proven on such a device.

### Windows Deck

- Help ▸ About and Help ▸ Keyboard Shortcuts close during a session, and the
  key that closes them does not reach the remote computer. Not yet tried on a
  physical keyboard.

## [0.20.5] — 2026-11-20

A Linux Pier joins your own GNOME Wayland session, a macOS Pier plays host
audio at the right speed on any output, and renewing a certificate can no
longer leave a broken pair behind. Works with every Deck and Pier from
0.17.0.

### Linux Pier

- Joins your own GNOME session on Wayland at the workstation: it unlocks it
  after your password, locks it when the Deck leaves and never ends it. A
  Deck that disconnects signs in again. With desk privacy on, a session
  shown on a desk monitor is refused, and so is a Wayland login screen with
  nobody signed in. Not yet proven with the GDM login screen, a remote-first
  sign-in or a monitor plugged in mid-session.
- On a desktop it joins, keyboard, pointer and pen reach that desktop only.
  If that cannot be proved for five seconds, the Deck is disconnected with
  the reason and the workstation locks. An input remapper such as `keyd` or
  `input-remapper` prevents it. Ctrl+Alt+F1 to F12 from the Deck no longer
  switch sessions.
- Native tablet works on a joined Xorg desktop, yours or another
  remote-desktop product's. Not yet tested with a physical tablet.
- A host without a display manager never starts a second session for an
  account that has one: a session it cannot read, or an X11 session at the
  workstation, is refused. A slow logind no longer ends an attachment; after
  10 to 25 seconds without an answer, the workstation is handed back locked.
- `arcen-new-host-cert` no longer needs OpenSSL or `flock`, and writes to
  `/etc/arcen` (or `ARCEN_TLS_DIRECTORY`) instead of `/etc/arcen/tls`.

### Windows Pier

- The installer refuses a TLS or Arcen folder that is a link or belongs to
  another account (delete it and run again), and keeps the key readable
  only by SYSTEM and Administrators while it is written.
- `new-host-cert.ps1` now runs `install-arcen-pier.exe --tls-only`, which
  also takes `--renew`; `host.cert-sha256` and `host.spki-sha256` replace
  the old `.txt` files.

### macOS Pier (preview)

- Host audio plays at the right speed from an output device at any rate
  from 8 to 384 kHz, and follows a device that changes rate mid-session.
  Outside that range the session carries on without host audio and says
  why.
- Takes a renewed certificate without a restart:
  `sudo launchctl kill HUP system/pier.arcen.tech.service`. A bad
  replacement is refused, and the Pier keeps the certificate it had.

### Every Pier

- Renewing a certificate keeps every name the old one covered and keeps the
  key, so paired Decks still trust the host. An interrupted renewal is
  finished or undone by the next run, and keys written by `openssl` renew on
  a Mac and in the Windows installer too.
- Canvas screen updates no longer restart near the edge of a screen such as
  1920 × 1080.
- Support bundles refuse a file reached through a link, a second name or a
  swap.

### macOS Deck

- Host audio follows your Mac's sound output when you pick another output or
  unplug a device. Physically unplugging a device is not yet qualified.

### Windows Deck

- A Deck running inside a Windows Pier's session no longer makes that Pier
  end it, and the Windows key, Alt+Tab and Print Screen go to the host
  again. A shortcut that another program on your PC blocks is not sent. Not
  yet tried on a physical keyboard.

## [0.20.4] — 2026-11-20

One keyboard switch on both Decks, with a chord you choose, and slow, fine
scrolling reaches the host. A Windows Pier locks the session even when its
service dies. Works with every Deck and Pier from 0.17.0.

### macOS Deck and Windows Deck

- Ctrl+Alt+Home (⌃⌥Home on a Mac, Fn+⌃⌥← on a laptop) moves the keyboard
  between the remote computer and this one, and a short notice says which
  has it. A click into the picture gives it back to the remote and is not
  sent.
- **Settings › Input › Keyboard switch** takes another chord:
  Ctrl+Alt+Shift+Z, Alt+F1 or one you type. Chords the system never passes
  on are refused.
- Slow mouse-wheel and gentle trackpad or touchpad scrolling reach the host.

### macOS Deck

- **Settings › Input › Send ⌘Tab, ⌘Space and Mission Control to the remote
  computer** (off by default; needs the Accessibility permission) also sends
  ⌃← and ⌃→. ⌥⌘Esc, ⌃⌘Q and keys under secure input stay on the Mac. The
  first time ⌘Tab leaves a session, the Deck offers it once.

### Windows Pier

- If the Pier service dies while a Deck is attached, the session still
  locks once the desk has its monitors back; applications keep running. The
  desk's speakers stay silent until the service runs again.
- A wide-colour display without HDR starts an ordinary session at once, not
  after about 25 seconds.

### Linux Pier

- A Pier without a working virtual tablet no longer claims pen pressure,
  tilt or eraser; mouse and keyboard still work.

## [0.20.3] — 2026-11-18

Speed no longer tears, the Windows Deck keeps 60 frames a second on two
monitors, and every streaming preset explains itself. The re-issue of 19
November turns desk privacy on by default and gives the keyboard switch to
both Decks. Works with every Deck and Pier from 0.17.0.

### macOS Deck and Windows Deck

- Speed waits for the display's refresh, about 3 ms on average, so no preset
  tears.
- Each streaming preset says in Settings what it favours and what it gives
  up first on a weak link.

### Windows Deck

- With Match my layout on two monitors, each shows 60 frames a second.
  Drivers that cannot share pictures between devices work as before, and
  Stream Statistics says which way the Deck decodes.

### Linux Pier

- Fullscreen video read straight from the screen (Grading on a depth-30
  desktop, or software encoding) no longer arrives torn.

### Re-issued 2026-11-19

Every 0.20.3 download was re-issued on 19 November 2026 with these changes.

#### Every Pier

- **Desk privacy is on by default.** While a Deck is attached, the host's own
  monitors are dark and its keyboard and mouse are blocked; leaving locks the
  session, then gives the desk back. A desk that cannot be kept private
  refuses the session.
- **Upgrade note:** to keep the desk live, set `"privacy": {"desk": "off"}`
  in `pier.json`. On macOS, `platform.desktop.deskside.enabled: false` no
  longer turns privacy off, and `input_backend: virtual_hid` refuses
  signed-in sessions until it is `auto` or `coregraphics`, or privacy is
  off.
- F13 to F24 and the Menu key reach the host; a Mac has no F21 to F24,
  Insert, Print Screen, Scroll Lock or Pause. Pen barrel buttons right-click
  and middle-click on every host.
- Software encoding follows the Deck up to 3840 × 2160 at 60 fps, as fast as
  the CPU allows, and lowers quality instead of freezing motion.
- Canvas screen updates: a Linux or Windows Pier encoding in software sends a
  single-display Deck only what changed, with text kept exact, within a CPU
  budget (`video.software.cpu_share`, half the cores by default). **Settings
  › Streaming › Canvas screen updates** on either Deck turns it off.

#### Windows Pier

- With desk privacy on, the session runs on a virtual display while the
  desk's monitors are detached, and their layout comes back exactly. For a
  few seconds after sign-in the desk can still see the session, and pen
  tablets and touch screens at the desk are not blocked yet.
- Hardware encoding on Intel, AMD and other GPUs without NVENC, marked
  **Alpha**: Auto tries NVENC, then this encoder, then software. Grading,
  HDR and multi-monitor sessions do not use it. Turn it off with
  `platform.media_foundation_hardware: false`.

#### Linux Pier

- A Deck's keys never reach a text console, and typed text never presses
  SysRq.
- Grading or HDR with Match my layout on Wayland starts as Auto instead of
  failing.

#### macOS Deck and Windows Deck

- **Upgrade note:** F9, Ctrl+Win+K, Ctrl+Win+U and Ctrl+Alt+Win+V (⌃⌘K, ⌃⌘U
  and ⌃⌥⌘V on a Mac) now reach the host. Their actions are in the
  **Connection** menu: **Release Stuck Keys**, **Keyboard: Physical Keys /
  Characters** and **Paste as Keystrokes**.
- **Connection › Send Key** sends Print Screen, Scroll Lock, Pause, Insert,
  Ctrl+Alt+Del, Menu and F13 to F24; **Help › Keyboard Shortcuts** lists the
  keys the Deck keeps.
- **Settings › Input › Tablet support** sets each pen button to Right click,
  Middle click or Off, and the tablet driver's own clicks work while the pen
  hovers. Updating the Deck alone fixes a Linux host.
- Home shows which Displays choice a saved connection uses, with **Use
  Settings** to hand it back.

#### Windows Deck

- **Ctrl+Alt+Home** moves the keyboard to this PC and back, and **Settings ›
  Input › System shortcuts go to** chooses the remote computer (the
  default), fullscreen only, or this computer. Not yet proven on a physical
  keyboard.

#### macOS Deck

- F13, F14 and F15 send Print Screen, Scroll Lock and Pause to a Windows or
  Linux host.

## [0.20.2] — 2026-11-17

A Linux Pier works beside another remote-desktop product on the same
workstation, finds the monitors of the desktop it joins and says why a
sign-in failed. Match my layout works with a Deck monitor turned on its
side. Two re-issues followed, and the second locks the session on every Pier
when the Deck leaves. Works with every Deck and Pier from 0.17.0.

### Linux Pier

- Joins a desktop that another remote-desktop product runs, as a guest, and
  never changes it. While that product's own client is connected, the Deck
  is told so instead.
- Reads the desktop's monitors at every sign-in, so Match my layout works
  after the login screen restarts. On a GPU that drives no monitor, the
  installer recommends `--console-outputs` with the GPU's head names
  ([administration guide](docs/operations/pier-administration.md#joining-the-users-session-console-mode)).
- When another product is the display manager and is stopped, the Pier
  starts your own desktop session.
- `platform.session.default_desktop` (for example `gnome-classic`) names the
  desktop an account gets when it has never chosen one.
- GNOME no longer asks for an administrator password to create a colour
  device, or for Power Off at the desk, and every failed sign-in tells the
  Deck why.

### macOS Deck and Windows Deck

- Match my layout works with a monitor turned on its side; a host that
  cannot rotate a display gets it upright.

### Re-issue — Fixed

The 0.20.2 Decks and the Linux Pier were re-issued with these fixes; the
Windows Pier is unchanged.

#### Linux Pier

- A firmware hotkey device no longer makes the Pier think another remote
  product is in use.
- When the Deck leaves a joined desktop, the desk gets its sound back and
  Arcen leaves; a lost connection is held only for the reconnect window.
- Match my layout on another product's desktop shows each host monitor on
  the Deck display in the same place, scaled to fit when sizes differ.

#### macOS Deck and Windows Deck

- A drag in Match my layout crosses from one display to the next.
- Multi-display sessions no longer report critical health.

#### macOS Deck

- In Match my layout, a still display no longer goes dark or keeps a stale
  picture, and mouse and keys work on every display without stuck buttons.

### Re-issued 2026-11-18 evening

Every 0.20.2 download was re-issued on the evening of 18 November 2026 with
these changes.

#### Every Pier

- Video bitrate no longer collapses on a network path whose round trip
  drifts; real congestion is cut as fast as before.
- Auto serves each monitor at its own display's refresh, and 120 and 144 Hz
  Deck displays above 60 fps where the host can.
- A Pier names a display it cannot keep up with, and both Decks show it in
  Stream Statistics. An idle multi-monitor desktop no longer reads as
  critical.
- A trackpad pinch zooms on Linux and Windows hosts.
- The unused WSS listener (`--wss-port`) is gone.

#### Linux Pier

- A remote-first sign-in unlocks the login keyring, and the login screen
  comes back after a session ends on GDM 40.
- A session that will not lock as the Deck leaves stays blank, with the
  desk's keyboard and mouse off, until it locks (at most a minute).
- Match my layout on a console reaches beyond 8192 pixels, such as two 5K
  monitors side by side.
- Primary Display Only on another product's desktop shows one monitor, and
  Native tablet on the console desktop is refused up front with the reason;
  Tablet support works there.
- Applications keep the user's GPU and driver choices, and windows a layout
  moved go back.

#### Windows Pier

- Locks the session when the Deck leaves, then gives the desk its sound
  back. A session held for a Deck's return stays unlocked for now.
- Mutes the host's own speakers during a session; set
  `"local_playback": "audible"` under `audio` to keep them playing.
- Gives every display the Remote UI scale you chose, at the nearest step
  Windows offers, and the Deck names a display at another scale.
- A fresh sign-in of the same account takes over its own waiting session.
- `install-arcen-pier --uninstall --purge` keeps the Windows Deck's USB
  component state.

#### macOS Pier (preview)

- Locks the session when the Deck leaves, even if the Pier's session helper
  dies; a returning Deck signs in at the streamed lock screen.
- Desk privacy (`platform.desktop.deskside.enabled`, off by default) darkens
  the desk's displays and blocks its input while a Deck is attached. It does
  not cover keys typed into a password field, Siri, Voice Control,
  dictation, or displays fed by DisplayLink, Sidecar or AirPlay.
- Keeps the Mac awake while serving, wakes its displays when a Deck
  connects, and needs no restart after installing.
- Counts failed sign-ins once for the whole Mac, and a pen leaving the
  tablet reaches browsers.

#### macOS Deck and Windows Deck

- Auto and Speed skip ahead to the next keyframe when this computer cannot
  decode every frame; Grading and HDR still show every frame.
- Security mode High says why it refuses a host and what to do.
- Settings › Displays names a saved connection's own choice, and the Deck
  says when a host kept its own layout.
- The Deck names an older copy of itself that may open instead.

#### macOS Deck

- Auto shows nearly every frame on a scaled or windowed display, and Grading
  after signing in through the Deck stays ten-bit.

#### Windows Deck

- Alt+Tab, the Windows key, Alt+Esc and Ctrl+Esc go to the host whenever a
  session window has focus; Windows+L and Ctrl+Alt+Del stay with the PC.
- Match my layout no longer holds the decoder up. On some GPUs, two windows
  on two displays still decode about 60 frames a second between them.

## [0.20.1] — 2026-11-17

**Arcen is an extension of your machine.** A Linux Pier joins the session
you already have at the workstation, with your applications open. Signing in
from a Deck while nobody is at the desk goes through the workstation's own
login screen, and disconnecting locks the session; it never ends it. Works
with every Deck and Pier from 0.17.0; 0.20.0 ones work without the new
features.

### Upgrade notes

- **An upgraded Linux Pier with an Xorg server joins the console.** To keep
  a private desktop per sign-in, set `"mode": "dedicated"` under
  `platform.session` in `pier.json` and restart the Pier
  ([administration guide](docs/operations/pier-administration.md#joining-the-users-session-console-mode)).
- **GNOME on Wayland at the desk** cannot be joined yet: set
  `WaylandEnable=false` in `/etc/gdm/custom.conf` and restart GDM while
  nobody is signed in.
- **A host without monitors** needs `install-arcen-pier --console-outputs 4`
  to serve several displays; then restart the display manager while nobody
  is signed in, or reboot, and restart the Pier.
- Hosts installed from an older template keep `"fps": 60` under `video`,
  which caps Auto at 60; remove it to let Auto follow the Deck.

### Linux Pier

- Joins the session the account holds at the workstation. With nobody
  signed in, the login screen signs the account in, so a later sign-in at
  the desk resumes the same session. While a Deck is attached, the desk's
  monitors are blank and its keyboard and mouse are off.
- Another account at the workstation, or another remote-desktop service
  holding it, is refused with a message that names it.
- A host without a display manager keeps one login session per account,
  which survives a Pier restart and stays blank and private between
  sign-ins.
- Active Directory accounts (SSSD with Group Policy) sign in remotely; the
  installer allows Arcen's sign-in services to log on locally, nothing
  broader.
- Match my layout gives one stream and one window per monitor. The
  workstation takes the Deck's layout while it is attached and gets its own
  back exactly when it leaves; a console that cannot take it offers Primary
  Display Only.

### Every Deck and Pier

- The monitors of a session show the same moment of the desktop, with any
  Pier.
- Auto follows your display's refresh, up to 60 Hz, instead of a fixed
  30 fps, and Stream Statistics says what limits it.
- Both Decks report a rotated monitor, and the macOS Pier accepts one.

### Known limits

- The macOS Pier remains a preview; its 0.20.1 changes have not yet run on a
  real Mac. Restart the Mac after installing or upgrading it.
- GNOME on Wayland at the desk is refused, and the headless Wayland desktop
  still starts a new desktop per connection.
- Decks ask for remote displays no faster than 60 Hz, so a 120 or 144 Hz
  display is served at 60, and four 4K monitors can run below 60 fps each on
  some GPUs.
- Console monitors are found when the Pier starts: after restarting the
  display manager or changing `--console-outputs`, restart the Pier.
- After a sign-in from a Deck with nobody at the desk, the login keyring
  stays locked, and GNOME may ask for an administrator password to "create a
  color managed device"; choose Cancel.
- A host without a display manager has no lock screen: its session resumes
  only through Arcen.
- The 0.20.0 limits for pens with Windows Ink turned off and for the
  Windows Deck with a Windows Pier still apply.

## [0.20.0] — 2026-11-16

**The Windows Deck.** Arcen Deck now runs on Windows 11 x64 as well as on
the Mac, with the same screens, presets, sign-in, reconnect and Stream
Statistics. It connects to Linux and macOS Piers with keyboard, mouse, pen,
clipboard both ways, host audio and microphone. Works with every Deck and
Pier from 0.17.0; 0.19.0 ones work without the new features.

### Windows Deck

- Two MSIs: the Deck installs for all users and never runs elevated; the
  optional USB component is needed only for Native tablet and lends the
  tablet Windows' own WinUSB driver for a session. There is no Arcen kernel
  driver ([packaging](packaging/windows-deck/README.md)).
- The MSIs are unsigned. SmartScreen says "Windows protected your PC":
  choose **More info**, then **Run anyway**. Smart App Control in
  enforcement mode blocks them; turn it off to install Arcen.
- Auto and Speed decode H.264 and HEVC on the GPU. Grading and HDR need the
  GPU's HEVC 4:4:4 ten-bit decoder; without it, Settings greys them out and
  names what is missing.
- Tablet support takes the pen from Windows Ink, with pressure, tilt, barrel
  and eraser; Native tablet attaches any USB pen tablet to the host.
  Ctrl+Alt+End sends Ctrl+Alt+Del, and the Deck reconnects by itself after a
  network loss.
- Displays work as on the Mac: Match my layout for up to four displays,
  Primary display only, or Windowed. Fullscreen draws nothing over the
  video; the connection bar opens at the top edge or with Ctrl+Alt+Home.
  Settings live in `%APPDATA%\Arcen\Deck` and logs in
  `%LOCALAPPDATA%\Arcen\Deck`; no password is stored.

### macOS Deck and Windows Deck

- Each preset shows frames on its own terms: Auto about twice as soon as
  before without tearing, Speed sooner still, Grading and HDR whole at the
  refresh. Fullscreen is pixel for pixel.
- A Deck never asks for video its decoder cannot decode, and Settings names
  the GPU and what it lacks. A host that cannot serve the requested video
  says so after the password, and it does not count as a failed sign-in.
- Support bundles replace user names, host names, addresses and home-folder
  names with codes, and leave crash reports out unless you include them:
  Settings › Logs › Create support bundle….
- Tablet support follows the tablet driver's own handedness and mapping;
  View › Tablet Orientation is gone.
- A connection an older Deck saved as WSS opens over QUIC, on port 18444
  instead of 18443.

### Every Pier

- Tells the Deck the host's keyboard layout, so every character types right
  from the first key.
- Slows down repeated failed sign-ins per source and account, and admits at
  most sixteen waiting connections, two per address; a person has 60 s to
  type a password.
- Pen pressure arrives exactly as the Deck sent it, and Native tablet takes
  any USB pen tablet.
- Updates rustls to 0.23.46 with upstream's security fixes.

### Windows Pier

- Native tablet works with no driver: the pen arrives as a Windows Ink pen,
  with pressure, tilt, barrel button and eraser.
- The host's displays and windows come back when a session ends; an
  interrupted session keeps its display until the Deck returns.

### Known limits

- macOS Pier: browsers get no `pointerleave` when the pen lifts out of
  range.
- Windows Deck: a tablet whose driver has Windows Ink turned off arrives as
  a mouse; turn Windows Ink on, or use Native tablet.
- macOS Deck: Grading after a macOS host's sign-in screen can show in eight
  bits.
- A Linux Pier that is killed may leave the private desktop running until
  the next sign-in. Not yet tested.
- macOS Pier: restart the Mac after installing or upgrading it, or it may
  refuse every session at the login window; a few failures after sign-in
  still close the connection without a reason.
- The Windows Deck works with a Windows Pier, but that pairing is not yet
  qualified.
- The macOS Pier is a preview: the cold-boot login window and multi-display
  hardware are not qualified.

## [0.19.1] — not published (included in 0.20.0)

**Exact still image, on by default.** When part of the picture stops moving,
the Pier sends its exact pixels and the macOS Deck checks them, so a still
picture becomes the host's own pixels
([user guide](docs/user-guide.md#exact-still-image)).

### Every Pier

- Works in single-display Grading and HDR sessions from Linux X11 at depth
  30, Linux Wayland on GNOME 50 or later, Windows and macOS. Other sessions
  stream as before, and Stream Statistics says why it is off.
- Uses only spare bandwidth while the picture is still, and pauses whenever
  video waits. On a local network, a 1080p desktop is exact in under a
  second, a 4K photograph in about 6.5 seconds.
- `video.lossless_refinement` defaults to `enabled`; set `"disabled"` to
  turn it off.

### macOS Deck

- **Settings › Streaming › Exact still image** is on by default, and Stream
  Statistics shows *Exact: 100% of picture verified* once every pixel is
  checked. A macOS host needs a Deck of this release.

## [0.19.0] — 2026-11-12

**Native tablet ships.** The pen tablet on your Mac's desk attaches to the
remote desktop as if it were plugged into the host, proven with a real Wacom
Intuos5 on Linux X11, Linux Wayland and macOS Piers. The Deck's pen dot
follows the pen about 16 ms behind it, against 80 ms before. The macOS Pier
types text, and the licence texts are final. Works with every Deck and Pier
from 0.17.0; pen barrel buttons need an updated Deck and an updated macOS or
Windows Pier together.

### Coming from 0.17.0

0.18.0 was not published, so 0.19.0 also brings its changes (listed under
[0.18.0] below): Paste as Keystrokes and Characters typing, Mac keyboards on
Windows hosts the Windows App way, real cursor images on X11 and Windows
hosts, the Colour check, **Test connection** and `arcen-deck diagnose`.
Wayland hosts re-qualify on their first start (a few minutes), and a Windows
user's keyboard layout should match the Mac keyboard.

### Upgrade, step by step

1. **Deck:** quit it, replace **Arcen Deck** (`Arcen-Deck-0.19.0-macOS.zip`,
   Apple silicon) or **Arcen Deck Intel** (`Arcen-Deck-Intel-0.19.0-macOS.zip`)
   in Applications, and open it. With Native tablet, restart the Mac (or turn
   the Arcen USB helper off and on in System Settings › General › Login
   Items).
2. **Linux Pier,** in a maintenance window (a restart ends running sessions):
   ```sh
   chmod +x install-arcen-pier-0.19.0-linux-x86_64          # a download is not executable
   sudo ./install-arcen-pier-0.19.0-linux-x86_64 --check     # what it will do
   sudo ./install-arcen-pier-0.19.0-linux-x86_64 --restart
   ```
   The upgrade keeps `/etc/arcen/pier.json`. Add `--native-tablet` to turn
   Native tablet on, `--no-native-tablet` to turn it off.
3. **Linux Pier that used `ARCEN_USB_HARD_LAB`:** run step 2 with
   `--native-tablet`, delete the systemd drop-in that sets it
   (`systemctl cat arcen-pier` names it) and run
   `sudo systemctl daemon-reload`.
4. **Linux X11 host with Native tablet for the first time:** restart the
   display manager once while nobody is signed in at the console
   (`sudo systemctl restart gdm`), or reboot.
5. **Windows Pier:** run `install-arcen-pier-0.19.0-windows-x64.exe` in
   PowerShell as Administrator, then reboot.
6. **macOS Pier (preview):** open `ArcenPier-0.19.0.pkg` in Installer.app;
   existing approvals carry over.

### Linux Pier

- Native tablet is an administrator opt-in: `install-arcen-pier
  --native-tablet` turns it on (on Rocky Linux and RHEL it also installs
  `kernel-modules-internal`). See
  [Native tablet](docs/operations/pier-administration.md#native-tablet-usbnative_tablet).
- On X11 the tablet works from the first connection, with its own driver's
  pressure curves and side switches. On GNOME Wayland it works on
  native-seat desktops; headless desktops refuse it.
- A host copy reaches the Deck once, and a desktop ended outside Arcen gives
  its seat back at once.
- Grading keeps the desktop's own colours for a 0.18.0 or later Deck,
  including the dark greys of a Wayland desktop.

### macOS Pier (preview)

- Native tablet for the Wacom Intuos5 touch L, with pressure, tilt, eraser
  and barrel buttons. Other models are refused, and the Deck keeps its
  tablet; touch and ExpressKeys do not reach the host.
- Types text: input-method text, Characters typing and Paste as Keystrokes
  arrive as typed, whatever the Mac's layout.
- Pen pressure reaches applications, and Connection Health shows the Pier's
  delivery and network path.

### Windows Pier

- Pens arrive through Windows Ink only: Wintab is not supported, and Native
  tablet is not offered on Windows hosts.
- The eraser, the second barrel button and a pen on a display left of the
  primary now work.
- A Deck that crashed hands its session to the same user's next sign-in at
  once.
- A refused Grading or HDR session names its hardware cause
  ([error codes](docs/operations/error-codes.md#grading-and-hdr-refusals)).
- On a slow network, pictures stay fresher and stutter far less;
  `ARCEN_VIDEO_BACKLOG=legacy` restores the old behaviour.

### macOS Deck

- Captures the tablet for a session and gives it back to the Mac as if it
  were replugged, and hides the Mac's arrow over the video while you draw.
- The Option keys have a new default, **Automatic**: Option for a Mac host,
  left Alt and right characters for Windows and Linux hosts.
- A [user guide](docs/user-guide.md) for artists and editors, and **Stream
  Statistics** in the Session menu.
- The USB helper moved to a safer socket: restart the Mac after updating the
  Deck, or turn the helper off and on in Login Items.

### Legal

- The licence exception, CLA, trademark policy and notice are final
  (version 1.0, effective 2026-11-12), and the exception names the Microsoft
  Azure Marketplace beside the Apple and Microsoft stores. Official builds
  carry a published build ID
  ([how to check](docs/operations/versioning-and-releases.md#telling-an-official-build-apart)).

### Known limitations

- Ink in X11 applications trails the pen dot on a slow link.
- GNOME Wayland draws lighter strokes: raise the stylus pressure curve in
  GNOME Settings › Wacom Tablet. A tablet remapped there offsets the pen dot.
- A held upper side switch on X11 shows pressure but draws nothing; lift the
  pen out of range and back.
- Safari reports every pen as a mouse; test pen pages in Chrome or Firefox.
- Multi-monitor Wayland and Windows Piers do not report pen positions yet.
  Native tablet on an Intel Deck is untested and needs macOS 13.
- The macOS Pier is a preview: the cold-boot login window and multi-display
  hardware are not qualified.

## [0.18.0] — 2026-11-09

A Mac keyboard works on a Windows host the way Windows App makes it work,
and Windows and Linux hosts type text by character. The new Colour check
measures every decoded pixel, and **Test connection** checks the way to a
Pier without a password. 0.18.0 was not published on its own; its changes
reached users in 0.19.0. Works with every Deck and Pier from 0.17.0.

### Upgrade notes

- **Linux Pier:** a host whose `/tmp/.X11-unix` is owned by a user serves
  desktops without X11 applications until an administrator runs
  `arcen-pier repair-x11-unix-dir` and re-qualifies. Wayland hosts
  re-qualify on their first start (a few minutes).
- **Windows Pier:** keys arrive by position, so the Windows user's own
  layout decides each character. Set it to match the Mac keyboard (for
  example Norwegian for a Norwegian Mac keyboard).
- **Windows Grading** carries the desktop's own sRGB colours to a 0.18.0
  Deck; update the Deck to get them.
- `ARCEN_QUIC_CONGESTION` accepts `bbr` (the default), `cubic`, `newreno`
  and the experimental `bbr-guarded`. `ARCEN_VIDEO_BACKLOG=legacy` restores
  the Linux Pier's 0.17.0 video queue.

### macOS Deck

- **Connection › Paste as Keystrokes** (⌃⌥⌘V) types the Mac clipboard's
  text where clipboard sharing cannot reach, such as a sign-in or lock
  screen. It asks before more than 2,000 characters, Esc stops it, and the
  text is never logged.
- **Keyboard: Characters** (⌃⌘U) sends each character as typed on the Mac,
  whatever the host's layout; **Physical Keys** (⌃⌘K) sends key positions.
- On a Windows host, ⌘ is the Windows key, ⌘C and ⌘V are Ctrl shortcuts,
  right ⌥ is AltGr, and the ISO key beside left ⇧ is its own key. Each saved
  connection can choose another mapping.
- **Session › Colour Check…** compares what the host serves with what you
  asked for and measures every decoded pixel against a test pattern. Retina
  fullscreen on a notched Mac is 1:1 again.
- **Test connection** and `arcen-deck diagnose` check the way to a Pier
  step by step without a password, and Connection Health shows the Pier's
  own measurement of the network path.

### Linux Pier

- Xorg desktops type text by character. GNOME Wayland types only characters
  the session's layout proves, and refuses and counts the rest.
- With the Mac's own cursor, X11 desktops show the application's real
  cursor images.
- Grading from a Retina Mac is served at its full size, and a 5K display at
  the largest size that fits.
- Encoded video no longer piles up behind a slow network.
- A host idle for ten days no longer loses X11 applications.

### Windows Pier

- Types text by character, and non-US punctuation comes out right.
- With the Mac's own cursor, the Deck shows the application's real cursor
  images.
- Grading keeps the desktop's colours code for code for a 0.18.0 Deck.
- HDR at Retina size no longer ends the session, and an HDR mode Windows
  will not turn on is refused with a reason.
- A refused Grading or HDR session names its hardware cause.

### Documentation

- [Error codes](docs/operations/error-codes.md), the
  [configuration reference](docs/operations/config-reference.md) and
  [Troubleshooting](docs/operations/troubleshooting.md) list every code,
  every `pier.json` key and every symptom.

## [0.17.0] — 2026-10-21

The Linux Pier serves Wayland as well as X11, and it closes a hole that gave
a remote X11 desktop the console's administrative rights. Update Deck and
Pier together: 0.17.0 refuses a 0.16 Deck or Pier and says to update both.
Linux operators: read the upgrade notes first.

### Upgrade notes

- **Linux hosts are muted by default** during a session; set
  `audio.local_playback` to `audible` to keep the speakers playing. A user
  also signed in at an X11 console is silent there too.
- **X11 desktop depth is `auto`:** depth 30 only for Grading or HDR, so
  browsers keep the GPU. Grading hosts (Flame, Resolve) should set
  `video.x11_desktop_depth` to `30`.
- **One X11 desktop per host:** sign every user out of the old build's
  desktops before upgrading.
- **Wayland hosts re-qualify themselves** at start after an update; expect
  one re-qualification now. `capture.wayland_auto_requalify: false` refuses
  instead.
- **A polkit rule** (`/etc/polkit-1/rules.d/05-arcen-remote-session.rules`)
  answers first for remote desktops: renumber site rules for remote users
  `00` to `04`, and `arcen-pier polkit-rule status` lists the ones affected.
  On polkit older than 0.106 (such as Ubuntu 22.04) the rule cannot be
  installed, and X11 desktops are served with a `SECURITY:` error in the
  log.
- **Native Wayland desktops** (`wayland.session_mode`, default `auto`) run
  where qualification proves them: an NVIDIA GPU without display connectors
  and `vkms`. A display-manager restart freezes one; the installer offers
  `--disable-gdm`. Set `headless` to keep every desktop headless.
- The Pier needs `libpipewire-0.3.so.0` on every host, X11 included; the
  installer names a missing library. The optional
  `capture.wayland_compositor_prefix` runs a newer GNOME beside the
  system's, for Grading and HDR.

### Security

- Linux Pier (X11): a remote desktop no longer gets the console's polkit
  rights. In 0.16.1 and older, its user could power off or reboot the host,
  control its network, mount disks or set the clock without a password.
- Linux Pier (X11): the keyboard and mouse at the console no longer drive a
  remote desktop, and a second desktop no longer receives the first one's
  input.
- Linux Pier: Alt+PrintScreen can no longer run a kernel SysRq action, and
  the password is wiped on every refused sign-in.
- Linux Pier (Wayland): Native tablet is refused, because the tablet would
  have reached the machine's own seat.

### Linux Pier

- A host without Xorg gives each sign-in its own GNOME Wayland desktop:
  Speed where proven, Grading and HDR on GNOME 50 or later, one to four
  monitors, clipboard, audio, typed text and X11 applications. The Pier
  chooses Xorg or Wayland from what the host has.
- A native Wayland desktop on stock GNOME gives the Deck's pen real pressure
  and tilt.
- Speed on Xorg reaches 60 fps, a pen on X11 reaches applications as a pen
  only, and a sign-in by the same user takes over its own detached session.
- Desktops get the user's locale, and the host never suspends under one.
- Sessions on SELinux hosts (RHEL, Rocky, Alma, Fedora) no longer fail with
  `pam_systemd did not create the required logind session`.

### Windows Pier

- `platform.font_smoothing = "grayscale"` takes the colour fringes off text
  for a session.
- A session that starts after the display went to sleep streams at full
  rate at once.

### macOS Deck

- The pointer follows the mouse 13 to 15 ms behind it, not 77 to 96 ms.
- Text edges in 4:2:0 streams are no longer coloured in hard steps.
- The Deck shows why a Pier refused it, and menu commands, Quit included,
  apply at once.

### Every Deck and Pier

- A blocked video stream no longer holds up audio, input or control, and
  clipboard items of 1 MiB or more cross again.

### Known limitations

- Wayland pen: a real pen needs a native desktop (one per host, an NVIDIA
  GPU without connectors, `vkms`, polkit 0.106 or later), verified only on
  Rocky Linux 10.2 with GNOME 49. On a headless desktop the pen acts as a
  mouse, and Native tablet is refused on Wayland.
- Wayland Grading and HDR need GNOME 50 or later and one output; several
  outputs are served as Auto. A desktop opened for Auto or Speed cannot be
  reattached with Grading or HDR: sign out and reconnect.
- Wayland has no hardware encode on Intel or AMD, refuses characters outside
  the keyboard layout, and adds about 10 to 20 ms against X11.
- An Xorg Grading desktop runs at depth 30, where Firefox and Chrome render
  in software (about 8 fps). A login screen that becomes active on the
  console during a remote session can receive the remote user's input.
- Typed text and native cursor images are Wayland-only for now, and the
  Windows Pier does not mute its speakers yet.
- The macOS Pier stays a preview: cold-boot login-window operation,
  multi-display hardware and microphone capture are not qualified.

## [0.16.1] — 2026-10-17

Sessions start on a freshly installed Linux host again.

### Linux Pier

- A fresh install no longer fails with `dedicated Xorg failed to start`:
  the installer finds the NVIDIA GPU and sets it in `/etc/arcen/xorg.conf`,
  keeping a backup of an operator's file. Rerun the installer to repair an
  existing file.
- On a host with several GPUs, capture and encoding run on the GPU that
  shows the screen.

## [0.16.0] — 2026-10-16

The Deck runs on Intel Macs and on macOS 12, and pen support works with any
pen tablet, not only Wacom.

### macOS Deck

- Two apps for macOS 12 or later: **Arcen Deck** for Apple silicon and
  **Arcen Deck Intel** for Intel Macs. AV1 needs Apple silicon and macOS 14,
  and Native tablet needs macOS 13.
- Tablet support works with any pen tablet, USB or Bluetooth, attached
  before or after you connect.
- Keys work before the first click.

### Linux Pier

- Native tablet (not yet in release builds) bridges any pen tablet, its express keys
  included. A 0.15 Deck's Native tablet request is refused with a reason;
  Tablet support is unaffected.

### Every Deck and Pier

- Updates rustls to 0.23.45. 0.15 and 0.16 Decks and Piers work together.

## [0.15.0] — 2026-10-06

Auto, Speed, Grading and HDR become named pipelines with their own bitrate
ceilings, the macOS Deck shows Auto and Speed with far less CPU, and the
macOS Pier takes the Deck's microphone.

### Every Pier

- The Deck asks for Auto, Speed, Grading or HDR by name, and the host says
  which one it serves. Grading may climb to 250 Mbit/s and HDR to
  500 Mbit/s, and Speed is tuned for one frame of latency at 60 fps.
- A host with only software encoding serves Speed as Auto at 30 fps, and
  refuses Grading and HDR with a reason.
- 30 fps sessions on NVIDIA get their full bitrate, and packaged
  configurations turn QP maps on for Auto and Speed.

### macOS Pier (preview)

- Sends host audio again for signed-in sessions.
- Installs an **Arcen Microphone** input device that carries the Deck's
  microphone when `microphone_input.enabled` is true.
- Honours `redirection.timezone`: apps started in the session use the
  Deck's time zone until the session ends.
- Auto and Speed are served as such, not as `custom`.

### Windows Pier

- An idle desktop no longer costs about 4.8 Mbit/s.
- A display on a virtual display adapter, such as a GeForce with a virtual
  display driver, streams again at its nearest mode, and a GeForce is no
  longer asked to write an EDID.
- HDR turns on for an HDR session and off for the others, and the user's own
  setting comes back afterwards. Mixed landscape and portrait Deck layouts
  work.
- Every failure before the session starts reaches the Deck with a reason.

### Linux Pier

- An upgrade renews only Arcen's own self-signed certificate, keeping the
  key; an operator's or a CA's certificate is left alone.

### macOS Deck

- Auto and Speed frames go straight to the screen, and a still desktop no
  longer keeps the Mac busy (about 48 % CPU before).
- A Wi-Fi or VPN stall no longer starts a repeating keyframe loop.
- The last picture stays on screen through a reconnect or the sign-in
  hand-over.
- Shows a Local Network hint when a host on the LAN cannot be reached.

## [0.14.0] — 2026-09-28

Every host starts with the same defaults, everything on, and the bitrate
follows the network on every Pier. The macOS Pier installer says what it
installs and asks for its approvals one at a time.

### Every Pier

- Installers write the same defaults everywhere: ten-bit video, Opus audio,
  microphone, clipboard both ways and time-zone redirection. Turn things off
  in the file; existing configurations are kept.
- The bitrate follows the network, with BBR congestion control, and random
  loss on Wi-Fi or a VPN no longer counts as congestion.
  `ARCEN_RATE_CONTROL=0` restores the fixed rate, and
  `ARCEN_QUIC_CONGESTION=cubic` restores Cubic.
- A preset the encoder cannot sustain starts at the best proven rate and
  says so, instead of being refused.
- Trackpad scrolling is precise, and gestures reach a macOS host.
- An install succeeds only when the Pier is running.

### Windows Pier

- Multi-display works on any eligible NVIDIA adapter, with no install-time
  probe; `excluded_adapters` keeps a GPU for other work.
- Colour conversion runs on the GPU in every preset.
- The same user reconnecting takes over the session at once, and time-zone
  redirection works.

### Linux Pier

- Multi-monitor finds the NVIDIA heads by itself;
  `platform.multi_monitor.heads` overrides it.
- After an upgrade without `--restart`, the running Pier keeps serving.
- On a `rec2100-pq` desktop, Grading is true BT.709 SDR and eight-bit
  presets are refused.

### macOS Pier (preview)

- One virtual display per Deck display, arranged as on the Deck.
- The installer says what it installs, shows one app in Applications and
  asks for system audio, Accessibility and Screen Recording one at a time;
  `uninstall.sh --purge` resets those approvals.
- No audio is dropped on a calm network.

### macOS Deck

- With several displays, the pointer no longer bounces between them.
- **Forget and Verify** reconnects at once, and a host's reason for closing a
  session is shown.
- Known issue: with several displays the Deck redraws far more often than
  frames arrive, which costs CPU.

### Known limitations

- macOS Pier: no microphone input or desk privacy yet, and the login-window
  agent runs as root.
- Windows Pier: the installer is unsigned, the optional microphone driver is
  not included, and a fresh install needs one reboot before remote sign-in.
- Linux Pier: needs an NVIDIA GPU and the installer's depth-30 Xorg
  configuration; HDR works only on a `rec2100-pq` desktop.

## [0.13.0] — 2026-09-27

The first macOS Pier package, HDR on Linux, and hosts that build their
display from the Deck's.

### macOS Pier (preview)

- A signed, notarised package installs a working host. Privacy permissions
  are approved at the Mac, so the command-line `installer` is refused by
  default.
- The login window streams, and the Deck follows sign-in into the desktop.
- Speed, Grading and HDR are separate pipelines; HDR runs only on proven EDR
  headroom, with SDR white at 203 nits.
- Still a preview: no cold-boot login window, and multi-monitor is not
  hardware-qualified.

### Linux Pier

- `video.desktop_encoding: "rec2100-pq"` declares a PQ desktop, such as
  Flame's HDR interface, so HDR is passed through as PQ; the default `sdr`
  serves Grading.
- The session's display is built from the Deck's, and audio has its own
  priority stream.

### Windows Pier

- HDR displays carry the Deck display's gamut and brightness, with SDR white
  at 203 nits, and HDR reaches its frame rate.
- An upgrade needs no flags, and a host without NVIDIA (a virtual machine)
  serves every preset as software H.264 instead of failing.

### macOS Deck

- Sends each screen's gamut and HDR headroom to the host, and greys out HDR
  when no screen can show it.
- ⌘ shortcuts reach a macOS host; hold ⌘Q for three seconds to quit the
  Deck.

### Known limitations

- macOS Pier: someone must have signed in once since boot, and capture at
  the login window needs a one-time approval at the Mac.
- Windows Pier: the installer is unsigned, the optional microphone driver is
  not included, and a fresh install needs one reboot before remote sign-in.
- Windows Pier on NVIDIA vGPU with multi-monitor: the virtual displays can
  disappear after a few sessions, and the Deck reports "authentication
  failed: DXGI could not uniquely resolve …"; reboot the host.
- Linux Pier: needs an NVIDIA GPU and the installer's depth-30 Xorg
  configuration, and an SDR session on a `rec2100-pq` desktop shows the PQ
  values as SDR.
- A completely still desktop may read as "critical"; the stream is fine.

## [0.12.0] — 2026-09-12

A native macOS Pier completes a session with the real Deck. It is not yet
complete: there is no installer, no cold-boot login window and no Native
tablet, and multi-monitor is not hardware-qualified.

### macOS Pier (in progress)

- Signs in through PAM, streams the desktop, takes pointer, keyboard and
  pen, carries the clipboard, and sends host audio while the Mac's own
  speakers stay silent.
- A rejected connection no longer takes the host offline, and an account is
  no longer served the console user's desktop.

### Every Pier

- `audio.local_playback`, default `muted`: someone beside the host never
  hears the remote user.

### Windows Pier

- Certificate renewal keeps the key, so pinned Decks keep trusting the host.

### Linux Pier

- `new-host-cert` writes the host's names and addresses into the
  certificate again.

## [0.10.0] — 2026-09-01

Four complete presets, Auto, Speed, Grading and HDR, replace separate
performance and colour controls, with real ten-bit and HDR paths.

### Every Deck and Pier

- Auto and Speed keep the fast eight-bit path, and Grading and HDR pay for
  their fidelity on their own. The Deck tells ten-bit SDR from real HDR and
  shows every fallback.

### Windows Pier

- Grading is genuine ten-bit, and HDR runs end to end on a session HDR
  display in HEVC 4:4:4 10-bit.
- A forced reconnect keeps the desktop without a new sign-in, and the
  installer works on localised systems.

### Linux Pier

- Grading on a depth-30 Xorg desktop is genuine ten-bit. An HDR request is
  served as Grading, BT.709 SDR, until a colour-managed Wayland route
  exists.

### macOS Deck

- Grading and HDR show through a ten-bit Metal layer, and EDR turns on only
  when the host sends PQ.

## [0.9.8] — 2026-08-25

**The first public release.** Arcen is published for the first time, as free
software under the AGPL-3.0. It is numbered 0.9.8, not 1.0.0, because
interfaces may still move and only two of the six host and client pairs
exist.

### Every Deck and Pier

- QUIC over TLS 1.3 on UDP 18444, with no TCP fallback.
- On first connection the Deck shows the host's fingerprints and lets you
  cancel, trust once, or trust and remember; pins are kept per saved
  connection.
- A dropped session reconnects within a bounded window and keeps the
  desktop.
- NVENC H.264 and HEVC up to 4:4:4 10-bit, AV1 and a software H.264
  fallback; Opus host audio, the microphone to the host, keyboard, mouse,
  pen pressure, USB tablet passthrough to Linux hosts and time-zone
  redirection.
- Every program names its licence and where its source is, and no feature is
  locked: the old licensing system is gone.

### Linux Pier

- A private Xorg desktop per sign-in, PAM sign-in and one self-contained
  installer.

### Windows Pier

- A virtual display and a Windows sign-in provider; a remote sign-in is
  refused while a local account holds the console.

### macOS Deck

- A native client with saved connections and trust for each of them.

### Known limitations

- Arcen is for direct connections on a trusted network, not for exposure to
  the internet.
- Released binaries are not code-signed on every platform; expect Gatekeeper
  and SmartScreen prompts.
- The macOS Pier, a Linux Deck and a Windows Deck do not exist yet.

[Unreleased]: https://github.com/Aanerud/arcen_public/compare/v0.25.2...HEAD
[0.25.2]: https://github.com/Aanerud/arcen_public/compare/v0.25.1...v0.25.2
[0.25.1]: https://github.com/Aanerud/arcen_public/compare/v0.25.0...v0.25.1
[0.25.0]: https://github.com/Aanerud/arcen_public/compare/v0.24.2...v0.25.0
[0.24.2]: https://github.com/Aanerud/arcen_public/compare/v0.24.1...v0.24.2
[0.24.1]: https://github.com/Aanerud/arcen_public/compare/v0.24.0...v0.24.1
[0.24.0]: https://github.com/Aanerud/arcen_public/compare/v0.23.2...v0.24.0
[0.23.2]: https://github.com/Aanerud/arcen_public/compare/v0.23.1...v0.23.2
[0.23.1]: https://github.com/Aanerud/arcen_public/compare/v0.23.0...v0.23.1
[0.23.0]: https://github.com/Aanerud/arcen_public/compare/v0.22.3...v0.23.0
[0.22.3]: https://github.com/Aanerud/arcen_public/compare/v0.22.2...v0.22.3
[0.22.2]: https://github.com/Aanerud/arcen_public/compare/v0.22.1...v0.22.2
[0.22.1]: https://github.com/Aanerud/arcen_public/compare/v0.22.0...v0.22.1
[0.22.0]: https://github.com/Aanerud/arcen_public/compare/v0.21.6...v0.22.0
[0.21.6]: https://github.com/Aanerud/arcen_public/compare/v0.21.5...v0.21.6
[0.21.5]: https://github.com/Aanerud/arcen_public/compare/v0.21.4...v0.21.5
[0.21.4]: https://github.com/Aanerud/arcen_public/compare/v0.21.3...v0.21.4
[0.21.3]: https://github.com/Aanerud/arcen_public/compare/v0.21.2...v0.21.3
[0.21.2]: https://github.com/Aanerud/arcen_public/compare/v0.21.1...v0.21.2
[0.21.1]: https://github.com/Aanerud/arcen_public/compare/v0.21.0...v0.21.1
[0.21.0]: https://github.com/Aanerud/arcen_public/compare/v0.20.8-build2...v0.21.0
[0.20.8]: https://github.com/Aanerud/arcen_public/compare/v0.20.7...v0.20.8
[0.20.7]: https://github.com/Aanerud/arcen_public/compare/v0.20.6...v0.20.7
[0.20.6]: https://github.com/Aanerud/arcen_public/compare/v0.20.5...v0.20.6
[0.20.5]: https://github.com/Aanerud/arcen_public/compare/v0.20.4...v0.20.5
[0.20.4]: https://github.com/Aanerud/arcen_public/compare/v0.20.3...v0.20.4
[0.20.3]: https://github.com/Aanerud/arcen_public/compare/v0.20.2...v0.20.3
[0.20.2]: https://github.com/Aanerud/arcen_public/compare/v0.20.1...v0.20.2
[0.20.1]: https://github.com/Aanerud/arcen_public/compare/v0.20.0...v0.20.1
[0.20.0]: https://github.com/Aanerud/arcen_public/compare/v0.19.0...v0.20.0
[0.19.0]: https://github.com/Aanerud/arcen_public/compare/v0.18.0...v0.19.0
[0.18.0]: https://github.com/Aanerud/arcen_public/compare/v0.17.0...v0.18.0
[0.17.0]: https://github.com/Aanerud/arcen_public/releases/tag/v0.17.0
[0.16.1]: https://github.com/Aanerud/arcen_public/releases/tag/v0.16.1
[0.16.0]: https://github.com/Aanerud/arcen_public/releases/tag/v0.16.0
[0.15.0]: https://github.com/Aanerud/arcen_public/releases/tag/v0.15.0
[0.14.0]: https://github.com/Aanerud/arcen_public/releases/tag/v0.14.0
[0.13.0]: https://github.com/Aanerud/arcen_public/releases/tag/v0.13.0
[0.10.0]: https://github.com/Aanerud/arcen_public/releases/tag/v0.10.0
[0.9.8]: https://github.com/Aanerud/arcen_public/releases/tag/v0.9.8
