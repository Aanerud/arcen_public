// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Windows adapter for `arcen_outputs::display_authority` (#553): one
//! named mutex in the session's own object namespace (`Local\`), taken by
//! every process that changes the session's displays: the session agent's
//! apply and restore, its crash watchdog and the service's
//! `restore-display --console`, all of which run in that session.
//!
//! A mutex belongs to a thread, and the agent's display work moves between
//! threads, so a holder thread of its own takes it and keeps it until the
//! last [`DisplayAuthority`] of the hold is released or dropped. A process
//! that ends while holding it, as a killed agent does, leaves it abandoned,
//! and the next waiter is handed it (`WAIT_ABANDONED`). The mutex carries an
//! explicit DACL so that whichever process creates it first, LocalSystem or
//! the user, the other can wait on it. A writer that cannot get it in time
//! goes on without it, as the shared policy says.
//!
//! A change that belongs to a hold's own transaction (a rollback as a lease
//! the apply made drops while the apply holds the authority) joins that
//! hold: it gets a guard of its own on the same live hold, which keeps the
//! mutex until every guard of it is gone, however the outer holder lets go
//! meanwhile. Belonging is never inferred from being in the same process:
//! a change joins only the [`Transaction`] it was handed (a lease keeps the
//! one it was made in) or the one its thread runs in
//! ([`Transaction::scope`]). Every other change, in this process or
//! another, waits for the mutex itself. A hold whose guards are all gone
//! can never be joined again, even while its holder thread is still
//! letting the mutex go (#553).

use std::cell::RefCell;
use std::sync::{mpsc, Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

pub(crate) use arcen_outputs::display_authority::{Acquired, Writer};

use crate::logging::DISPLAY;

thread_local! {
    /// The transaction this thread's display work runs in, while a
    /// [`Transaction::scope`] on it lasts.
    static SCOPE: RefCell<Weak<Hold>> = const { RefCell::new(Weak::new()) };
}

/// One display transaction's claim on its hold: a change made as part of
/// it (a rollback of what it changed) joins the hold while it is live
/// instead of waiting for the mutex its own holder thread owns. It does not
/// keep the hold alive: once every guard is gone it joins nothing, and the
/// change waits for the mutex like any other.
#[derive(Clone, Debug, Default)]
pub(crate) struct Transaction(Weak<Hold>);

impl Transaction {
    /// The transaction this thread runs in ([`Self::scope`]), or none.
    pub(crate) fn current() -> Self {
        Self(SCOPE.with(|scope| scope.borrow().clone()))
    }

    /// Runs `work` (blocking) as part of this transaction: a change in it
    /// that takes the authority, a lease made in it included, joins this
    /// transaction's hold.
    pub(crate) fn scope<T>(&self, work: impl FnOnce() -> T) -> T {
        struct Restore(Weak<Hold>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let outer = std::mem::take(&mut self.0);
                SCOPE.with(|scope| *scope.borrow_mut() = outer);
            }
        }
        let _restore = Restore(SCOPE.with(|scope| scope.replace(self.0.clone())));
        work()
    }

    /// A guard of its own on this transaction's hold, for a worker that
    /// must keep the authority until it has finished, however long its
    /// caller waits for it (#968). `None` when the hold is already gone.
    pub(crate) fn guard(&self) -> Option<DisplayAuthority> {
        self.join()
    }

    /// A guard on this transaction's hold, while one of its guards is.
    fn join(&self) -> Option<DisplayAuthority> {
        self.0
            .upgrade()
            .map(|hold| DisplayAuthority { hold: Some(hold) })
    }
}

/// How long [`DisplayAuthority::release`] waits for the holder thread to
/// let the mutex go.
const RELEASE_WAIT: Duration = Duration::from_secs(1);

/// One ownership of the mutex by a holder thread, shared by every guard of
/// it; the holder thread releases the mutex when the last one goes.
struct Hold {
    release: Mutex<Option<mpsc::Sender<()>>>,
    released: Mutex<mpsc::Receiver<()>>,
}

impl Hold {
    /// Tells the holder thread to let the mutex go and waits, briefly,
    /// until it has.
    fn release_and_wait(&self) {
        let release = self
            .release
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(release) = release {
            let _ = release.send(());
            let _ = self
                .released
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .recv_timeout(RELEASE_WAIT);
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        // The holder thread releases the mutex once the sender is gone.
        drop(
            self.release
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }
}

/// This process holds the display authority until the guard, and every
/// other guard of the same hold, is released or dropped.
pub(crate) struct DisplayAuthority {
    hold: Option<Arc<Hold>>,
}

impl DisplayAuthority {
    /// Takes the authority for `writer`, waiting at most `longest`.
    /// Blocking. `None` when the writer goes on without it; the outcome is
    /// logged either way. A change in the transaction this thread runs in
    /// ([`Transaction::scope`]) joins its live hold
    /// ([`Acquired::AlreadyHeld`]) and keeps it alive until its own guard
    /// goes; any other change waits for the mutex.
    pub(crate) fn acquire(writer: Writer, longest: Duration) -> (Option<Self>, Acquired) {
        Self::acquire_in(writer, longest, &Transaction::default())
    }

    /// [`Self::acquire`] for a change of `transaction` (a rollback of what
    /// it changed): joins its hold while it is live.
    pub(crate) fn acquire_in(
        writer: Writer,
        longest: Duration,
        transaction: &Transaction,
    ) -> (Option<Self>, Acquired) {
        if let Some(joined) = transaction.join().or_else(|| Transaction::current().join()) {
            report(writer, Acquired::AlreadyHeld, Duration::ZERO, None);
            return (Some(joined), Acquired::AlreadyHeld);
        }
        let (ready_tx, ready_rx) = mpsc::sync_channel::<(platform::Waited, Duration)>(1);
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (released_tx, released_rx) = mpsc::sync_channel::<()>(1);
        let spawned = std::thread::Builder::new()
            .name("display-authority".to_string())
            .spawn(move || {
                let started = Instant::now();
                let mutex = match platform::open() {
                    Ok(mutex) => mutex,
                    Err(error) => {
                        let _ = ready_tx.send((platform::Waited::Failed(error), started.elapsed()));
                        return;
                    }
                };
                let waited = platform::wait(&mutex, longest);
                let owned = matches!(waited, platform::Waited::Owned { .. });
                if ready_tx.send((waited, started.elapsed())).is_err() || !owned {
                    if owned {
                        platform::release(&mutex);
                    }
                    return;
                }
                // Until the last guard of the hold is released or dropped.
                let _ = release_rx.recv();
                platform::release(&mutex);
                let _ = released_tx.send(());
            });
        let (waited, elapsed) = match spawned {
            Ok(_) => ready_rx.recv().unwrap_or_else(|_| {
                (
                    platform::Waited::Failed("the holder thread ended".to_string()),
                    Duration::ZERO,
                )
            }),
            Err(error) => (
                platform::Waited::Failed(format!("start the holder thread: {error}")),
                Duration::ZERO,
            ),
        };
        let (acquired, detail) = match waited {
            platform::Waited::Owned { abandoned } => {
                (Acquired::after_wait(elapsed, abandoned), None)
            }
            platform::Waited::TimedOut => (Acquired::TimedOut, None),
            platform::Waited::Failed(error) => (Acquired::Unavailable, Some(error)),
        };
        report(writer, acquired, elapsed, detail.as_deref());
        if !acquired.ordered() {
            return (None, acquired);
        }
        let hold = Arc::new(Hold {
            release: Mutex::new(Some(release_tx)),
            released: Mutex::new(released_rx),
        });
        (Some(Self { hold: Some(hold) }), acquired)
    }

    /// This hold's transaction, to hand to the changes that belong to it.
    pub(crate) fn transaction(&self) -> Transaction {
        Transaction(self.hold.as_ref().map_or_else(Weak::new, Arc::downgrade))
    }

    /// [`Self::acquire`] off the async executor.
    #[allow(
        clippy::disallowed_methods,
        reason = "the wait is bounded by `longest` and awaited to completion, as the Windows Pier's other blocking calls are"
    )]
    pub(crate) async fn acquire_async(
        writer: Writer,
        longest: Duration,
    ) -> (Option<Self>, Acquired) {
        Self::acquire_in_async(writer, longest, Transaction::default()).await
    }

    /// [`Self::acquire_in`] off the async executor.
    #[allow(
        clippy::disallowed_methods,
        reason = "the wait is bounded by `longest` and awaited to completion, as the Windows Pier's other blocking calls are"
    )]
    pub(crate) async fn acquire_in_async(
        writer: Writer,
        longest: Duration,
        transaction: Transaction,
    ) -> (Option<Self>, Acquired) {
        tokio::task::spawn_blocking(move || Self::acquire_in(writer, longest, &transaction))
            .await
            .unwrap_or((None, Acquired::Unavailable))
    }

    /// Runs `change` holding the authority for `writer` (or inside the
    /// live hold of the transaction its thread runs in), and lets it go as
    /// `change` ends. Blocking. For a change no outer holder covers: a live
    /// resize, a layout put back while streaming.
    pub(crate) fn while_held<T>(writer: Writer, change: impl FnOnce() -> T) -> T {
        Self::while_held_in(writer, &Transaction::default(), change)
    }

    /// [`Self::while_held`] for a change of `transaction`: a rollback as a
    /// lease it made drops joins its hold while it is live.
    pub(crate) fn while_held_in<T>(
        writer: Writer,
        transaction: &Transaction,
        change: impl FnOnce() -> T,
    ) -> T {
        let (authority, _) = Self::acquire_in(writer, writer.longest_wait(), transaction);
        let changed = change();
        if let Some(authority) = authority {
            authority.release();
        }
        changed
    }

    /// Lets this guard go; the last guard of the hold waits, briefly, until
    /// the holder thread has released the mutex, so a process that exits
    /// next does not leave it abandoned. Blocking.
    pub(crate) fn release(mut self) {
        if let Some(hold) = self.hold.take().and_then(Arc::into_inner) {
            hold.release_and_wait();
        }
    }
}

fn report(writer: Writer, acquired: Acquired, waited: Duration, detail: Option<&str>) {
    let waited_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
    match acquired {
        Acquired::Free | Acquired::AlreadyHeld => tracing::debug!(
            target: DISPLAY,
            writer = writer.token(),
            acquired = acquired.token(),
            waited_ms,
            "display authority taken"
        ),
        Acquired::AfterWait => tracing::info!(
            target: DISPLAY,
            writer = writer.token(),
            acquired = acquired.token(),
            waited_ms,
            "another process was changing the session's displays; this change waited for it to finish (#553)"
        ),
        Acquired::HolderDied => tracing::warn!(
            target: DISPLAY,
            writer = writer.token(),
            acquired = acquired.token(),
            waited_ms,
            "the process that was changing the session's displays ended without finishing; this change goes on after it (#553)"
        ),
        Acquired::TimedOut => tracing::warn!(
            target: DISPLAY,
            writer = writer.token(),
            acquired = acquired.token(),
            waited_ms,
            longest_ms = u64::try_from(writer.longest_wait().as_millis()).unwrap_or(u64::MAX),
            "another process kept changing the session's displays past this change's wait; going on without the display authority (#553)"
        ),
        Acquired::Unavailable => tracing::warn!(
            target: DISPLAY,
            writer = writer.token(),
            acquired = acquired.token(),
            error = detail.unwrap_or(""),
            "the display authority could not be opened; going on without it (#553)"
        ),
    }
}

#[cfg(windows)]
mod platform {
    use std::time::Duration;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, LocalFree, HANDLE, HLOCAL, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

    /// In the session's own namespace: the agent, its watchdog and the
    /// service's console replay all run in the session whose displays they
    /// change, and no other session can create or squat the name.
    const NAME: &str = "Local\\ArcenDisplayTopology";

    /// The name; a test process takes one of its own, never a running
    /// Pier's.
    fn name() -> String {
        if cfg!(test) {
            format!("{NAME}Test{}", std::process::id())
        } else {
            NAME.to_string()
        }
    }
    /// LocalSystem, Administrators and the interactive user may wait on and
    /// release it, whichever of them creates it.
    const SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;IU)";

    pub(super) enum Waited {
        Owned { abandoned: bool },
        TimedOut,
        Failed(String),
    }

    pub(super) struct Mutex(HANDLE);

    impl Drop for Mutex {
        fn drop(&mut self) {
            // SAFETY: this wrapper owns the handle CreateMutexW returned.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn open() -> Result<Mutex, String> {
        let sddl = wide(SDDL);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is NUL-terminated; the descriptor is LocalAlloc'd
        // and freed below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(|error| format!("display authority security descriptor: {error}"))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let wide_name = wide(&name());
        // SAFETY: `attributes` and `name` outlive the call; an existing
        // mutex of the name is opened rather than created.
        let created = unsafe { CreateMutexW(Some(&attributes), false, PCWSTR(wide_name.as_ptr())) };
        // SAFETY: allocated by the SDDL conversion above.
        unsafe {
            let _ = LocalFree(HLOCAL(descriptor.0));
        }
        created
            .map(Mutex)
            .map_err(|error| format!("open {}: {error}", name()))
    }

    pub(super) fn wait(mutex: &Mutex, longest: Duration) -> Waited {
        let millis = u32::try_from(longest.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: a live mutex handle owned by `mutex`.
        let result = unsafe { WaitForSingleObject(mutex.0, millis) };
        if result == WAIT_OBJECT_0 {
            Waited::Owned { abandoned: false }
        } else if result == WAIT_ABANDONED {
            Waited::Owned { abandoned: true }
        } else if result == WAIT_TIMEOUT {
            Waited::TimedOut
        } else {
            Waited::Failed(format!(
                "wait for the display authority: {}",
                std::io::Error::last_os_error()
            ))
        }
    }

    pub(super) fn release(mutex: &Mutex) {
        // SAFETY: called on the thread that owns the mutex.
        unsafe {
            let _ = ReleaseMutex(mutex.0);
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use std::time::Duration;

    #[allow(dead_code)]
    pub(super) enum Waited {
        Owned { abandoned: bool },
        TimedOut,
        Failed(String),
    }

    pub(super) struct Mutex;

    pub(super) fn open() -> Result<Mutex, String> {
        Err("the display authority is only available on Windows".to_string())
    }

    pub(super) fn wait(_mutex: &Mutex, _longest: Duration) -> Waited {
        Waited::TimedOut
    }

    pub(super) fn release(_mutex: &Mutex) {}
}

#[cfg(all(test, windows))]
pub(crate) mod test_support {
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    /// Tests that take the authority run one at a time: it is one per
    /// process.
    pub(crate) fn serial() -> MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether some thread holds the mutex now, as another process would
    /// find it: a thread of its own tries to take it without waiting.
    pub(crate) fn held() -> bool {
        std::thread::spawn(|| {
            let mutex = super::platform::open().expect("open the display authority");
            match super::platform::wait(&mutex, Duration::ZERO) {
                super::platform::Waited::Owned { .. } => {
                    super::platform::release(&mutex);
                    false
                }
                super::platform::Waited::TimedOut => true,
                super::platform::Waited::Failed(error) => panic!("{error}"),
            }
        })
        .join()
        .expect("probe thread")
    }

    /// Waits up to `longest` for every holder to let it go.
    pub(crate) fn released_within(longest: Duration) -> bool {
        let started = std::time::Instant::now();
        while held() {
            if started.elapsed() > longest {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_change_holds_the_authority_until_it_ends_and_lets_it_go() {
        let _serial = test_support::serial();
        assert!(!test_support::held());
        let held_during = DisplayAuthority::while_held(Writer::Restore, test_support::held);
        assert!(held_during, "another process waits while the change runs");
        assert!(test_support::released_within(Duration::from_secs(2)));
    }

    /// A rollback that joined the apply's hold keeps the authority until it
    /// ends, even when the apply lets its own guard go meanwhile.
    #[test]
    fn a_change_inside_a_hold_keeps_it_after_the_outer_holder_lets_go() {
        let _serial = test_support::serial();
        let (outer, acquired) = DisplayAuthority::acquire(Writer::Apply, Duration::from_secs(1));
        assert!(acquired.ordered());
        let outer = outer.expect("the apply holds the authority");
        let transaction = outer.transaction();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let rollback = std::thread::spawn(move || {
            DisplayAuthority::while_held_in(Writer::Restore, &transaction, || {
                started_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                test_support::held()
            })
        });
        started_rx.recv().unwrap();
        outer.release();
        go_tx.send(()).unwrap();
        assert!(
            rollback.join().unwrap(),
            "the rollback still runs under the authority after the apply let go"
        );
        assert!(test_support::released_within(Duration::from_secs(2)));
    }

    /// A hold whose last guard is gone is never joined: the next change
    /// waits for the mutex itself, even while the holder thread is still
    /// letting it go.
    #[test]
    fn a_hold_whose_guards_are_gone_is_never_joined_again() {
        let _serial = test_support::serial();
        for _ in 0..50 {
            let (outer, _) = DisplayAuthority::acquire(Writer::Apply, Duration::from_secs(1));
            let outer = outer.expect("the apply holds the authority");
            let transaction = outer.transaction();
            drop(outer);
            let (again, acquired) =
                DisplayAuthority::acquire_in(Writer::Restore, Duration::from_secs(2), &transaction);
            assert_ne!(acquired, Acquired::AlreadyHeld);
            again.expect("the rollback takes the authority").release();
        }
        assert!(test_support::released_within(Duration::from_secs(2)));
    }

    /// Being in the same process is not belonging to the transaction: a
    /// change handed no transaction, and not running in one, waits for the
    /// mutex while another transaction holds it, on another thread or on
    /// the holder's own.
    #[test]
    fn a_change_outside_the_transaction_never_joins_its_hold() {
        let _serial = test_support::serial();
        let (outer, _) = DisplayAuthority::acquire(Writer::Apply, Duration::from_secs(1));
        let outer = outer.expect("the apply holds the authority");
        let elsewhere = std::thread::spawn(|| {
            DisplayAuthority::acquire(Writer::Apply, Duration::from_millis(100))
        })
        .join()
        .unwrap();
        assert!(elsewhere.0.is_none());
        assert_eq!(elsewhere.1, Acquired::TimedOut);
        let (here, acquired) =
            DisplayAuthority::acquire(Writer::Restore, Duration::from_millis(100));
        assert!(here.is_none());
        assert_eq!(acquired, Acquired::TimedOut);
        // In its scope, the same change joins.
        let (joined, acquired) = outer
            .transaction()
            .scope(|| DisplayAuthority::acquire(Writer::Restore, Duration::from_millis(100)));
        assert_eq!(acquired, Acquired::AlreadyHeld);
        joined.expect("a change in the transaction joins").release();
        // The scope ends with its work.
        assert!(Transaction::current().join().is_none());
        outer.release();
        assert!(test_support::released_within(Duration::from_secs(2)));
    }
}
