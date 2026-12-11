// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Keeping the Mac awake while it serves, and waking its displays when a Deck
//! arrives.
//!
//! The Linux Pier holds a logind `sleep:idle` inhibitor and the Windows Pier
//! `SetThreadExecutionState` for the life of a desktop; this is the macOS
//! counterpart through `IOKit` power assertions. A session's own input already
//! counts as user activity, but a Deck that only watches (a build log, a
//! video) sends none, and an idle Mac would then sleep under it.

/// Tells the power manager a person is using the Mac, which wakes sleeping
/// displays: a sleeping display is not an active one, and the agent would
/// otherwise find nothing to serve (`inventory is empty`). Returns whether the
/// power manager took it.
#[must_use]
pub fn declare_user_activity() -> bool {
    native::declare_user_activity()
}

/// Wakes sleeping displays for a Deck whose account is proved, so the
/// handshake can read them: a sleeping display is not an active one.
///
/// Only once the account is proved (`crate::session`'s deferred offer,
/// #712 R5-24): a connection that has given no password changes nothing on
/// the desk. And only when no display is awake: declaring activity over an
/// awake display would postpone its idle sleep, and with it a "require
/// password after the display turns off" lock.
pub async fn wake_displays() {
    let asleep = || crate::displays::probe().is_ok_and(|displays| displays.is_empty());
    if !asleep() || !declare_user_activity() {
        return;
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while asleep() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// An `IOPMAssertion` that keeps the Mac from idle sleep while it is held;
/// released on drop. The display may still sleep by the user's settings
/// (a remote session is not looking at it); the machine does not.
#[derive(Debug)]
pub struct SleepAssertion {
    id: Option<u32>,
}

impl SleepAssertion {
    /// Prevents idle sleep until dropped. Holds nothing when the power manager
    /// refuses, which is logged by the caller as a degraded session, not a
    /// refused one.
    #[must_use]
    pub fn hold(reason: &str) -> Self {
        Self {
            id: native::prevent_idle_sleep(reason),
        }
    }

    /// Whether the power manager granted the assertion.
    #[must_use]
    pub const fn is_held(&self) -> bool {
        self.id.is_some()
    }
}

impl Drop for SleepAssertion {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            native::release(id);
        }
    }
}

#[cfg(target_os = "macos")]
mod native {
    // IOKit power-management entry points, each with its SAFETY note below.
    #![allow(unsafe_code)]

    use std::ffi::{c_char, c_void};

    type CFTypeRef = *const c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            allocator: CFTypeRef,
            text: *const c_char,
            encoding: u32,
        ) -> CFTypeRef;
        fn CFRelease(value: CFTypeRef);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionDeclareUserActivity(
            name: CFTypeRef,
            user_type: u32,
            assertion: *mut u32,
        ) -> i32;
        fn IOPMAssertionCreateWithName(
            assertion_type: CFTypeRef,
            level: u32,
            name: CFTypeRef,
            assertion: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(assertion: u32) -> i32;
    }

    const UTF8: u32 = 0x0800_0100;
    /// `kIOPMUserActiveLocal`.
    const USER_ACTIVE_LOCAL: u32 = 0;
    /// `kIOPMAssertionLevelOn`.
    const LEVEL_ON: u32 = 255;

    /// An owned Core Foundation string, released on drop.
    struct CfString(CFTypeRef);

    impl CfString {
        fn new(text: &str) -> Option<Self> {
            let text = std::ffi::CString::new(text).ok()?;
            // SAFETY: a NUL-terminated UTF-8 string and the default allocator;
            // the result follows the create rule and is released on drop.
            Self::owned(unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), UTF8) })
        }

        /// Takes a Create-rule string; `None` for null. Not `then_some`: an
        /// eager `Self(null)` would be dropped, and CFRelease(NULL) aborts
        /// the process.
        fn owned(string: CFTypeRef) -> Option<Self> {
            if string.is_null() {
                None
            } else {
                Some(Self(string))
            }
        }
    }

    impl Drop for CfString {
        fn drop(&mut self) {
            // SAFETY: owned since creation, released once.
            unsafe { CFRelease(self.0) };
        }
    }

    /// The id of the last declared activity, passed back on the next
    /// declaration so it renews that assertion (`IOPMLib.h`: "track the
    /// returned value for assertionID, and pass it in"). A fresh id each
    /// time added an assertion per declaration, and with display sleep off
    /// none of them ever lapsed (LF-708-07).
    ///
    /// Held across the read, the declaration and the store, so two first
    /// declarations at once cannot both pass zero and allocate two (A3-11).
    static USER_ACTIVITY: std::sync::Mutex<u32> = std::sync::Mutex::new(0);

    pub(super) fn declare_user_activity() -> bool {
        let Some(name) = CfString::new("Arcen Deck connecting") else {
            return false;
        };
        renew(&USER_ACTIVITY, |assertion| {
            // SAFETY: a live name and a writable id. A declared activity
            // lasts as long as the user's display-sleep setting and then
            // lapses by itself; a lapsed id passed back gets a new one.
            unsafe { IOPMAssertionDeclareUserActivity(name.0, USER_ACTIVE_LOCAL, assertion) }
        })
    }

    /// Declares with the id `held` keeps, and keeps the id declared; one
    /// caller at a time, the id unchanged when the declaration fails.
    fn renew(held: &std::sync::Mutex<u32>, declare: impl FnOnce(*mut u32) -> i32) -> bool {
        let mut id = held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut assertion = *id;
        let declared = declare(&raw mut assertion) == 0;
        if declared {
            *id = assertion;
        }
        declared
    }

    pub(super) fn prevent_idle_sleep(reason: &str) -> Option<u32> {
        // `kIOPMAssertPreventUserIdleSystemSleep`.
        let kind = CfString::new("PreventUserIdleSystemSleep")?;
        let name = CfString::new(reason)?;
        let mut assertion = 0_u32;
        // SAFETY: live strings and a writable id; the id is released once,
        // by `release`, when the holder drops.
        let status =
            unsafe { IOPMAssertionCreateWithName(kind.0, LEVEL_ON, name.0, &raw mut assertion) };
        (status == 0).then_some(assertion)
    }

    pub(super) fn release(assertion: u32) {
        // SAFETY: an id `prevent_idle_sleep` created and nobody released.
        let _ = unsafe { IOPMAssertionRelease(assertion) };
    }

    #[cfg(test)]
    mod tests {
        use super::{CFRelease, CFStringCreateWithCString, CFTypeRef, CfString, UTF8, c_void};

        /// A string Core Foundation could not make (bytes that are not
        /// UTF-8) is never released (night review N-10).
        #[test]
        fn a_string_that_cannot_be_made_is_never_released() {
            // SAFETY: a NUL-terminated byte string and the default allocator.
            let string =
                unsafe { CFStringCreateWithCString(std::ptr::null(), c"\xff\xfe".as_ptr(), UTF8) };
            assert!(CfString::owned(string).is_none());
            assert!(CfString::new("Arcen Deck connecting").is_some());
        }

        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFNumberCreate(allocator: CFTypeRef, kind: isize, value: *const c_void)
            -> CFTypeRef;
            fn CFDictionaryGetValue(dictionary: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
            fn CFArrayGetCount(array: CFTypeRef) -> isize;
            fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
            fn CFEqual(left: CFTypeRef, right: CFTypeRef) -> u8;
        }

        #[link(name = "IOKit", kind = "framework")]
        unsafe extern "C" {
            fn IOPMCopyAssertionsByProcess(by_process: *mut CFTypeRef) -> i32;
        }

        /// `kCFNumberSInt32Type`.
        const SINT32: isize = 3;

        /// How many of this process's power assertions are named `name`.
        fn own_assertions_named(name: &str) -> usize {
            let name = CfString::new(name).expect("assertion name");
            let name_key = CfString::new("AssertName").expect("key");
            let pid = i32::try_from(std::process::id()).expect("pid");
            let mut by_process: CFTypeRef = std::ptr::null();
            // SAFETY: a writable out-pointer; the copy is released below.
            assert_eq!(
                unsafe { IOPMCopyAssertionsByProcess(&raw mut by_process) },
                0
            );
            assert!(!by_process.is_null());
            // SAFETY: a live `i32` read as `kCFNumberSInt32Type`; released below.
            let pid_key =
                unsafe { CFNumberCreate(std::ptr::null(), SINT32, (&raw const pid).cast()) };
            assert!(!pid_key.is_null());
            let mut count = 0;
            // SAFETY: a live dictionary and keys; what the get rule returns is
            // borrowed from `by_process`, which outlives this block.
            unsafe {
                let assertions = CFDictionaryGetValue(by_process, pid_key);
                if !assertions.is_null() {
                    for index in 0..CFArrayGetCount(assertions) {
                        let entry = CFArrayGetValueAtIndex(assertions, index);
                        let entry_name = CFDictionaryGetValue(entry, name_key.0);
                        if !entry_name.is_null() && CFEqual(entry_name, name.0) != 0 {
                            count += 1;
                        }
                    }
                }
                CFRelease(pid_key);
                CFRelease(by_process);
            }
            count
        }

        /// Two first declarations at once allocate one assertion, and a
        /// declaration that fails keeps the id (A3-11). The allocator is a
        /// stand-in, slow enough for the two callers to overlap.
        #[test]
        fn simultaneous_first_declarations_allocate_one_assertion() {
            use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
            let held = std::sync::Mutex::new(0);
            let allocated = AtomicU32::new(0);
            let start = std::sync::Barrier::new(2);
            let declare = |assertion: *mut u32| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                // SAFETY: `renew` passes a live, writable id.
                let id = unsafe { &mut *assertion };
                if *id == 0 {
                    *id = allocated.fetch_add(1, SeqCst) + 1;
                }
                0
            };
            std::thread::scope(|scope| {
                for _ in 0..2 {
                    scope.spawn(|| {
                        start.wait();
                        assert!(super::renew(&held, declare));
                    });
                }
            });
            assert_eq!(allocated.load(SeqCst), 1);
            // SAFETY: as above.
            assert!(!super::renew(&held, |id| unsafe {
                *id = 99;
                1
            }));
            let held = held
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(held, 1);
        }

        /// Repeated declarations renew one assertion; a fresh one per call
        /// never lapsed with display sleep off (LF-708-07). Wakes this Mac's
        /// displays, as a Deck arriving does.
        #[test]
        fn repeated_user_activity_renews_one_assertion() {
            for _ in 0..3 {
                assert!(super::declare_user_activity());
            }
            assert_eq!(own_assertions_named("Arcen Deck connecting"), 1);
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod native {
    pub(super) fn declare_user_activity() -> bool {
        false
    }

    pub(super) fn prevent_idle_sleep(_reason: &str) -> Option<u32> {
        None
    }

    pub(super) fn release(_assertion: u32) {}
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn a_held_assertion_is_granted_and_given_back() {
        // Holds idle sleep off for the length of the test only.
        let assertion = SleepAssertion::hold("Arcen Pier test");
        assert!(assertion.is_held());
        drop(assertion);
    }
}
