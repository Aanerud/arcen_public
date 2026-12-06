// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A desktop agent's first contact with its native media stack, kept off
//! the path that registers the agent and serves Decks (#597).
//!
//! The first video encoder a process creates can wait on system services
//! the agent does not own. Measured on a macOS Pier: `VTCompressionSession`
//! creation enumerates capture devices, which makes the process's first
//! Core Audio connection, and with `coreaudiod` wedged that call never
//! returned. The agent made it on its main thread before it registered, so
//! no Deck reached the login window and the network service told every Deck
//! that nobody was logged in.
//!
//! So the agent registers first and warms its media stack on a thread of
//! its own ([`Warmup`]). A Deck that arrives meanwhile waits at most
//! [`DECK_WAIT`] ([`Warmup::deck_verdict`]) and is then refused; nothing
//! else of its session (no sound device read, no encoder) starts before the
//! warm-up has answered. A warm-up still running after [`REPLACE_AFTER`]
//! makes a supervised agent replace itself ([`replacement`]): the stuck call
//! cannot be cancelled, and a fresh process meets the media services as they
//! are now. The same decision replaces an agent whose executor stopped
//! turning ([`Heartbeat`]) after it learned that its media services had
//! restarted under it: the restart that would wait for its sessions to end
//! can then never run.
//!
//! What the refusal promises depends on [`Recovery`]: only a process that a
//! watchdog replaces and a supervisor restarts may tell the Deck that the
//! host restarts the encoder by itself ([`DECK_REASON_SELF_RESTART`]). A
//! process nobody restarts, such as one an operator runs in the foreground,
//! says that someone has to ([`DECK_REASON_NEEDS_RESTART`]).
//!
//! Every wait here is bounded; the platform supplies the clock, the native
//! work and the exit.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a Deck that arrives during the warm-up waits for it.
pub const DECK_WAIT: Duration = Duration::from_secs(8);

/// How long a warm-up may run before the agent replaces itself.
///
/// A healthy warm-up takes well under a second; a cold boot's media
/// services answer within seconds. Long enough that a slow start is not
/// cut short, short enough that an agent wedged in a native call is gone
/// within a minute.
pub const REPLACE_AFTER: Duration = Duration::from_secs(60);

/// How long an agent's executor may stay silent, once its media services
/// are known to have restarted under it, before the agent replaces itself.
pub const EXECUTOR_STALL: Duration = Duration::from_secs(20);

/// How often a waiting Deck looks at the warm-up again.
pub const POLL: Duration = Duration::from_millis(100);

/// What a Deck refused by [`DeckVerdict::Refuse`] is told when the process
/// replaces itself ([`Recovery::SelfReplacing`]). Both reasons fit a
/// WebSocket close frame (123 bytes) and say what the person can do.
pub const DECK_REASON_SELF_RESTART: &str = "The host's video encoder is not answering; the host restarts it by itself. Reconnect in a minute.";

/// What a Deck refused by [`DeckVerdict::Refuse`] is told when nothing
/// restarts the process ([`Recovery::Manual`]).
pub const DECK_REASON_NEEDS_RESTART: &str = "The host's video encoder is not answering. Restart Arcen or the audio service on the host, then reconnect.";

/// Whether anything replaces a process whose warm-up does not answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// A watchdog replaces the process ([`replacement`]) and a supervisor
    /// starts a fresh one.
    SelfReplacing,
    /// Nothing does: someone has to restart it, or the media services
    /// have to come back.
    Manual,
}

/// A finished warm-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished<T> {
    /// What the warm-up found.
    pub value: T,
    /// How long it ran.
    pub took: Duration,
}

/// One process's warm-up: started once, finished at most once.
#[derive(Debug)]
pub struct Warmup<T> {
    started: Instant,
    finished: Mutex<Option<Finished<T>>>,
}

impl<T: Clone> Warmup<T> {
    /// A warm-up that started at `started`.
    #[must_use]
    pub const fn new(started: Instant) -> Self {
        Self {
            started,
            finished: Mutex::new(None),
        }
    }

    /// Records the warm-up's answer at `now`; the first answer stands.
    /// Returns how long the warm-up ran.
    pub fn finish(&self, value: T, now: Instant) -> Duration {
        let took = now.saturating_duration_since(self.started);
        let mut finished = self.finished.lock().unwrap_or_else(PoisonError::into_inner);
        if finished.is_none() {
            *finished = Some(Finished { value, took });
        }
        took
    }

    /// The answer, once there is one.
    #[must_use]
    pub fn finished(&self) -> Option<Finished<T>> {
        self.finished
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// How long the warm-up has been running at `now`; `None` once it
    /// answered.
    #[must_use]
    pub fn running_for(&self, now: Instant) -> Option<Duration> {
        self.finished()
            .is_none()
            .then(|| now.saturating_duration_since(self.started))
    }

    /// What to do with a Deck that arrived at `arrived`, at `now`, when it
    /// may wait `wait` in all, in a process recovered as `recovery` says.
    #[must_use]
    pub fn deck_verdict(
        &self,
        arrived: Instant,
        now: Instant,
        wait: Duration,
        recovery: Recovery,
    ) -> DeckVerdict<T> {
        if let Some(finished) = self.finished() {
            return DeckVerdict::Serve(finished.value);
        }
        let waited = now.saturating_duration_since(arrived);
        if waited >= wait {
            return DeckVerdict::Refuse(WarmupStalled {
                running_for: now.saturating_duration_since(self.started),
                recovery,
            });
        }
        DeckVerdict::Wait(wait.saturating_sub(waited).min(POLL))
    }
}

/// What a Deck that arrived during the warm-up gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeckVerdict<T> {
    /// The warm-up answered: serve the Deck with what it found.
    Serve(T),
    /// Look again after this long.
    Wait(Duration),
    /// The Deck waited its fill: refuse it.
    Refuse(WarmupStalled),
}

/// A warm-up that has not answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarmupStalled {
    /// How long it has been running.
    pub running_for: Duration,
    /// Whether anything replaces the process.
    pub recovery: Recovery,
}

impl WarmupStalled {
    /// The Deck's close reason: it promises a restart only when one comes.
    #[must_use]
    pub const fn deck_reason(&self) -> &'static str {
        match self.recovery {
            Recovery::SelfReplacing => DECK_REASON_SELF_RESTART,
            Recovery::Manual => DECK_REASON_NEEDS_RESTART,
        }
    }
}

impl std::fmt::Display for WarmupStalled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the media stack has not answered its first video encoder in {} s; ",
            self.running_for.as_secs()
        )?;
        match self.recovery {
            Recovery::SelfReplacing => write!(
                formatter,
                "the agent replaces itself after {} s",
                REPLACE_AFTER.as_secs()
            ),
            Recovery::Manual => formatter.write_str(
                "nothing restarts this process by itself: restart it, or the host's audio \
                 service, if the media stack does not come back",
            ),
        }
    }
}

impl std::error::Error for WarmupStalled {}

/// When an agent's executor last turned, readable from any thread.
#[derive(Debug)]
pub struct Heartbeat {
    base: Instant,
    last_ms: AtomicU64,
}

impl Heartbeat {
    /// A heartbeat that last beat at `now`.
    #[must_use]
    pub const fn new(now: Instant) -> Self {
        Self {
            base: now,
            last_ms: AtomicU64::new(0),
        }
    }

    /// The executor turned at `now`.
    pub fn beat(&self, now: Instant) {
        let at =
            u64::try_from(now.saturating_duration_since(self.base).as_millis()).unwrap_or(u64::MAX);
        self.last_ms.fetch_max(at, Ordering::AcqRel);
    }

    /// How long the executor has been silent at `now`.
    #[must_use]
    pub fn silent_for(&self, now: Instant) -> Duration {
        let last = self.base + Duration::from_millis(self.last_ms.load(Ordering::Acquire));
        now.saturating_duration_since(last)
    }
}

/// What a watchdog reads about its agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentHealth {
    /// [`Warmup::running_for`].
    pub warmup_running_for: Option<Duration>,
    /// The agent's media services restarted under it, so it has asked to
    /// be replaced once its sessions end.
    pub restart_requested: bool,
    /// [`Heartbeat::silent_for`].
    pub executor_silent_for: Duration,
}

/// Why an agent replaces itself now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replacement {
    /// The warm-up has run [`REPLACE_AFTER`] without an answer.
    WarmupStalled {
        /// How long it has run.
        running_for: Duration,
    },
    /// The agent asked to be replaced and its executor has been silent for
    /// [`EXECUTOR_STALL`]: the restart that waits for its sessions cannot
    /// run.
    ExecutorStalled {
        /// How long the executor has been silent.
        silent_for: Duration,
    },
}

impl std::fmt::Display for Replacement {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WarmupStalled { running_for } => write!(
                formatter,
                "the media stack has not answered its first video encoder in {} s",
                running_for.as_secs()
            ),
            Self::ExecutorStalled { silent_for } => write!(
                formatter,
                "the media services restarted under this agent and its executor has been stuck \
                 for {} s",
                silent_for.as_secs()
            ),
        }
    }
}

/// Whether the agent must replace itself now, and why.
#[must_use]
pub fn replacement(health: AgentHealth) -> Option<Replacement> {
    if let Some(running_for) = health
        .warmup_running_for
        .filter(|running_for| *running_for >= REPLACE_AFTER)
    {
        return Some(Replacement::WarmupStalled { running_for });
    }
    (health.restart_requested && health.executor_silent_for >= EXECUTOR_STALL).then_some(
        Replacement::ExecutorStalled {
            silent_for: health.executor_silent_for,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_deck_is_served_once_the_warm_up_answers() {
        let start = Instant::now();
        let warmup = Warmup::new(start);
        assert_eq!(
            warmup.deck_verdict(start, start + SECOND, DECK_WAIT, Recovery::SelfReplacing),
            DeckVerdict::Wait(POLL)
        );
        assert_eq!(warmup.finish("hevc", start + 2 * SECOND), 2 * SECOND);
        assert_eq!(
            warmup.deck_verdict(start, start + 3 * SECOND, DECK_WAIT, Recovery::Manual),
            DeckVerdict::Serve("hevc")
        );
        // The first answer stands.
        warmup.finish("none", start + 4 * SECOND);
        assert_eq!(
            warmup.finished(),
            Some(Finished {
                value: "hevc",
                took: 2 * SECOND
            })
        );
        assert_eq!(warmup.running_for(start + 5 * SECOND), None);
    }

    #[test]
    fn a_deck_waits_a_bounded_time_and_is_told_why() {
        let start = Instant::now();
        let warmup: Warmup<()> = Warmup::new(start);
        let arrived = start + 30 * SECOND;
        assert_eq!(
            warmup.deck_verdict(
                arrived,
                arrived + Duration::from_millis(7_960),
                DECK_WAIT,
                Recovery::SelfReplacing
            ),
            DeckVerdict::Wait(Duration::from_millis(40))
        );
        let stalled = |recovery| {
            let refused = warmup.deck_verdict(arrived, arrived + DECK_WAIT, DECK_WAIT, recovery);
            let DeckVerdict::Refuse(stalled) = refused else {
                panic!("refused after its wait: {refused:?}");
            };
            assert_eq!(stalled.running_for, 30 * SECOND + DECK_WAIT);
            assert!(stalled.to_string().contains("38 s"));
            assert!(
                stalled.deck_reason().len() <= 123,
                "fits a close frame: {}",
                stalled.deck_reason().len()
            );
            stalled
        };
        let supervised = stalled(Recovery::SelfReplacing);
        assert!(supervised.deck_reason().contains("restarts it by itself"));
        assert!(
            supervised
                .to_string()
                .contains("replaces itself after 60 s")
        );
    }

    #[test]
    fn a_process_nobody_restarts_never_promises_a_restart() {
        // `serve` in the foreground: no watchdog replaces it and no
        // supervisor starts it again, so neither the Deck nor the log may
        // say that it restarts itself.
        let start = Instant::now();
        let warmup: Warmup<()> = Warmup::new(start);
        let refused = warmup.deck_verdict(start, start + DECK_WAIT, DECK_WAIT, Recovery::Manual);
        let DeckVerdict::Refuse(stalled) = refused else {
            panic!("refused after its wait: {refused:?}");
        };
        let deck = stalled.deck_reason();
        assert!(deck.len() <= 123, "fits a close frame: {}", deck.len());
        assert!(!deck.contains("by itself"), "{deck}");
        assert!(deck.contains("Restart"), "{deck}");
        let log = stalled.to_string();
        assert!(!log.contains("replaces itself"), "{log}");
        assert!(log.contains("nothing restarts this process"), "{log}");
    }

    #[test]
    fn a_stalled_warm_up_replaces_the_agent() {
        let healthy = AgentHealth {
            warmup_running_for: Some(Duration::from_secs(59)),
            restart_requested: false,
            executor_silent_for: Duration::ZERO,
        };
        assert_eq!(replacement(healthy), None);
        assert_eq!(
            replacement(AgentHealth {
                warmup_running_for: Some(REPLACE_AFTER),
                ..healthy
            }),
            Some(Replacement::WarmupStalled {
                running_for: REPLACE_AFTER
            })
        );
        assert_eq!(
            replacement(AgentHealth {
                warmup_running_for: None,
                ..healthy
            }),
            None
        );
    }

    #[test]
    fn a_stuck_executor_is_replaced_only_after_the_media_services_restarted() {
        let stuck = AgentHealth {
            warmup_running_for: None,
            restart_requested: false,
            executor_silent_for: 10 * EXECUTOR_STALL,
        };
        // A busy executor alone is not a reason: nothing says it is wedged.
        assert_eq!(replacement(stuck), None);
        let requested = AgentHealth {
            restart_requested: true,
            ..stuck
        };
        assert_eq!(
            replacement(requested),
            Some(Replacement::ExecutorStalled {
                silent_for: 10 * EXECUTOR_STALL
            })
        );
        assert_eq!(
            replacement(AgentHealth {
                executor_silent_for: Duration::from_secs(19),
                ..requested
            }),
            None
        );
    }

    #[test]
    fn the_heartbeat_reports_silence_from_the_last_beat() {
        let start = Instant::now();
        let heartbeat = Heartbeat::new(start);
        assert_eq!(heartbeat.silent_for(start + 3 * SECOND), 3 * SECOND);
        heartbeat.beat(start + 2 * SECOND);
        assert_eq!(heartbeat.silent_for(start + 3 * SECOND), SECOND);
        // A late beat from an older reading never moves it back.
        heartbeat.beat(start + SECOND);
        assert_eq!(heartbeat.silent_for(start + 5 * SECOND), 3 * SECOND);
    }
}
