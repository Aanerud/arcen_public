// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Sharing one display through the paired broker (ADR 0037), the macOS Pier's
//! part: what the operating system and its sockets force, and nothing else.
//! The offer, the tap, the share connection and the end of a share are
//! `arcen_session::share_driver`.
//!
//! # Where it lives
//!
//! In the network service, not in the desktop agents. The service already holds
//! what a share needs: the paired-broker book the attach check reads, the
//! Deck's connection (the `share_*` messages) and the operator's lanes, on
//! which the driver installs its tap so a share sees exactly what the lanes
//! accept. The agent, its capture and its encoder are untouched: nothing is
//! captured, converted or encoded for a share.
//!
//! # What stays here
//!
//! - Reading the config's `sharing` key and the paired-broker file, off the
//!   relay, into the driver's snapshot cell ([`snapshot_reader`]).
//! - The served monitors from the agent's `server_hello`
//!   ([`served_monitors_of_hello`]).
//! - A non-waiting write of share text to the Deck ([`ShareOut`]): a text is
//!   taken only once it is in a retained in-flight write that is driven to
//!   completion, and its failure is not the operator's.
//! - The agent's own lock observation (`screen_lock::report_text`), which the
//!   relay turns into `ShareSession::end(Locked)`.
//! - A share's key frame is asked of the agent the way the Deck asks, with
//!   `request_full_frame`, which the agent's coalescer merges with the
//!   operator's requests.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arcen_protocol::lanes::SessionRecord;
use arcen_session::share_driver::ShareSnapshot;
use arcen_session::share_registry::SharingPolicy;
use futures_util::FutureExt as _;

/// How often the config and the paired-broker file are read.
pub const SNAPSHOT_EVERY: Duration = Duration::from_secs(2);

/// How often the relay asks whether a share needs a key frame, and sends the
/// session's share text.
pub const SHARE_POLL: Duration = Duration::from_millis(250);

/// How often the session's share text (`poll_outbox`) goes to the Deck.
pub const OUTBOX_EVERY: Duration = Duration::from_secs(1);

/// The longest the relay spends handing a session's final share text to a
/// Deck whose control lane is still open.
pub const FINAL_NOTICE_WAIT: Duration = Duration::from_secs(2);

/// Reads the administrator's `sharing` key again; `None` when it cannot be
/// read (the last good value stays).
pub type PolicySource = Arc<dyn Fn() -> Option<SharingPolicy> + Send + Sync>;

/// What the snapshot refresher thread runs: the paired broker from the
/// service's book and the policy as last read. A policy that cannot be read
/// keeps the last good one; a book that cannot be read keeps the last
/// snapshot (`None`).
pub fn snapshot_reader(
    tls: Arc<crate::tls_material::TlsLifecycle>,
    directory: PathBuf,
    initial: SharingPolicy,
    source: Option<PolicySource>,
) -> impl FnMut() -> Option<ShareSnapshot> + Send + 'static {
    let mut policy = initial;
    move || {
        if let Some(read) = source.as_ref().and_then(|source| source()) {
            policy = read;
        }
        let identity = tls.material().host_identity().ok()?;
        let book = arcen_session::paired_status::PairedPeerBook::in_directory(
            &directory,
            identity.as_str(),
        );
        Some(ShareSnapshot {
            paired: book.paired_broker(),
            policy,
        })
    }
}

/// Writes share text to the Deck's control lane without waiting, and counts a
/// text as taken only once it is in a write that is driven to completion: one
/// retained in-flight write at a time, flushed by [`Self::drive`] on every poll
/// whether or not anything else is sent, so a final text is not left
/// depending on an unrelated operator write.
#[derive(Debug, Default)]
pub struct ShareOut {
    in_flight: bool,
    failed: bool,
}

impl ShareOut {
    /// Offers `text`. `false` when the lane cannot take it now (the driver
    /// keeps it owed and offers it again): the previous write is still in
    /// flight, the sink is not ready, or the lane failed. `true` when it has
    /// been handed to the one in-flight write, which [`Self::drive`] finishes.
    pub fn send<S>(&mut self, deck: &mut S, text: &str) -> bool
    where
        S: futures_util::Sink<SessionRecord> + Unpin,
    {
        if self.failed || !self.drive(deck) {
            return false;
        }
        let ready = futures_util::future::poll_fn(|context| {
            futures_util::Sink::<SessionRecord>::poll_ready(std::pin::Pin::new(&mut *deck), context)
        })
        .now_or_never();
        if !matches!(ready, Some(Ok(()))) {
            self.failed |= matches!(ready, Some(Err(_)));
            return false;
        }
        if futures_util::Sink::<SessionRecord>::start_send(
            std::pin::Pin::new(&mut *deck),
            SessionRecord::Text(text.to_owned()),
        )
        .is_err()
        {
            self.failed = true;
            return false;
        }
        self.in_flight = true;
        self.drive(deck);
        // A write that failed at once is not a delivery.
        !self.failed
    }

    /// Drives the in-flight write. `true` when nothing is in flight now.
    pub fn drive<S>(&mut self, deck: &mut S) -> bool
    where
        S: futures_util::Sink<SessionRecord> + Unpin,
    {
        if !self.in_flight {
            return true;
        }
        match futures_util::future::poll_fn(|context| {
            futures_util::Sink::<SessionRecord>::poll_flush(std::pin::Pin::new(&mut *deck), context)
        })
        .now_or_never()
        {
            Some(Ok(())) => {
                self.in_flight = false;
                true
            }
            Some(Err(_)) => {
                // The write failed: nothing more is accepted (a failed
                // control lane is the operator relay's to end).
                self.in_flight = false;
                self.failed = true;
                false
            }
            None => false,
        }
    }

    /// Whether a write is still in flight.
    #[must_use]
    pub const fn in_flight(&self) -> bool {
        self.in_flight
    }
}

/// Logs a share's transitions: reason tokens and the share's redacted label,
/// never a credential or a whole id. Non-blocking.
pub fn log_event(event: &arcen_session::share_driver::ShareEvent) {
    use arcen_session::share_driver::ShareEvent;
    match event {
        ShareEvent::Started { share, monitor } => {
            tracing::info!(target: "arcen::share", %share, monitor, "share started");
        }
        ShareEvent::StartRefused { reason } => {
            tracing::info!(target: "arcen::share", reason, "share start refused");
        }
        ShareEvent::Attached { share, monitor } => {
            tracing::info!(target: "arcen::share", %share, monitor, "share attached");
        }
        ShareEvent::AttachRefused { reason } => {
            tracing::info!(target: "arcen::share", reason, "share attach refused");
        }
        ShareEvent::Ended {
            share,
            reason,
            attached,
        } => {
            tracing::info!(
                target: "arcen::share",
                %share,
                reason = reason.token(),
                attached,
                "share ended"
            );
        }
        ShareEvent::ConnectionEnded { end } => {
            tracing::info!(target: "arcen::share", ?end, "share connection ended");
        }
    }
}

/// What the console says about one account's session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleState {
    /// The session is there.
    Open,
    /// The account has no session, or it is logging out.
    SignedOut,
    /// The console could not be read: no decision.
    Unknown,
}

/// The state of `uid`'s session in the console records.
#[must_use]
pub fn console_state(records: Option<&[crate::handover::ConsoleRecord]>, uid: u32) -> ConsoleState {
    let Some(records) = records else {
        return ConsoleState::Unknown;
    };
    match records
        .iter()
        .find(|record| record.uid == uid && !record.is_login_window())
    {
        Some(record) if !record.logging_out => ConsoleState::Open,
        _ => ConsoleState::SignedOut,
    }
}

/// Reads one account's console state (the real console, or a test's own).
pub type ConsoleProbe = Arc<dyn Fn(u32) -> ConsoleState + Send + Sync>;

/// The real console, read through `scutil`.
#[must_use]
pub fn real_console() -> ConsoleProbe {
    Arc::new(|uid| console_state(crate::handover::console_records().as_deref(), uid))
}

/// Ends every share of the session for `reason` and hands the Deck what that
/// owes it (`share_ended`, in order) while its control lane still takes it,
/// so the text reaches it before any terminal `Close`. A Deck whose connection
/// is already gone is not waited for, and the wait is bounded.
pub async fn finish_shares(
    shares: &arcen_session::share_driver::ShareSession,
    out: &mut ShareOut,
    deck: &mut arcen_transport::quic::SessionLaneSocket,
    connection: &quinn::Connection,
    reason: arcen_protocol::share::ShareEndReason,
) {
    use futures_util::SinkExt as _;
    shares.end(reason);
    shares.close();
    let deadline = tokio::time::Instant::now() + FINAL_NOTICE_WAIT;
    while connection.close_reason().is_none() && tokio::time::Instant::now() < deadline {
        let delivery = shares.deliver(|text| out.send(deck, text));
        if !delivery.pending && !shares.has_pending() && out.drive(deck) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Whatever was handed to the lane goes out before the Close that follows.
    if connection.close_reason().is_none() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let _ = tokio::time::timeout(left, deck.flush()).await;
    }
}

/// How often a session with a live share is checked for a native sign-out.
pub const SIGN_OUT_EVERY: Duration = Duration::from_secs(1);

/// One console read at a time across sessions: the read is a native call that
/// a dropped future cannot cancel.
static CONSOLE_READ: crate::blocking::BlockingSlot = crate::blocking::BlockingSlot::new();

/// Watches the account's own login session for a sign-out while `session` has
/// a live share, independently of the agent's connection (the agent may keep
/// running while its session is logging out). Sends `()` once and returns when
/// the session is gone. Meant to run as a task of the session's relay.
///
/// It holds the session only weakly and ends when the session is gone (the
/// owner closed it) or when `gone`'s receiver is dropped (the relay ended or
/// was cancelled), so it never outlives its relay.
pub async fn watch_sign_out(
    session: std::sync::Weak<arcen_session::share_driver::ShareSession>,
    probe: ConsoleProbe,
    uid: u32,
    gone: tokio::sync::mpsc::UnboundedSender<()>,
) {
    loop {
        tokio::select! {
            () = tokio::time::sleep(SIGN_OUT_EVERY) => {}
            () = gone.closed() => return,
        }
        let Some(strong) = session.upgrade() else {
            return;
        };
        let live = strong.live_shares();
        drop(strong);
        if live == 0 {
            continue;
        }
        let mut state = ConsoleState::Unknown;
        for _ in 0..40 {
            let read = Arc::clone(&probe);
            match crate::blocking::run_exclusive(
                "share-console",
                &CONSOLE_READ,
                |failure| failure,
                move || read(uid),
            )
            .await
            {
                Ok(read) => {
                    state = read;
                    break;
                }
                Err(crate::blocking::ExclusiveFailure::Busy) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(_) => break,
            }
        }
        if state == ConsoleState::SignedOut {
            let _ = gone.send(());
            return;
        }
    }
}

/// Submits `message` to the agent's socket without waiting: written only if
/// the sink is ready now. `true` when it was accepted; `false` when the sink
/// is busy or failed (a share's own request is retried on the next poll and a
/// failure is never the operator's: the caller does not end the relay).
pub fn try_send_nowait<S, M>(sink: &mut S, message: M) -> bool
where
    S: futures_util::Sink<M> + Unpin,
{
    let ready = futures_util::future::poll_fn(|context| {
        futures_util::Sink::<M>::poll_ready(std::pin::Pin::new(&mut *sink), context)
    })
    .now_or_never();
    if !matches!(ready, Some(Ok(()))) {
        return false;
    }
    if futures_util::Sink::<M>::start_send(std::pin::Pin::new(&mut *sink), message).is_err() {
        return false;
    }
    // What is not flushed now goes out with the relay's next write.
    let _ = futures_util::future::poll_fn(|context| {
        futures_util::Sink::<M>::poll_flush(std::pin::Pin::new(&mut *sink), context)
    })
    .now_or_never();
    true
}

#[cfg(test)]
pub(crate) mod tests;
