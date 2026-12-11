// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The agent's first contact with Core Audio and `VideoToolbox`, on a thread
//! of its own (#597). The decisions are shared
//! (`arcen_session::native_warmup`); this is the thread, the clock and the
//! exit.
//!
//! `VTCompressionSessionCreate` reaches Core Audio: on macOS 26 it creates a
//! reactions observer that enumerates capture devices, and the process's
//! first Core Audio call connects it to `coreaudiod`
//! (`HALC_ProxySystem`). With `coreaudiod` wedged that call does not return.
//! The agent used to probe the encoder on its main thread before it
//! registered with the network service, so a login window whose Core Audio
//! was stuck was never served and every Deck was told nobody was logged in.
//! Reproduced on a lab Mac by stopping `coreaudiod` and restarting the
//! login window's agent.
//!
//! Now the agent registers first. [`start`] makes the first Core Audio
//! contact and the encoder probe here; a Deck waits for them at most
//! `DECK_WAIT` ([`ready_for_deck`]) before anything of its session touches
//! Core Audio or `VideoToolbox`, and is refused with a reason when they do
//! not answer. The [`spawn_watchdog`] thread replaces an agent whose warm-up
//! stays stuck, or whose executor stopped after Core Audio restarted under
//! it, with `_exit`, because the stuck thread may hold the locks an orderly
//! exit's handlers take. Only the agent starts it, because launchd starts a
//! fresh agent, and an agent whose watchdog cannot start is replaced before
//! it admits a Deck ([`replace_without_watchdog`]); `serve` has nothing that
//! would restart it, so its Decks are told that someone has to
//! ([`recovery`]).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arcen_session::native_warmup::{
    AgentHealth, DECK_WAIT, DeckVerdict, Heartbeat, Recovery, Replacement, Warmup, WarmupStalled,
};

use crate::session::EncoderCapabilityEvidence;

static WARMUP: OnceLock<Warmup<EncoderCapabilityEvidence>> = OnceLock::new();
static HEARTBEAT: OnceLock<Heartbeat> = OnceLock::new();
/// Set once the watchdog thread runs: only then is a stuck process replaced.
static WATCHDOG_RUNNING: AtomicBool = AtomicBool::new(false);

/// Exit status that has launchd start a fresh agent, as every other
/// restart of the agent uses.
const REPLACE_STATUS: i32 = 75;

/// How often the watchdog reads the agent's health.
const WATCHDOG_PERIOD: Duration = Duration::from_secs(1);

/// Starts the warm-up on its own thread, once per process; later calls
/// return at once.
pub fn start() {
    let mut first = false;
    let warmup = WARMUP.get_or_init(|| {
        first = true;
        Warmup::new(Instant::now())
    });
    if !first {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("arcen-media-warmup".to_owned())
        .spawn(move || {
            // Core Audio first, on purpose: whichever call is the process's
            // first connects it to `coreaudiod`, and it must be this thread's,
            // never a session's on the agent's executor.
            let output_running = crate::audio::output_is_running();
            let evidence = crate::session::encoder_capabilities();
            let took = warmup.finish(evidence, Instant::now());
            println!(
                "media warm-up answered in {} ms: h264={} hevc={} main10={} 4:4:4={} \
                 output_running={output_running}",
                took.as_millis(),
                evidence.h264,
                evidence.hevc,
                evidence.main10,
                evidence.chroma_444,
            );
        });
    if let Err(error) = spawned {
        // Without the thread there is no warm-up to wait for: answer now,
        // and every Deck is told the encoder is unavailable.
        warmup.finish(EncoderCapabilityEvidence::unavailable(), Instant::now());
        tracing::error!(
            target: arcen_telemetry::names::target::MEDIA,
            %error,
            "the media warm-up thread could not be started; no Deck can be served"
        );
    }
}

/// What the encoder can do, once the warm-up has answered; waits at most
/// `DECK_WAIT` for it.
///
/// # Errors
///
/// Returns [`WarmupStalled`] when the warm-up has not answered in time.
pub async fn ready_for_deck() -> Result<EncoderCapabilityEvidence, WarmupStalled> {
    start();
    match WARMUP.get() {
        Some(warmup) => ready_with(warmup, DECK_WAIT, recovery()).await,
        None => Ok(EncoderCapabilityEvidence::unavailable()),
    }
}

/// Whether this process is replaced when its warm-up does not answer: only
/// once [`spawn_watchdog`] runs, which only the agent starts.
#[must_use]
pub fn recovery() -> Recovery {
    if WATCHDOG_RUNNING.load(Ordering::Acquire) {
        Recovery::SelfReplacing
    } else {
        Recovery::Manual
    }
}

async fn ready_with<T: Clone>(
    warmup: &Warmup<T>,
    wait: Duration,
    recovery: Recovery,
) -> Result<T, WarmupStalled> {
    let arrived = Instant::now();
    let mut waited = false;
    loop {
        match warmup.deck_verdict(arrived, Instant::now(), wait, recovery) {
            DeckVerdict::Serve(value) => {
                if waited {
                    println!(
                        "a Deck waited {} ms for the media warm-up",
                        arrived.elapsed().as_millis()
                    );
                }
                return Ok(value);
            }
            DeckVerdict::Refuse(stalled) => return Err(stalled),
            DeckVerdict::Wait(pause) => {
                waited = true;
                tokio::time::sleep(pause).await;
            }
        }
    }
}

fn heartbeat() -> &'static Heartbeat {
    HEARTBEAT.get_or_init(|| Heartbeat::new(Instant::now()))
}

/// The agent's executor turned; called from a task on it.
pub fn beat() {
    heartbeat().beat(Instant::now());
}

/// Starts the thread that replaces a wedged agent. Only for a process that
/// launchd starts again: nothing restarts one that exits otherwise.
///
/// # Errors
///
/// Returns the error when the thread cannot be started.
pub fn spawn_watchdog() -> std::io::Result<()> {
    beat();
    let spawned = std::thread::Builder::new()
        .name("arcen-agent-watchdog".to_owned())
        .spawn(|| {
            loop {
                std::thread::sleep(WATCHDOG_PERIOD);
                let now = Instant::now();
                let health = AgentHealth {
                    warmup_running_for: WARMUP.get().and_then(|warmup| warmup.running_for(now)),
                    restart_requested: crate::audio::core_audio_connection_stale(),
                    executor_silent_for: heartbeat().silent_for(now),
                };
                if let Some(replacement) = arcen_session::native_warmup::replacement(health) {
                    replace(replacement);
                }
            }
        })
        .map(drop);
    if spawned.is_ok() {
        WATCHDOG_RUNNING.store(true, Ordering::Release);
    }
    spawned
}

/// Replaces an agent whose watchdog thread could not be started, before it
/// admits any Deck: without the watchdog a stuck hand-back step would wait
/// forever (R4-07). Only for the agent, which launchd starts again.
pub fn replace_without_watchdog(error: &std::io::Error) -> ! {
    // Logged here too: the thread `exit_for_replacement` logs from may fail
    // to start for the same reason, and a tracing event only queues.
    tracing::error!(
        target: arcen_telemetry::names::target::SESSION,
        %error,
        "the agent watchdog could not be started; exiting for replacement"
    );
    exit_for_replacement(format!("the agent watchdog could not be started: {error}"))
}

fn replace(replacement: Replacement) -> ! {
    exit_for_replacement(replacement.to_string())
}

/// Replaces an agent whose hand-back step `step` has not finished in
/// `waited`, through the same exit as a stalled warm-up: launchd starts a
/// fresh agent, and the lock guard, still armed, locks the session and gives
/// the desk back when this one is gone (ADR 0025). Returns `false`, and the
/// caller keeps waiting, when nothing would restart this process: only the
/// agent runs the watchdog ([`recovery`]).
#[must_use]
pub fn replace_for_stuck_hand_back(step: &str, waited: Duration) -> bool {
    if recovery() != Recovery::SelfReplacing {
        return false;
    }
    exit_for_replacement(format!(
        "the hand-back step {step} has not finished in {} s",
        waited.as_secs()
    ))
}

fn exit_for_replacement(reason: String) -> ! {
    // The diagnostic is written on a thread of its own: a stderr nobody
    // reads, or a writer stuck behind the wedged thread, must not hold up the
    // exit (R3-01). Without that thread the agent exits unlogged.
    let _ = std::thread::Builder::new()
        .name("arcen-agent-replace-log".to_owned())
        .spawn(move || {
            tracing::error!(
                target: arcen_telemetry::names::target::SESSION,
                %reason,
                "the agent replaces itself"
            );
            eprintln!("agent: {reason}; exiting now so launchd starts a fresh agent");
        });
    // A moment for the structured log's writer thread.
    std::thread::sleep(Duration::from_millis(250));
    // SAFETY: `_exit` takes a plain status and never returns. It is chosen
    // over `exit` on purpose: atexit handlers and static destructors would
    // run while the stuck thread may hold the Core Audio locks they take,
    // and the process would then never end.
    unsafe { libc::_exit(REPLACE_STATUS) }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_deck_is_refused_when_the_warm_up_does_not_answer() {
        let warmup: Warmup<u8> = Warmup::new(Instant::now());
        let started = Instant::now();
        let refused = ready_with(&warmup, Duration::from_millis(60), Recovery::SelfReplacing).await;
        assert!(refused.is_err(), "{refused:?}");
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert!(started.elapsed() < Duration::from_secs(5), "bounded");
    }

    /// The review of #597: `serve` gates its Decks on the warm-up too, but
    /// nothing replaces or restarts it, so it must not promise a restart.
    #[tokio::test]
    async fn a_process_without_the_watchdog_tells_the_deck_to_restart_it() {
        // This test process, like `serve`, never starts the watchdog.
        assert_eq!(recovery(), Recovery::Manual);
        let warmup: Warmup<u8> = Warmup::new(Instant::now());
        let stalled = ready_with(&warmup, Duration::from_millis(20), recovery())
            .await
            .expect_err("refused");
        assert_eq!(
            stalled.deck_reason(),
            arcen_session::native_warmup::DECK_REASON_NEEDS_RESTART
        );
        assert!(
            !stalled.to_string().contains("replaces itself"),
            "{stalled}"
        );
    }

    #[tokio::test]
    async fn a_deck_is_served_when_the_warm_up_answers_while_it_waits() {
        let warmup = std::sync::Arc::new(Warmup::new(Instant::now()));
        let answering = std::sync::Arc::clone(&warmup);
        let answer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            answering.finish(7_u8, Instant::now());
        });
        assert_eq!(
            ready_with(&warmup, Duration::from_secs(5), Recovery::Manual).await,
            Ok(7)
        );
        answer.join().expect("answered");
    }
}
