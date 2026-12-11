// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The clipboard seam.
//!
//! The shared clipboard controller
//! (`runtime::clipboard_controller`: policy, size limits, PNG
//! validation, echo suppression, sequence numbers) talks to the operating
//! system's clipboard only through [`PlatformClipboard`]. macOS:
//! `NSPasteboard` (change count, TIFF → PNG);
//! Windows: a message-only window with `AddClipboardFormatListener`,
//! `GetClipboardSequenceNumber`, `CF_UNICODETEXT` and a registered `PNG`
//! format (DIB → PNG only when no PNG is offered).

use arcen_protocol::messages::ClipboardContentKind;
use zeroize::Zeroizing;

/// The operating system's clipboard, as the shared controller sees it.
///
/// Not `Send`: macOS requires the main thread, Windows the thread that owns
/// the clipboard window. Every read returns owned bytes; the controller
/// validates them against the session's clipboard policy before anything
/// leaves the Deck.
pub trait PlatformClipboard {
    /// A value that changes whenever any application writes the clipboard
    /// (`changeCount`, `GetClipboardSequenceNumber`). The controller reads
    /// the contents only when it changed, and reads it again after reading
    /// a change: another application can write between the separate reads
    /// of one change (`NSPasteboard` reads take no lock; Windows opens the
    /// clipboard separately for the marker, the text and the image), and a
    /// read the token moved under is dropped so one item never mixes two
    /// copies. So it is a plain read, safe to call any number of times, and
    /// Arcen's own writes move it like any other copy: the origin marker,
    /// not the token, says a change was Arcen's.
    fn change_token(&mut self) -> u64;

    /// Arcen's own origin marker, if the current contents carry one (the
    /// controller wrote them; `arcen_media::clipboard::ECHO_MARKER_BYTES`
    /// long). Lets the controller suppress echoes back to the Pier.
    fn read_origin_marker(&mut self) -> Option<Vec<u8>>;

    /// Plain text, wiped on drop (it may be a password).
    fn read_text(&mut self) -> Option<Zeroizing<String>>;

    /// An image as PNG bytes no longer than `max_encoded_bytes`. The
    /// platform converts its native image format (TIFF, DIB) when no PNG is
    /// offered, and refuses rather than truncates anything larger.
    fn read_png(&mut self, max_encoded_bytes: usize) -> Option<Vec<u8>>;

    /// Another image of the current contents, as PNG bytes no longer than
    /// `max_encoded_bytes`, for when the one [`Self::read_png`] returned
    /// fails the controller's off-thread validation (macOS: the TIFF behind
    /// a PNG whose header looked right and whose body was corrupt). `None`
    /// when the platform has no other representation, which is the default.
    fn read_png_alternative(&mut self, max_encoded_bytes: usize) -> Option<Vec<u8>> {
        let _ = max_encoded_bytes;
        None
    }

    /// Whether a read since the last call could not look at the clipboard
    /// at all (Windows: another process held it open), as opposed to
    /// finding nothing there. The controller then looks at the same change
    /// again at its next poll instead of treating it as empty. Clears the
    /// flag. `NSPasteboard` reads cannot be blocked.
    fn take_read_blocked(&mut self) -> bool {
        false
    }

    /// Replaces the contents with `bytes` of `kind`, tagged with
    /// `origin_marker` so the next poll recognises them as Arcen's (the
    /// write moves [`Self::change_token`]; the marker is what keeps it from
    /// being sent back). Returns whether the write took: whether the marker
    /// and the primary payload (the text, or the PNG) are on the clipboard.
    /// An auxiliary format the platform adds (Windows: `CF_DIBV5`) that
    /// failed is reported by the platform and does not make the write fail:
    /// the controller would stop suppressing a host item that is on the
    /// clipboard, marked, and send it back as a local copy.
    fn write(&mut self, origin_marker: &[u8], kind: ClipboardContentKind, bytes: &[u8]) -> bool;

    /// Whether this clipboard writes an image as a bitmap it would
    /// otherwise make from the PNG on its own thread (Windows: `CF_DIBV5`).
    /// The session's image checker then makes it, from the one decode that
    /// proves the PNG, and [`Self::write_prepared`] receives it.
    fn wants_image_bitmap(&self) -> bool {
        false
    }

    /// [`Self::write`], with the image's `CF_DIBV5` already made when
    /// [`Self::wants_image_bitmap`] asked for it (`None` for text, or an
    /// image checked before the clipboard opened).
    fn write_prepared(
        &mut self,
        origin_marker: &[u8],
        kind: ClipboardContentKind,
        bytes: &[u8],
        bitmap: Option<&[u8]>,
    ) -> bool {
        let _ = bitmap;
        self.write(origin_marker, kind, bytes)
    }
}

/// What the in-session notice says when the host blocks the clipboard.
pub const HOST_TURNED_CLIPBOARD_OFF: &str = "Clipboard is turned off by this host.";

/// The host's clipboard policy as its hello advertised it
/// (`ServerHelloMsg::clipboard`). Every Pier advertises its policy, with
/// the direction `disabled` when its operator or its session forbids the
/// clipboard; a Pier that predates the clipboard advertises nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostClipboard {
    /// No policy: an older Pier, or no session yet. Nothing is said.
    NotAdvertised,
    /// The Pier turned the clipboard off.
    TurnedOff,
    /// The Pier allows it, within this policy.
    Allowed(arcen_protocol::messages::ClipboardPolicyMsg),
}

impl HostClipboard {
    /// The host's side, from its hello.
    #[must_use]
    pub fn from_hello(policy: Option<arcen_protocol::messages::ClipboardPolicyMsg>) -> Self {
        match policy {
            None => Self::NotAdvertised,
            Some(policy)
                if policy.direction
                    == arcen_protocol::messages::ClipboardDirectionMsg::Disabled =>
            {
                Self::TurnedOff
            }
            Some(policy) => Self::Allowed(policy),
        }
    }

    /// What the session says about the clipboard: only that the host turned
    /// it off, and only when the user shares it (with sharing off in
    /// Settings, the user's own choice already explains it). Never a
    /// setting the user can change: the host has the last word.
    #[must_use]
    pub const fn session_notice(self, user_shares_clipboard: bool) -> Option<&'static str> {
        match self {
            Self::TurnedOff if user_shares_clipboard => Some(HOST_TURNED_CLIPBOARD_OFF),
            Self::TurnedOff | Self::NotAdvertised | Self::Allowed(_) => None,
        }
    }

    /// The notice for a session that connected with `overrides` over the
    /// app-wide consent `app_shares`: the same effective value the session
    /// itself connects with, so a connection that turned the clipboard off
    /// itself is never told the host did.
    #[must_use]
    pub const fn connection_notice(
        self,
        overrides: &crate::overrides::ConnectionOverrides,
        app_shares: bool,
    ) -> Option<&'static str> {
        self.session_notice(overrides.effective_clipboard_enabled(app_shares).value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_protocol::messages::{
        ClipboardContentMsg, ClipboardDirectionMsg, ClipboardPolicyMsg,
    };

    fn policy(direction: ClipboardDirectionMsg) -> ClipboardPolicyMsg {
        ClipboardPolicyMsg {
            protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
            direction,
            content: ClipboardContentMsg::All,
            max_bytes: 1 << 20,
        }
    }

    #[test]
    fn the_session_says_the_host_turned_the_clipboard_off_only_when_it_did() {
        let off = HostClipboard::from_hello(Some(policy(ClipboardDirectionMsg::Disabled)));
        assert_eq!(off, HostClipboard::TurnedOff);
        assert_eq!(off.session_notice(true), Some(HOST_TURNED_CLIPBOARD_OFF));
        // The user's own choice explains itself.
        assert_eq!(off.session_notice(false), None);
        // An older Pier says nothing, so neither does the Deck.
        assert_eq!(HostClipboard::from_hello(None).session_notice(true), None);
        for direction in [
            ClipboardDirectionMsg::Both,
            ClipboardDirectionMsg::ClientToHost,
            ClipboardDirectionMsg::HostToClient,
        ] {
            let allowed = HostClipboard::from_hello(Some(policy(direction)));
            assert!(matches!(allowed, HostClipboard::Allowed(_)));
            assert_eq!(allowed.session_notice(true), None);
        }
    }

    #[test]
    fn a_connection_that_turned_the_clipboard_off_is_not_told_the_host_did() {
        use crate::overrides::{ConnectionOverrides, Override};
        let off = HostClipboard::from_hello(Some(policy(ClipboardDirectionMsg::Disabled)));
        let follows = ConnectionOverrides::default();
        let own_off = ConnectionOverrides {
            clipboard_enabled: Override::Own(false),
            ..ConnectionOverrides::default()
        };
        let own_on = ConnectionOverrides {
            clipboard_enabled: Override::Own(true),
            ..ConnectionOverrides::default()
        };
        assert_eq!(
            off.connection_notice(&follows, true),
            Some(HOST_TURNED_CLIPBOARD_OFF)
        );
        assert_eq!(off.connection_notice(&own_off, true), None);
        assert_eq!(
            off.connection_notice(&own_on, true),
            Some(HOST_TURNED_CLIPBOARD_OFF)
        );
        // A connection cannot share what Settings does not.
        assert_eq!(off.connection_notice(&own_on, false), None);
    }
}
