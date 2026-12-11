// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! One persistent set of row-conversion threads, shared by every CPU
//! conversion that splits a frame into bands.
//!
//! The software H.264 session (BGRA to I420), the Windows FP16 CPU fallback
//! (scRGB or BGRA to I444P16) and the Linux ten-bit staging (RGB10 to
//! I444P16) all cut each frame into row bands and convert them at once.
//! Spawning a scoped thread per band per frame costs tens of microseconds a
//! thread, hundreds of thread starts a second at 60 fps, and lets the
//! scheduler place the threads anew every frame. A [`ConversionPool`] owns
//! its threads for as long as its encoder lives, and lends each frame's
//! borrowed jobs to them through `rayon`'s scope, which is safe code: this
//! crate stays free of `unsafe` here.

use std::error::Error;
use std::fmt::{Display, Formatter};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// The most threads one pool runs, the calling thread included: more never
/// paid on a measured host, and the bound keeps a mistaken request cheap.
pub const MAX_CONVERSION_THREADS: usize = 64;

/// A pool could not start its threads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversionPoolError(String);

impl Display for ConversionPoolError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "could not start the conversion threads: {}",
            self.0
        )
    }
}

impl Error for ConversionPoolError {}

/// Why one [`ConversionPool::run`] did not complete every job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversionJobError<E> {
    /// A job returned this error; with several, the first to finish wins.
    Failed(E),
    /// A job panicked. The pool survives and serves the next call.
    Panicked,
}

impl<E: Display> Display for ConversionJobError<E> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => error.fmt(formatter),
            Self::Panicked => formatter.write_str("a conversion worker panicked"),
        }
    }
}

impl<E: Error + 'static> Error for ConversionJobError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Failed(error) => Some(error),
            Self::Panicked => None,
        }
    }
}

/// Persistent threads that run one frame's band jobs at a time.
///
/// A pool of `n` threads is the calling thread plus `n - 1` workers that
/// sleep between frames. A pool of one thread has no workers and runs every
/// job on the caller, so a caller never needs a separate serial path.
pub struct ConversionPool {
    workers: Option<rayon::ThreadPool>,
    threads: usize,
}

impl std::fmt::Debug for ConversionPool {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConversionPool")
            .field("threads", &self.threads)
            .field("workers", &self.workers.is_some())
            .finish()
    }
}

impl ConversionPool {
    /// A pool that runs up to `threads` jobs at once (the caller's thread
    /// plus `threads - 1` workers named `arcen-<name>-<index>`), held to
    /// 1..=[`MAX_CONVERSION_THREADS`].
    ///
    /// # Errors
    ///
    /// The operating system refused a worker thread. A caller that can live
    /// without parallel conversion uses [`Self::serial`] instead.
    pub fn new(threads: usize, name: &str) -> Result<Self, ConversionPoolError> {
        let threads = threads.clamp(1, MAX_CONVERSION_THREADS);
        if threads == 1 {
            return Ok(Self::serial());
        }
        let name = name.to_owned();
        let workers = rayon::ThreadPoolBuilder::new()
            .num_threads(threads - 1)
            .thread_name(move |index| format!("arcen-{name}-{}", index + 1))
            .build()
            .map_err(|error| ConversionPoolError(error.to_string()))?;
        Ok(Self {
            workers: Some(workers),
            threads,
        })
    }

    /// A pool without workers: every job runs on the calling thread.
    #[must_use]
    pub const fn serial() -> Self {
        Self {
            workers: None,
            threads: 1,
        }
    }

    /// Jobs that run concurrently, the calling thread included.
    #[must_use]
    pub const fn threads(&self) -> usize {
        self.threads
    }

    /// Runs every job exactly once and returns when all have finished. The
    /// first job runs on the calling thread while the workers take the rest;
    /// more jobs than threads queue. Jobs may borrow the caller's frame and
    /// planes for this call only.
    ///
    /// # Errors
    ///
    /// The first [`ConversionJobError::Failed`] a job returned, or
    /// [`ConversionJobError::Panicked`]. Every job still ran or was
    /// unwound before this returns.
    pub fn run<'scope, J, E, I>(&self, jobs: I) -> Result<(), ConversionJobError<E>>
    where
        I: IntoIterator<Item = J>,
        J: FnOnce() -> Result<(), E> + Send + 'scope,
        E: Send + 'scope,
    {
        let outcome = Outcome::default();
        let mut jobs = jobs.into_iter();
        let Some(first) = jobs.next() else {
            return Ok(());
        };
        match &self.workers {
            None => {
                outcome.record(first);
                for job in jobs {
                    outcome.record(job);
                }
            }
            Some(workers) => workers.in_place_scope(|scope| {
                let outcome = &outcome;
                for job in jobs {
                    scope.spawn(move |_| outcome.record(job));
                }
                outcome.record(first);
            }),
        }
        outcome.finish()
    }
}

struct Outcome<E> {
    first_error: Mutex<Option<E>>,
    panicked: AtomicBool,
}

impl<E> Default for Outcome<E> {
    fn default() -> Self {
        Self {
            first_error: Mutex::new(None),
            panicked: AtomicBool::new(false),
        }
    }
}

impl<E> Outcome<E> {
    fn record(&self, job: impl FnOnce() -> Result<(), E>) {
        match catch_unwind(AssertUnwindSafe(job)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let mut first = self
                    .first_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if first.is_none() {
                    *first = Some(error);
                }
            }
            Err(_) => self.panicked.store(true, Ordering::Relaxed),
        }
    }

    fn finish(self) -> Result<(), ConversionJobError<E>> {
        if let Some(error) = self
            .first_error
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return Err(ConversionJobError::Failed(error));
        }
        if self.panicked.into_inner() {
            return Err(ConversionJobError::Panicked);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn every_job_runs_exactly_once_per_call() {
        let pool = ConversionPool::new(4, "test").unwrap();
        assert_eq!(pool.threads(), 4);
        for jobs in [0, 1, 2, 4, 9] {
            let counts: Vec<AtomicUsize> = (0..9).map(|_| AtomicUsize::new(0)).collect();
            for _ in 0..50 {
                pool.run((0..jobs).map(|index| {
                    let counts = &counts;
                    move || -> Result<(), ()> {
                        counts[index].fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    }
                }))
                .unwrap();
            }
            for (index, count) in counts.iter().enumerate() {
                let expected = if index < jobs { 50 } else { 0 };
                assert_eq!(count.load(Ordering::Relaxed), expected, "{jobs} jobs");
            }
        }
    }

    #[test]
    fn borrowed_mutable_bands_are_written_in_place() {
        let pool = ConversionPool::new(3, "test").unwrap();
        let mut data = vec![0u32; 30];
        pool.run(data.chunks_mut(10).zip(1u32..).map(|(band, value)| {
            move || -> Result<(), ()> {
                band.fill(value);
                Ok(())
            }
        }))
        .unwrap();
        assert!(data[..10].iter().all(|&v| v == 1));
        assert!(data[10..20].iter().all(|&v| v == 2));
        assert!(data[20..].iter().all(|&v| v == 3));
    }

    #[test]
    fn the_workers_persist_between_calls() {
        let pool = ConversionPool::new(3, "persist").unwrap();
        let names = Mutex::new(HashSet::new());
        for _ in 0..20 {
            let barrier = std::sync::Barrier::new(3);
            pool.run((0..3).map(|_| {
                let (names, barrier) = (&names, &barrier);
                move || -> Result<(), ()> {
                    // All three run at once: the caller and both workers.
                    barrier.wait();
                    let name = std::thread::current().name().map(str::to_owned);
                    names.lock().unwrap().insert(name);
                    Ok(())
                }
            }))
            .unwrap();
        }
        let names = names.into_inner().unwrap();
        let workers: HashSet<_> = names
            .iter()
            .flatten()
            .filter(|name| name.starts_with("arcen-persist-"))
            .collect();
        assert_eq!(workers.len(), 2, "{names:?}");
    }

    #[test]
    fn a_failing_or_panicking_job_is_an_error_and_the_pool_survives() {
        let pool = ConversionPool::new(2, "test").unwrap();
        let failed =
            pool.run((0..4).map(|index| move || if index == 2 { Err(index) } else { Ok(()) }));
        assert_eq!(failed, Err(ConversionJobError::Failed(2)));
        let panicked = pool.run((0..2).map(|index| {
            move || -> Result<(), ()> {
                assert_ne!(index, 1, "worker fails");
                Ok(())
            }
        }));
        assert_eq!(panicked, Err(ConversionJobError::Panicked));
        let ran = AtomicUsize::new(0);
        pool.run((0..2).map(|_| {
            let ran = &ran;
            move || -> Result<(), ()> {
                ran.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }))
        .unwrap();
        assert_eq!(ran.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_serial_pool_runs_every_job_on_the_caller() {
        for pool in [
            ConversionPool::serial(),
            ConversionPool::new(0, "x").unwrap(),
        ] {
            assert_eq!(pool.threads(), 1);
            let caller = std::thread::current().id();
            let ran = AtomicUsize::new(0);
            pool.run((0..3).map(|_| {
                let ran = &ran;
                move || -> Result<(), ()> {
                    assert_eq!(std::thread::current().id(), caller);
                    ran.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
            }))
            .unwrap();
            assert_eq!(ran.load(Ordering::Relaxed), 3);
        }
        assert_eq!(
            ConversionPool::new(1000, "x").unwrap().threads(),
            MAX_CONVERSION_THREADS
        );
    }
}
