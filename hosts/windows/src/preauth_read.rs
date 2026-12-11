// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Native host reads the broker makes before a Deck signs in, shared by
//! every connection that arrives while one runs (#799 R4-08).
//!
//! The multi-monitor offer needs the physical outputs (DXGI, CCD, display
//! modes) and, with IddCx, the driver's strict readiness (`DeviceIoControl`).
//! Both were read again for every connection, before its password prompt:
//! concurrent sign-ins each repeated the read, and a slow driver held the
//! prompt for as long as the read took. The policy is the shared
//! [`arcen_session::preauth_snapshot`] (one read at a time, a fresh reading
//! reused, a recent good reading served when a new one is late), as on the
//! Linux Pier; this module only runs the read on a blocking worker and wakes
//! the sign-ins that wait for it. The signed-in session still reads its
//! outputs itself, so a reading served here only shapes the offer.

use std::time::{Duration, Instant};

use arcen_session::preauth_snapshot::{PreauthSnapshot, SnapshotRead};

use crate::logging::DISPLAY;

/// One pre-authentication host read: its readings, the sign-ins waiting
/// for it, and its two bounds.
pub(crate) struct PreauthRead<T, E> {
    snapshot: PreauthSnapshot<T, E>,
    done: tokio::sync::Notify,
    /// How long a sign-in waits for a new reading.
    wait: Duration,
    /// How long the read may run before it is reported as overrunning; it
    /// keeps its slot until its worker exits.
    deadline: Duration,
}

impl<T, E> PreauthRead<T, E>
where
    T: Clone + Send + 'static,
    E: Clone + Send + 'static,
{
    /// A reading is served as it is for `reuse`, and as a fallback for a
    /// late read for at most `stale_limit` (a successful one only); a
    /// sign-in waits at most `wait`, and a read running past `deadline` is
    /// reported.
    pub(crate) const fn new(
        reuse: Duration,
        stale_limit: Duration,
        wait: Duration,
        deadline: Duration,
    ) -> Self {
        Self {
            snapshot: PreauthSnapshot::new(reuse, stale_limit),
            done: tokio::sync::Notify::const_new(),
            wait,
            deadline,
        }
    }

    /// The reading for one sign-in: a fresh one as it is; otherwise the one
    /// being read (started here, on a blocking worker, when this caller
    /// claims it), waited for within the wait; past that, the last good
    /// reading within the stale limit, else `not_read` with the reason.
    pub(crate) async fn read<F>(
        &'static self,
        what: &'static str,
        read: F,
        not_read: fn(String) -> E,
    ) -> Result<T, E>
    where
        F: FnOnce() -> Result<T, E> + Send + 'static,
    {
        // Registered before the snapshot is read, so a read finishing in
        // between still wakes this caller.
        let notified = self.done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        match self.snapshot.read(Instant::now()) {
            SnapshotRead::Fresh(reading) => return reading,
            SnapshotRead::Refresh { start: true } => self.spawn_refresh(what, read),
            SnapshotRead::Refresh { start: false } => {}
        }
        let _ = tokio::time::timeout(self.wait, notified).await;
        let now = Instant::now();
        if let Some(reading) = self.snapshot.fresh(now) {
            return reading;
        }
        if let Some(reading) = self.snapshot.stale(now) {
            tracing::info!(
                target: DISPLAY,
                what,
                wait_ms = self.wait.as_millis(),
                "a pre-sign-in host read was late; this sign-in is offered the last reading"
            );
            return Ok(reading);
        }
        Err(not_read(format!(
            "{what}: not read within {} ms before sign-in",
            self.wait.as_millis()
        )))
    }

    /// Runs the claimed read on a blocking worker, which owns the slot
    /// until it exits: a read that overruns the deadline (a hung driver) is
    /// reported and still holds the slot, so no second native read starts
    /// beside it while sign-ins are served the last good reading or none.
    /// A read that fails to finish (a panic) gives its slot back and wakes
    /// the waiters, so the next sign-in reads again.
    #[allow(
        clippy::disallowed_methods,
        reason = "the worker is supervised to its exit: its handle is awaited past the deadline and only then is its slot given back"
    )]
    fn spawn_refresh<F>(&'static self, what: &'static str, read: F)
    where
        F: FnOnce() -> Result<T, E> + Send + 'static,
    {
        tokio::spawn(async move {
            let mut claim = Claim {
                owner: self,
                completed: false,
            };
            let mut worker = tokio::task::spawn_blocking(read);
            let finished = match tokio::time::timeout(self.deadline, &mut worker).await {
                Ok(finished) => finished,
                Err(_) => {
                    tracing::warn!(
                        target: DISPLAY,
                        what,
                        deadline_ms = self.deadline.as_millis(),
                        "a pre-sign-in host read overran its deadline; no new read starts until it ends"
                    );
                    worker.await
                }
            };
            match finished {
                Ok(reading) => {
                    claim.owner.snapshot.complete(Instant::now(), reading);
                    claim.completed = true;
                    claim.owner.done.notify_waiters();
                }
                Err(error) => tracing::warn!(
                    target: DISPLAY,
                    what,
                    %error,
                    "a pre-sign-in host read did not finish; the next sign-in reads again"
                ),
            }
        });
    }
}

/// The slot of a claimed read: given back, and its waiters woken, unless
/// the read completed.
struct Claim<T: Clone + 'static, E: Clone + 'static> {
    owner: &'static PreauthRead<T, E>,
    completed: bool,
}

impl<T: Clone + 'static, E: Clone + 'static> Drop for Claim<T, E> {
    fn drop(&mut self) {
        if !self.completed {
            self.owner.snapshot.abandon();
            self.owner.done.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn concurrent_sign_ins_share_one_read() {
        static READ: PreauthRead<u32, String> = PreauthRead::new(
            Duration::from_secs(5),
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::from_secs(10),
        );
        static READS: AtomicUsize = AtomicUsize::new(0);
        let slow = || -> Result<u32, String> {
            READS.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            Ok(7)
        };
        let readings = tokio::join!(
            READ.read("the outputs", slow, String::from),
            READ.read("the outputs", slow, String::from),
        );
        assert_eq!(readings, (Ok(7), Ok(7)));
        // A fresh reading is served as it is.
        assert_eq!(READ.read("the outputs", slow, String::from).await, Ok(7));
        assert_eq!(READS.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_late_read_does_not_hold_the_sign_in() {
        static READ: PreauthRead<u32, String> = PreauthRead::new(
            Duration::from_secs(5),
            Duration::ZERO,
            Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let hung = || -> Result<u32, String> {
            std::thread::sleep(Duration::from_millis(500));
            Ok(1)
        };
        let started = Instant::now();
        let reading = READ.read("IddCx readiness", hung, String::from).await;
        assert!(started.elapsed() < Duration::from_millis(400));
        assert_eq!(
            reading,
            Err("IddCx readiness: not read within 50 ms before sign-in".to_owned())
        );
    }

    #[tokio::test]
    async fn an_overrunning_read_keeps_its_slot_until_it_exits() {
        static READ: PreauthRead<u32, String> = PreauthRead::new(
            Duration::from_secs(5),
            Duration::ZERO,
            Duration::from_millis(20),
            Duration::from_millis(50),
        );
        static READS: AtomicUsize = AtomicUsize::new(0);
        let hung = || -> Result<u32, String> {
            READS.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(400));
            Ok(3)
        };
        assert!(READ.read("the outputs", hung, String::from).await.is_err());
        // Past the deadline the native read still runs: a sign-in now must
        // not start a second one beside it.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(READ.read("the outputs", hung, String::from).await.is_err());
        assert_eq!(READS.load(Ordering::SeqCst), 1);
        // Once it exits its reading is served.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(READ.read("the outputs", hung, String::from).await, Ok(3));
        assert_eq!(READS.load(Ordering::SeqCst), 1);
    }
}
