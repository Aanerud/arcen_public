// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Where a Deck's optional Arcen USB component stands, and what the Deck says
//! about it.
//!
//! USB forwarding needs a privileged component beside the unprivileged Deck:
//! a launchd daemon on macOS (ADR 0011), a `LocalSystem` service with a
//! per-tablet `WinUSB` package on Windows. Settings › USB forwarding shows
//! where it stands with at most one action, and no device is forwarded until
//! the component is [`NativeUsbComponentState::Ready`]. A ticked tablet that
//! cannot be forwarded leaves the pen on Tablet support, and the device's row
//! says so.
//!
//! Both Decks show the same words for the same state, with the platform noun
//! ("this Mac" / "this PC"); only the steps that differ (where an approval
//! happens, which system is required, what blocks it) are selected by
//! [`DeckPlatform`]. A platform adapter only reports facts
//! ([`NativeComponentFacts`]) or maps its own status onto a state; it never
//! writes its own guidance.

use std::fmt::{Display, Formatter};

/// The Deck platform whose wording a state is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckPlatform {
    /// The macOS Deck: a launchd daemon registered with `SMAppService`.
    MacOs,
    /// The Windows Deck: a service its own installer adds as the optional
    /// feature "USB support", and tablet packages.
    Windows,
}

impl DeckPlatform {
    /// The platform noun in shared wording: "this Mac" or "this PC".
    #[must_use]
    pub const fn this_computer(self) -> &'static str {
        match self {
            Self::MacOs => "this Mac",
            Self::Windows => "this PC",
        }
    }
}

/// Longest component reason a Deck shows, in characters.
pub const MAX_COMPONENT_REASON_CHARS: usize = 240;

/// A reason the component itself gave, made safe to show: control characters
/// become spaces, runs of whitespace collapse, and the text is cut after
/// [`MAX_COMPONENT_REASON_CHARS`] characters, marked with an ellipsis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentReason(String);

impl ComponentReason {
    /// Bounds and cleans a reason received from the component.
    #[must_use]
    pub fn new(text: &str) -> Self {
        let mut out = String::new();
        let mut chars = 0;
        let mut pending_space = false;
        for c in text.chars() {
            if c.is_whitespace() || c.is_control() {
                pending_space = !out.is_empty();
                continue;
            }
            let needed = usize::from(pending_space) + 1;
            if chars + needed > MAX_COMPONENT_REASON_CHARS {
                out.push('…');
                break;
            }
            if pending_space {
                out.push(' ');
                chars += 1;
                pending_space = false;
            }
            out.push(c);
            chars += 1;
        }
        if out.is_empty() {
            out.push_str("no reason given");
        }
        Self(out)
    }

    /// The cleaned text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for ComponentReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where the Arcen USB component stands, from the Deck's point of view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeUsbComponentState {
    /// Not installed (or removed).
    NotInstalled,
    /// Installed, but the system waits for the user to approve it (macOS
    /// Login Items).
    AwaitingApproval,
    /// Installed and approved, but not running.
    ServiceStopped,
    /// The component runs, but the tablet's model has not been prepared for
    /// it yet (Windows: no `WinUSB` package for this tablet).
    DeviceNotPrepared,
    /// A system policy keeps the component from running.
    BlockedByPolicy,
    /// This system cannot run the component at all.
    UnsupportedOs,
    /// The component may run on this system, but has not been qualified
    /// there yet, so the Deck offers no forwarding. Nothing reaches this
    /// state while [`NATIVE_USB_QUALIFIED_ON_WINDOWS_10`] holds; it stays for
    /// turning the switch back off.
    NotQualifiedOs,
    /// The component runs and can bridge the tablet.
    Ready,
    /// The component answered and refused, with its own reason.
    Refused(ComponentReason),
    /// The system still runs the component from before the Deck was
    /// updated, and the Deck could not restart it
    /// ([`crate::component_ipc::ComponentVersion`]). It still serves what
    /// it can; a restart of the computer finishes the update.
    Outdated {
        /// The version it reported, if any.
        running: Option<String>,
    },
    /// The system has the component approved and turned on, but does not
    /// start it, even after the Deck registered it again
    /// ([`crate::component_ipc::ComponentVersion::Absent`]). On macOS this
    /// is what a damaged Background Task Management record looks like:
    /// `SMAppService` reports it enabled while launchd refuses the job.
    NotStarting,
    /// A status this build does not recognise.
    Unknown,
}

/// What the component's status control does when clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeComponentAction {
    /// Install the component (one administrator approval).
    Install,
    /// Take the user to where the system approves it.
    Approve,
    /// Start the installed component.
    Start,
    /// Prepare this tablet's model (one administrator approval per model).
    Prepare,
    /// Nothing to change; read the status again.
    Recheck,
}

impl NativeUsbComponentState {
    /// Whether Native tablet may be offered: the option is unavailable
    /// (greyed, with [`Self::guidance`]) in every other state.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// What the status control beside the Native tablet option does.
    #[must_use]
    pub const fn action(&self) -> NativeComponentAction {
        match self {
            Self::NotInstalled => NativeComponentAction::Install,
            Self::AwaitingApproval => NativeComponentAction::Approve,
            Self::ServiceStopped => NativeComponentAction::Start,
            Self::DeviceNotPrepared => NativeComponentAction::Prepare,
            Self::BlockedByPolicy
            | Self::UnsupportedOs
            | Self::NotQualifiedOs
            | Self::Ready
            | Self::Refused(_)
            | Self::Outdated { .. }
            | Self::NotStarting
            | Self::Unknown => NativeComponentAction::Recheck,
        }
    }

    /// Whether the component block offers its action as a button. Ready,
    /// a blocking policy and an unsupported or unqualified system have
    /// nothing to click.
    #[must_use]
    pub const fn offers_action(&self) -> bool {
        !matches!(
            self,
            Self::Ready | Self::BlockedByPolicy | Self::UnsupportedOs | Self::NotQualifiedOs
        )
    }

    /// The control's label: one short verb phrase.
    #[must_use]
    pub const fn action_label(&self, platform: DeckPlatform) -> &'static str {
        match self {
            Self::NotInstalled => match platform {
                DeckPlatform::MacOs => "Install component…",
                DeckPlatform::Windows => "Install USB support…",
            },
            Self::AwaitingApproval => match platform {
                DeckPlatform::MacOs => "Open Login Items…",
                DeckPlatform::Windows => "Check again",
            },
            Self::ServiceStopped => "Start component…",
            Self::DeviceNotPrepared => "Prepare this device…",
            Self::BlockedByPolicy => "Blocked by policy",
            Self::UnsupportedOs => match platform {
                DeckPlatform::MacOs => "Requires macOS 13",
                DeckPlatform::Windows => "Requires Windows 10 22H2 or later, x64",
            },
            Self::NotQualifiedOs => match platform {
                DeckPlatform::MacOs => "Not yet qualified on this macOS",
                DeckPlatform::Windows => "Not yet qualified on Windows 10",
            },
            Self::Ready => "Component ready",
            Self::Refused(_) | Self::Outdated { .. } | Self::NotStarting | Self::Unknown => {
                "Check again"
            }
        }
    }

    /// The sentence shown beside the component, so no Deck invents wording
    /// for a state it did not expect.
    #[must_use]
    pub fn guidance(&self, platform: DeckPlatform) -> String {
        match self {
            Self::NotInstalled => match platform {
                DeckPlatform::MacOs => "Forwarding needs the Arcen USB component. Installing it \
                                        asks for an administrator once."
                    .to_owned(),
                DeckPlatform::Windows => "Forwarding needs Arcen Deck's USB support. Installing \
                                          it asks for an administrator once."
                    .to_owned(),
            },
            Self::AwaitingApproval => match platform {
                DeckPlatform::MacOs => {
                    "Turn on Arcen in System Settings › General › Login Items.".to_owned()
                }
                DeckPlatform::Windows => "Approve the Arcen USB component in Windows.".to_owned(),
            },
            Self::ServiceStopped => "The component is installed but not running.".to_owned(),
            // The component runs; preparing is a step on the device's own row.
            Self::DeviceNotPrepared => "Needs preparing once, with an administrator.".to_owned(),
            Self::BlockedByPolicy => format!(
                "{} blocks the Arcen USB component. Ask your administrator.",
                match platform {
                    DeckPlatform::MacOs => "macOS policy",
                    DeckPlatform::Windows => "Windows policy (Smart App Control or App Control)",
                }
            ),
            Self::UnsupportedOs => format!(
                "USB forwarding needs {}.",
                match platform {
                    DeckPlatform::MacOs => "macOS 13 or later",
                    DeckPlatform::Windows => "Windows 10 version 22H2 or later on an x64 PC",
                }
            ),
            Self::NotQualifiedOs => match platform {
                DeckPlatform::MacOs => "USB forwarding and Native tablet are not yet qualified on \
                                        this version of macOS, so this Mac does not offer them. \
                                        Tablet support still works."
                    .to_owned(),
                DeckPlatform::Windows => "USB forwarding and Native tablet are not yet qualified \
                                          on Windows 10, so this PC does not offer them. They \
                                          need Windows 11 on an x64 PC for now; Tablet support \
                                          still works."
                    .to_owned(),
            },
            Self::Ready => "Installed and running.".to_owned(),
            Self::Refused(reason) => format!("The Arcen USB component refused: {reason}"),
            Self::Outdated { running } => format!(
                "The Arcen USB component still runs {} from before the update; restart the \
                 computer once to finish updating it.",
                running
                    .as_deref()
                    .map_or_else(|| "an older version".to_owned(), |v| format!("version {v}")),
            ),
            Self::NotStarting => match platform {
                DeckPlatform::MacOs => "macOS has Arcen turned on in Login Items but does not \
                                        start the Arcen USB component. Restart the Mac. If this \
                                        line is still here afterwards, macOS's record of \
                                        background items is damaged: an administrator can run \
                                        `sudo sfltool resetbtm` in Terminal and restart again \
                                        (this resets the Login Items approvals of every app), \
                                        then turn Arcen on under System Settings › General › \
                                        Login Items."
                    .to_owned(),
                DeckPlatform::Windows => "Windows has Arcen Deck's USB support installed but \
                                          does not start it. Restart the PC; if this line is \
                                          still here afterwards, repair Arcen Deck from \
                                          Settings › Apps › Installed apps."
                    .to_owned(),
            },
            Self::Unknown => {
                "The Arcen USB component is in a state this Deck doesn't know.".to_owned()
            }
        }
    }

    /// Whether the component runs, so a device may be forwarded through it
    /// (a device that still needs preparing says so on its own row).
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(
            self,
            Self::Ready | Self::DeviceNotPrepared | Self::Outdated { .. }
        )
    }
}

impl NativeComponentAction {
    /// The line shown while the action runs (it may wait for a system
    /// prompt).
    #[must_use]
    pub const fn busy_line(self, platform: DeckPlatform) -> &'static str {
        match (self, platform) {
            (Self::Install, DeckPlatform::MacOs) => {
                "Enter an administrator's name and password when macOS asks."
            }
            (Self::Install, DeckPlatform::Windows) => {
                "Windows asks for an administrator once, then adds USB support to Arcen Deck."
            }
            (Self::Prepare, _) => "Windows asks for an administrator once.",
            (Self::Approve | Self::Start | Self::Recheck, _) => "Checking the component…",
        }
    }

    /// The busy button's label.
    #[must_use]
    pub const fn busy_label(self) -> &'static str {
        match self {
            Self::Install => "Installing…",
            Self::Prepare => "Preparing…",
            Self::Start => "Starting…",
            Self::Approve | Self::Recheck => "Checking…",
        }
    }

    /// A failed action's line, with the component's reason.
    #[must_use]
    pub fn failure_line(self, reason: &str) -> String {
        let reason = ComponentReason::new(reason);
        match self {
            Self::Install => format!("The component didn't install: {reason}"),
            Self::Prepare => format!("The device wasn't prepared: {reason}"),
            Self::Start => format!("The component didn't start: {reason}"),
            Self::Approve | Self::Recheck => reason.as_str().to_owned(),
        }
    }
}

/// What a platform adapter observed, in the order a Deck learns it.
///
/// The adapter fills in only what it can observe; [`Self::resolve`] decides
/// the state, so both Decks rank the same problems the same way.
// Independent observations, each of which an adapter may or may not make.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeComponentFacts {
    /// The system cannot run the component (wrong OS version or CPU).
    pub unsupported_os: bool,
    /// The component may run on this system but has not been qualified
    /// there yet.
    pub os_not_qualified: bool,
    /// A system policy blocks the component.
    pub blocked_by_policy: bool,
    /// The component is installed.
    pub installed: bool,
    /// The system still waits for the user to approve it.
    pub awaiting_approval: bool,
    /// The component answers its local endpoint.
    pub running: bool,
    /// The component's own answer when it refused, already received.
    pub refusal: Option<ComponentReason>,
    /// Whether the tablet in question is prepared; `None` when no tablet is
    /// being asked about, or the platform needs no preparation.
    pub device_prepared: Option<bool>,
}

impl NativeComponentFacts {
    /// The one state these facts mean. The first unmet prerequisite wins:
    /// the system, its policy, installation, approval, the running
    /// component, its own refusal, then the tablet.
    #[must_use]
    pub fn resolve(&self) -> NativeUsbComponentState {
        if self.unsupported_os {
            NativeUsbComponentState::UnsupportedOs
        } else if self.os_not_qualified {
            NativeUsbComponentState::NotQualifiedOs
        } else if self.blocked_by_policy {
            NativeUsbComponentState::BlockedByPolicy
        } else if !self.installed {
            NativeUsbComponentState::NotInstalled
        } else if self.awaiting_approval {
            NativeUsbComponentState::AwaitingApproval
        } else if !self.running {
            NativeUsbComponentState::ServiceStopped
        } else if let Some(reason) = &self.refusal {
            NativeUsbComponentState::Refused(reason.clone())
        } else if self.device_prepared == Some(false) {
            NativeUsbComponentState::DeviceNotPrepared
        } else {
            NativeUsbComponentState::Ready
        }
    }
}

/// The first Windows build the Windows Deck supports: Windows 10 version
/// 22H2. Its installer refuses older builds
/// (`packaging/windows-deck/wix/ArcenDeck.wxs`).
pub const WINDOWS_DECK_MIN_BUILD: u32 = 19_045;

/// The first Windows 11 build.
pub const WINDOWS_11_FIRST_BUILD: u32 = 22_000;

/// Whether the Windows Deck offers its USB component on Windows 10 22H2 as
/// on Windows 11 (ADR 0024, amendment 2026-12-05, on the API audit that
/// found nothing newer than Windows 10 1809; the first field qualification
/// on a Windows 10 PC is pending, issue #607). On, Windows 10
/// gets USB support from the installer, the Deck offers USB forwarding and
/// Native tablet and advertises them in its hello, and the component
/// prepares and claims devices there. Off, all of that is withheld and the
/// Deck shows [`NativeUsbComponentState::NotQualifiedOs`]; turning it off
/// again also needs the installer's `UsbComponent` level conditions and the
/// Windows wording of [`NativeUsbComponentState::UnsupportedOs`] back, which
/// tests keep in step.
pub const NATIVE_USB_QUALIFIED_ON_WINDOWS_10: bool = true;

/// Whether a Windows system may use the Deck's USB component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeUsbSystem {
    /// It may: Windows 10 22H2 or Windows 11, on x64.
    Supported,
    /// It cannot: not x64, or a build the Deck does not support, or one it
    /// could not read.
    Unsupported,
    /// It may run there, but has not been qualified there yet: Windows 10
    /// while [`NATIVE_USB_QUALIFIED_ON_WINDOWS_10`] is off.
    NotQualified,
}

impl NativeUsbSystem {
    /// Whether the component may be used at all.
    #[must_use]
    pub const fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }

    /// Why nothing may be forwarded on this system, in the Deck's words;
    /// `None` where it may.
    #[must_use]
    pub fn refusal(self) -> Option<String> {
        match self {
            Self::Supported => None,
            Self::Unsupported => {
                Some(NativeUsbComponentState::UnsupportedOs.guidance(DeckPlatform::Windows))
            }
            Self::NotQualified => {
                Some(NativeUsbComponentState::NotQualifiedOs.guidance(DeckPlatform::Windows))
            }
        }
    }
}

/// Whether the Windows Deck's USB component may be used on this system:
/// `build` is `CurrentBuildNumber` (`None` when it could not be read), `x64`
/// whether the system is x64. The Deck, the component service and the
/// prepare tool all ask this.
#[must_use]
pub const fn windows_native_usb(build: Option<u32>, x64: bool) -> NativeUsbSystem {
    match build {
        Some(build) if x64 && build >= WINDOWS_DECK_MIN_BUILD => {
            if build < WINDOWS_11_FIRST_BUILD && !NATIVE_USB_QUALIFIED_ON_WINDOWS_10 {
                NativeUsbSystem::NotQualified
            } else {
                NativeUsbSystem::Supported
            }
        }
        _ => NativeUsbSystem::Unsupported,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLATFORMS: [DeckPlatform; 2] = [DeckPlatform::MacOs, DeckPlatform::Windows];

    fn every_state() -> Vec<NativeUsbComponentState> {
        vec![
            NativeUsbComponentState::NotInstalled,
            NativeUsbComponentState::AwaitingApproval,
            NativeUsbComponentState::ServiceStopped,
            NativeUsbComponentState::DeviceNotPrepared,
            NativeUsbComponentState::BlockedByPolicy,
            NativeUsbComponentState::UnsupportedOs,
            NativeUsbComponentState::NotQualifiedOs,
            NativeUsbComponentState::Ready,
            NativeUsbComponentState::Refused(ComponentReason::new("tablet busy")),
            NativeUsbComponentState::Outdated {
                running: Some("0.22.2".to_owned()),
            },
            NativeUsbComponentState::NotStarting,
            NativeUsbComponentState::Unknown,
        ]
    }

    #[test]
    fn only_ready_offers_native_tablet() {
        for state in every_state() {
            assert_eq!(
                state.is_ready(),
                state == NativeUsbComponentState::Ready,
                "{state:?}"
            );
        }
    }

    #[test]
    fn every_state_explains_itself_and_labels_its_control_on_both_decks() {
        for platform in PLATFORMS {
            for state in every_state() {
                assert!(!state.guidance(platform).is_empty(), "{state:?}");
                assert!(!state.action_label(platform).is_empty(), "{state:?}");
            }
        }
    }

    #[test]
    fn the_decks_differ_only_where_their_systems_do() {
        let differ: Vec<_> = every_state()
            .into_iter()
            .filter(|state| {
                state.guidance(DeckPlatform::MacOs) != state.guidance(DeckPlatform::Windows)
                    || state.action_label(DeckPlatform::MacOs)
                        != state.action_label(DeckPlatform::Windows)
            })
            .collect();
        assert_eq!(
            differ,
            [
                // macOS registers the helper the app carries; Windows adds
                // the Deck installer's USB support feature.
                NativeUsbComponentState::NotInstalled,
                NativeUsbComponentState::AwaitingApproval,
                NativeUsbComponentState::BlockedByPolicy,
                NativeUsbComponentState::UnsupportedOs,
                NativeUsbComponentState::NotQualifiedOs,
                // A launchd daemon's record and a Windows service's
                // installation are repaired differently.
                NativeUsbComponentState::NotStarting,
            ]
        );
    }

    #[test]
    fn only_states_with_something_to_do_offer_a_button() {
        use NativeUsbComponentState as S;
        let without: Vec<_> = every_state()
            .into_iter()
            .filter(|state| !state.offers_action())
            .collect();
        assert_eq!(
            without,
            [
                S::BlockedByPolicy,
                S::UnsupportedOs,
                S::NotQualifiedOs,
                S::Ready
            ]
        );
        assert!(S::DeviceNotPrepared.is_running() && S::Ready.is_running());
        // An outdated component still serves what it can.
        assert!(S::Outdated { running: None }.is_running());
        assert!(
            S::Outdated { running: None }
                .guidance(DeckPlatform::MacOs)
                .contains("an older version")
        );
        assert!(!S::ServiceStopped.is_running());
        assert_eq!(
            NativeComponentAction::Install.failure_line("the administrator declined"),
            "The component didn't install: the administrator declined"
        );
        for platform in PLATFORMS {
            for action in [
                NativeComponentAction::Install,
                NativeComponentAction::Approve,
                NativeComponentAction::Start,
                NativeComponentAction::Prepare,
                NativeComponentAction::Recheck,
            ] {
                assert!(action.busy_label().ends_with('…'));
                assert!(!action.busy_line(platform).is_empty());
            }
        }
    }

    #[test]
    fn each_fixable_state_offers_its_own_fix() {
        use NativeComponentAction as A;
        use NativeUsbComponentState as S;
        assert_eq!(S::NotInstalled.action(), A::Install);
        assert_eq!(S::AwaitingApproval.action(), A::Approve);
        assert_eq!(S::ServiceStopped.action(), A::Start);
        assert_eq!(S::DeviceNotPrepared.action(), A::Prepare);
        for state in [
            S::BlockedByPolicy,
            S::UnsupportedOs,
            S::NotQualifiedOs,
            S::Ready,
            S::Refused(ComponentReason::new("x")),
            S::Unknown,
        ] {
            assert_eq!(state.action(), A::Recheck, "{state:?} cannot be fixed here");
        }
    }

    #[test]
    fn approval_on_a_mac_points_at_login_items() {
        assert!(
            NativeUsbComponentState::AwaitingApproval
                .guidance(DeckPlatform::MacOs)
                .contains("Login Items")
        );
    }

    #[test]
    fn a_refusal_is_shown_bounded_and_on_one_line() {
        let raw = format!("line one\r\nline\ttwo\u{7}{}", "x".repeat(1000));
        let reason = ComponentReason::new(&raw);
        assert!(reason.as_str().starts_with("line one line two x"));
        assert!(reason.as_str().chars().count() <= MAX_COMPONENT_REASON_CHARS + 1);
        assert!(reason.as_str().ends_with('…'));
        assert!(!reason.as_str().chars().any(char::is_control));
        let shown =
            NativeUsbComponentState::Refused(reason.clone()).guidance(DeckPlatform::Windows);
        assert!(shown.ends_with(reason.as_str()));
        assert_eq!(ComponentReason::new(" \n\t").as_str(), "no reason given");
        assert_eq!(ComponentReason::new("  ok  ").as_str(), "ok");
    }

    #[test]
    fn facts_resolve_to_the_first_unmet_prerequisite() {
        use NativeUsbComponentState as S;
        let ready = NativeComponentFacts {
            installed: true,
            running: true,
            device_prepared: Some(true),
            ..NativeComponentFacts::default()
        };
        assert_eq!(ready.resolve(), S::Ready);
        assert_eq!(
            NativeComponentFacts {
                device_prepared: None,
                ..ready.clone()
            }
            .resolve(),
            S::Ready
        );
        assert_eq!(
            NativeComponentFacts {
                device_prepared: Some(false),
                ..ready.clone()
            }
            .resolve(),
            S::DeviceNotPrepared
        );
        let refused = NativeComponentFacts {
            refusal: Some(ComponentReason::new("tablet in use")),
            device_prepared: Some(false),
            ..ready.clone()
        };
        assert_eq!(
            refused.resolve(),
            S::Refused(ComponentReason::new("tablet in use"))
        );
        let stopped = NativeComponentFacts {
            running: false,
            ..refused
        };
        assert_eq!(stopped.resolve(), S::ServiceStopped);
        let pending = NativeComponentFacts {
            awaiting_approval: true,
            ..stopped
        };
        assert_eq!(pending.resolve(), S::AwaitingApproval);
        let missing = NativeComponentFacts {
            installed: false,
            ..pending
        };
        assert_eq!(missing.resolve(), S::NotInstalled);
        let blocked = NativeComponentFacts {
            blocked_by_policy: true,
            ..missing
        };
        assert_eq!(blocked.resolve(), S::BlockedByPolicy);
        let not_qualified = NativeComponentFacts {
            os_not_qualified: true,
            ..blocked
        };
        assert_eq!(not_qualified.resolve(), S::NotQualifiedOs);
        let unsupported = NativeComponentFacts {
            unsupported_os: true,
            ..not_qualified
        };
        assert_eq!(unsupported.resolve(), S::UnsupportedOs);
    }

    #[test]
    fn usb_forwarding_is_offered_on_windows_10_22h2_and_windows_11() {
        use NativeUsbSystem as S;
        assert_eq!(windows_native_usb(Some(26_200), true), S::Supported);
        assert_eq!(
            windows_native_usb(Some(WINDOWS_11_FIRST_BUILD), true),
            S::Supported
        );
        assert_eq!(
            windows_native_usb(Some(WINDOWS_DECK_MIN_BUILD), true),
            S::Supported,
            "Windows 10 22H2"
        );
        assert_eq!(
            windows_native_usb(Some(19_044), true),
            S::Unsupported,
            "below the Deck's minimum"
        );
        assert_eq!(
            windows_native_usb(Some(26_200), false),
            S::Unsupported,
            "ARM64"
        );
        assert_eq!(
            windows_native_usb(None, true),
            S::Unsupported,
            "unknown build"
        );
        assert_eq!(S::Supported.refusal(), None);
        assert_eq!(
            S::NotQualified.refusal(),
            Some(NativeUsbComponentState::NotQualifiedOs.guidance(DeckPlatform::Windows))
        );
        assert!(S::Unsupported.refusal().is_some());
    }

    #[test]
    fn the_installer_withholds_usb_support_exactly_where_it_is_not_qualified() {
        let wxs = include_str!("../../../packaging/windows-deck/wix/ArcenDeck.wxs");
        let gate = format!(
            "<Level Value=\"0\" Condition=\"ARCENWINDOWSBUILD &lt; {WINDOWS_11_FIRST_BUILD}\" />"
        );
        assert_eq!(
            wxs.contains(&gate),
            !NATIVE_USB_QUALIFIED_ON_WINDOWS_10,
            "{gate}"
        );
        // Qualified: no feature level of the package reads the build.
        let feature_levels_read_the_build = wxs
            .lines()
            .any(|line| line.contains("<Level ") && line.contains("ARCENWINDOWSBUILD"));
        assert_eq!(
            feature_levels_read_the_build,
            !NATIVE_USB_QUALIFIED_ON_WINDOWS_10
        );
    }

    #[test]
    fn the_unsupported_wording_names_the_system_usb_forwarding_needs() {
        let state = NativeUsbComponentState::UnsupportedOs;
        let words = format!(
            "{} {}",
            state.action_label(DeckPlatform::Windows),
            state.guidance(DeckPlatform::Windows)
        );
        // Lifting the switch makes Windows 10 22H2 enough: say so then.
        assert_eq!(
            words.contains("Windows 11"),
            !NATIVE_USB_QUALIFIED_ON_WINDOWS_10,
            "{words}"
        );
        assert_eq!(
            words.contains("Windows 10 22H2") && words.contains("Windows 10 version 22H2"),
            NATIVE_USB_QUALIFIED_ON_WINDOWS_10,
            "{words}"
        );
    }

    #[test]
    fn an_unqualified_system_is_greyed_with_its_reason_and_nothing_to_click() {
        let state = NativeUsbComponentState::NotQualifiedOs;
        assert!(!state.is_ready() && !state.is_running() && !state.offers_action());
        assert_eq!(state.action(), NativeComponentAction::Recheck);
        assert_eq!(
            state.guidance(DeckPlatform::Windows),
            "USB forwarding and Native tablet are not yet qualified on Windows 10, so this PC \
             does not offer them. They need Windows 11 on an x64 PC for now; Tablet support \
             still works."
        );
    }
}
