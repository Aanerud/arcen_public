// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Which publisher signed a program: the Authenticode signature Windows
//! verifies on an executable file (#791, the Windows mirror of R5-09).
//!
//! A release-signed service serves only a Deck whose image its own
//! publisher signed; an unsigned (developer) service serves on the user
//! check alone. The rule is shared
//! (`arcen_identity::code_identity::signed_client`); only the reads are here.
//!
//! The client is the process the kernel recorded as the pipe's opener, held
//! by handle (`pipe::verify`), so the question is its image. Windows names
//! that image by the path it was started from; the file at that path is the
//! running one only while no user can rename or replace it. So the image,
//! and every folder above it below the volume root, must be one only
//! SYSTEM, Administrators or `TrustedInstaller` can change
//! ([`protected_image`]). A program of the same user can still inject code
//! into a genuine, running Deck: Windows gives no process protection from
//! its own user short of Protected Process Light, which is not available to
//! a Deck. The check binds a capture to the signed Deck program, not to an
//! uncompromised one.

use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::Path;

use windows::Win32::Foundation::{HANDLE, HWND, TRUST_E_NOSIGNATURE};
use windows::Win32::Security::Cryptography::{
    CERT_X500_NAME_STR, CRYPT_INTEGER_BLOB, CertNameToStrW, X509_ASN_ENCODING,
};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTD_UICONTEXT_EXECUTE, WTHelperGetProvSignerFromChain,
    WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows::core::PCWSTR;

use super::common::require_trusted;
use super::wide;

/// `FILE_SHARE_READ`: nobody may write, rename or delete the file while its
/// signature is checked.
const SHARE_READ: u32 = 0x1;

/// Why a file has no publisher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unsigned {
    /// It carries no signature at all.
    NoSignature,
    /// It could not be opened, or its signature is not valid and trusted.
    Invalid(String),
}

impl std::fmt::Display for Unsigned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSignature => f.write_str("no Authenticode signature"),
            Self::Invalid(reason) => f.write_str(reason),
        }
    }
}

/// The publisher of this service's own executable: `None` for an unsigned
/// (developer) build, which serves on the user check alone.
///
/// # Errors
///
/// The executable is signed but its signature cannot be verified now: the
/// caller refuses the connection rather than serve less safely.
pub(crate) fn own_publisher() -> Result<Option<String>, String> {
    let path = std::env::current_exe().map_err(|error| format!("this service's image: {error}"))?;
    match publisher(&path) {
        Ok(publisher) => Ok(Some(publisher)),
        Err(Unsigned::NoSignature) => Ok(None),
        Err(Unsigned::Invalid(reason)) => Err(format!("this service's signature: {reason}")),
    }
}

/// The verified publisher of the program at `image`, which must be a
/// [`protected_image`].
///
/// # Errors
///
/// Why it has none, or why its path does not reliably name it.
pub(crate) fn client_publisher(image: &Path) -> Result<String, String> {
    protected_image(image)?;
    publisher(image).map_err(|unsigned| format!("{}: {unsigned}", image.display()))
}

/// Refuses an image a user could have renamed or replaced: the file and
/// every folder above it, below the volume root, must be plain (no link)
/// and changeable only by SYSTEM, Administrators or `TrustedInstaller`.
///
/// # Errors
///
/// The first file or folder that is not.
pub(crate) fn protected_image(image: &Path) -> Result<(), String> {
    if !image.is_absolute() {
        return Err(format!("{} is not an absolute path", image.display()));
    }
    for step in image.ancestors().take_while(|step| step.parent().is_some()) {
        require_trusted(step)?;
    }
    Ok(())
}

/// The leaf signer's full subject of the file at `path`, once Windows has
/// verified its embedded Authenticode signature to a trusted root. No
/// network: revocation is not checked online, as for a program Windows
/// starts.
///
/// # Errors
///
/// [`Unsigned::NoSignature`], or why it is not validly signed.
pub(crate) fn publisher(path: &Path) -> Result<String, Unsigned> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ)
        .open(path)
        .map_err(|error| Unsigned::Invalid(format!("open {}: {error}", path.display())))?;
    let name = wide(&path.to_string_lossy());
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: u32::try_from(size_of::<WINTRUST_FILE_INFO>()).unwrap_or(0),
        pcwszFilePath: PCWSTR(name.as_ptr()),
        hFile: HANDLE(file.as_raw_handle()),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: u32::try_from(size_of::<WINTRUST_DATA>()).unwrap_or(0),
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &raw mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
        dwUIContext: WTD_UICONTEXT_EXECUTE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and `file_info` describe the open file and outlive the
    // call; no window, no UI. The state it opens is closed below.
    let status =
        unsafe { WinVerifyTrust(HWND::default(), &raw mut action, (&raw mut data).cast()) };
    let subject = if status == 0 {
        // SAFETY: the state data of the successful verification above.
        unsafe { leaf_subject(data.hWVTStateData) }
    } else if status == TRUST_E_NOSIGNATURE.0 {
        Err(Unsigned::NoSignature)
    } else {
        Err(Unsigned::Invalid(format!(
            "not validly signed (WinVerifyTrust {status:#010x})"
        )))
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: closes the state the verification opened, with the same data.
    let _ = unsafe { WinVerifyTrust(HWND::default(), &raw mut action, (&raw mut data).cast()) };
    drop(file);
    subject
}

/// The leaf signer certificate's subject from a verification's state.
///
/// # Safety
///
/// `state` is the `hWVTStateData` of a successful, not yet closed
/// `WinVerifyTrust` verification.
unsafe fn leaf_subject(state: HANDLE) -> Result<String, Unsigned> {
    let missing = |what: &str| Unsigned::Invalid(format!("the verified signature has no {what}"));
    // SAFETY: per the contract, the provider data lives until the close.
    let provider = unsafe { WTHelperProvDataFromStateData(state) };
    if provider.is_null() {
        return Err(missing("provider data"));
    }
    // SAFETY: the primary signer of that provider data.
    let signer = unsafe { WTHelperGetProvSignerFromChain(provider, 0, false, 0) };
    if signer.is_null() {
        return Err(missing("signer"));
    }
    // SAFETY: a signer the helper returned, valid until the close.
    let signer = unsafe { &*signer };
    if signer.csCertChain == 0 || signer.pasCertChain.is_null() {
        return Err(missing("certificate chain"));
    }
    // SAFETY: the chain holds at least one entry; the first is the leaf.
    let leaf = unsafe { (*signer.pasCertChain).pCert };
    // SAFETY: a certificate context the chain holds, with its info.
    if leaf.is_null() || unsafe { (*leaf).pCertInfo }.is_null() {
        return Err(missing("signer certificate"));
    }
    // SAFETY: as above.
    let subject = unsafe { &(*(*leaf).pCertInfo).Subject };
    name_text(subject).ok_or_else(|| missing("readable subject"))
}

/// An encoded X.500 name as text (`CN=…, O=…, C=…`).
fn name_text(name: &CRYPT_INTEGER_BLOB) -> Option<String> {
    // SAFETY: measures the text of a valid encoded name.
    let needed = unsafe { CertNameToStrW(X509_ASN_ENCODING, name, CERT_X500_NAME_STR, None) };
    if needed <= 1 {
        return None;
    }
    let mut buffer = vec![0_u16; needed as usize];
    // SAFETY: writes at most `buffer.len()` characters, NUL included.
    let written = unsafe {
        CertNameToStrW(
            X509_ASN_ENCODING,
            name,
            CERT_X500_NAME_STR,
            Some(&mut buffer),
        )
    };
    let text = String::from_utf16_lossy(&buffer[..(written as usize).saturating_sub(1)]);
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test build is not signed: the service it stands for serves on the
    /// user check alone, and a client like it has no publisher.
    #[test]
    fn an_unsigned_image_has_no_publisher() {
        let exe = std::env::current_exe().expect("test image");
        assert_eq!(publisher(&exe), Err(Unsigned::NoSignature));
        assert_eq!(own_publisher(), Ok(None));
    }

    /// A program a user may change is never trusted to be what its path
    /// says, signed or not; a relative path names nothing.
    #[test]
    fn an_image_outside_protected_folders_is_refused() {
        assert!(protected_image(Path::new(r"arcen-deck.exe")).is_err());
        let temp = std::env::temp_dir().join("arcen-signer-test.exe");
        std::fs::write(&temp, b"MZ").expect("write");
        let refused = client_publisher(&temp);
        let _ = std::fs::remove_file(&temp);
        assert!(refused.is_err(), "{refused:?}");
    }

    /// A program Windows verifies as signed names its publisher: the leaf
    /// signer's full subject (Microsoft Edge's embedded signature, where
    /// Edge is installed).
    #[test]
    fn a_signed_image_names_its_publisher() {
        let program_files = std::env::var_os("ProgramFiles(x86)").expect("ProgramFiles(x86)");
        let edge = Path::new(&program_files).join(r"Microsoft\Edge\Application\msedge.exe");
        if !edge.exists() {
            eprintln!("skipped: {} is not installed", edge.display());
            return;
        }
        let publisher = publisher(&edge).expect("Edge is validly signed");
        assert!(
            publisher.contains("O=Microsoft Corporation") && publisher.contains("CN="),
            "{publisher}"
        );
    }

    /// The folders a Deck is installed in are ones only administrators can
    /// change, so the check admits an installed Deck.
    #[test]
    fn program_files_is_a_protected_home_for_the_deck() {
        let program_files = std::env::var_os("ProgramFiles").expect("ProgramFiles");
        let program_files = Path::new(&program_files);
        assert_eq!(protected_image(program_files), Ok(()));
        let installed = program_files.join(r"Arcen\Deck\arcen-deck.exe");
        if installed.exists() {
            assert_eq!(protected_image(&installed), Ok(()));
        }
    }
}
