# macOS Pier: building, notarizing and installing the package

How to produce a `.pkg` another Mac will accept, and the install-time traps
behind "it installed fine and the client times out".

Identity and entitlements live in [`SIGNING.md`](SIGNING.md); this file is
about getting a working host onto a machine that has never seen one.

## Two certificates, not one

This is the first thing that surprises people. Signing an installer needs a
**different certificate** from signing the applications inside it:

| Certificate | Signs |
| --- | --- |
| `Developer ID Application: … (NWR7ZH8L7U)` | the `.app` bundles |
| `Developer ID Installer: … (NWR7ZH8L7U)` | the `.pkg` itself |

Having the first and not the second produces a package that builds, reports
success, and is refused by Gatekeeper on every Mac except the one that built
it. Check what is actually in the keychain before concluding anything is
missing:

```sh
security find-identity -v | grep -i "developer id"
```

## The build

```sh
cargo build --locked --release -p arcen-pier-macos

packaging/macos/build-pier-pkg.sh \
  --identity           "Developer ID Application: Tuttifrutti AS (NWR7ZH8L7U)" \
  --installer-identity "Developer ID Installer: Tuttifrutti AS (NWR7ZH8L7U)"
```

Both flags are optional and the script says so loudly when they are omitted —
it emits `ArcenPier-<version>.pkg.unsigned` and warns. That is fine for a
local test on the build machine and useless for anything else.

Build the release binary first. The app script assembles from
`target/release`, and a stale binary there is silently packaged as though it
were current.

## Notarize, staple, verify

Notarization is a separate step from signing, and the ticket has to be
stapled or the package only validates on a machine that can reach Apple.

```sh
xcrun notarytool submit dist/macos/ArcenPier-<version>.pkg \
  --keychain-profile "$NOTARY_PROFILE" --wait

xcrun stapler staple dist/macos/ArcenPier-<version>.pkg
```

Then confirm what a *clean* Mac will decide, rather than assuming:

```sh
spctl -a -vvv -t install dist/macos/ArcenPier-<version>.pkg
```

The verdict you want:

```text
accepted
source=Notarized Developer ID
origin=Developer ID Installer: Tuttifrutti AS (NWR7ZH8L7U)
```

`source=Notarized Developer ID` is the part that matters. A merely signed
package reports something else and will be refused.

`$NOTARY_PROFILE` names a keychain profile holding the Apple ID credentials,
created once with `xcrun notarytool store-credentials`. Confirm it exists
with `xcrun notarytool history --keychain-profile "$NOTARY_PROFILE"` rather
than discovering it is absent halfway through a release. The profile name is
local to whoever builds releases and is deliberately not recorded here.

## Verify the payload, not the script

A build script that ran without error is not a package containing what you
intended. Twice now the shipped `postinstall` has been missing something the
source clearly had. Unpack the real artefact:

```sh
cd "$(mktemp -d)"
xar -xf /path/to/ArcenPier-<version>.pkg
mkdir sx && cd sx
cat ../Scripts | gunzip -dc | cpio -i
grep -c 'launchctl enable' postinstall
```

This takes fifteen seconds and has caught real omissions.

The licence and third-party notices are part of the payload too:
`Arcen Pier.app/Contents/Resources/LICENSE` and `THIRD_PARTY_NOTICES.md`,
byte-identical to `LICENSE` and `legal/THIRD_PARTY_NOTICES.md`. The package
build refuses a payload without them; check a built package with
`ARCEN_PIER_PKG=/path/to/ArcenPier-<version>.pkg python3 -m unittest discover -s packaging/macos/tests`.

Neither the payload nor the scripts archive may hold AppleDouble (`._`)
entries. On macOS 26 every file the build writes carries
`com.apple.provenance`, which `xattr` cannot remove, and `pkgbuild` turns it
into a `._` companion for every file and directory. `strip_appledouble.py`
drops companions that hold only that attribute (and refuses any other),
rebuilds the Bom to match, and `build-pier-pkg.sh` runs
`strip_appledouble.py --check` on the finished package. The Deck release zip
is written by `zip-app.sh` (`ditto --norsrc --noextattr --noqtn`) for the
same reason.

## The three install-time traps

Each of these produced the same symptom — an install that reported success,
showed the app in `/Applications`, listed the helper in Login Items, held its
privacy grants, and never once listened on UDP 18444. The operator connects
and gets a timeout with nothing to read.

### 1. The host needs a configuration, and the installer must write it

Linux ships `packaging/linux/arcen-pier.json` to `/etc/arcen/pier.json`.
macOS ships `packaging/macos/arcen-pier.json` to
`/Library/Application Support/Arcen/pier.json`. Same shared schema — a Pier
is one product on three platforms — with only the platform section differing.

Written only when absent, so an upgrade never replaces an edited
configuration. The template is substituted into the `postinstall` at build
time from that one file, so there is no second copy to drift, and the build
fails if the marker is lost.

Without the file the host falls back to its built-in defaults, which are
deliberately fail-safe and copied from Linux's rather than invented:
**loopback only, audio off, microphone off**. A host nobody configured must
not expose itself to the network or redirect sound. The shipped template is
what makes a deliberate installation reachable — so the fall-back and the
template must differ in exactly that way, and a test asserts it.

Absent, named and malformed are three different things, settled by
`hosts/linux/src/config.rs:110-121` and matched here:

| Case | Behaviour |
| --- | --- |
| No file at the default path | Built-in defaults |
| No file at a path given with `--config` | Error — a typo must not silently yield defaults |
| File present, does not parse | Error |

### 2. `launchctl disable` is permanent, and poisons every later install

`launchctl disable gui/<uid>/<label>` writes an override into launchd's own
database. It outlives the job, the plist, the uninstall **and the next
install**. Every subsequent bootstrap of that label is then refused with:

```text
Bootstrap failed: 5: Input/output error
```

which names neither the label nor the reason, and looks exactly like a
malformed plist. Check for it:

```sh
sudo launchctl print-disabled gui/$(stat -f%u /dev/console) | grep arcen
```

Use `bootout` to stop an agent. Use `disable` only if you intend a machine to
keep refusing that label after a reinstall, which is essentially never — and
never in a cleanup script.

The installer runs `launchctl enable` before `bootstrap` for this reason: it
cannot know what a previous removal, an administrator or an older version
left behind, and an override it did not create is exactly what it must clear.

### 3. Never swallow the command that starts the product

This was the load step for a long time:

```sh
launchctl bootstrap "gui/$CONSOLE_UID" ... 2>/dev/null || true
```

Both the error text and the exit status discarded, on the single command that
decides whether anything runs. The same mistake is documented a few lines
above it in the same script, for the certificate step, and was still present
below.

Report it, and give the operator the two commands that recover. Treat
`already bootstrapped` as the success it is — an upgrade over a running agent
— and `kickstart` instead.

`launchctl enable`, `kickstart` and the permission request may keep their
suppression: the first is harmless when nothing was disabled, and the other
two are best-effort by design.

### 4. Nothing belongs to the person who ran the installer

A host that runs entirely as a LaunchAgent in the console user's session,
and hands `/Library/Application Support/Arcen` — key included — to whoever
was at the console during install, breaks for the next account to log in: it
cannot read the key (`EX_CONFIG`, a restart loop, no listener), its `/tmp`
log then belongs to that account and locks the first one out in turn, and
the install-time user can copy the identity every Deck has pinned.

The package therefore installs two processes, the split the Linux and Windows
Piers already had: a `_arcen` LaunchDaemon that owns UDP 18444, the key and
admission from boot, and a LaunchAgent in every Aqua session that captures,
injects and holds the privacy grants, with no key and no port. The service
hands each admitted Deck to the agent of the session on the console over
`/Library/Application Support/Arcen/run/agent.sock`, checking the agent's uid
from the kernel and its executable path, and relays the stream. The agent
serves only its own account: a different account that authenticates is told
the screen belongs to someone else before it is told it succeeded. With
`platform.service_checks_sign_in` (off by default, and never written into the
packaged `pier.json`, which an earlier release would refuse) the service checks
the password itself as `_arcen` and the agent of a signed-in account is given
a single-use grant instead (#712 R5-03); the login window's agent is still
given the password it types.

Upgrading a Mac an earlier build gave to a person (#712):
- **The tree is repaired without following anything left in it** (R5-02).
  Root never follows a link there (`chown -h`, `chmod -h`): a link where the
  support folder, the configuration, `recovery`, `tls` or the logs should be
  stops the install. Root makes each directory its own and strips its ACL
  before it reads what is in it, because macOS keeps ACLs across `chown` and
  an octal `chmod`, so an old owner's `everyone allow add_file,delete_child,
  file_inherit` would still let them add and remove entries and read new
  files. It refuses anything in `tls`, `recovery` or the logs that is not a
  plain file with one name (a hard link to a system file would otherwise be
  re-owned and re-moded with it). It strips every file's ACL and copies each
  file a person owned to a new inode, so a descriptor they kept open writes
  only to the unlinked old file. `run` holds only the stopped service's
  sockets and is made anew. The shell helpers are in `common.sh` ("A tree a
  person may once have owned").
- **Every refusal leaves nothing that can run.** Each refusal after the
  payload check goes through `refuse`, which calls `arcen_keep_stopped` (as
  a payload that does not verify does): no launchd definition, driver, PAM
  policy or log rotation is left to start or be read at the next boot, and
  nothing serves a key that may have been copied.
- **A key a person could have read is replaced, not kept** (R5-04).
  Re-owning a key cannot revoke a copy. The installer records the
  SubjectPublicKeyInfo SHA-256 of every key it creates or keeps in
  `/Library/Application Support/Arcen/identity.spki-sha256`. Only root writes
  that file, and it sits outside `tls`. Before anything is re-owned,
  `postinstall` replaces the key when any of these holds:
  - the support folder, `tls` or anything in `tls` belongs to an account
    other than root or `_arcen`, or carries an ACL. This holds with or
    without a key: a person who could write `tls` could have left a
    transaction for provisioning to "recover";
  - an earlier install required a rekey that has not been met (below);
  - the key is readable by every account, or is not a plain file;
  - there is a record, and the key is neither the recorded one nor one made
    after the record was written. Only root or `_arcen` can put a key in the
    claimed `tls` or set its creation time, so such a key is an
    administrator's `--new-key`, which is kept. A record that root does not
    own, or that has a second name, is writable by others or carries an ACL,
    counts as no record;
  - there is no record, and the key file was created before 0.13.0
    (2026-09-28), the first released package, which created the key as
    `_arcen` with mode 600; or its creation time cannot be read. Renewals
    keep the key file, so its creation time is the key's.

  The creation-time test is a heuristic for the first install of this
  version only: whoever owned the file could have changed it. After that,
  the record decides. **Residual:** a Mac that ever ran an unreleased
  branch build from before 0.13.0 (when the support tree belonged to the
  person at the console) should have its key replaced by hand once:

  ```sh
  sudo -u _arcen "/Applications/Arcen Pier.app/Contents/MacOS/arcen-pier-macos" \
    new-host-cert --new-key --directory "/Library/Application Support/Arcen/tls"
  ```

  **The verdict is kept before the evidence is repaired away, and only a
  rekey Arcen performs clears it.** When any of these holds, `postinstall`
  removes the record and writes `identity.rekey-required` (root's alone)
  before it re-owns `tls`. While that file exists the tree is exposed,
  whatever state the key is in. It is removed only when this install's own
  `new-host-cert --new-key` (or, for half a pair, its creation of a new
  one) succeeds, after the tree is claimed and every file in it re-inoded.
  The new key's SPKI is recorded at that moment. No later install infers
  from a key's owner, mode, SPKI or creation time that someone else
  replaced it. A former owner can swap a key in before the claim, write
  one through a descriptor an ACL gave them, or rename a key they know over
  a marker that named none, and none of those removes the requirement. An
  administrator who replaces the pair by hand accepts it explicitly, below.
  Deleting the file by hand
  (`sudo rm "/Library/Application Support/Arcen/identity.rekey-required"`)
  keeps the key that may have been copied; do it only for a key you know
  was never readable by anyone else.

  **On an exposed tree every file gets a new inode**, the machine's
  included: the configuration, `recovery` and `tls`. An ACL a person once
  had may have let them open even a machine-owned file for writing. A
  descriptor they kept then writes only to the unlinked old file.

  **Transactions: discarded on an exposed tree, recovered on the
  machine's.** Provisioning first "recovers" an interrupted transaction. On
  an exposed tree, a journal and backups a former owner left would be
  restored into a key they know, so every transaction journal, backup,
  staging and lock file in `tls` is removed after the claim and before any
  provisioning. A tree that is not exposed was written by root and `_arcen`
  alone, since any entry a person owns makes it exposed. Its interrupted
  transaction (a renewal, rekey or first creation that preinstall's stop
  cut short) is the machine's own. `postinstall` lets the ordinary
  provisioning run recover it before deciding anything else, as every
  provisioning run does. Half a pair on an exposed tree is not rekeyed:
  what is left of it is removed and a new identity made. The record and the
  marker are written atomically into the root-owned folder. Anything at
  their paths that is not root's plain file (a link, a directory) is
  removed first, never followed, and the result is read back.

  To replace a key, `postinstall` runs `new-host-cert --new-key` as `_arcen`.
  When that refuses a pair without an ownership marker, it runs the ordinary
  provisioning once, which takes over only a pair the shared classifier
  recognises as an earlier Arcen's own self-signed one, and tries again.
  **An operator's own CA-issued pair is never re-issued.** The install stops
  and says what to do. Either remove both files, and the next install makes
  a pair of its own, or put a new pair in place as root, with the key
  readable by the service alone, and accept it explicitly:

  ```sh
  sudo install -m 600 -o _arcen -g admin NEW.key "/Library/Application Support/Arcen/tls/host.key"
  sudo install -m 644 -o _arcen -g admin NEW.crt "/Library/Application Support/Arcen/tls/host.crt"
  sudo bash -c '. "/Applications/Arcen Pier.app/Contents/Resources/common.sh" && arcen_accept_identity'
  ```

  `arcen_accept_identity` refuses unless the support folder, `tls` and the
  key are root's or `_arcen`'s with no ACL, the key is a plain file with one
  name and mode 600, and no transaction is in flight. It then records the
  key's SPKI and removes the requirement. The installer never accepts a
  replacement pair implicitly. The next install keeps and records that
  pair. The install log and the
  closing note give the new certificate SHA-256 of a key the installer
  made. An upgrade with none of these signs keeps the identity, and every
  Deck's pin with it.
- **Re-pinning after a replaced key:** every Deck that pinned the old key
  refuses the Pier, or asks again, because the SPKI changed. On each Deck,
  check that the certificate SHA-256 it shows matches the one the installer
  printed (also in `/Library/Application Support/Arcen/tls/host.cert-sha256`)
  before trusting it. Do this over a channel you trust, not the same network
  path. No Deck is told to trust the new key by the installer. The procedure
  is the explicit trust-changing rekey in
  [TLS certificates](../../docs/operations/tls-certificates.md#explicit-trust-changing-rekey).

Why this cannot be one process, why the service account exists, and what each
installer prompt is for are written up for administrators and users in
[`docs/security/macos-pier-process-model.md`](../../docs/security/macos-pier-process-model.md).
The installer's welcome page (`packaging/macos/pier/welcome.html`) gives the
same explanation in short. Keep the two in step when the design changes.

### The installer checks its own result

Because two different causes produced one symptom, the `postinstall` now
waits for the service to be running *and* bound to UDP 18444, and for an
agent in every logged-in session, and names whichever is missing. Package
scripts run with a minimal `PATH`, so it calls `/usr/sbin/lsof` by full path:
the first version of this check reported a healthy service as not listening
because `lsof` was not found.

An installer that verifies its own work converts a silent failure discovered
by a user into a message at install time.

## Installing: on the Mac, with Installer.app

The package is opened in Finder, on the Mac it installs, by the person who will
approve its privacy permissions. Its final page lists them. The package's
installation check (`packaging/macos/pier/distribution.xml`) refuses the
command-line `installer` before anything is installed:

```
$ sudo installer -pkg ArcenPier-<version>.pkg -target /
installer: Error - Arcen Pier must be installed with Installer.app on this Mac, not from Terminal. …
```

A Terminal or SSH install finishes with a host that accepts a Deck but shows no
picture and takes no keys. Nobody at the Mac has approved Screen Recording or
Accessibility, and nothing will tell them to. Administrators whose Macs get the
permissions some other way can opt in explicitly:

```sh
sudo ARCEN_ALLOW_COMMAND_LINE_INSTALL=1 installer -pkg ArcenPier-<version>.pkg -target /
```

This was measured on the lab Mac:
- The command-line installer sets `COMMAND_LINE_INSTALL=1`.
- The installation check sees the caller's environment, including the opt-in.
- The package scripts see neither the opt-in nor any other caller variable, so
  the check cannot live in `preinstall`.
- A refused check prints its message and exits 1.

## Privacy permissions: what the installer cannot do

The package sets up everything a root installer is allowed to:
- the `_arcen` service account;
- the host identity;
- configuration, logs and the PAM service;
- the firewall exception;
- the service, and an agent for each session that is logged in.

It cannot grant privacy permissions. macOS keeps those in TCC, which SIP
protects, and only a person or an MDM profile can change them. The installer
prints what is still needed:

| Permission | For | Who grants it |
| --- | --- | --- |
| Screen & System Audio Recording, "Arcen Agent Helper" | capture and system audio | each user, once, in their own session |
| Accessibility, "Arcen Agent Helper" | keyboard input, and virtual HID devices | each user, once |
| Screen capture at the login window | serving the login window before anyone signs in | someone at the Mac, the first time a Deck connects there |

On a managed Mac, a Privacy Preferences Policy Control (PPPC) profile can
pre-approve Accessibility for the Agent Helper's bundle ID and code
requirement. It cannot pre-approve Screen Recording: Apple allows only
`AllowStandardUserToSetSystemService`, which lets a standard user approve it
without an administrator. That consent always involves a person.

## Upgrading and rolling back

Install the other version's package the same way as the first one. From
0.23.1 a Pier package lays down its own files whether the Pier on disk is
older or newer, so installing the previous package is a rollback.

Packages up to and including 0.23.0 do not. Installer skipped every bundle
in them when a newer copy was on disk, exited 0, and wrote the older receipt,
so the newer Pier kept running while `pkgutil` named the older one;
`/var/log/install.log` said `PackageKit: Skipping component "pier.arcen.tech"
(…) because the version … is already installed`. Those packages are
published and cannot change. To go back to one of them, remove the newer Pier
first; without `--purge` the uninstaller keeps the host identity Decks have
pinned, `pier.json`, the logs, the `_arcen` account and the privacy
approvals:

```sh
sudo "/Applications/Arcen Pier.app/Contents/Resources/uninstall.sh"
# then open the older package in Finder, or from Terminal (see above):
sudo ARCEN_ALLOW_COMMAND_LINE_INSTALL=1 installer -pkg ArcenPier-0.23.0.pkg -target /
```

Check that the files, not only the receipt, are the version you installed:

```sh
pkgutil --pkg-info pier.arcen.tech | grep version
defaults read "/Applications/Arcen Pier.app/Contents/Info" CFBundleShortVersionString
defaults read "/Library/PrivilegedHelperTools/Arcen Agent Helper.app/Contents/Info" CFBundleShortVersionString
```

Why it works now, and how a package proves it:
- `pkgbuild --analyze` marks every bundle version-checked
  (`BundleIsVersionChecked`, "Don't install bundle if newer version on disk?"
  in `pkgbuild(1)`) and relocatable. `installer_bundles.py pin` turns both off
  and sets `BundleOverwriteAction` to `upgrade`, which `pkgbuild(1)`
  documents as "the bundle in the package atomically replaces any version on
  disk", with no version checking. `installer_bundles.py check` then reads the
  finished package's `PackageInfo` and fails the build unless every bundle
  is under `upgrade-bundle` and none under `bundle-version` or `relocate`.
- The package carries the SHA-256 of every payload file
  (`payload.sha256` in its scripts). `postinstall` checks them before it
  changes or runs anything. If Installer kept anything else, nothing the
  package laid down is run: not `activate` or the identity tool as root or
  as `_arcen`, and no launchd job (#712, R5-01). preinstall already stopped
  the jobs. postinstall then leaves nothing unverified that could run after
  a reboot (`arcen_keep_stopped`, the same removals `uninstall.sh` makes):
  - the launchd definitions, current and earlier, are removed and every job
    is stopped again, in case a session loaded the agent in between. If a
    job is still loaded (a launchctl that cannot address the login window's
    session) and nobody is signed in, the login window is restarted, as
    `uninstall.sh` does, so KeepAlive cannot start the agent again there;
    anything still loaded is reported;
  - the HAL driver is removed and Core Audio restarted without it, never
    asking the payload whether it loaded;
  - the PAM policy and log rotation, which root reads, are removed. Without
    the policy PAM falls back to `other`, which denies every sign-in.

  The configuration, the host identity, the logs and the applications are
  kept for the operator. The install fails, naming the files and the
  `uninstall.sh` route (or, when the uninstaller itself did not verify,
  deleting the two applications). The Mac serves no Deck until a package
  whose files verify is installed. An install that reports success has the
  package's own files on disk.
- The microphone driver's `Info.plist` is a source file; the build refuses it
  unless its version is the workspace's, so the receipt never lists two
  versions.

## Uninstalling, and verifying it

Check **paths**, never counts. `ls dir_a dir_b | grep -ci arcen` returning
`0` also happens when a `rm` failed behind `2>/dev/null`, when `ls` errored
on one directory, or when a shell glob aborted because one pattern had no
match. That combination once reported a clean machine with the launch agent
still installed, and somebody installed on top of it.

The uninstaller does this itself and fails if anything is left:

```sh
sudo "/Applications/Arcen Pier.app/Contents/Resources/uninstall.sh"          # keeps identity, config, logs, _arcen
sudo "/Applications/Arcen Pier.app/Contents/Resources/uninstall.sh" --purge  # removes those too
```

It boots the agent out of **every** graphical session (found through each
session's `loginwindow`), not only the console's, and out of the login
window's own session, then the service, then checks by path, by process, by
launchd job and by UDP 18444.

The login window is a launchd session of its own, and it is not `gui/0`:
launchd calls the domain `loginwindow` (`launchctl procinfo <agent pid>` reads
`domain = loginwindow/<pid of loginwindow>`), and the agent's
`LimitLoadToSessionType LoginWindow` and `KeepAlive` put it there. Address it
as `loginwindow/pier.arcen.tech.agent` to print or boot it out, and load it
with `launchctl bootstrap loginwindow <plist>` (macOS 26.7, measured). Booting
out only `gui/<uid>` left that job loaded: launchd restarted the agent it
killed, from the bundle it had just deleted, and the uninstaller exited 1
(#518). The package loads the new agent into the same session, and restarts
the login window only if that fails while nobody is signed in.

```sh
sudo launchctl print loginwindow/pier.arcen.tech.agent   # at the login window
```

Everything a full install leaves:

```text
/Applications/Arcen Pier.app
/Library/PrivilegedHelperTools/Arcen Agent Helper.app
/Library/LaunchDaemons/pier.arcen.tech.service.plist   (network service, runs as _arcen)
/Library/LaunchAgents/pier.arcen.tech.agent.plist      (desktop agent, every Aqua session)
/Library/Application Support/Arcen/   root:wheel 755   (pier.json root 644)
/Library/Application Support/Arcen/tls/   _arcen:admin 750, host.key 600
/Library/Application Support/Arcen/run/   _arcen, the agent socket
/Library/Logs/Arcen/Pier/   _arcen:admin 750   (service.log, service jsonl)
~/Library/Logs/Arcen/Pier/  each user's agent.log and agent jsonl
/etc/pam.d/arcen
/etc/newsyslog.d/pier.arcen.tech.conf
the _arcen user and group (dscl, id below 500)
pkgutil receipt: pier.arcen.tech
```

Earlier builds also left `/Library/LaunchAgents/pier.arcen.tech.plist` and
`/tmp/arcen-pier.{out,err}.log`; the installer and the uninstaller remove both.

`/etc/pam.d/arcen` is the one a hand-written list always misses — it is the
only artefact not named `pier.arcen.tech` and not under a directory anyone
thinks of as Arcen's. So finish with a sweep:

```sh
find /Applications /Library /etc/pam.d /etc/newsyslog.d "$HOME/Library" -maxdepth 4 -iname '*arcen*'
sudo launchctl print-disabled system | grep arcen
launchctl list | grep arcen
pkgutil --pkgs | grep arcen
lsof -iUDP:18444
```

Two things an uninstall cannot reach:

- **launchd keeps a job registered in memory** after its plist is deleted, so
  it has to be booted out by label separately.
- **TCC grants survive everything.** SIP makes that database read-only and the
  rows are keyed to the bundle ID, so a reinstall inherits the permissions
  rather than re-prompting. Testing a genuine first-run experience means
  clearing them by hand in System Settings first.

## Validate installers on a clean target

Installer qualification answers one question: does the shipped package
install, run and uninstall on a machine that never built it. That is only
worth anything while the target stays a machine that never built it.

Nothing developer-side runs there — no `xcrun`, no `cargo`, no `clang`, no
toolchain install, no compiling a scratch probe in `/tmp`. Invoking `xcrun`
alone raises the Command Line Tools installer on its console, which both
interrupts whoever is sitting there and quietly makes the clean machine
dirty. Build on a development Mac, copy the artefact across, run it there.
