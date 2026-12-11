# macOS Pier: why it runs as separate processes and a service account

The macOS Pier package installs more than one app bundle. It also creates a
hidden account called `_arcen`, and it raises macOS prompts that other apps do
not. The obvious question is why it is not one app. This page gives the reason
for each piece, what each piece can and cannot do, and what is still open.

The short answer: macOS requires two things of a remote-desktop host that no
single process can satisfy at once. The split also keeps the code that faces
the network away from everything it does not need.

Version note: three details below arrive in the package after 0.13.0. The
Agent Helper moves from `/Applications/Arcen Agent Helper.app` to
`/Library/PrivilegedHelperTools` (installing the newer package moves it). The
launchd definitions name the Pier app. And declining the account prompt stops
the install with a reason. The design itself is the same in 0.13.0.

## The two requirements that force the split

**1. Capture and input work only inside a signed-in session, as that person.**
Screen capture, synthetic keyboard and pointer events, and the pasteboard all
belong to a graphical session. The privacy approvals that allow them (Screen &
System Audio Recording, Accessibility) are also held per person and per app.
A system service started at boot has no session, so macOS will not let it
capture or type. The part that does this must be a launch agent. launchd starts
one in each graphical session and stops it at logout.

**2. The host must stay reachable when nobody is signed in, and across user
switches.** There is one listening port (UDP 18444) and one TLS private key.
An agent dies with its session. With two people signed in, two agents would
compete for the same port, and every account's agent would need to read the
key. An earlier package did exactly that: it ran the whole host as a launch
agent. The next account to sign in could not read the key, so the host stopped
listening. See `hosts/macos/PACKAGING.md`, "Nothing belongs to the person who
ran the installer". The listener must therefore be a launch daemon that starts
at boot and belongs to the machine.

Each way of merging them breaks one of the two:

| Merged into | What breaks |
| --- | --- |
| The per-session agent | Nothing listens at the login window or after logout, users fight over the port, and every user can read the host key |
| The boot-time service | macOS refuses capture and input: there is no session |
| A root service that reaches into each session | The whole host, including code that parses untrusted network input, runs as root |

The Linux and Windows Piers make the same split for the same reason: a system
service that owns the network and a per-session agent that owns the desktop.

## What runs, as whom, and what it can do

| Process | Bundle | Started by | Runs as | Can | Cannot |
| --- | --- | --- | --- | --- | --- |
| Network service | `/Applications/Arcen Pier.app` (`pier.arcen.tech`) | launchd, at boot (`/Library/LaunchDaemons/pier.arcen.tech.service.plist`) | `_arcen` | Bind UDP 18444, read the host key, check passwords through PAM, relay an admitted Deck to an agent | See or control any desktop; it refuses to start as root |
| Desktop agent | `/Library/PrivilegedHelperTools/Arcen Agent Helper.app` (`pier.arcen.tech.agent`) | launchd, in each Aqua session and at the login window (`/Library/LaunchAgents/pier.arcen.tech.agent.plist`) | The signed-in person; **root at the login window** | Capture, encode, inject input, use the pasteboard, and set `TZ` in its own GUI launchd domain for newly launched apps | Bind the port, read the host key, change the system timezone, or serve an account other than its own |
| Virtual keyboard and pointer | The Pier's own executable, run as `arcen-pier-macos hid-injector` | The agent, as its child, only while the agent's desktop holds the console (the login window, for the login window's agent) | The same account as the agent | Present one virtual HID keyboard and one absolute pointer, fed by the agent over standard input, once a release-signed child has proven the service's grant for the agent's attachment | Anything else: it has no network, no session and no policy |
| Bridged tablet devices (lab builds, ADR 0022) | The same executable, run as `arcen-pier-macos hid-injector --bridged-usb` | The agent, as its child, per Native tablet attachment, only while the agent's account holds the console (killed the moment it does not); never at the login window | The same account as the agent | Present one `IOHIDUserDevice` per pen digitizer or vendor HID interface of a Deck's authorized tablet (never a keyboard, keypad or mouse), fed reports by the agent, and pass the host's get/set report calls back to it; exits when its input closes | Anything else: the descriptors were authorized and guarded in the agent; it has no network, no session and no policy |

Where each claim is enforced:

- **Time-zone redirection stays inside the launchd agent.** The Agent Helper validates the Deck IANA name against `/var/db/timezone/zoneinfo`, then sets `ARCEN_SESSION_TZ` and `TZ` in its own GUI launchd domain. Redirection is enabled only for the launchd-managed `pier.arcen.tech.agent` Aqua job; launchd runs one such job per GUI domain, which is the single-writer guarantee. A same-uid manual process has no extra authority over that user's environment and is out of scope. Only applications launched after the setting is applied inherit the Deck zone; the menu bar clock, the system timezone, and already-running apps are not changed. If a user already has `TZ` without Arcen's sentinel, redirection is skipped. Restore unsets `TZ` only while it still equals the sentinel; if the agent is SIGKILLed before restore, the value can last until that GUI session logs out, but never beyond it.
- **The service refuses root.** `hosts/macos/src/main.rs` (`run_daemon`) exits
  when started as root, unless a developer sets `ARCEN_DAEMON_ALLOW_ROOT`. The
  packaged definition never does. `hosts/macos/src/service.rs` renders `UserName _arcen`
  into the daemon definition, and the test
  `the_daemon_never_runs_as_root` checks it.
- **The agent has no key and no port.** `run_agent` in
  `hosts/macos/src/main.rs`. The TLS directory is `_arcen:admin 750` and the key
  is `600` (`hosts/macos/src/host_cert.rs`); the service reads it through the
  shared `arcen_transport::host_material` loader, which refuses a linked file,
  a key with any mode other than `600` or an owner other than root or `_arcen`
  (`hosts/macos/src/tls_material.rs`).
- **Each side verifies the other.** The service checks the connecting agent's
  uid from the kernel and, as a hint, the executable path of the socket's
  pid against the installed helper (`hosts/macos/src/relay.rs`,
  `expected_agent_program`). A Unix socket's peer pid and audit token are
  not an identity: XNU reads them from the socket's `last_pid`, the last
  process to use it, at the time of the query (`LOCAL_PEERPID`,
  `LOCAL_PEERTOKEN` in `bsd/kern/uipc_usrreq.c`; `so_update_last_owner_locked`
  in `bsd/kern/uipc_socket.c`), so a process that forks a child to keep the
  socket and then executes the helper passes them. A release-signed service
  therefore gives each registering socket a fresh 128-bit nonce, and
  registers it only once the agent has sent that nonce back as a Mach
  message to the service's Mach service, whose audit trailer the kernel
  fills in for the sending process at send time and which must satisfy the
  Agent Helper's release signing requirement and run as the socket's account
  (`hosts/macos/src/agent_identity.rs`, shared
  `agent_relay::IdentityProofBook`). The helper proves only nonces read on
  sockets it opened itself, and first requires the Mach service to answer as
  the release-signed Pier service running as `_arcen`, so a name shadowed in
  its session's bootstrap is never given a nonce. A service that is installed
  as a development build (defined below: a developer's own install) keeps
  only the path hint, and says so in its log. A service that cannot verify
  its own signature (also defined below) refuses to start; so does one that
  cannot tell which helper is installed, unless a developer running it from
  a build tree sets `ARCEN_DAEMON_ALLOW_UNPINNED_AGENTS=1` (#712 R5-06). The
  agent refuses a socket served by anyone other than root or the service account
  (`park` in the same file).
- **An agent serves only its own account.** `session_policy.serving_uid` in
  `run_agent`. A different account that authenticates is told that the screen
  belongs to someone else.
- **A Deck's lanes are granted only after an admitted sign-in** (#712
  R5-07). The service relay grants the attachment after the agent's
  successful `auth_result`, which the desktop's ledger admitted, and before
  its `server_hello`. A `server_hello` before that is refused and grants
  nothing (`relay_lanes_handover`, `hosts/macos/src/relay.rs`). Only the
  harness relay `relay_lanes_without_sign_in`, which no product path calls,
  grants at the hello.
- **A person's agent never receives another account's password** (#712
  R5-03). Before the service forwards a Deck's `auth_response` to an agent
  that runs as a person, `SignInGate` (`hosts/macos/src/relay.rs`, shared
  `arcen_session::credential_route`) compares the name the Deck gave with
  that agent's account: only its exact short name is matched locally; every
  other name (another case, the full name, an alias) is forwarded only when
  the directory, asked off the runtime with a timeout, resolves it to the
  agent's uid. A full name is never matched locally, because two accounts may
  share one and one account's full name may be another's short name. Any other account, or
  no account, is refused by the service with the agent's own "someone else
  is signed in" words and the `authenticate`/`not_console_owner` record; an
  unknown name reads the same, so the refusal says nothing about which
  accounts exist. Only the login window's agent, which runs as root, is
  given any account's credentials, and it alone is given them again after a
  sign-out. By default the password is still checked in the agent. With
  `platform.service_checks_sign_in` (off until the live check that `_arcen`
  may verify another account's password through PAM/OpenDirectory has
  passed, #708 L26) the service checks it itself, through the same PAM
  conversation (`check_sign_in`, `hosts/macos/src/relay.rs`), and the agent
  never receives a credential: it is relayed the `auth_response` without
  one, issues a fresh challenge for its attachment
  (`AgentMessage::GrantChallenge`) on the socket it verified as the
  service's, and admits the sign-in only with the service's
  `ServiceMessage::AuthGranted` answering it. The shared `AuthGrant` and
  `GrantChallenges` (`arcen_session::credential_route`, over the shared
  `IdentityProofBook`) bind the grant to that challenge, the agent's own
  uid and the attachment, admit it once, and read its lifetime on the
  agent's own clock; the relay refuses the grant's type from a Deck. A
  Deck that proves another account and can confirm a change of account is
  handed to the hand-over by the service, which builds the candidate from
  its own check.
- **An unproven connection changes nothing on the desk** (#712 R5-24).
  Displays that are asleep are not woken before the sign-in prompt: the
  agent asks for the password first, offering the displays the Mac has
  online, and wakes and reads them (`power::wake_displays`) only after the
  account is proved. A Mac with no display online at all is still refused
  before the prompt.
- **The virtual HID child is minimal.** `hosts/macos/src/input/virtual_keyboard.rs`.
  It exists because only the `pier.arcen.tech` signature carries
  `com.apple.developer.hid.virtual.device`, while the Agent Helper holds the
  Accessibility approval the kernel also requires. If the agent goes away, the
  child's input closes and it releases every key and button before exiting.
- **The device-owner child checks what it publishes** (#712 R5-08).
  `hid-injector --bridged-usb [--forwarded]` (`hosts/macos/src/input/bridged_hid.rs`)
  publishes system-wide `IOHIDUserDevice`s from a plan it reads on a pipe.
  The session plans under the publish policy, and the child checks the plan
  again (`admit_plan`, shared `arcen_usb_bridge::admit_publication`): every
  device passes its mode's policy (`PenAndVendorOnly` for a tablet,
  `GameAndVendorOnly` for a forwarded device), and the primary usage it claims
  must be the one its report descriptor declares. The child also publishes
  only while its own account holds the console, re-reads the console every
  100 ms, and exits, which removes its devices, when that account leaves.
  The session reads the console again whenever a child stops, so a child
  that noticed first ends its devices as a console change: nothing is
  remembered as refused, and no pen release is posted.
  After creating its devices and before it reads a report or sends
  `Ready`, it reads back what macOS named each one (`PrimaryUsagePage`,
  `PrimaryUsage` and `DeviceUsagePairs` in the registry, found by a serial
  number that carries the child's own nonce) and withdraws them all when
  one is a mouse, keyboard, keypad, consumer or system control, or anything
  else outside its mode's policy (shared
  `arcen_usb_bridge::published_naming_verdict`, #785). The descriptor rules
  decide what macOS will make of a device; this checks what it did.
- **Every `hid-injector` child is bound to an attachment the service
  authorized** (#777). `hosts/macos/src/hid_grant.rs`. A parent check
  would not do: a fork-then-exec defeats it as in R5-06. The service
  records each attachment it hands an agent, with the agent's account. The
  agent, inside that attachment, asks the service over its Mach service for
  a single-use grant for each child it starts; the service issues one only
  to the release-signed Agent Helper, for a live attachment of its own
  account. The agent writes the grant to the child's standard input, never
  its arguments or environment, which other processes of the account can
  read. Before it creates any device, a release-signed child first requires
  the Mach service to answer as the release-signed Pier service, then
  proves the grant; the service checks from the audit trailer that the
  sender is the release-signed Pier executable of the grant's account, that
  the attachment is still live, and that the grant was never used (shared
  `AttachmentGrants`, beside `IdentityProofBook`). A child started without a
  grant publishes nothing, in both the bridged and the plain mode. The
  plain mode, the keyboard and absolute pointer, also publishes only while
  its desktop holds the console (a user's account, or the login window for
  the root agent's child) and exits when it leaves. The child reads its
  own code signature first. A development build is one whose signature is
  readable and either names no team or a team other than Arcen's release
  team (unsigned, ad hoc, or a developer's own certificate), or is a valid
  signature of Arcen's team whose leaf is not Developer ID (Apple
  Development); its child publishes on its other checks alone. A child (or
  service) that cannot verify its own signature, meaning it cannot read its
  own code or signature, carries a Developer ID signature of Arcen's team
  that fails the release requirement, or carries a signature of Arcen's
  team that fails validation (its leaf cannot then be told), publishes
  nothing: a failed check is never read as a development build.
  A release-signed child started outside a service attachment (`serve`,
  the lab probes) publishes nothing.

## Why a dedicated `_arcen` account

The service needs an identity that is not root and not a person. `_arcen` is
that identity, nothing more (`packaging/macos/pier/preinstall`):

- password `*`, so no password can log in to it;
- shell `/usr/bin/false`, home `/var/empty`;
- hidden, with an id below 500, so it never appears at the login window or in
  Users & Groups.

Nobody can sign in as `_arcen`. It exists so that a flaw in the network-facing
code yields an account that can read one key and bind one port, instead of the
whole machine. The alternatives are worse:

- **Root:** any single mistake in TLS, QUIC or message parsing becomes a total
  compromise. Rejected by this repository and by Apple's guidance to run only
  the smallest necessary piece with privilege.
- **`nobody`:** shared with other daemons, so it cannot own the host key
  exclusively.

`uninstall.sh --purge` deletes the account again.

## What the installer asks, and why

| Prompt | Cause | When |
| --- | --- | --- |
| Administrator password | Installing into `/Library` and `/Applications` | Every install |
| "Installer would like to administer your computer" | Creating the `_arcen` account. macOS guards changes to local accounts behind this approval (the TCC service `SystemPolicySysAdminFiles`). | First install on a Mac only; an upgrade finds the account and creates nothing |
| Screen & System Audio Recording, Accessibility for **Arcen Agent Helper** | The agent's capture and input | Once per person who will be served |
| System Audio Recording for **Arcen Agent Helper** | Core Audio process taps, which carry host audio and silence the host's speakers during a session. A separate approval from screen recording. The helper asks for all three approvals as soon as it starts, one at a time: system audio, then Accessibility, then Screen Recording. Each waits up to two minutes for the one before it, so the dialogs never stack. | Once per person who will be served. Until it is allowed, a host whose `audio.local_playback` is `muted` (the default) refuses sessions, and the Deck is told why |
| Screen capture at the login window | Serving the login window before anyone signs in | The first time a Deck connects there |
| "Background Items Added" notification | macOS reports new launchd jobs. Both definitions carry `AssociatedBundleIdentifiers = pier.arcen.tech`, so System Settings attributes them to Arcen Pier (`hosts/macos/src/service.rs`) | Once, after install |

The account prompt was measured on the lab Mac. The Installer raised
`SystemPolicySysAdminFiles` in the same second that `preinstall` logged
"creating service account _arcen". The same `dscl` call, run from a background
launchd job instead, was refused with `eDSPermissionError` and no prompt at
all. The prompt is therefore the only route. Declining it makes the install
fail, with the reason in the install log (`preinstall`), rather than leaving
launchd to fail without explanation.

The prompt does not come from `/Library/PrivilegedHelperTools`. Placing a
helper there triggers no approval of its own.

## Why not `SMAppService`

macOS 13 and later can register launchd jobs from inside an app bundle with
`SMAppService.daemon(plistName:)` and `SMAppService.agent(plistName:)`. That
would change where the definitions live, not the design above. It still needs
two processes and a non-root account. It also does not remove the account
prompt, because it creates no accounts. And it costs the host something that
matters:

- Only the app itself can register the job, so someone must open Arcen Pier
  after installing it. The package alone could not start the host.
- Apple documents registration as "subject to user approval". Until someone
  approves it in Login Items, or an MDM profile pre-approves it, the service
  does not run. A host that nobody is sitting at cannot wait for that.
- Whether an `SMAppService` agent may run at the login window has not been
  verified.

The package therefore installs ordinary launchd definitions, which start at
boot with no one at the Mac.

## Open: the login window agent runs as root

At the login window launchd starts the agent as root. That includes the capture
and encode pipeline and the code that handles Deck input. The service that
faces the network is still `_arcen`, and the agent is reached only through the
verified local socket. Even so, this is the one place where more code holds
privilege than needs it.

The intended fix follows the same principle as the rest of this page: keep
only the virtual HID device in a root process, and run capture and input
handling unprivileged. This has not been built. It must first be measured
whether capture at the login window still works after privileges are dropped.

## Related

- `hosts/macos/PACKAGING.md`: building, notarizing, installing, uninstalling,
  and the full list of files a package leaves.
- `docs/security/trust-boundaries.md`: the other trust boundaries in Arcen.
