// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Whether a host session may carry the clipboard at all.
//!
//! The checks run before negotiation. A host that is not eligible advertises
//! `disabled` and never reads its desktop clipboard, whatever the client asks
//! for. Every Linux desktop provider makes this decision from the same facts,
//! so the rule lives here once and is not written separately per provider.

/// Whose desktop the session's clipboard would be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardDesktop {
    /// A desktop the host created for this session (a dedicated Xorg
    /// display, a headless Wayland compositor).
    Dedicated,
    /// The authenticated account's own console session, which the host
    /// joined (ADR 0025): the same account, already signed in, and nobody
    /// else's clipboard. A desk at the console is the same account.
    JoinedConsole,
    /// The account's console session that another remote-desktop product
    /// owns (ADR 0025 §8). That product carries its own client's clipboard
    /// on the same desktop, so the two would exchange each other's copies.
    OtherProductConsole,
    /// A display the host cannot tie to this session (a shared or static
    /// display someone else may be using).
    Unproven,
}

/// What a host knows about the session it would carry the clipboard for.
///
/// Independent facts, each a separate refusal reason; one enum would hide
/// which one failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardHostFacts {
    /// The client authenticated as the session's user.
    pub authenticated: bool,
    /// Whose desktop it is.
    pub desktop: ClipboardDesktop,
    /// The session's user is not a privileged account.
    pub unprivileged_user: bool,
    /// The provider proved a native clipboard bridge for this session.
    pub native_bridge: bool,
}

/// Why a session carries no clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardIneligible {
    /// No per-user authentication.
    NotAuthenticated,
    /// The desktop is shared or not the session's own.
    SharedDesktop,
    /// The desktop is the account's own console, but another remote-desktop
    /// product owns it.
    OtherProductDesktop,
    /// The session runs as a privileged user.
    PrivilegedUser,
    /// The desktop provider has no proven clipboard bridge.
    NoNativeBridge,
}

impl ClipboardIneligible {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::NotAuthenticated => "not_authenticated",
            Self::SharedDesktop => "shared_desktop",
            Self::OtherProductDesktop => "other_product_desktop",
            Self::PrivilegedUser => "privileged_user",
            Self::NoNativeBridge => "no_native_bridge",
        }
    }
}

/// Decides eligibility, naming the first reason it fails.
///
/// # Errors
///
/// [`ClipboardIneligible`] when the session may not carry the clipboard.
pub const fn clipboard_eligibility(facts: ClipboardHostFacts) -> Result<(), ClipboardIneligible> {
    if !facts.authenticated {
        return Err(ClipboardIneligible::NotAuthenticated);
    }
    match facts.desktop {
        ClipboardDesktop::Dedicated | ClipboardDesktop::JoinedConsole => {}
        ClipboardDesktop::OtherProductConsole => {
            return Err(ClipboardIneligible::OtherProductDesktop);
        }
        ClipboardDesktop::Unproven => return Err(ClipboardIneligible::SharedDesktop),
    }
    if !facts.unprivileged_user {
        return Err(ClipboardIneligible::PrivilegedUser);
    }
    if !facts.native_bridge {
        return Err(ClipboardIneligible::NoNativeBridge);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ELIGIBLE: ClipboardHostFacts = ClipboardHostFacts {
        authenticated: true,
        desktop: ClipboardDesktop::Dedicated,
        unprivileged_user: true,
        native_bridge: true,
    };

    #[test]
    fn every_fact_is_required_and_named() {
        assert_eq!(clipboard_eligibility(ELIGIBLE), Ok(()));
        let cases = [
            (
                ClipboardHostFacts {
                    authenticated: false,
                    ..ELIGIBLE
                },
                "not_authenticated",
            ),
            (
                ClipboardHostFacts {
                    desktop: ClipboardDesktop::Unproven,
                    ..ELIGIBLE
                },
                "shared_desktop",
            ),
            (
                ClipboardHostFacts {
                    desktop: ClipboardDesktop::OtherProductConsole,
                    ..ELIGIBLE
                },
                "other_product_desktop",
            ),
            (
                ClipboardHostFacts {
                    unprivileged_user: false,
                    ..ELIGIBLE
                },
                "privileged_user",
            ),
            (
                ClipboardHostFacts {
                    native_bridge: false,
                    ..ELIGIBLE
                },
                "no_native_bridge",
            ),
        ];
        for (facts, token) in cases {
            assert_eq!(clipboard_eligibility(facts).unwrap_err().token(), token);
        }
    }

    #[test]
    fn the_accounts_own_joined_console_is_its_own_desktop() {
        assert_eq!(
            clipboard_eligibility(ClipboardHostFacts {
                desktop: ClipboardDesktop::JoinedConsole,
                ..ELIGIBLE
            }),
            Ok(())
        );
        assert_eq!(
            clipboard_eligibility(ClipboardHostFacts {
                desktop: ClipboardDesktop::JoinedConsole,
                unprivileged_user: false,
                ..ELIGIBLE
            }),
            Err(ClipboardIneligible::PrivilegedUser)
        );
    }
}
