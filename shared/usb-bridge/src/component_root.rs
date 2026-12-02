// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows Arcen USB component's folder (`%ProgramData%\Arcen\USB`), as
//! decisions: when the `LocalSystem` service may use it, how it says it
//! will not, and what the elevated installer may repair.
//!
//! `%ProgramData%` lets any user create a folder, and a folder made in it
//! inherits a grant that lets every user add files and folders. So `Arcen`
//! may exist before the component: made by a program running without
//! administrator rights (owned by that user, who may then change it at
//! will), or by an installer that let it inherit `%ProgramData%`'s
//! permissions (the 0.22.0 and 0.22.1 component MSIs did, which failed
//! their own install). The service never adopts such a tree. Instead it
//! keeps running in a *refused* state that serves nothing, and records the
//! reason ([`RootRefusal::code`]) as the volatile value [`REFUSAL_VALUE`]
//! under [`REFUSAL_KEY`], inside the service's own registry key, which only
//! SYSTEM and administrators may write and any user may read; the Deck
//! turns it into words ([`RootRefusal::reason`]). (The service control
//! manager keeps no exit code for a running service, so the status cannot
//! carry it.)
//!
//! The installer, elevated and running as SYSTEM, is the only party that
//! repairs the tree ([`repair_plan`]), and it works only through handles it
//! holds. It never adopts an object someone else made: a handle opened on it
//! earlier keeps the rights it was opened with (`WRITE_DAC` included), so a
//! new owner and DACL would not stop its maker. An untrusted `Arcen` (a
//! plain folder, never a link) is moved aside, as it is, with everything
//! inside, into a new protected `%ProgramData%\Arcen-quarantine-…` folder
//! (handles opened on it follow it there), and a new `Arcen` is created in
//! its place; a component folder someone else made inside a trusted `Arcen`
//! goes to a quarantine subfolder the same way. No permission is set on, and
//! no walk enters, anything the installer did not make, so nothing below the
//! old `Arcen`, or elsewhere through a link or a hard link, is touched. It
//! refuses an `Arcen` that is a link or not a folder, and the `Arcen` of an
//! installed Arcen Pier, whose installer protects it.
//!
//! The Windows adapters gather the facts and carry out the steps; nothing
//! here touches a file.

use crate::native_component::ComponentReason;

/// The registry key (under `HKEY_LOCAL_MACHINE`) where the refused service
/// records why: a volatile subkey of the service's own key, so it is gone
/// after a restart of Windows and with the service.
pub const REFUSAL_KEY: &str = r"SYSTEM\CurrentControlSet\Services\ArcenUsbComponent\State";

/// The `REG_DWORD` value under [`REFUSAL_KEY`]: a [`RootRefusal::code`]
/// while the service runs refused; absent otherwise.
pub const REFUSAL_VALUE: &str = "Refusal";

/// The event-log source the component writes under (Application log).
pub const EVENT_SOURCE: &str = "ArcenUsbComponent";

/// How often the refused service looks at its folder again, so a repair by
/// the installer takes effect without a restart.
pub const REFUSED_RECHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// The component's three folders, outermost first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootFolder {
    /// `%ProgramData%\Arcen`, which a Windows Pier on the same PC shares.
    Arcen,
    /// `%ProgramData%\Arcen\USB`: the journal, the log, the allowed Decks.
    Usb,
    /// `%ProgramData%\Arcen\USB\packages`: the prepared device packages.
    Packages,
}

impl RootFolder {
    /// Outermost first, the order every check and step follows.
    pub const ALL: [Self; 3] = [Self::Arcen, Self::Usb, Self::Packages];

    /// The folder relative to `%ProgramData%`.
    #[must_use]
    pub const fn relative(self) -> &'static str {
        match self {
            Self::Arcen => r"Arcen",
            Self::Usb => r"Arcen\USB",
            Self::Packages => r"Arcen\USB\packages",
        }
    }
}

/// What the adapter saw of one folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderFacts {
    /// It does not exist.
    Missing,
    /// It is a reparse point: a junction, symbolic link or mount point.
    ReparsePoint,
    /// It is a file, not a folder.
    NotAFolder,
    /// Its owner or DACL could not be read.
    Unreadable,
    /// Owned by SYSTEM, Administrators or `TrustedInstaller`, and nobody
    /// else may write to it, delete it or change its permissions.
    Trusted,
    /// Anything else: another owner, or a grant that lets someone else
    /// change it.
    Untrusted,
}

/// Why the service runs without serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootRefusal {
    /// A folder is owned by, or changeable by, an account that is not
    /// SYSTEM or an administrator. The installer repairs it.
    Untrusted,
    /// A folder is a link (a junction, symbolic link or mount point) or not
    /// a folder. The installer does not repair it.
    Linked,
    /// A folder could not be read or created.
    Failed,
}

/// The first refusal code; the codes are stable across releases.
const CODE_BASE: u32 = 0x4152_0100;

impl RootRefusal {
    /// The code the service records while refused.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::Untrusted => CODE_BASE + 1,
            Self::Linked => CODE_BASE + 2,
            Self::Failed => CODE_BASE + 3,
        }
    }

    /// The refusal a recorded code names, if any.
    #[must_use]
    pub const fn from_code(code: u32) -> Option<Self> {
        match code.wrapping_sub(CODE_BASE) {
            1 => Some(Self::Untrusted),
            2 => Some(Self::Linked),
            3 => Some(Self::Failed),
            _ => None,
        }
    }

    /// What the refusal means for the user, with the fix.
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::Untrusted => {
                "its folder ProgramData\\Arcen can be changed by accounts that are not \
                 administrators, so the component does not use it. Run the Arcen Deck installer \
                 again: it repairs the folder."
            }
            Self::Linked => {
                "its folder ProgramData\\Arcen is a link (a junction, symbolic link or mount \
                 point) or not a folder, so the component does not use it. An administrator must \
                 remove it, then run the Arcen Deck installer again."
            }
            Self::Failed => {
                "it could not check or create its folder ProgramData\\Arcen. The Windows event \
                 log (Application, source ArcenUsbComponent) says why."
            }
        }
    }

    /// [`Self::words`] as the reason a Deck shows.
    #[must_use]
    pub fn reason(self) -> ComponentReason {
        ComponentReason::new(self.words())
    }

    /// The reason for a running service that recorded `code`: the known
    /// words, or the code itself.
    #[must_use]
    pub fn reason_for_code(code: u32) -> ComponentReason {
        Self::from_code(code).map_or_else(
            || {
                ComponentReason::new(&format!(
                    "it reported problem {code:#x}. The Windows event log (Application, source \
                     {EVENT_SOURCE}) says why."
                ))
            },
            Self::reason,
        )
    }
}

/// Whether the service may use its folders: every existing one trusted and
/// none a link. A missing folder is fine: the service creates it, protected
/// from the start.
///
/// # Errors
///
/// The first refusal, outermost folder first.
pub fn service_verdict(facts: &[FolderFacts; 3]) -> Result<(), RootRefusal> {
    for fact in facts {
        match fact {
            FolderFacts::Missing | FolderFacts::Trusted => {}
            FolderFacts::ReparsePoint | FolderFacts::NotAFolder => {
                return Err(RootRefusal::Linked);
            }
            FolderFacts::Unreadable => return Err(RootRefusal::Failed),
            FolderFacts::Untrusted => return Err(RootRefusal::Untrusted),
        }
    }
    Ok(())
}

/// What the installer does to one folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairStep {
    /// Trusted already: leave it.
    Keep,
    /// Missing: create it with the component's owner and DACL.
    Create,
    /// `Arcen` only: move it aside, as it is and with everything in it, into
    /// a new protected quarantine folder beside it, then create it anew.
    /// Never adopted: a handle someone opened on it keeps its rights.
    MoveAside,
    /// `USB` or `packages` made by someone else: move it into the
    /// quarantine as it is, then create it anew.
    Quarantine,
}

/// The installer's steps for the three folders, outermost first. Inside a
/// folder moved aside, quarantined or created, everything is created anew.
///
/// # Errors
///
/// [`RootRefusal::Linked`] when `Arcen` is a link or not a folder (the
/// installer never goes through or replaces it), [`RootRefusal::Untrusted`]
/// when `Arcen` would have to be moved aside but an Arcen Pier is installed
/// (`pier_installed`): only the Pier's installer may change its folder.
/// Nothing is changed then.
pub fn repair_plan(
    facts: &[FolderFacts; 3],
    pier_installed: bool,
) -> Result<[RepairStep; 3], RootRefusal> {
    let mut steps = [RepairStep::Keep; 3];
    let mut renewed = false;
    for (index, (folder, fact)) in RootFolder::ALL.iter().zip(facts).enumerate() {
        steps[index] = match (folder, fact) {
            _ if renewed => RepairStep::Create,
            (_, FolderFacts::Missing) => RepairStep::Create,
            (_, FolderFacts::Trusted) => RepairStep::Keep,
            (RootFolder::Arcen, FolderFacts::ReparsePoint | FolderFacts::NotAFolder) => {
                return Err(RootRefusal::Linked);
            }
            (RootFolder::Arcen, _) if pier_installed => return Err(RootRefusal::Untrusted),
            (RootFolder::Arcen, _) => RepairStep::MoveAside,
            (RootFolder::Usb | RootFolder::Packages, _) => RepairStep::Quarantine,
        };
        renewed |= steps[index] != RepairStep::Keep;
    }
    Ok(steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use FolderFacts::{Missing, NotAFolder, ReparsePoint, Trusted, Unreadable, Untrusted};
    use RepairStep::{Create, Keep, MoveAside, Quarantine};

    #[test]
    fn codes_round_trip_and_are_distinct_from_win32_errors() {
        for refusal in [
            RootRefusal::Untrusted,
            RootRefusal::Linked,
            RootRefusal::Failed,
        ] {
            assert_eq!(RootRefusal::from_code(refusal.code()), Some(refusal));
            // Win32 errors are below 0x4000; a stray one is never a refusal.
            assert!(refusal.code() > 0xFFFF);
        }
        assert_eq!(RootRefusal::from_code(0), None);
        assert_eq!(RootRefusal::from_code(1), None);
        assert_eq!(RootRefusal::from_code(CODE_BASE), None);
        assert_eq!(RootRefusal::from_code(CODE_BASE + 4), None);
    }

    #[test]
    fn every_refusal_fits_the_deck_and_names_its_fix() {
        for refusal in [
            RootRefusal::Untrusted,
            RootRefusal::Linked,
            RootRefusal::Failed,
        ] {
            let reason = refusal.reason();
            assert_eq!(
                reason.as_str(),
                refusal.words(),
                "{refusal:?} must not be cut"
            );
            assert!(reason.as_str().contains(r"ProgramData\Arcen"));
        }
        assert!(RootRefusal::Untrusted.words().contains("installer again"));
        assert!(RootRefusal::Linked.words().contains("must remove it"));
        assert!(RootRefusal::Failed.words().contains(EVENT_SOURCE));
        let unknown = RootRefusal::reason_for_code(7);
        assert!(unknown.as_str().contains("0x7") && unknown.as_str().contains(EVENT_SOURCE));
    }

    #[test]
    fn the_service_uses_only_trusted_or_missing_folders() {
        assert_eq!(service_verdict(&[Missing; 3]), Ok(()));
        assert_eq!(service_verdict(&[Trusted, Trusted, Missing]), Ok(()));
        assert_eq!(
            service_verdict(&[Untrusted, Missing, Missing]),
            Err(RootRefusal::Untrusted)
        );
        assert_eq!(
            service_verdict(&[Trusted, Trusted, Untrusted]),
            Err(RootRefusal::Untrusted)
        );
        assert_eq!(
            service_verdict(&[ReparsePoint, Missing, Missing]),
            Err(RootRefusal::Linked)
        );
        // The outermost problem wins.
        assert_eq!(
            service_verdict(&[Unreadable, ReparsePoint, Untrusted]),
            Err(RootRefusal::Failed)
        );
    }

    #[test]
    fn an_untrusted_arcen_is_taken_over_and_everything_inside_made_anew() {
        assert_eq!(repair_plan(&[Missing; 3], false), Ok([Create; 3]));
        assert_eq!(repair_plan(&[Trusted; 3], false), Ok([Keep; 3]));
        assert_eq!(
            repair_plan(&[Untrusted, Missing, Missing], false),
            Ok([MoveAside, Create, Create])
        );
        // What was inside an Arcen moved aside goes with it, never adopted.
        assert_eq!(
            repair_plan(&[Untrusted, Trusted, Trusted], false),
            Ok([MoveAside, Create, Create])
        );
        assert_eq!(
            repair_plan(&[Unreadable, Missing, Missing], false),
            Ok([MoveAside, Create, Create])
        );
    }

    #[test]
    fn a_component_folder_made_by_someone_else_is_quarantined() {
        assert_eq!(
            repair_plan(&[Trusted, Untrusted, Missing], false),
            Ok([Keep, Quarantine, Create])
        );
        assert_eq!(
            repair_plan(&[Trusted, ReparsePoint, Trusted], false),
            Ok([Keep, Quarantine, Create])
        );
        assert_eq!(
            repair_plan(&[Trusted, Trusted, NotAFolder], false),
            Ok([Keep, Keep, Quarantine])
        );
        assert_eq!(
            repair_plan(&[Trusted, Missing, Missing], false),
            Ok([Keep, Create, Create])
        );
        // Below a Pier's trusted Arcen the component's own folders are fixed.
        assert_eq!(
            repair_plan(&[Trusted, Untrusted, Missing], true),
            Ok([Keep, Quarantine, Create])
        );
    }

    #[test]
    fn a_linked_arcen_or_a_piers_arcen_is_refused_unchanged() {
        assert_eq!(
            repair_plan(&[ReparsePoint, Missing, Missing], false),
            Err(RootRefusal::Linked)
        );
        assert_eq!(
            repair_plan(&[NotAFolder, Missing, Missing], false),
            Err(RootRefusal::Linked)
        );
        assert_eq!(
            repair_plan(&[Untrusted, Trusted, Trusted], true),
            Err(RootRefusal::Untrusted)
        );
        assert_eq!(
            service_verdict(&[NotAFolder, Missing, Missing]),
            Err(RootRefusal::Linked)
        );
    }
}
