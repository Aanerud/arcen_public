// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Why the Pier's service is stopping, and how long its departures may take
//! (shared `host_shutdown`, GAP-057).
//!
//! systemd sends `SIGTERM` for `systemctl stop` and for a host that is
//! shutting down alike. Only the host's shutdown puts the Pier on the
//! operating system's clock: the user sessions are ending anyway, a display
//! journal left behind is replayed when the Pier next starts, and a stop
//! that outlasts systemd's own limit is killed. So the cause is read once
//! from systemd (`is-system-running` says `stopping` only while the manager
//! is shutting down) and the shared policy bounds the departures by it. A
//! read that gives no answer is a requested stop, which keeps its full
//! limit: a host shutdown is never assumed.

use std::future::Future;
use std::time::{Duration, Instant};

use std::sync::OnceLock;

use arcen_session::host_shutdown::{DrainDeadline, SessionEndedBy, StopCause};
use tokio::process::Command;

const SYSTEMCTL: &str = "/usr/bin/systemctl";
/// What one question to the service manager may take.
const OBSERVE_BUDGET: Duration = Duration::from_secs(1);

/// The cause a service manager's `is-system-running` state gives.
pub(crate) fn cause_of_system_state(state: &str) -> StopCause {
    if state.trim() == "stopping" {
        StopCause::HostShutdown
    } else {
        StopCause::Requested
    }
}

/// Why the service is stopping, asked of systemd now (read-only, bounded).
pub(crate) async fn observe() -> StopCause {
    let mut command = Command::new(SYSTEMCTL);
    command
        .arg("is-system-running")
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    // The state is printed whatever the exit status: `stopping` exits 1.
    match tokio::time::timeout(OBSERVE_BUDGET, command.output()).await {
        Ok(Ok(output)) => cause_of_system_state(&String::from_utf8_lossy(&output.stdout)),
        _ => StopCause::Requested,
    }
}

/// The cause of this service's stop, once it is known. Set before any
/// attachment is told to stop, so an attachment that ends with the stop
/// reads it.
static RECORDED: OnceLock<StopCause> = OnceLock::new();

/// Records why the service is stopping; the first record stands.
pub(crate) fn record(cause: StopCause) {
    let _ = RECORDED.set(cause);
}

/// Why the service is stopping, if it is and the cause was read.
pub(crate) fn recorded() -> Option<StopCause> {
    RECORDED.get().copied()
}

/// How an attachment that ended with the service's stop is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopEnd {
    /// The operating system is shutting down.
    HostShutdown,
    /// The service was stopped, or its cause was not read: the operating
    /// system is not claimed to be shutting down.
    ServiceStopped,
}

/// The record for an attachment that ended with a stop whose cause is
/// `cause`: `host_shutdown` only on proof.
pub(crate) const fn stop_end(cause: Option<StopCause>) -> StopEnd {
    match cause {
        Some(StopCause::HostShutdown) => StopEnd::HostShutdown,
        Some(StopCause::Requested) | None => StopEnd::ServiceStopped,
    }
}

/// Who ended a session logind proved ended under a Deck: the host when it
/// is shutting down (the operating system signs its users out before it
/// stops services), the user otherwise.
pub(crate) const fn session_end_by(cause: StopCause) -> SessionEndedBy {
    match cause {
        StopCause::HostShutdown => SessionEndedBy::HostShutdown,
        StopCause::Requested => SessionEndedBy::SignOut,
    }
}

/// How long a wait of at most `wait` may take for this stop: the shared
/// deadline bounds a host shutdown; a requested stop keeps `wait`.
pub(crate) fn wait_for(
    cause: StopCause,
    deadline: DrainDeadline,
    now: Instant,
    wait: Duration,
) -> Duration {
    match cause {
        StopCause::Requested => wait,
        StopCause::HostShutdown => deadline.bound(now, wait),
    }
}

/// Runs a departure that has no limit of its own. On a host shutdown it is
/// abandoned at the shared deadline (`None`): what it left is replayed from
/// its journal at the next start. A requested stop waits for it, as before.
pub(crate) async fn within_departure<F: Future>(
    cause: StopCause,
    deadline: DrainDeadline,
    departure: F,
) -> Option<F::Output> {
    match cause {
        StopCause::Requested => Some(departure.await),
        StopCause::HostShutdown => {
            tokio::time::timeout(deadline.bound(Instant::now(), Duration::MAX), departure)
                .await
                .ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_session::host_shutdown::DEPARTURE_BUDGET;

    #[test]
    fn only_a_stopping_system_is_a_host_shutdown() {
        assert_eq!(cause_of_system_state("stopping\n"), StopCause::HostShutdown);
        for state in [
            "running\n",
            "degraded\n",
            "starting\n",
            "maintenance\n",
            "offline\n",
            "unknown\n",
            "",
            "garbage",
        ] {
            assert_eq!(
                cause_of_system_state(state),
                StopCause::Requested,
                "{state:?}"
            );
        }
    }

    #[test]
    fn the_service_stop_names_its_cause_as_the_operator_guide_documents() {
        assert_eq!(
            cause_of_system_state("stopping\n").service_stop_reason(),
            "host_shutdown"
        );
        assert_eq!(
            cause_of_system_state("running\n").service_stop_reason(),
            "clean_shutdown"
        );
    }

    #[test]
    fn a_requested_stop_keeps_its_limit_and_a_shutdown_is_cut_to_the_budget() {
        let now = Instant::now();
        let limit = Duration::from_secs(130);
        let requested = DrainDeadline::new(now, StopCause::Requested, limit);
        let shutdown = DrainDeadline::new(now, StopCause::HostShutdown, limit);
        assert_eq!(wait_for(StopCause::Requested, requested, now, limit), limit);
        assert_eq!(
            wait_for(StopCause::HostShutdown, shutdown, now, limit),
            DEPARTURE_BUDGET
        );
        // What the shutdown already spent comes off what is left.
        let later = now + Duration::from_secs(5);
        assert_eq!(
            wait_for(StopCause::HostShutdown, shutdown, later, limit),
            DEPARTURE_BUDGET - Duration::from_secs(5)
        );
        assert_eq!(
            wait_for(
                StopCause::HostShutdown,
                shutdown,
                now + DEPARTURE_BUDGET + Duration::from_secs(1),
                limit
            ),
            Duration::ZERO
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_abandons_a_departure_at_the_deadline_and_a_requested_stop_waits() {
        let slow = || async {
            tokio::time::sleep(Duration::from_secs(600)).await;
            7
        };
        let shutdown = DrainDeadline::new(
            Instant::now(),
            StopCause::HostShutdown,
            Duration::from_secs(130),
        );
        assert_eq!(
            within_departure(StopCause::HostShutdown, shutdown, slow()).await,
            None
        );
        let requested = DrainDeadline::new(
            Instant::now(),
            StopCause::Requested,
            Duration::from_secs(130),
        );
        assert_eq!(
            within_departure(StopCause::Requested, requested, slow()).await,
            Some(7)
        );
        // A departure that finishes in time is its own result.
        let quick = async { 1 };
        assert_eq!(
            within_departure(StopCause::HostShutdown, shutdown, quick).await,
            Some(1)
        );
    }

    #[test]
    fn only_a_proved_host_shutdown_is_recorded_as_one_for_a_session_end() {
        assert_eq!(
            stop_end(Some(StopCause::HostShutdown)),
            StopEnd::HostShutdown
        );
        // A requested stop, and a stop whose cause was not read, never
        // claim the operating system is shutting down.
        assert_eq!(
            stop_end(Some(StopCause::Requested)),
            StopEnd::ServiceStopped
        );
        assert_eq!(stop_end(None), StopEnd::ServiceStopped);
        // A session logind ended is the user's sign-out unless the host is
        // already shutting down.
        assert_eq!(
            session_end_by(StopCause::Requested).reason_class(),
            "signed_out"
        );
        assert_eq!(
            session_end_by(StopCause::HostShutdown).reason_class(),
            "host_shutdown"
        );
    }
}
