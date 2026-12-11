// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Binding a capture to the signed Arcen Deck (#712 R5-09, part 2c).
//!
//! Peer uid says which user connected, not which program. Before it
//! captures, a release-signed helper sends the Deck a one-time nonce
//! ([`TAG_PROVE`]) on the socket, and captures only once that nonce comes
//! back in a Mach message to [`PROOF_MACH_SERVICE`] whose audit trailer the
//! kernel wrote: the sender runs as the socket's user and its code satisfies
//! Arcen's release requirement for the Deck (`deck.arcen.tech`). The nonce
//! bookkeeping is the shared [`IdentityProofBook`]; only the Mach receive
//! and the code-signing check are here.
//!
//! What the helper requires follows from its own code signature
//! ([`SelfSignature`]), read once at start:
//! - **release**: it satisfies Arcen's release requirement for the helper,
//!   so every capture waits for the proof;
//! - **development**: its signature is readable and either names no team or
//!   a team other than Arcen's release team (unsigned, ad hoc, or a
//!   developer's own certificate), or is a valid signature of Arcen's team
//!   whose leaf is not Developer ID (Apple Development, as
//!   `build-deck-app.sh --dev-sign` signs). Such a helper cannot be told
//!   apart from any other program by its signature, so it serves on peer uid
//!   alone, as before, and says so in its log;
//! - **unverified**: anything else: its own code or signature cannot be
//!   read, it is a Developer ID signature of Arcen's team that fails the
//!   release requirement, or a signature of Arcen's team that fails
//!   validation (whose leaf then cannot be told). It captures nothing,
//!   rather than fall back to peer uid.

use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

use arcen_identity::code_identity::ARCEN_RELEASE_TEAM_ID;
use arcen_identity::local_proof::{IdentityNonce, IdentityProofBook, ProofOutcome};
use arcen_usb_bridge::component_ipc::{
    encode_prove, PROOF_NONCE_BYTES, PROOF_REFUSED, PROOF_WAIT, TAG_PROVE,
};

use crate::frame::write_frame;

/// The signing identifier of the program a capture is for.
const DECK_IDENTIFIER: &str = "deck.arcen.tech";
/// The signing identifier this helper carries in a release build.
const HELPER_IDENTIFIER: &str = "arcen-usb-helper";

/// What this helper's own code signature says, and so what it requires
/// before a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfSignature {
    /// Signed by Arcen for release: captures wait for the Deck's proof.
    Release,
    /// Readable, and not a Developer ID signature of Arcen's release team: a
    /// development build, served on peer uid alone.
    Development,
    /// The check itself failed: captures are refused.
    Unverified,
}

/// How code fared against a signing requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum Check {
    /// Valid, and it satisfies the requirement.
    Satisfied,
    /// Valid, and it does not (`errSecCSReqFailed`).
    NotSatisfied,
    /// The check failed: the code is not valid, or the requirement could
    /// not be made.
    Failed,
}

/// The Developer ID markers of the release requirement alone: an
/// intermediate issued for Developer ID and a Developer ID Application leaf.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const DEVELOPER_ID_REQUIREMENT: &str = "anchor apple generic and \
     certificate 1[field.1.2.840.113635.100.6.2.6] exists and \
     certificate leaf[field.1.2.840.113635.100.6.1.13] exists";

/// The rule, from the release requirement (`release`), the Developer ID
/// markers (`developer_id`) and the signing team (`team`, `None` when
/// unsigned or ad hoc, `Err` when it could not be read):
/// - release when the release requirement is satisfied;
/// - development when the team was read and is not Arcen's release team,
///   or is Arcen's on a valid signature whose leaf is not Developer ID
///   (Apple Development);
/// - unverified otherwise: an unreadable team, a Developer ID signature of
///   Arcen's team that fails the release requirement, or a signature of
///   Arcen's team that is not valid (its leaf cannot be told).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn classify(release: Check, developer_id: Check, team: Result<Option<&str>, ()>) -> SelfSignature {
    if release == Check::Satisfied {
        return SelfSignature::Release;
    }
    let Ok(team) = team else {
        return SelfSignature::Unverified;
    };
    let apple_development = release == Check::NotSatisfied && developer_id == Check::NotSatisfied;
    if team != Some(ARCEN_RELEASE_TEAM_ID) || apple_development {
        SelfSignature::Development
    } else {
        SelfSignature::Unverified
    }
}

/// Whether captures wait for a proof, and the proofs that came in.
pub struct ProofGate {
    /// What this helper's signature requires before a capture.
    signature: SelfSignature,
    book: Mutex<IdentityProofBook>,
    answered: Condvar,
    epoch: Instant,
}

impl ProofGate {
    /// Starts the gate: a release-signed helper checks in its Mach service
    /// and listens for proofs; a development helper serves on peer uid
    /// alone; a helper whose signature could not be verified captures
    /// nothing. A release-signed helper whose service cannot be checked in
    /// still requires proofs, so it captures nothing rather than less safely.
    pub fn start() -> Arc<Self> {
        let signature = darwin::self_signature(HELPER_IDENTIFIER);
        let gate = Arc::new(Self {
            signature,
            book: Mutex::new(IdentityProofBook::default()),
            answered: Condvar::new(),
            epoch: Instant::now(),
        });
        match signature {
            SelfSignature::Release => match darwin::listen(Arc::clone(&gate), DECK_IDENTIFIER) {
                Ok(()) => eprintln!(
                    "arcen-usb-helper: captures are for the signed Deck only (Mach identity proof)"
                ),
                Err(error) => eprintln!(
                    "arcen-usb-helper: identity proofs unavailable ({error}); capturing nothing"
                ),
            },
            SelfSignature::Development => eprintln!(
                "arcen-usb-helper: development helper (not signed by Arcen's release team): \
                 captures are checked by peer uid only"
            ),
            SelfSignature::Unverified => eprintln!(
                "arcen-usb-helper: this helper's own code signature could not be verified; \
                 capturing nothing"
            ),
        }
        gate
    }

    fn now(&self) -> std::time::Duration {
        self.epoch.elapsed()
    }

    fn book(&self) -> std::sync::MutexGuard<'_, IdentityProofBook> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a proof of `nonce` by a sender running as `euid` whose code
    /// the caller has checked.
    fn record(&self, nonce: [u8; PROOF_NONCE_BYTES], euid: u32) {
        if self
            .book()
            .prove(IdentityNonce::from_bytes(nonce), euid, self.now())
        {
            self.answered.notify_all();
        }
    }

    /// Asks the Deck on `stream` (connection `socket`, peer `uid`) to prove
    /// it is the signed Deck, and waits up to [`PROOF_WAIT`].
    ///
    /// # Errors
    ///
    /// [`PROOF_REFUSED`] when no valid proof came back, or the request could
    /// not be sent.
    pub fn prove(&self, stream: &UnixStream, socket: u64, uid: u32) -> Result<(), String> {
        match self.signature {
            SelfSignature::Development => return Ok(()),
            SelfSignature::Unverified => return Err(PROOF_REFUSED.to_owned()),
            SelfSignature::Release => {}
        }
        let nonce = IdentityNonce::from_bytes(darwin::random_nonce());
        self.book()
            .issue(nonce, socket, uid, self.now())
            .map_err(|refusal| format!("issue an identity proof: {refusal:?}"))?;
        write_frame(&mut &*stream, TAG_PROVE, &encode_prove(nonce.to_bytes()))
            .map_err(|error| format!("ask the Deck to prove its identity: {error}"))?;
        let deadline = Instant::now() + PROOF_WAIT;
        let mut book = self.book();
        while !book.answered(nonce) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            book = self
                .answered
                .wait_timeout(book, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        match book.take(nonce, socket) {
            ProofOutcome::Proven => Ok(()),
            outcome => {
                eprintln!("arcen-usb-helper: identity proof for slot socket {socket}: {outcome:?}");
                Err(PROOF_REFUSED.to_owned())
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod darwin {
    //! The Mach receive and the code-signing check. The same calls as the
    //! macOS Pier's agent identity (#764), kept here because a Deck program
    //! may not depend on a Pier crate; a shared Darwin crate is not decided.
    use std::ffi::{c_void, CString};
    use std::mem::size_of;
    use std::sync::Arc;

    use arcen_identity::code_identity::{release_requirement, AuditToken, ARCEN_RELEASE_TEAM_ID};
    use arcen_usb_bridge::component_ipc::{
        PROOF_MACH_MESSAGE_ID, PROOF_MACH_SERVICE, PROOF_NONCE_BYTES,
    };
    use mach2::bootstrap::{bootstrap_check_in, bootstrap_port};
    use mach2::message::{
        audit_token_t, mach_msg, mach_msg_audit_trailer_t, mach_msg_destroy, mach_msg_header_t,
        mach_msg_return_t, MACH_MSGH_BITS_COMPLEX, MACH_MSG_MASK, MACH_MSG_SUCCESS,
        MACH_MSG_TRAILER_FORMAT_0, MACH_RCV_BODY_ERROR, MACH_RCV_MSG, MACH_RCV_TRAILER_AUDIT,
    };
    use mach2::port::{mach_port_t, MACH_PORT_NULL};

    use super::{Check, ProofGate, SelfSignature};

    const RCV_TRAILER_AUDIT: i32 =
        ((MACH_MSG_TRAILER_FORMAT_0 as i32) << 28) | ((MACH_RCV_TRAILER_AUDIT as i32) << 24);

    type CFTypeRef = *const c_void;
    type CFIndex = isize;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDataCreate(allocator: CFTypeRef, bytes: *const u8, length: CFIndex) -> CFTypeRef;
        fn CFDictionaryCreate(
            allocator: CFTypeRef,
            keys: *mut *const c_void,
            values: *mut *const c_void,
            count: CFIndex,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFTypeRef;
        fn CFDictionaryGetValue(dictionary: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
        fn CFGetTypeID(value: CFTypeRef) -> usize;
        fn CFRelease(value: CFTypeRef);
        fn CFStringCreateWithCString(
            allocator: CFTypeRef,
            text: *const libc::c_char,
            encoding: u32,
        ) -> CFTypeRef;
        fn CFStringGetCString(
            string: CFTypeRef,
            buffer: *mut u8,
            size: CFIndex,
            encoding: u32,
        ) -> bool;
        fn CFStringGetTypeID() -> usize;
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecGuestAttributeAudit: CFTypeRef;
        static kSecCodeInfoTeamIdentifier: CFTypeRef;
        fn SecCodeCheckValidity(code: CFTypeRef, flags: u32, requirement: CFTypeRef) -> i32;
        fn SecCodeCopyGuestWithAttributes(
            host: CFTypeRef,
            attributes: CFTypeRef,
            flags: u32,
            guest: *mut CFTypeRef,
        ) -> i32;
        fn SecCodeCopySelf(flags: u32, code: *mut CFTypeRef) -> i32;
        fn SecCodeCopySigningInformation(
            code: CFTypeRef,
            flags: u32,
            information: *mut CFTypeRef,
        ) -> i32;
        fn SecRequirementCreateWithString(
            text: CFTypeRef,
            flags: u32,
            requirement: *mut CFTypeRef,
        ) -> i32;
    }

    const UTF8: u32 = 0x0800_0100;
    /// `kSecCSSigningInformation`: include the certificates and team.
    const SIGNING_INFORMATION: u32 = 1 << 1;
    /// `errSecCSUnsigned`: the code carries no signature at all.
    const UNSIGNED: i32 = -67062;
    /// `errSecCSReqFailed`: valid code that does not satisfy a requirement.
    const REQUIREMENT_FAILED: i32 = -67050;

    /// A CoreFoundation object this code owns (Create/Copy rule).
    struct Owned(CFTypeRef);

    impl Owned {
        fn new(raw: CFTypeRef) -> Option<Self> {
            // Not `then_some`: it would build (and so drop and CFRelease) a
            // null `Owned` before discarding it.
            if raw.is_null() {
                None
            } else {
                Some(Self(raw))
            }
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: `Owned` holds only Create/Copy-rule objects, released once.
            unsafe { CFRelease(self.0) };
        }
    }

    fn requirement(identifier: &str) -> Option<Owned> {
        compile(&release_requirement(identifier, ARCEN_RELEASE_TEAM_ID)?)
    }

    fn compile(text: &str) -> Option<Owned> {
        let text = CString::new(text).ok()?;
        // SAFETY: `text` is a NUL-terminated UTF-8 string alive for the call.
        let string = Owned::new(unsafe {
            CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), UTF8)
        })?;
        let mut raw = std::ptr::null();
        // SAFETY: `string` is a CFString; `raw` receives a retained requirement.
        let status = unsafe { SecRequirementCreateWithString(string.0, 0, &mut raw) };
        if status == 0 {
            Owned::new(raw)
        } else {
            None
        }
    }

    fn check(code: &Owned, requirement: Option<Owned>) -> Check {
        let Some(requirement) = requirement else {
            return Check::Failed;
        };
        // SAFETY: both are live Security objects owned by this frame.
        match unsafe { SecCodeCheckValidity(code.0, 0, requirement.0) } {
            0 => Check::Satisfied,
            REQUIREMENT_FAILED => Check::NotSatisfied,
            _ => Check::Failed,
        }
    }

    fn satisfies(code: &Owned, identifier: &str) -> bool {
        check(code, requirement(identifier)) == Check::Satisfied
    }

    /// The team `code` is signed by: `Ok(None)` when it is unsigned or ad
    /// hoc, `Err` when its signing information cannot be read.
    fn signing_team(code: &Owned) -> Result<Option<String>, ()> {
        let mut raw = std::ptr::null();
        // SAFETY: `code` is a live SecCodeRef; `raw` receives a retained dictionary.
        let status =
            unsafe { SecCodeCopySigningInformation(code.0, SIGNING_INFORMATION, &mut raw) };
        if status == UNSIGNED {
            return Ok(None);
        }
        if status != 0 {
            return Err(());
        }
        let information = Owned::new(raw).ok_or(())?;
        // SAFETY: a CFDictionary and an immutable framework key; the value is
        // borrowed (Get rule) from `information`, which outlives its use.
        let team = unsafe { CFDictionaryGetValue(information.0, kSecCodeInfoTeamIdentifier) };
        if team.is_null() {
            return Ok(None);
        }
        // SAFETY: `team` is a live CF object borrowed from `information`.
        if unsafe { CFGetTypeID(team) != CFStringGetTypeID() } {
            return Err(());
        }
        let mut buffer = [0_u8; 256];
        let size = CFIndex::try_from(buffer.len()).map_err(|_| ())?;
        // SAFETY: `team` is a CFString; `buffer` is writable for `size` bytes.
        if !unsafe { CFStringGetCString(team, buffer.as_mut_ptr(), size, UTF8) } {
            return Err(());
        }
        std::ffi::CStr::from_bytes_until_nul(&buffer)
            .ok()
            .and_then(|team| team.to_str().ok())
            .map(|team| Some(team.to_owned()))
            .ok_or(())
    }

    /// What this helper's own signature says, for the helper signed for
    /// release as `identifier` ([`super::classify`]).
    pub fn self_signature(identifier: &str) -> SelfSignature {
        let mut raw = std::ptr::null();
        // SAFETY: `raw` receives a retained SecCodeRef for this process.
        if unsafe { SecCodeCopySelf(0, &mut raw) } != 0 {
            return SelfSignature::Unverified;
        }
        let Some(code) = Owned::new(raw) else {
            return SelfSignature::Unverified;
        };
        let team = signing_team(&code);
        super::classify(
            check(&code, requirement(identifier)),
            check(&code, compile(super::DEVELOPER_ID_REQUIREMENT)),
            team.as_ref().map(Option::as_deref).map_err(|_| ()),
        )
    }

    /// The code that sent the message `token` came with.
    fn sender_code(token: &audit_token_t) -> Option<Owned> {
        // SAFETY: `token` is a live audit token for the duration of the copy.
        let data = Owned::new(unsafe {
            CFDataCreate(
                std::ptr::null(),
                std::ptr::from_ref(token).cast::<u8>(),
                CFIndex::try_from(size_of::<audit_token_t>()).ok()?,
            )
        })?;
        // SAFETY: reading an immutable framework constant.
        let mut keys = [unsafe { kSecGuestAttributeAudit }];
        let mut values = [data.0];
        // SAFETY: one CF key and one CF value; the standard CF callbacks.
        let attributes = Owned::new(unsafe {
            CFDictionaryCreate(
                std::ptr::null(),
                keys.as_mut_ptr(),
                values.as_mut_ptr(),
                1,
                std::ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                std::ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            )
        })?;
        let mut code = std::ptr::null();
        // SAFETY: `attributes` holds kSecGuestAttributeAudit; `code` is writable.
        let status =
            unsafe { SecCodeCopyGuestWithAttributes(std::ptr::null(), attributes.0, 0, &mut code) };
        if status == 0 {
            Owned::new(code)
        } else {
            None
        }
    }

    /// A fresh nonce from the system's random source.
    pub fn random_nonce() -> [u8; PROOF_NONCE_BYTES] {
        let mut nonce = [0_u8; PROOF_NONCE_BYTES];
        // SAFETY: `nonce` is writable for its whole length.
        unsafe { libc::arc4random_buf(nonce.as_mut_ptr().cast(), nonce.len()) };
        nonce
    }

    /// A proof as it arrives: the header, the nonce, and room for the
    /// kernel's audit trailer.
    #[repr(C)]
    struct Received {
        header: mach_msg_header_t,
        nonce: [u8; PROOF_NONCE_BYTES],
        trailer: mach_msg_audit_trailer_t,
        // Room for a larger message, which is refused, not truncated into
        // something else.
        spare: [u8; 64],
    }

    /// Checks in the helper's Mach service and serves proofs on a thread.
    pub fn listen(gate: Arc<ProofGate>, deck_identifier: &'static str) -> Result<(), String> {
        let service = CString::new(PROOF_MACH_SERVICE).map_err(|error| error.to_string())?;
        let mut port: mach_port_t = MACH_PORT_NULL;
        // SAFETY: `bootstrap_port` comes from libSystem; `service` is a C string.
        let status = unsafe { bootstrap_check_in(bootstrap_port, service.as_ptr(), &mut port) };
        if status != 0 || port == MACH_PORT_NULL {
            return Err(format!(
                "check in {PROOF_MACH_SERVICE}: kern_return {status}"
            ));
        }
        std::thread::Builder::new()
            .name("identity-proof".to_owned())
            .spawn(move || loop {
                receive_one(port, &gate, deck_identifier);
            })
            .map(|_| ())
            .map_err(|error| format!("start the identity-proof thread: {error}"))
    }

    fn receive_one(port: mach_port_t, gate: &ProofGate, deck_identifier: &str) {
        // SAFETY: an all-zero `Received` is a valid empty message buffer.
        let mut message: Received = unsafe { std::mem::zeroed() };
        let capacity = u32::try_from(size_of::<Received>()).unwrap_or(u32::MAX);
        // The whole buffer, not its first field: the kernel writes, and
        // `mach_msg_destroy` reads, past the header.
        let header = std::ptr::from_mut(&mut message).cast::<mach_msg_header_t>();
        // SAFETY: `header` starts writable storage of `capacity` bytes.
        let status = unsafe {
            mach_msg(
                header,
                MACH_RCV_MSG | RCV_TRAILER_AUDIT,
                0,
                capacity,
                port,
                0,
                MACH_PORT_NULL,
            )
        };
        if !holds_received_message(status) {
            return;
        }
        let expected = size_of::<mach_msg_header_t>() + PROOF_NONCE_BYTES;
        let plain = message.header.msgh_bits & MACH_MSGH_BITS_COMPLEX == 0;
        let shaped = usize::try_from(message.header.msgh_size).ok() == Some(expected)
            && message.header.msgh_id == PROOF_MACH_MESSAGE_ID
            && usize::try_from(message.trailer.msgh_trailer_size).unwrap_or(0)
                >= size_of::<mach_msg_audit_trailer_t>();
        let nonce = message.nonce;
        let token = message.trailer.msgh_audit;
        // SAFETY: `header` points at the message mach_msg just received into
        // the zeroed `message`, a partly delivered body as far as it was
        // delivered; this releases the rights and memory it carried, once.
        unsafe { mach_msg_destroy(header) };
        // A partly delivered message is destroyed, never a proof.
        if !(status == MACH_MSG_SUCCESS && plain && shaped) {
            return;
        }
        let euid = AuditToken::from_words(token.val).euid();
        if sender_code(&token).is_some_and(|code| satisfies(&code, deck_identifier)) {
            gate.record(nonce, euid);
        } else {
            eprintln!(
                "arcen-usb-helper: an identity proof from uid {euid} is not from the signed Deck"
            );
        }
    }

    /// Whether a receive left a message in the buffer whose rights and
    /// memory this process now holds, so it must be destroyed: a whole one,
    /// or one whose body was only partly delivered (`MACH_RCV_BODY_ERROR`
    /// with its special bits). Any other failure leaves nothing held: no
    /// message was taken, the kernel destroyed it (`MACH_RCV_TOO_LARGE`
    /// without `MACH_RCV_LARGE`), or it destroyed its rights and memory and
    /// delivered a bare header (`MACH_RCV_HEADER_ERROR`; XNU
    /// `mach_msg_receive_results`).
    fn holds_received_message(status: mach_msg_return_t) -> bool {
        status == MACH_MSG_SUCCESS || (status & !MACH_MSG_MASK) == MACH_RCV_BODY_ERROR
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A partly delivered proof is destroyed like a whole one; a
        /// failure that left nothing held is not.
        #[test]
        fn a_partly_delivered_proof_is_destroyed_too() {
            use mach2::message::{
                MACH_MSG_IPC_SPACE, MACH_MSG_VM_SPACE, MACH_RCV_HEADER_ERROR,
                MACH_RCV_INVALID_DATA, MACH_RCV_TOO_LARGE,
            };
            assert!(holds_received_message(MACH_MSG_SUCCESS));
            assert!(holds_received_message(MACH_RCV_BODY_ERROR));
            assert!(holds_received_message(
                MACH_RCV_BODY_ERROR | MACH_MSG_VM_SPACE | MACH_MSG_IPC_SPACE
            ));
            for nothing_held in [
                MACH_RCV_HEADER_ERROR | MACH_MSG_IPC_SPACE,
                MACH_RCV_TOO_LARGE,
                MACH_RCV_INVALID_DATA,
            ] {
                assert!(!holds_received_message(nothing_held), "{nothing_held:#x}");
            }
        }

        /// A null CoreFoundation result is not owned, so nothing releases it
        /// (CFRelease(NULL) aborts the process).
        #[test]
        fn a_null_result_is_never_released() {
            assert!(Owned::new(std::ptr::null()).is_none());
        }

        /// A test binary is ad hoc signed or unsigned: its signature is read
        /// as a development build's, not as a failed check.
        #[test]
        fn a_test_build_reads_as_development() {
            assert_eq!(
                self_signature(super::super::HELPER_IDENTIFIER),
                SelfSignature::Development
            );
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod darwin {
    //! The helper runs only on macOS; elsewhere it builds for tests and
    //! never requires a proof.
    use std::sync::Arc;

    use arcen_usb_bridge::component_ipc::PROOF_NONCE_BYTES;

    use super::{ProofGate, SelfSignature};

    pub fn self_signature(_identifier: &str) -> SelfSignature {
        SelfSignature::Development
    }

    pub fn random_nonce() -> [u8; PROOF_NONCE_BYTES] {
        [0; PROOF_NONCE_BYTES]
    }

    pub fn listen(_gate: Arc<ProofGate>, _deck: &'static str) -> Result<(), String> {
        Err("identity proofs need macOS".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(signature: SelfSignature) -> ProofGate {
        ProofGate {
            signature,
            book: Mutex::new(IdentityProofBook::default()),
            answered: Condvar::new(),
            epoch: Instant::now(),
        }
    }

    /// An unsigned helper never asks for a proof; a release-signed one
    /// captures only after a proof from the socket's own user arrives, and
    /// not for a proof of another nonce or from another user.
    #[test]
    fn a_capture_waits_for_a_proof_from_the_sockets_own_user() {
        let (helper, mut deck) = UnixStream::pair().expect("pair");
        assert!(gate(SelfSignature::Development)
            .prove(&helper, 1, 501)
            .is_ok());

        let required = Arc::new(gate(SelfSignature::Release));
        let prover = Arc::clone(&required);
        let answer = std::thread::spawn(move || {
            let (tag, payload) =
                arcen_usb_bridge::component_ipc::read_frame(&mut deck).expect("prove frame");
            assert_eq!(tag, TAG_PROVE);
            let nonce = arcen_usb_bridge::component_ipc::decode_prove(&payload).expect("nonce");
            prover.record(nonce, 501);
            deck
        });
        assert!(required.prove(&helper, 7, 501).is_ok());
        let mut deck = answer.join().expect("deck");

        let wrong_user = Arc::clone(&required);
        let answer = std::thread::spawn(move || {
            let (_, payload) =
                arcen_usb_bridge::component_ipc::read_frame(&mut deck).expect("prove frame");
            let nonce = arcen_usb_bridge::component_ipc::decode_prove(&payload).expect("nonce");
            wrong_user.record(nonce, 502);
        });
        // On macOS the nonces differ; elsewhere they are all zero, so the
        // second socket is still a fresh issue only after the first was taken.
        assert_eq!(
            required.prove(&helper, 8, 501),
            Err(PROOF_REFUSED.to_owned())
        );
        answer.join().expect("deck");
    }

    /// Only a signature that was read and is not a Developer ID signature
    /// of Arcen's team is a development build; a failed read, a Developer
    /// ID signature of Arcen's team failing the release requirement, or an
    /// invalid signature of Arcen's team is not (night review N-01, R-01).
    #[test]
    fn only_a_readable_non_release_signature_is_a_development_build() {
        use Check::{Failed, NotSatisfied, Satisfied};
        use SelfSignature::{Development, Release, Unverified};
        let arcen = Some(ARCEN_RELEASE_TEAM_ID);
        let cases = [
            // Developer ID, Arcen's team, this identifier: the release build.
            (Satisfied, Satisfied, Ok(arcen), Release),
            // Unsigned or ad hoc (cargo's linker signature).
            (Failed, Failed, Ok(None), Development),
            (NotSatisfied, NotSatisfied, Ok(None), Development),
            // A developer's own certificate, valid or not.
            (
                NotSatisfied,
                NotSatisfied,
                Ok(Some("ABCDE12345")),
                Development,
            ),
            (NotSatisfied, Satisfied, Ok(Some("ABCDE12345")), Development),
            (Failed, Failed, Ok(Some("ABCDE12345")), Development),
            // Arcen's team, Apple Development leaf (`--dev-sign`).
            (NotSatisfied, NotSatisfied, Ok(arcen), Development),
            // Arcen's team, Developer ID, failing the release requirement.
            (NotSatisfied, Satisfied, Ok(arcen), Unverified),
            // Arcen's team on a signature that is not valid.
            (Failed, Failed, Ok(arcen), Unverified),
            // The Developer ID check itself failed on Arcen's team.
            (NotSatisfied, Failed, Ok(arcen), Unverified),
            // The team could not be read.
            (NotSatisfied, NotSatisfied, Err(()), Unverified),
            (Failed, Failed, Err(()), Unverified),
        ];
        for (release, developer_id, team, expected) in cases {
            assert_eq!(
                classify(release, developer_id, team),
                expected,
                "{release:?} {developer_id:?} {team:?}"
            );
        }
    }

    /// A helper whose own signature could not be verified refuses every
    /// capture at once, without asking the Deck for a proof.
    #[test]
    fn an_unverified_helper_captures_nothing() {
        let (helper, deck) = UnixStream::pair().expect("pair");
        assert_eq!(
            gate(SelfSignature::Unverified).prove(&helper, 1, 501),
            Err(PROOF_REFUSED.to_owned())
        );
        drop(helper);
        let mut sent = Vec::new();
        std::io::Read::read_to_end(&mut &deck, &mut sent).expect("read");
        assert!(sent.is_empty(), "no proof was asked for");
    }
}
