// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Which operating system release a Deck runs on, and what that release
//! means for it (ADR 0024, amendments 2026-12-02 and 2026-12-05).
//!
//! The Windows Deck supports Windows 10 version 22H2 (build 19045) and
//! Windows 11, on x64. On Windows 10 it greys out, with the reason, what
//! that system cannot do or what has not been qualified there, and never
//! fails silently:
//!
//! - **Grading and HDR** stay decided by the decoder probe, as on every PC;
//!   when the probe finds no HEVC 4:4:4 decoding on Windows 10, the reason
//!   names the system as the likely cause
//!   ([`ClientOs::fidelity_decode_hint`]);
//! - **USB forwarding and Native tablet** are offered on Windows 10 22H2 as
//!   on Windows 11 (amendment 2026-12-05; first field qualification
//!   pending). The verdict is [`windows_native_usb`], with one switch,
//!   [`NATIVE_USB_QUALIFIED_ON_WINDOWS_10`]; both live in
//!   `arcen_usb_bridge`, which the component service and the prepare tool
//!   also ask. Turned off, Windows 10 gets neither, nor their hello
//!   capabilities, nor the component from the installer;
//! - **a quiet servicing line** in Settings › Logs and in the support
//!   bundle says how long Arcen supports the PC and that Windows 10 gets
//!   security updates only with Extended Security Updates
//!   ([`ClientOs::servicing_notice`]).
//!
//! The shell only reads the release ([`crate::DeckServices::client_os`]);
//! every decision is here.

pub use arcen_usb_bridge::{
    NATIVE_USB_QUALIFIED_ON_WINDOWS_10, NativeUsbSystem, WINDOWS_11_FIRST_BUILD,
    WINDOWS_DECK_MIN_BUILD as WINDOWS_MIN_BUILD, windows_native_usb,
};

/// The Windows release from which Microsoft documents hardware decoding of
/// HEVC 4:4:4 (`DXVA_PicParams_HEVC_RangeExt`, minimum client Windows 11
/// version 24H2), which Grading and HDR stream.
pub const FIDELITY_DECODE_DOCUMENTED_RELEASE: &str = "Windows 11 version 24H2";

/// The last day Arcen supports the Windows Deck on Windows 10: the end of
/// Microsoft's consumer Extended Security Updates for Windows 10. After it,
/// the next release raises the installer's minimum to Windows 11.
pub const WINDOWS_10_SUPPORT_ENDS: &str = "12 October 2027";

/// The operating system release a Deck runs on, as its shell reads it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClientOs {
    /// Not read, or a system whose release decides nothing here (the macOS
    /// Deck).
    #[default]
    Unknown,
    /// Windows, with its `CurrentBuildNumber`.
    Windows {
        /// For example 19045 or 26100.
        build: u32,
    },
}

impl ClientOs {
    /// Windows with `build`, or [`Self::Unknown`] when the build could not
    /// be read.
    #[must_use]
    pub const fn windows(build: Option<u32>) -> Self {
        match build {
            Some(build) => Self::Windows { build },
            None => Self::Unknown,
        }
    }

    /// Whether this is Windows 10 (any build before Windows 11).
    #[must_use]
    pub const fn is_windows_10(self) -> bool {
        matches!(self, Self::Windows { build } if build < WINDOWS_11_FIRST_BUILD)
    }

    /// The quiet line Settings › Logs and the support bundle show on
    /// Windows 10; `None` elsewhere. Never a prompt.
    #[must_use]
    pub const fn servicing_notice(self) -> Option<&'static str> {
        if self.is_windows_10() {
            Some(
                "Windows 10: Arcen supports this PC until 12 October 2027. Windows 10 gets \
                 security updates only on PCs enrolled in Extended Security Updates (ESU).",
            )
        } else {
            None
        }
    }

    /// [`Self::servicing_notice`] as a word for the support bundle's public
    /// summary.
    #[must_use]
    pub const fn servicing_token(self) -> Option<&'static str> {
        if self.is_windows_10() {
            Some("windows-10-supported-until-2027-10-12-esu-only")
        } else {
            None
        }
    }

    /// The sentence that names the system as the likely reason a decoder
    /// probe found no HEVC 4:4:4 decoding, so Grading and HDR are greyed
    /// out; `None` where the system is not the likely reason. Windows 10
    /// drivers may still offer it: the probe stays the judge.
    #[must_use]
    pub const fn fidelity_decode_hint(self) -> Option<&'static str> {
        if self.is_windows_10() {
            Some(
                "Windows 10 is the likely cause: Microsoft documents HEVC 4:4:4 hardware \
                 decoding from Windows 11 version 24H2.",
            )
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOWS_10: ClientOs = ClientOs::Windows { build: 19_045 };
    const WINDOWS_11: ClientOs = ClientOs::Windows { build: 26_100 };

    #[test]
    fn the_installer_refuses_exactly_the_builds_the_deck_does_not_support() {
        let wxs = include_str!("../../../packaging/windows-deck/wix/ArcenDeck.wxs");
        assert!(wxs.contains(&format!(
            "Condition=\"Installed OR (VersionNT64 AND ARCENWINDOWSBUILD &gt;= {WINDOWS_MIN_BUILD})\""
        )));
    }

    #[test]
    fn only_windows_10_gets_the_servicing_line_and_the_decode_hint() {
        let notice = WINDOWS_10.servicing_notice().unwrap();
        assert!(notice.contains(WINDOWS_10_SUPPORT_ENDS), "{notice}");
        assert!(notice.contains("Extended Security Updates"), "{notice}");
        assert!(
            ClientOs::Windows { build: 19_044 }.is_windows_10(),
            "LTSC 2021"
        );
        assert!(
            WINDOWS_10
                .fidelity_decode_hint()
                .unwrap()
                .contains(FIDELITY_DECODE_DOCUMENTED_RELEASE)
        );
        for os in [
            WINDOWS_11,
            ClientOs::Windows {
                build: WINDOWS_11_FIRST_BUILD,
            },
            ClientOs::Unknown,
        ] {
            assert_eq!(os.servicing_notice(), None, "{os:?}");
            assert_eq!(os.servicing_token(), None, "{os:?}");
            assert_eq!(os.fidelity_decode_hint(), None, "{os:?}");
        }
        assert_eq!(ClientOs::windows(None), ClientOs::Unknown);
    }
}
