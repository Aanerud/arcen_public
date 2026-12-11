# Clipboard redirection privacy and trust boundary

Clipboard v1 is available only after exact subprotocol-version negotiation on
direct macOS Deck connections to the active Windows Pier and to Linux Piers
serving a dedicated-Xorg or headless Wayland (GNOME/Mutter) desktop, or the
authenticated account's own console session (ADR 0025: an X11 or Wayland
session the display manager or Arcen's login session started). On an X11
console the bridge is the same per-attachment child as on dedicated Xorg,
run as the session's user on the display and authority file the session's
own processes name. A console another remote-desktop product owns (ADR 0025
§8) carries no Arcen clipboard: that product bridges its own client's
clipboard on the same desktop. The host policy is authoritative in both directions and is rechecked
before offers, allocation growth, native injection, and host emission.

Clipboard payloads are ephemeral. Arcen retains at most one active transfer and
one replaceable pending item per sender, one reassembly, and one native latest
slot. Owned buffers are scrubbed on replacement, abort, expiry, disconnect, and
teardown. Arcen does not log or persist text, pixels, hashes, origin tokens,
paths, or native handles. Logs contain bounded direction/kind/size/reason
metadata only.

The private origin marker prevents loops; it is not a credential or integrity
control. QUIC/TLS 1.3 and authenticated host-session binding remain the security
boundary. Unnegotiated, disabled, old-peer, Linux no-auth/shared-display, and
Deck-local-off states, and another product's console, start no OS watcher and
send/accept no clipboard payload. The Pier logs `clipboard_not_eligible` with
the reason (`not_authenticated`, `shared_desktop`, `other_product_desktop`,
`privileged_user`, `no_native_bridge`) when an attachment carries none.
A headless Wayland desktop whose agent did not prove the compositor clipboard
at start advertises disabled. Linux helpers receive the negotiated directions
as well as the host policy, so a helper never reads a kind the Deck did not
ask for. A Linux host copy larger than the policy is refused (helper diagnostic
`clipboard_host_item_refused`, reason `too_large`), never truncated, and the
session goes on.

One shared rule decides what crosses (`arcen_media::clipboard::relay`): a
cheap direction/kind/size admission before anything is read or buffered,
then the whole content check (UTF-8 text, or a PNG within 64 MiB decoded and
8192 pixels a side) once per trust boundary, under the protocol's 20 MiB hard
limit whatever the configured maximum says. Truncation is directional: only
text a Deck sends automatically may arrive as a UTF-8 prefix marked
`truncated`; a host copy above the negotiated cap is refused whole and
logged (`clipboard_host_item_refused`, reason `too_large`, whatever the
text's script; the shared item refuses a host copy marked truncated), images are never
truncated, and an oversized incoming transfer is refused rather than
shortened, on every Pier (the Windows Pier sent host text above the cap as a
truncated UTF-8 prefix before this release).

The rule binds senders. A Deck receiving a host copy still accepts text
marked `truncated` as the UTF-8 prefix it is, checked as UTF-8 within the
negotiated cap (`ReceivedHostItem`), because a 0.23.2 Windows Pier sends one.
A Pier never builds a truncated host copy: a received item has no cursor and
cannot be sent, and the contract check forbids `ReceivedHostItem` under
`hosts/`.

Text is UTF-8. Images are PNG on the wire; DIBV5 and TIFF exist only inside the
Windows and macOS adapters. Files, HTML, RTF and delayed rendering
are not implemented.

On a headless Wayland desktop the Pier reaches the clipboard only through the
session agent's `arcen-clipboard.sock`. It proves that socket the way it
proves the input socket: the socket and directory are private to the session
user, and the peer is the agent's uid and pid. The agent drives Mutter's
`RemoteDesktop` clipboard on a session of its own. It subscribes to selection
changes, and reads the selection, only while a Pier is connected. The owner
present when a Deck attaches is not sent.

After a remote injection the endpoint OS clipboard may continue owning the
latest item after the Arcen connection ends. Windows stores the eager native
payload, macOS pasteboard retains its eager item, and the Linux child releases
its X11 selection on disconnect (so its remotely injected item becomes
unavailable). On a Linux Wayland desktop the bridge releases its selection on
disconnect. Mutter's clipboard manager has already copied it, though (text up
to 4 MiB, images up to 200 MiB), and reinstalls that copy. The item therefore
stays on the session's clipboard, as on Windows and macOS. Users must overwrite or clear sensitive clipboard content when
residual endpoint ownership is unacceptable.

This implementation and its dependency/notice changes require explicit
Release/Security, Shared/Architecture, macOS Client, Windows Host, and Linux Host
review. Lab soak and release approval have not been performed.
