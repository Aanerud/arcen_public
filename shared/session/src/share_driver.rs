// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The portable share driver (ADR 0037): everything a Pier does to offer, tap,
//! serve and end a share that is not native observation or a socket. A Pier
//! keeps only what the operating system forces: reading its config and its
//! paired-broker file (off the relay, into a [`ShareSnapshotCell`]), noticing
//! sign-out, lock and monitor changes, and the sockets.
//!
//! # How a Pier wires this
//!
//! One [`ShareHub`] per Pier process ([`ShareHub::new`] with a snapshot
//! cell). Then:
//!
//! 1. **Snapshots, off the relay.** [`ShareSnapshotCell::spawn_refresher`]
//!    with a closure that reads the config's `sharing` key and
//!    `PairedPeerBook::paired_broker` (it may block; `None` keeps the last good
//!    snapshot). Nothing on the operator's relay reads a file.
//! 2. **Per operator session.** After the lanes are granted:
//!    `let shares = hub.open_session(key, &lanes, source_ip);` returns a
//!    [`ShareSessionOwner`]: not `Clone`, and dropping it (a relay task that
//!    was cancelled included) closes the session, ends its shares and removes
//!    the lane tap. The hub and the tap hold only weak links to it.
//!    - Deck control text: `shares.on_deck_text(&text)` (consumes
//!      `share_start` and `share_stop`; `true` when it did). In memory only.
//!    - `note_via_fingerprint`, `set_served_monitors` (see
//!      [`arcen_protocol::share::served_monitors_of_hello`]), and the encoder's
//!      `key_frame_due`.
//!    - **Delivery to the Deck.** On [`ShareSession::wake`] and on a short tick
//!      while it says anything is pending: `shares.deliver(|text| try_send(text))`.
//!      `try_send` must not wait and returns whether the control lane
//!      accepted the text. Texts leave in order; a refused one stays queued and
//!      is offered again on the next call, so a temporarily full sender loses
//!      nothing (and `share_available` is announced again until accepted).
//!      One latest-only `share_stats` per live share goes out at most once a
//!      second. If the bounded lifecycle queue ever overflowed, the next
//!      delivery reconciles: the availability, every live share's
//!      `share_started` and the recent `share_ended` texts again.
//!    - Native transitions: [`ShareSession::apply_native_state`] with a
//!      [`crate::native_state::NativeStateReport`] (lock, sign-out, an initial
//!      state) or [`ShareSession::end`]. Starts are refused while the desktop
//!      is locked or before the first native state when
//!      [`ShareSession::require_native_state`] asked for one. A Pier that must
//!      wait for native proof before it knows why the session ends calls
//!      [`ShareSession::begin_end`] first (everything stops now, the Deck is
//!      told nothing) and then [`ShareSession::end`] with the reason.
//!    - Dropping the owner (or [`ShareSession::close`]) ends everything.
//! 3. **Share connections.** `hub.serve_share_connection(socket, &book,
//!    source_ip, admitted).await`: reads the first record only (into a
//!    guarded buffer), checks it, refuses silently after the floor, and
//!    otherwise sends the display's records on media lanes until the share
//!    ends. `admitted` runs when the attach is accepted.
//! 4. **Events.** [`ShareHub::set_event_sink`]: a nonblocking sink gets one
//!    typed [`ShareEvent`] per transition (start, start refusal, attach,
//!    attach refusal, per-share end including a share never attached,
//!    connection end), with reason tokens and a redacted share label only.
//!
//! # What the driver guarantees
//!
//! - **The operator's path does no share work.** The lane tap inspects the
//!   borrowed record, wraps a cheap `Bytes` handle and `try_send`s it into a
//!   bounded handoff; a full handoff is an explicit loss (every share
//!   resynchronises at a key frame). A distributor thread does the routing,
//!   queueing, reclamation and waking.
//! - Start, native end, served-set changes and snapshot reconciliation are
//!   serialized per session; a start validates the snapshot generation at
//!   publication.
//! - A persistent cancellation reaches the connection when the registry ends
//!   the share. The connection's writer is its own task, so a pending write
//!   never delays reads, stats or cancellation, and the lanes are ended rather
//!   than a backlog flushed.
//! - A broker may send only `share_keyframe_request` and `share_detach`;
//!   every other record closes the connection.
//! - Records ride the media lanes (picture and cursor on the video lane,
//!   audio on the audio-output lane).

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use arcen_media::share_fanout::{
    CursorOffer, MAX_SHARE_RECORD_BYTES, ShareBytes, ShareFanout, ShareQueueConfig,
    ShareQueueStats, ShareRecordClass, ShareRecordKind, classify_record,
};
use arcen_protocol::cursor::{
    CursorAppearance, CursorImageCache, decode_cursor_update, encode_cursor_update,
};
use arcen_protocol::lanes::{LaneRole, LaneRoleSet, SessionRecord, session_text_type};
use arcen_protocol::share::{
    SHARE_START, SHARE_STOP, ShareBrokerRecord, ShareEndReason, ShareEndedMsg, ShareId,
    ShareStartMsg, ShareStartedMsg, ShareStopMsg,
};
use arcen_protocol::wire::FrameType;
use arcen_transport::quic::{
    LaneConnection, LaneTap, LaneWriteOutcome, LocalLaneWriter, SessionLaneSocket,
    grant_attachment, next_attachment_generation,
};
use bytes::Bytes;
use futures_util::{FutureExt, SinkExt, StreamExt};
use tokio::sync::{Notify, oneshot, watch};
use zeroize::Zeroizing;

use crate::native_state::NativeStateReport;
use crate::paired_status::{PairedBrokerRef, PairedPeerBook, PairedPeerStore};
use crate::share_registry::{
    ATTACH_RECORD_WAIT, ShareAttachRefusal, ShareAvailability, ShareAvailabilityInput, ShareEnded,
    ShareRefusal, ShareRegistry, SharingPolicy, decide_share_availability,
};

pub use crate::share_registry::SessionKey;

/// Records the writer sends in one slice before it yields.
pub const DRAIN_BATCH: usize = 16;
/// The longest one drain slice runs.
pub const DRAIN_SLICE: Duration = Duration::from_millis(20);
/// How long one write may make no progress before the connection ends.
pub const WRITE_STALL: Duration = Duration::from_secs(30);
/// How often a share's stats go to the broker and the Deck.
pub const STATS_EVERY: Duration = Duration::from_secs(1);
/// Lifecycle texts one session holds for its Deck. Past it the queue is
/// dropped and the next delivery reconciles.
pub const OUTBOX_LIMIT: usize = 64;
/// Ended shares remembered, so a retried Stop is answered.
pub const RECENT_ENDED: usize = 32;
/// Records the tap's handoff holds.
pub const HANDOFF_RECORDS: usize = 2048;
/// Bytes the tap's handoff holds (two maximum legal records).
pub const HANDOFF_BYTES: usize = 2 * MAX_SHARE_RECORD_BYTES;

/// What a share decision reads, refreshed off the relay.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShareSnapshot {
    /// The paired broker (`PairedPeerBook::paired_broker`).
    pub paired: Option<PairedBrokerRef>,
    /// The administrator's `sharing` key as last read.
    pub policy: SharingPolicy,
}

/// The latest [`ShareSnapshot`]: read in memory by the relay, written by a
/// refresher of the Pier's own.
#[derive(Debug, Default)]
pub struct ShareSnapshotCell {
    inner: Mutex<(u64, Arc<ShareSnapshot>)>,
}

impl ShareSnapshotCell {
    /// A cell holding the default snapshot (no broker, sharing allowed).
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    fn lock(&self) -> MutexGuard<'_, (u64, Arc<ShareSnapshot>)> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The latest snapshot. In memory; never waits for I/O.
    #[must_use]
    pub fn load(&self) -> Arc<ShareSnapshot> {
        Arc::clone(&self.lock().1)
    }

    fn generation(&self) -> u64 {
        self.lock().0
    }

    /// The latest snapshot and its generation, read together.
    fn load_with_generation(&self) -> (u64, Arc<ShareSnapshot>) {
        let guard = self.lock();
        (guard.0, Arc::clone(&guard.1))
    }

    /// Publishes `snapshot` when it differs from the current one.
    pub fn store(&self, snapshot: ShareSnapshot) {
        let mut guard = self.lock();
        if *guard.1 != snapshot {
            guard.0 += 1;
            guard.1 = Arc::new(snapshot);
        }
    }

    /// Starts a thread that calls `read` now and then every `every`, and
    /// stores what it returns; `None` (a read that failed) keeps the last
    /// good snapshot. `read` may block on files. Dropping the guard stops it.
    #[must_use]
    pub fn spawn_refresher(
        self: &Arc<Self>,
        every: Duration,
        mut read: impl FnMut() -> Option<ShareSnapshot> + Send + 'static,
    ) -> SnapshotRefresher {
        let cell = Arc::clone(self);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                if let Some(snapshot) = read() {
                    cell.store(snapshot);
                }
                std::thread::park_timeout(every);
            }
        });
        SnapshotRefresher {
            stop,
            thread: Some(thread),
        }
    }
}

/// The refresher thread of [`ShareSnapshotCell::spawn_refresher`].
#[derive(Debug)]
pub struct SnapshotRefresher {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SnapshotRefresher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
        }
    }
}

/// One transition of a share, for the Pier's log. Carries reason tokens and a
/// redacted share label (the first characters of the id), never a credential
/// or a whole id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareEvent {
    /// A share was made.
    Started { share: String, monitor: u16 },
    /// A `share_start` was refused (`ShareRefusal::token`).
    StartRefused { reason: &'static str },
    /// A broker attached to a share.
    Attached { share: String, monitor: u16 },
    /// A share connection was refused (`ShareAttachRefusal::token`).
    AttachRefused { reason: &'static str },
    /// A share ended, attached or not.
    Ended {
        share: String,
        reason: ShareEndReason,
        attached: bool,
    },
    /// A share connection ended.
    ConnectionEnded { end: ShareServeEnd },
}

type EventSink = Arc<dyn Fn(&ShareEvent) + Send + Sync>;

#[cfg(test)]
type StartHook = Arc<dyn Fn(StartPhase) + Send + Sync>;

/// The points of `start` a test can pause at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
enum StartPhase {
    AfterSnapshotRead,
    AfterRegistry,
}

struct HubInner {
    registry: ShareRegistry,
    sessions: Mutex<HashMap<SessionKey, Weak<ShareSession>>>,
    snapshots: Arc<ShareSnapshotCell>,
    applied: AtomicU64,
    queue: ShareQueueConfig,
    events: RwLock<Option<EventSink>>,
    #[cfg(test)]
    start_hook: Mutex<Option<StartHook>>,
}

/// A Pier's shares. Cheap to clone.
#[derive(Clone)]
pub struct ShareHub {
    inner: Arc<HubInner>,
}

impl std::fmt::Debug for ShareHub {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ShareHub")
            .field("live_shares", &self.inner.registry.live_count())
            .finish_non_exhaustive()
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ShareHub {
    /// A hub reading `snapshots`, with the default queue bounds.
    #[must_use]
    pub fn new(snapshots: Arc<ShareSnapshotCell>) -> Self {
        Self::with_queue(snapshots, ShareQueueConfig::default())
    }

    /// [`Self::new`] with explicit per-share queue bounds.
    #[must_use]
    pub fn with_queue(snapshots: Arc<ShareSnapshotCell>, queue: ShareQueueConfig) -> Self {
        Self {
            inner: Arc::new(HubInner {
                registry: ShareRegistry::new(),
                sessions: Mutex::new(HashMap::new()),
                snapshots,
                applied: AtomicU64::new(0),
                queue,
                events: RwLock::new(None),
                #[cfg(test)]
                start_hook: Mutex::new(None),
            }),
        }
    }

    /// The registry, for read-only questions and tests.
    #[must_use]
    pub fn registry(&self) -> &ShareRegistry {
        &self.inner.registry
    }

    /// Installs the sink that gets every [`ShareEvent`]. It is called inline
    /// from the driver (never from the operator's path) and **must not
    /// block**: hand the event to a logger that cannot wait.
    pub fn set_event_sink(&self, sink: impl Fn(&ShareEvent) + Send + Sync + 'static) {
        *self
            .inner
            .events
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(sink));
    }

    /// Reports a refusal the Pier decided itself (for example no paired-broker
    /// book at all) through the same event sink as every shared refusal path.
    /// Never waits; carries no token or id.
    pub fn emit_refusal(&self, refusal: ShareRefusalEvent) {
        self.emit(&match refusal {
            ShareRefusalEvent::Start(reason) => ShareEvent::StartRefused {
                reason: reason.token(),
            },
            ShareRefusalEvent::Attach(reason) => ShareEvent::AttachRefused {
                reason: reason.token(),
            },
        });
    }

    fn emit(&self, event: &ShareEvent) {
        let sink = self
            .inner
            .events
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(sink) = sink {
            sink(event);
        }
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<SessionKey, Weak<ShareSession>>> {
        locked(&self.inner.sessions)
    }

    /// Opens the shares of the operator session `key`, whose lanes are
    /// `lanes` and which came from `source`, and installs the lane tap. The
    /// owner closes the session when it is dropped.
    #[must_use]
    pub fn open_session(
        &self,
        key: SessionKey,
        lanes: &LaneConnection,
        source: IpAddr,
    ) -> ShareSessionOwner {
        let session = self.open_inner(key, Some(lanes), source);
        lanes.set_lane_tap(Arc::new(SessionTap(Arc::clone(&session.tap))));
        ShareSessionOwner { session }
    }

    fn open_inner(
        &self,
        key: SessionKey,
        lanes: Option<&LaneConnection>,
        source: IpAddr,
    ) -> Arc<ShareSession> {
        let (tap, distributor) = Distributor::start(self.inner.queue);
        let session = Arc::new(ShareSession {
            hub: self.clone(),
            key,
            source,
            lanes: lanes.cloned(),
            tap,
            distributor,
            state: Mutex::new(SessionState::default()),
            outbox: Mutex::new(Outbox::default()),
            wake: Arc::new(Notify::new()),
        });
        self.sessions().insert(key, Arc::downgrade(&session));
        session
    }

    fn session(&self, key: SessionKey) -> Option<Arc<ShareSession>> {
        self.sessions().get(&key).and_then(Weak::upgrade)
    }

    /// Applies the latest snapshot to every live share when it changed since
    /// the last application.
    fn reconcile(&self) {
        let generation = self.inner.snapshots.generation();
        if self.inner.applied.swap(generation, Ordering::AcqRel) != generation {
            self.reconcile_now();
        }
    }

    /// Applies the latest snapshot to every live share: a block ends them, a
    /// broker that is no longer the paired one ends its shares.
    fn reconcile_now(&self) {
        let snapshot = self.inner.snapshots.load();
        let mut ended = self.inner.registry.apply_policy(snapshot.policy);
        ended.extend(
            self.inner
                .registry
                .reconcile_broker(snapshot.paired.as_ref()),
        );
        for share in ended {
            if let Some(session) = self.session(share.session) {
                session.handle_ended(vec![share]);
            }
        }
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn phase(&self, phase: StartPhase) {
        #[cfg(test)]
        {
            let hook = locked(&self.inner.start_hook).clone();
            if let Some(hook) = hook {
                hook(phase);
            }
        }
        #[cfg(not(test))]
        let _ = phase;
    }

    /// Serves a connection that stated `LanePurpose::Share` (see the module
    /// documentation). Never returns an error: every outcome is a
    /// [`ShareServeEnd`] for the log.
    pub async fn serve_share_connection<S: PairedPeerStore>(
        &self,
        mut socket: SessionLaneSocket,
        book: &PairedPeerBook<S>,
        source: IpAddr,
        admitted: impl FnOnce(),
    ) -> ShareServeEnd {
        let first = tokio::time::timeout(ATTACH_RECORD_WAIT, socket.next()).await;
        let started = Instant::now();
        // Every way the first record can be wrong takes the same path, and a
        // record that may hold a token lives in storage that is wiped.
        let attached = match first {
            Ok(Some(Ok(SessionRecord::Text(text)))) => {
                let text = Zeroizing::new(text);
                self.inner
                    .registry
                    .attach(&text, source, book, crate::paired_status::epoch_secs())
            }
            _ => Err(ShareAttachRefusal::Token),
        };
        let attachment = match attached {
            Ok(attachment) => attachment,
            Err(refusal) => {
                tokio::time::sleep(ShareAttachRefusal::remaining_hold(started.elapsed())).await;
                self.emit(&ShareEvent::AttachRefused {
                    reason: refusal.token(),
                });
                return ShareServeEnd::Refused(refusal.token());
            }
        };
        admitted();
        let Some(session) = self.session(attachment.session()) else {
            return self.finish(ShareServeEnd::Ended(ShareEndReason::SessionEnded));
        };
        let Some((cancel, stats, fanout)) = session.live_share(attachment.share_id()) else {
            return self.finish(ShareServeEnd::Ended(ShareEndReason::SessionEnded));
        };
        self.emit(&ShareEvent::Attached {
            share: attachment.share_id().log_token(),
            monitor: attachment.session_monitor_id(),
        });
        let end = drive(
            socket,
            attachment.share_id().clone(),
            cancel,
            stats,
            fanout,
            Arc::clone(&session.tap),
        )
        .await;
        if end == ShareServeEnd::Detached {
            session.handle_ended(attachment.detach().into_iter().collect());
        }
        self.finish(end)
    }

    /// Refuses a share connection when the Pier has no paired-broker book at
    /// all: the same silent path as every other refusal (the first record is
    /// read into a wiped buffer, the shared floor is held, one event is
    /// emitted), so no Pier has a branch of its own.
    pub async fn refuse_share_connection(&self, mut socket: SessionLaneSocket) -> ShareServeEnd {
        let first = tokio::time::timeout(ATTACH_RECORD_WAIT, socket.next()).await;
        let started = Instant::now();
        if let Ok(Some(Ok(SessionRecord::Text(text)))) = first {
            drop(Zeroizing::new(text));
        }
        tokio::time::sleep(ShareAttachRefusal::remaining_hold(started.elapsed())).await;
        self.emit_refusal(ShareRefusalEvent::Attach(ShareAttachRefusal::Token));
        ShareServeEnd::Refused(ShareAttachRefusal::Token.token())
    }

    fn finish(&self, end: ShareServeEnd) -> ShareServeEnd {
        self.emit(&ShareEvent::ConnectionEnded { end });
        end
    }
}

/// A key-frame decision of [`ShareSession::key_frame_ticket`], not yet paced.
#[derive(Debug)]
#[must_use = "commit it with ShareSession::commit_key_frame once the request was accepted"]
pub struct ShareKeyFrameTicket {
    monitor: u16,
    due: bool,
    ticket: Option<arcen_media::share_fanout::KeyFrameTicket>,
}

impl ShareKeyFrameTicket {
    /// Whether a key frame should be requested now.
    #[must_use]
    pub fn is_due(&self) -> bool {
        self.due
    }
}

/// A refusal a Pier decided itself, for [`ShareHub::emit_refusal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareRefusalEvent {
    /// A `share_start` was refused.
    Start(ShareRefusal),
    /// A share connection was refused.
    Attach(ShareAttachRefusal),
}

/// A task that is aborted when this handle is dropped, so work spawned for a
/// session cannot outlive the future that owns it: a cancelled relay or serving
/// task takes its helpers with it. Use it for every task a Pier spawns on
/// behalf of a session or a share connection.
#[derive(Debug)]
pub struct ScopedTask<T = ()> {
    handle: tokio::task::JoinHandle<T>,
}

impl<T: Send + 'static> ScopedTask<T> {
    /// Spawns `future`; dropping the returned handle aborts it.
    #[must_use]
    pub fn spawn(future: impl std::future::Future<Output = T> + Send + 'static) -> Self {
        Self {
            handle: tokio::spawn(future),
        }
    }

    /// Aborts the task now.
    pub fn abort(&self) {
        self.handle.abort();
    }

    /// Whether the task has finished (or was aborted and has stopped).
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
}

impl<T> Drop for ScopedTask<T> {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// How a share connection ended, for the Pier's log. A reason token, never an
/// id or a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareServeEnd {
    /// The attach was refused (the [`ShareAttachRefusal::token`]).
    Refused(&'static str),
    /// The share ended (registry cause).
    Ended(ShareEndReason),
    /// The broker closed the connection, or sent a record it may not send.
    BrokerGone,
    /// The broker sent `share_detach`: the share ended.
    Detached,
    /// A write made no progress for [`WRITE_STALL`], or the connection failed.
    Failed,
}

/// What a share connection holds of its live share: the persistent
/// cancellation, the stats cell and the monitor's fan-out.
type LiveHandles = (
    watch::Receiver<Option<ShareEndReason>>,
    Arc<Mutex<ShareQueueStats>>,
    Arc<ShareFanout>,
);

struct LiveShare {
    monitor: u16,
    cancel: watch::Sender<Option<ShareEndReason>>,
    stats: Arc<Mutex<ShareQueueStats>>,
}

#[derive(Default)]
struct SessionState {
    closed: bool,
    /// The desktop is locked, or no native state has arrived when one is
    /// required: no share starts.
    suspended: bool,
    awaiting_native_state: bool,
    lock_epoch: u64,
    via: Option<String>,
    served: Vec<u16>,
    shares: HashMap<ShareId, LiveShare>,
    /// `Some` once [`ShareSession::begin_end`] ran (no share starts again):
    /// the shares it cancelled whose `share_ended` is still owed.
    pending_ends: Option<Vec<ShareEnded>>,
}

#[derive(Default)]
struct Outbox {
    lifecycle: VecDeque<String>,
    announced: Option<ShareAvailability>,
    reannounce: bool,
    /// When each live share's stats were last accepted by the Deck's sink.
    stats_sent: HashMap<ShareId, Instant>,
    /// A refusal was lost with the queue: the next reconciliation says the
    /// request failed so a Deck that is waiting for it is not left busy.
    refusal_dropped: bool,
    overflowed: bool,
    recent_ended: VecDeque<(ShareId, ShareEndReason)>,
}

/// What [`ShareSession::deliver`] left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delivery {
    /// Texts the sink accepted.
    pub sent: usize,
    /// Whether anything is still waiting (the sink refused one): call again
    /// on the next tick or wake.
    pub pending: bool,
}

/// The non-cloneable owner of one operator session's shares. Dropping it
/// closes the session: its shares end, the lane tap is removed and the hub
/// forgets it. A relay task that is cancelled drops it too.
pub struct ShareSessionOwner {
    session: Arc<ShareSession>,
}

impl ShareSessionOwner {
    /// A handle to the session for tasks that only use it (the owner still
    /// closes it when dropped).
    #[must_use]
    pub fn handle(&self) -> Arc<ShareSession> {
        Arc::clone(&self.session)
    }
}

impl std::ops::Deref for ShareSessionOwner {
    type Target = ShareSession;
    fn deref(&self) -> &ShareSession {
        &self.session
    }
}

impl std::fmt::Debug for ShareSessionOwner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.session.fmt(formatter)
    }
}

impl Drop for ShareSessionOwner {
    fn drop(&mut self) {
        self.session.close();
    }
}

/// One operator session's shares. See the module documentation.
pub struct ShareSession {
    hub: ShareHub,
    key: SessionKey,
    source: IpAddr,
    lanes: Option<LaneConnection>,
    tap: Arc<TapCore>,
    distributor: Arc<Distributor>,
    state: Mutex<SessionState>,
    outbox: Mutex<Outbox>,
    wake: Arc<Notify>,
}

impl ShareSession {
    /// Fires when the outbox gained something to deliver (an end, a refusal).
    #[must_use]
    pub fn wake(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    fn state(&self) -> MutexGuard<'_, SessionState> {
        locked(&self.state)
    }

    /// Records the broker fingerprint this session's Deck named
    /// (`ViaBrokerNote::via_fingerprint`).
    pub fn note_via_fingerprint(&self, via: Option<String>) {
        self.state().via = via;
    }

    /// Asks for a native state report before any share may start
    /// ([`Self::apply_native_state`]): a Pier that cannot know the desktop is
    /// unlocked until its agent said so.
    pub fn require_native_state(&self) {
        let mut state = self.state();
        state.awaiting_native_state = true;
        state.suspended = true;
    }

    /// Applies the native state the Pier observed: sign-out ends every share
    /// ([`ShareEndReason::SignedOut`]); a lock, seen as a rise of the report's
    /// `lock_epoch` even if the desktop is unlocked again by now, ends them
    /// ([`ShareEndReason::Locked`]); starts are refused while locked. The
    /// first report ([`NativeStateReport::initial`]) only sets the state.
    pub fn apply_native_state(&self, report: &NativeStateReport) {
        let mut state = self.state();
        state.awaiting_native_state = false;
        state.suspended = report.locked || report.signed_out;
        let locked_again = report.lock_epoch > state.lock_epoch;
        state.lock_epoch = state.lock_epoch.max(report.lock_epoch);
        let reason = if report.signed_out {
            Some(ShareEndReason::SignedOut)
        } else if report.locked || (locked_again && !report.initial) {
            Some(ShareEndReason::Locked)
        } else {
            None
        };
        if let Some(reason) = reason {
            self.end_locked(&mut state, reason);
        }
    }

    /// Records the session monitors being served; shares of a monitor that
    /// left end with [`ShareEndReason::MonitorLeft`]. Serialized with starts.
    pub fn set_served_monitors(&self, served: &[u16]) {
        let mut state = self.state();
        state.served = served.to_vec();
        let ended = self.hub.inner.registry.retain_monitors(self.key, served);
        self.handle_ended_locked(&mut state, ended);
    }

    fn input<'a>(
        &'a self,
        snapshot: &'a ShareSnapshot,
        via: Option<&'a str>,
    ) -> ShareAvailabilityInput<'a> {
        ShareAvailabilityInput {
            paired: snapshot.paired.as_ref(),
            via_fingerprint: via,
            session_source: self.source,
            policy: snapshot.policy,
        }
    }

    /// Handles a Deck control text if it is `share_start` or `share_stop`:
    /// returns `true` when it consumed it. In-memory only; never awaits.
    pub fn on_deck_text(&self, text: &str) -> bool {
        match session_text_type(text).as_deref() {
            Some(SHARE_START) => {
                self.start(text);
                true
            }
            Some(SHARE_STOP) => {
                if let Some(stop) = ShareStopMsg::read(text) {
                    self.stop(&stop.share_id);
                }
                true
            }
            _ => false,
        }
    }

    fn stop(&self, share_id: &ShareId) {
        let mut state = self.state();
        if let Some(ended) = self.hub.inner.registry.stop(self.key, share_id) {
            self.handle_ended_locked(&mut state, vec![ended]);
            return;
        }
        if state
            .pending_ends
            .iter()
            .flatten()
            .any(|end| end.share_id == *share_id)
        {
            // Its one `share_ended` is owed and goes out with the real reason.
            return;
        }
        // A retry for a share that is already gone is answered with what is
        // known of its end.
        let reason = locked(&self.outbox)
            .recent_ended
            .iter()
            .find(|(id, _)| id == share_id)
            .map_or(ShareEndReason::Other, |(_, reason)| *reason);
        self.push(ShareEndedMsg::new(share_id.clone(), reason).to_text());
    }

    fn start(&self, text: &str) {
        let Some(request) = ShareStartMsg::read(text) else {
            self.refuse(ShareRefusal::MonitorNotServed, None);
            return;
        };
        let generation;
        {
            let mut state = self.state();
            if state.closed || state.suspended || state.pending_ends.is_some() {
                drop(state);
                self.refuse(ShareRefusal::Unavailable, Some(request.session_monitor_id));
                return;
            }
            let (read_generation, snapshot) = self.hub.inner.snapshots.load_with_generation();
            generation = read_generation;
            self.hub.phase(StartPhase::AfterSnapshotRead);
            let started = self.hub.inner.registry.start(
                self.key,
                &self.input(&snapshot, state.via.as_deref()),
                request.session_monitor_id,
                &state.served,
            );
            self.hub.phase(StartPhase::AfterRegistry);
            match started {
                Ok(started) => {
                    let (cancel, _) = watch::channel(None);
                    state.shares.insert(
                        started.share_id.clone(),
                        LiveShare {
                            monitor: started.session_monitor_id,
                            cancel,
                            stats: Arc::new(Mutex::new(ShareQueueStats::default())),
                        },
                    );
                    self.distributor.fanout_for(started.session_monitor_id);
                    self.tap.live.fetch_add(1, Ordering::AcqRel);
                    self.push(started.message().to_text());
                    self.hub.emit(&ShareEvent::Started {
                        share: started.share_id.log_token(),
                        monitor: started.session_monitor_id,
                    });
                }
                Err(refusal) => {
                    drop(state);
                    self.refuse(refusal, Some(request.session_monitor_id));
                    return;
                }
            }
        }
        // The snapshot may have changed while the share was being published:
        // apply the current one to it now that no lock is held.
        if self.hub.inner.snapshots.generation() != generation {
            self.hub.reconcile_now();
        }
    }

    fn refuse(&self, refusal: ShareRefusal, monitor: Option<u16>) {
        let message = refusal.message();
        self.push(
            monitor
                .map_or(message.clone(), |m| message.for_monitor(m))
                .to_text(),
        );
        self.hub.emit(&ShareEvent::StartRefused {
            reason: refusal.token(),
        });
    }

    fn live_share(&self, share_id: &ShareId) -> Option<LiveHandles> {
        let state = self.state();
        let share = state.shares.get(share_id)?;
        let fanout = self.distributor.fanout_for(share.monitor);
        Some((share.cancel.subscribe(), Arc::clone(&share.stats), fanout))
    }

    fn push(&self, text: String) {
        {
            let mut outbox = locked(&self.outbox);
            if outbox.lifecycle.len() >= OUTBOX_LIMIT {
                // The Deck is not taking texts: drop the queue and reconcile
                // when it does. Remember whether a refusal went with it.
                let lost_refusal = text.contains("share_refused")
                    || outbox.lifecycle.iter().any(|t| t.contains("share_refused"));
                outbox.refusal_dropped |= lost_refusal;
                outbox.lifecycle.clear();
                outbox.overflowed = true;
            } else {
                outbox.lifecycle.push_back(text);
            }
        }
        self.wake.notify_one();
    }

    fn handle_ended(&self, ended: Vec<ShareEnded>) {
        let mut state = self.state();
        self.handle_ended_locked(&mut state, ended);
    }

    /// Closes the share's connection (dropping what is queued for it) and
    /// stops its media. Says nothing to the Deck.
    fn cancel_locked(&self, state: &mut SessionState, share: &ShareEnded) {
        if let Some(live) = state.shares.remove(&share.share_id) {
            // Persistent: a connection that attaches or checks later still
            // sees it.
            live.cancel.send_replace(Some(share.reason));
            self.tap.live.fetch_sub(1, Ordering::AcqRel);
            self.distributor.forget_share(live.monitor, &share.share_id);
        }
    }

    fn handle_ended_locked(&self, state: &mut SessionState, ended: Vec<ShareEnded>) {
        for share in ended {
            self.cancel_locked(state, &share);
            {
                let mut outbox = locked(&self.outbox);
                outbox
                    .recent_ended
                    .push_back((share.share_id.clone(), share.reason));
                while outbox.recent_ended.len() > RECENT_ENDED {
                    outbox.recent_ended.pop_front();
                }
            }
            self.push(share.message().to_text());
            self.hub.emit(&ShareEvent::Ended {
                share: share.share_id.log_token(),
                reason: share.reason,
                attached: share.was_attached,
            });
        }
    }

    /// Begins ending every live share now, before the reason is known: no
    /// share starts again, the ids are retired (no broker attaches), each
    /// share connection is cancelled with what was queued for it, and no
    /// more media reaches a share. The Deck is told nothing yet: the next
    /// [`Self::end`] (or [`Self::close`], as `session_ended`) sends exactly
    /// one `share_ended` per share. A broker detaching meanwhile changes
    /// nothing. Repeating it is harmless. Returns the ends owed.
    pub fn begin_end(&self) -> usize {
        let mut state = self.state();
        let mut pending = state.pending_ends.take().unwrap_or_default();
        let retired = self
            .hub
            .inner
            .registry
            .end_session(self.key, ShareEndReason::SessionEnded);
        for share in retired {
            self.cancel_locked(&mut state, &share);
            pending.push(share);
        }
        // No share starts again: the distributor routes nothing from now on.
        locked(&self.distributor.fanouts).clear();
        let owed = pending.len();
        state.pending_ends = Some(pending);
        owed
    }

    /// Ends every share of this session for `reason` (sign-out, lock,
    /// disconnect, the session ending), including those
    /// [`Self::begin_end`] already cancelled.
    pub fn end(&self, reason: ShareEndReason) {
        let mut state = self.state();
        self.end_locked(&mut state, reason);
    }

    fn end_locked(&self, state: &mut SessionState, reason: ShareEndReason) {
        let mut ended = state
            .pending_ends
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default();
        for share in &mut ended {
            share.reason = reason;
        }
        ended.extend(self.hub.inner.registry.end_session(self.key, reason));
        self.handle_ended_locked(state, ended);
    }

    /// The session is gone: ends its shares ([`ShareEndReason::SessionEnded`]
    /// unless [`Self::end`] already did), removes the lane tap, forgets the
    /// session and refuses every later start. Dropping the owner calls it.
    pub fn close(&self) {
        {
            let mut state = self.state();
            if state.closed {
                return;
            }
            state.closed = true;
            self.end_locked(&mut state, ShareEndReason::SessionEnded);
        }
        if let Some(lanes) = &self.lanes {
            lanes.clear_lane_tap();
        }
        self.hub.sessions().remove(&self.key);
    }

    /// Offers the Deck its texts, in order, through `try_send` (which must not
    /// wait; it returns whether the control lane accepted the text): the
    /// availability when it changed (never an initial `Hidden`, but a
    /// withdrawal), the lifecycle texts, and at most once a second the latest
    /// `share_stats` of each live share. A text the sink refuses stays queued
    /// and is offered again by the next call. Also applies a changed
    /// [`ShareSnapshot`] to every live share.
    pub fn deliver(&self, mut try_send: impl FnMut(&str) -> bool) -> Delivery {
        self.hub.reconcile();
        let snapshot = self.hub.inner.snapshots.load();
        let (availability, live) = {
            let state = self.state();
            let availability = if state.closed {
                ShareAvailability::Hidden
            } else {
                decide_share_availability(&self.input(&snapshot, state.via.as_deref()))
            };
            let live: Vec<(ShareId, u16, Arc<Mutex<ShareQueueStats>>)> = state
                .shares
                .iter()
                .map(|(id, share)| (id.clone(), share.monitor, Arc::clone(&share.stats)))
                .collect();
            (availability, live)
        };
        let mut outbox = locked(&self.outbox);
        let mut sent = 0;
        if outbox.overflowed {
            // The Deck missed texts: say again what is true now, **before**
            // anything queued since (older state first, so a newer reply is
            // never overtaken), idempotently: a replayed start says so
            // (`replay`), so a Deck that already knows the share ignores it.
            outbox.overflowed = false;
            outbox.reannounce = true;
            let mut again = Vec::new();
            if std::mem::take(&mut outbox.refusal_dropped) {
                // Which request it answered is unknown: no display is named.
                again.push(ShareRefusal::NoEntropy.message().to_text());
            }
            for (share_id, monitor, _) in &live {
                again.push(ShareStartedMsg::replayed(share_id.clone(), *monitor).to_text());
            }
            for (share_id, reason) in &outbox.recent_ended {
                again.push(ShareEndedMsg::new(share_id.clone(), *reason).to_text());
            }
            for text in again.into_iter().rev() {
                outbox.lifecycle.push_front(text);
            }
        }
        let initial_hidden = outbox.announced.is_none()
            && !outbox.reannounce
            && availability == ShareAvailability::Hidden;
        if outbox.reannounce || (outbox.announced != Some(availability) && !initial_hidden) {
            if !try_send(&availability.message().to_text()) {
                return Delivery {
                    sent,
                    pending: true,
                };
            }
            sent += 1;
            outbox.announced = Some(availability);
            outbox.reannounce = false;
        }
        while let Some(text) = outbox.lifecycle.front() {
            if !try_send(text) {
                return Delivery {
                    sent,
                    pending: true,
                };
            }
            sent += 1;
            outbox.lifecycle.pop_front();
        }
        // Stats: each live share's latest sample, once a second, tracked per
        // share, so a refused row is retried alone and an accepted one is not
        // sent twice.
        let live_ids: Vec<&ShareId> = live.iter().map(|(id, ..)| id).collect();
        outbox.stats_sent.retain(|id, _| live_ids.contains(&id));
        let mut pending = false;
        for (share_id, _, stats) in &live {
            let due = outbox
                .stats_sent
                .get(share_id)
                .is_none_or(|last| last.elapsed() >= STATS_EVERY.mul_f32(0.9));
            if !due {
                continue;
            }
            let latest = *locked(stats);
            if try_send(&latest.message_for(share_id).to_text()) {
                sent += 1;
                outbox.stats_sent.insert(share_id.clone(), Instant::now());
            } else {
                pending = true;
            }
        }
        Delivery { sent, pending }
    }

    /// Whether texts are waiting for [`Self::deliver`].
    #[must_use]
    pub fn has_pending(&self) -> bool {
        let outbox = locked(&self.outbox);
        outbox.overflowed || !outbox.lifecycle.is_empty()
    }

    /// Whether the encoder of `session_monitor_id` should force a key frame
    /// now: the operator's own wish, or a share's need, paced at most once
    /// every [`arcen_media::share_fanout::KEY_FRAME_INTERVAL`] per live share.
    /// Call it where the encoder decides; never waits for a share.
    #[must_use]
    pub fn key_frame_due(&self, session_monitor_id: u16, operator_requested: bool) -> bool {
        let ticket = self.key_frame_ticket(session_monitor_id, operator_requested);
        let due = ticket.is_due();
        self.commit_key_frame(ticket);
        due
    }

    /// The two-step form of [`Self::key_frame_due`]: decides, but commits no
    /// pacing. Request the key frame when [`ShareKeyFrameTicket::is_due`],
    /// and call [`Self::commit_key_frame`] once the agent or encoder accepted
    /// the request; a refused request is asked again at once, not after 2 s.
    pub fn key_frame_ticket(
        &self,
        session_monitor_id: u16,
        operator_requested: bool,
    ) -> ShareKeyFrameTicket {
        let ticket = self
            .distributor
            .existing(session_monitor_id)
            .map(|fanout| fanout.key_frame_ticket(operator_requested, Instant::now()));
        ShareKeyFrameTicket {
            monitor: session_monitor_id,
            due: ticket.as_ref().map_or(
                operator_requested,
                arcen_media::share_fanout::KeyFrameTicket::is_due,
            ),
            ticket,
        }
    }

    /// Commits the pacing of an accepted [`Self::key_frame_ticket`].
    pub fn commit_key_frame(&self, ticket: ShareKeyFrameTicket) {
        if let (Some(inner), Some(fanout)) =
            (ticket.ticket, self.distributor.existing(ticket.monitor))
        {
            fanout.commit_key_frame(inner, Instant::now());
        }
    }

    /// Share connections attached to `session_monitor_id` now.
    #[must_use]
    pub fn attached_shares(&self, session_monitor_id: u16) -> usize {
        self.distributor
            .existing(session_monitor_id)
            .map_or(0, |fanout| fanout.share_count())
    }

    /// Live shares of this session.
    #[must_use]
    pub fn live_shares(&self) -> usize {
        self.tap.live.load(Ordering::Acquire)
    }
}

impl Drop for ShareSession {
    fn drop(&mut self) {
        if let Some(lanes) = &self.lanes {
            lanes.clear_lane_tap();
        }
    }
}

impl std::fmt::Debug for ShareSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ShareSession")
            .field("key", &self.key)
            .field("live_shares", &self.live_shares())
            .finish_non_exhaustive()
    }
}

/// Lanes numbered for gap detection.
const LANES: usize = 4;
const AUDIO_LANE: usize = 2;

fn lane_index(role: LaneRole) -> usize {
    match role {
        LaneRole::Video => 0,
        LaneRole::Refine => 1,
        LaneRole::AudioOutput => AUDIO_LANE,
        _ => 3,
    }
}

/// One record handed from the operator's lane writer to the distributor.
struct Handoff {
    /// The record's place in the order the lane accepted records.
    seq: u64,
    /// Which lane and its own running number (see `TapCore::lane_seq`).
    lane: usize,
    lane_seq: u64,
    class: ShareRecordClass,
    bytes: ShareBytes,
}

/// What the lane tap shares with its session: the handoff, the loss marker
/// and the counts. Nothing in it can wait.
struct TapCore {
    /// Live shares of the session.
    live: AtomicUsize,
    /// Share connections attached now: only with one is a picture or audio
    /// record kept (a cursor image always is).
    attached: AtomicUsize,
    /// The sequence of the last record seen.
    seq: AtomicU64,
    /// Per-lane counters: a missing number between two records handed over is
    /// a loss, however many there were and whatever order they were lost in.
    lane_seq: [AtomicU64; LANES],
    /// The highest sequence that was lost (the handoff was full): the
    /// distributor resynchronises at exactly that boundary.
    lost_seq: AtomicU64,
    inflight: AtomicUsize,
    tx: SyncSender<Handoff>,
}

impl TapCore {
    /// Records a loss that needs the pictures to resynchronise. A lost audio
    /// record needs none: the picture fan-outs stay as they are.
    fn note_loss(&self, lane: usize, seq: u64) {
        if lane != AUDIO_LANE {
            self.lost_seq.fetch_max(seq, Ordering::AcqRel);
        }
    }

    /// Hands `record` over without waiting; a full handoff is a loss that is
    /// ordered with the missing record, not with whatever is dequeued next.
    fn hand_off(&self, record: Handoff) {
        let len = record.bytes.len();
        let (seq, lane) = (record.seq, record.lane);
        // Reserve the bytes atomically: concurrent producers cannot overshoot.
        let before = self.inflight.fetch_add(len, Ordering::AcqRel);
        if before.saturating_add(len) > HANDOFF_BYTES {
            self.inflight.fetch_sub(len, Ordering::AcqRel);
            self.note_loss(lane, seq);
            return;
        }
        match self.tx.try_send(record) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.inflight.fetch_sub(len, Ordering::AcqRel);
                self.note_loss(lane, seq);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.inflight.fetch_sub(len, Ordering::AcqRel);
            }
        }
    }
}

/// Keeps `attached` right on every exit of a share connection.
struct AttachedGuard(Arc<TapCore>);

impl Drop for AttachedGuard {
    fn drop(&mut self) {
        self.0.attached.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The lane tap of one session: looks at the borrowed record and, if a share
/// wants it, hands a cheap handle over. No copy, no lock, no wait.
struct SessionTap(Arc<TapCore>);

impl LaneTap for SessionTap {
    fn enqueued(&self, role: LaneRole, record: &Bytes) {
        let core = &self.0;
        let payload: &[u8] = match role {
            LaneRole::Video | LaneRole::Refine | LaneRole::AudioOutput => record,
            LaneRole::InputCursor => match SessionRecord::binary_payload(record) {
                Some(payload) => payload,
                None => return,
            },
            _ => return,
        };
        // With no attached share only a cursor image is kept (a later share
        // needs it); everything else is dropped before it is classified.
        let image = payload.first() == Some(&(FrameType::CursorUpdate as u8));
        if core.attached.load(Ordering::Acquire) == 0 && !image {
            return;
        }
        let Some(class) = classify_record(payload) else {
            return;
        };
        let seq = core.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let lane = lane_index(role);
        let lane_seq = core.lane_seq[lane].fetch_add(1, Ordering::AcqRel) + 1;
        core.hand_off(Handoff {
            seq,
            lane,
            lane_seq,
            class,
            bytes: ShareBytes::new(record.slice_ref(payload)),
        });
    }
}

/// The per-session routing: the fan-out of each monitor, the sticky cursor
/// image and the cache that makes a reference update self-contained. Runs on
/// a thread of its own, so nothing on the operator's path touches it.
struct Distributor {
    fanouts: Mutex<HashMap<u16, Arc<ShareFanout>>>,
    sticky: Mutex<Option<ShareBytes>>,
    /// The inline PNGs the operator's lane holds, by id, in the lane's own
    /// least-recently-used order.
    cursor_cache: Mutex<CursorImageCache<Arc<Vec<u8>>>>,
    queue: ShareQueueConfig,
}

impl Distributor {
    fn start(queue: ShareQueueConfig) -> (Arc<TapCore>, Arc<Self>) {
        let (tx, rx) = std::sync::mpsc::sync_channel(HANDOFF_RECORDS);
        let tap = Arc::new(TapCore {
            live: AtomicUsize::new(0),
            attached: AtomicUsize::new(0),
            seq: AtomicU64::new(0),
            lane_seq: std::array::from_fn(|_| AtomicU64::new(0)),
            lost_seq: AtomicU64::new(0),
            inflight: AtomicUsize::new(0),
            tx,
        });
        let distributor = Arc::new(Self {
            fanouts: Mutex::new(HashMap::new()),
            sticky: Mutex::new(None),
            cursor_cache: Mutex::new(CursorImageCache::default()),
            queue,
        });
        let routing = Arc::clone(&distributor);
        let core = Arc::downgrade(&tap);
        std::thread::spawn(move || routing.run(&rx, &core));
        (tap, distributor)
    }

    fn run(&self, rx: &Receiver<Handoff>, core: &Weak<TapCore>) {
        let mut applied_loss = 0;
        let mut expected = [0u64; LANES];
        loop {
            let received = rx.recv_timeout(Duration::from_millis(50));
            let Some(core) = core.upgrade() else {
                return;
            };
            let lost = core.lost_seq.load(Ordering::Acquire);
            match received {
                Ok(handoff) => {
                    core.inflight
                        .fetch_sub(handoff.bytes.len(), Ordering::AcqRel);
                    // A number missing on a picture or cursor lane is a gap
                    // before this record: every share resynchronises before
                    // it, so a delta is never delivered across any loss. (A
                    // missing audio record needs no key frame.)
                    let gap = expected[handoff.lane] != 0
                        && handoff.lane_seq != expected[handoff.lane]
                        && handoff.lane != AUDIO_LANE;
                    expected[handoff.lane] = handoff.lane_seq + 1;
                    let tail = lost > applied_loss && handoff.seq > lost;
                    if tail {
                        applied_loss = lost;
                    }
                    if gap || tail {
                        self.resync();
                    }
                    self.route(&handoff);
                }
                Err(RecvTimeoutError::Timeout) => {
                    // Nothing came after a loss: the shares still hold a stale
                    // picture and must be told to resynchronise.
                    if lost > applied_loss {
                        applied_loss = lost;
                        self.resync();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn resync(&self) {
        for fanout in self.all() {
            fanout.mark_lost();
        }
    }

    fn route(&self, handoff: &Handoff) {
        if handoff.class.kind == ShareRecordKind::CursorImage {
            self.cursor_image(handoff);
            return;
        }
        for (monitor, fanout) in self.listed() {
            if handoff.class.belongs_to(monitor) {
                fanout.offer_sequenced(
                    handoff.class.kind,
                    handoff.class.key_frame,
                    handoff.bytes.clone(),
                    handoff.seq,
                );
            }
        }
    }

    fn listed(&self) -> Vec<(u16, Arc<ShareFanout>)> {
        locked(&self.fanouts)
            .iter()
            .map(|(monitor, fanout)| (*monitor, Arc::clone(fanout)))
            .collect()
    }

    fn all(&self) -> Vec<Arc<ShareFanout>> {
        self.listed()
            .into_iter()
            .map(|(_, fanout)| fanout)
            .collect()
    }

    /// A cursor update, made self-contained and offered. An inline image is
    /// remembered in the operator lane's own LRU; a reference is **resolved**
    /// from it (a hit marks it used, as the lane's mirror does) into a record
    /// that carries the image inline with the update's own sequence and
    /// metadata, so every share, live or joining, can show it. A reference to
    /// an image never seen inline is not offered.
    fn cursor_image(&self, handoff: &Handoff) {
        let Ok(mut update) = decode_cursor_update(&handoff.bytes) else {
            return;
        };
        let (resolved, offer) = match &mut update.appearance {
            CursorAppearance::Hidden => (handoff.bytes.clone(), None),
            CursorAppearance::Image(reference) => {
                let (id, width, height) = (reference.id, reference.width, reference.height);
                let inline = reference.inline_png.is_some();
                let resolved = if let Some(png) = &reference.inline_png {
                    let weight = CursorImageCache::<()>::weight(width, height);
                    locked(&self.cursor_cache).insert(id, weight, Arc::new(png.clone()));
                    handoff.bytes.clone()
                } else {
                    let Some(png) = locked(&self.cursor_cache).touch(id).cloned() else {
                        return;
                    };
                    reference.inline_png = Some(png.as_ref().clone());
                    let Ok(bytes) = encode_cursor_update(&update) else {
                        return;
                    };
                    ShareBytes::new(bytes)
                };
                let offer = CursorOffer {
                    id,
                    width,
                    height,
                    inline,
                    resolved: resolved.clone(),
                };
                (resolved, Some(offer))
            }
        };
        *locked(&self.sticky) = Some(resolved.clone());
        for fanout in self.all() {
            fanout.set_sticky(Some(resolved.clone()));
            // Not cut off by the attach sequence: an image that was already
            // in the handoff when a share attached is newer than the sticky
            // one it was seeded with, and must follow it. A share that holds
            // the image gets the operator's record unchanged.
            match &offer {
                Some(offer) => fanout.offer_cursor_update(handoff.bytes.clone(), offer),
                None => fanout.offer_sequenced(
                    ShareRecordKind::CursorImage,
                    false,
                    handoff.bytes.clone(),
                    u64::MAX,
                ),
            }
        }
    }

    fn fanout_for(&self, monitor: u16) -> Arc<ShareFanout> {
        let mut fanouts = locked(&self.fanouts);
        Arc::clone(fanouts.entry(monitor).or_insert_with(|| {
            let fanout = Arc::new(ShareFanout::new(self.queue));
            fanout.set_sticky(locked(&self.sticky).clone());
            fanout
        }))
    }

    fn existing(&self, monitor: u16) -> Option<Arc<ShareFanout>> {
        locked(&self.fanouts).get(&monitor).cloned()
    }

    fn forget_share(&self, monitor: u16, share_id: &ShareId) {
        if let Some(fanout) = self.existing(monitor) {
            fanout.forget_share(share_id);
        }
    }
}

/// What a broker may send on an attached share connection: only the two
/// documented messages. Every other record, of every kind (a ping or a pong
/// included: they are application records here), is `None` and closes the
/// connection.
#[must_use]
pub fn broker_record_of(record: &SessionRecord) -> Option<ShareBrokerRecord> {
    match record {
        SessionRecord::Text(text) => ShareBrokerRecord::read(text),
        SessionRecord::Binary(_)
        | SessionRecord::Close(_)
        | SessionRecord::Ping(_)
        | SessionRecord::Pong(_) => None,
    }
}

struct Writers {
    lanes: LaneConnection,
    video: Option<LocalLaneWriter>,
    audio: Option<LocalLaneWriter>,
}

impl Writers {
    /// Sends one record on its media lane; `Ok(true)` when the lane was
    /// replaced (the share needs a key frame).
    async fn send(&mut self, kind: ShareRecordKind, bytes: &ShareBytes) -> Result<bool, ()> {
        let (slot, role) = if kind == ShareRecordKind::Audio {
            (&mut self.audio, LaneRole::AudioOutput)
        } else {
            (&mut self.video, LaneRole::Video)
        };
        if slot.is_none() {
            *slot = Some(
                LocalLaneWriter::open(&self.lanes, role)
                    .await
                    .map_err(|_| ())?,
            );
        }
        let writer = slot.as_mut().ok_or(())?;
        let frame = bytes
            .downcast_ref::<Bytes>()
            .cloned()
            .unwrap_or_else(|| Bytes::copy_from_slice(bytes));
        match writer.send(frame).await {
            Ok(LaneWriteOutcome::Reopened { .. }) => Ok(true),
            Ok(_) => Ok(false),
            Err(_) => Err(()),
        }
    }
}

async fn cancelled(cancel: &mut watch::Receiver<Option<ShareEndReason>>) -> ShareEndReason {
    loop {
        if let Some(reason) = *cancel.borrow_and_update() {
            return reason;
        }
        if cancel.changed().await.is_err() {
            return ShareEndReason::SessionEnded;
        }
    }
}

/// Ends the connection's lanes at once: what is queued on them is dropped,
/// not flushed.
fn close_now(socket: &SessionLaneSocket) {
    socket
        .lanes()
        .end(arcen_transport::lanes::LaneEndReason::Closed);
}

/// The share's writer: its own task, so a pending write never delays the
/// control loop. Sends in bounded slices, tells the receiver when it is ready
/// (idle or just written, never while a write is pending) and reports failure.
async fn write_loop(
    lanes: LaneConnection,
    receiver: Arc<arcen_media::share_fanout::ShareReceiver>,
    notify: Arc<Notify>,
    failed: oneshot::Sender<()>,
) {
    let mut writers = Writers {
        lanes,
        video: None,
        audio: None,
    };
    loop {
        let mut slice = Instant::now();
        let mut sent = 0;
        while let Some(record) = receiver.try_next() {
            let written =
                tokio::time::timeout(WRITE_STALL, writers.send(record.kind, &record.bytes)).await;
            let Ok(Ok(reopened)) = written else {
                let _ = failed.send(());
                return;
            };
            receiver.note_sent(&record);
            receiver.writer_ready();
            if reopened {
                receiver.request_keyframe();
            }
            sent += 1;
            if sent >= DRAIN_BATCH || slice.elapsed() >= DRAIN_SLICE {
                tokio::task::yield_now().await;
                sent = 0;
                slice = Instant::now();
            }
        }
        // Idle and healthy: no write is pending, so the share may ask for a
        // key frame even though there was nothing to send.
        receiver.writer_ready();
        notify.notified().await;
    }
}

/// Offers `text` to the broker's control lane only if it is ready now.
fn try_send_text(socket: &mut SessionLaneSocket, text: String) -> bool {
    let ready = futures_util::future::poll_fn(|context| {
        futures_util::Sink::<SessionRecord>::poll_ready(std::pin::Pin::new(&mut *socket), context)
    })
    .now_or_never();
    if !matches!(ready, Some(Ok(()))) {
        return false;
    }
    let accepted = futures_util::Sink::<SessionRecord>::start_send(
        std::pin::Pin::new(&mut *socket),
        SessionRecord::Text(text),
    )
    .is_ok();
    // Start the write; a lane that cannot finish it now finishes it later.
    let _ = futures_util::future::poll_fn(|context| {
        futures_util::Sink::<SessionRecord>::poll_flush(std::pin::Pin::new(&mut *socket), context)
    })
    .now_or_never();
    accepted
}

async fn drive(
    mut socket: SessionLaneSocket,
    share_id: ShareId,
    mut cancel: watch::Receiver<Option<ShareEndReason>>,
    stats: Arc<Mutex<ShareQueueStats>>,
    fanout: Arc<ShareFanout>,
    tap: Arc<TapCore>,
) -> ShareServeEnd {
    let Ok(grant) = grant_attachment(
        socket.lanes(),
        next_attachment_generation(),
        LaneRoleSet::all(),
    ) else {
        return ShareServeEnd::Failed;
    };
    let granted = serde_json::to_string(&grant).unwrap_or_default();
    if socket.send(SessionRecord::Text(granted)).await.is_err() {
        return ShareServeEnd::Failed;
    }
    let notify = Arc::new(Notify::new());
    let wake = Arc::clone(&notify);
    // The share takes only records handed over after this point: a stale key
    // frame from before the attach (or from an earlier share of the monitor)
    // never seeds it. The tap keeps pictures only while one is attached.
    let cutoff = tap.seq.load(Ordering::Acquire);
    let receiver = Arc::new(fanout.add_share_since(&share_id, cutoff, move || wake.notify_one()));
    tap.attached.fetch_add(1, Ordering::AcqRel);
    let _attached = AttachedGuard(tap);
    let (failed, mut writer_failed) = oneshot::channel();
    // Owned by this future: dropping it (a cancelled serving task) aborts the
    // writer, which drops its receiver and lane writers.
    let _writer = ScopedTask::spawn(write_loop(
        socket.lanes().clone(),
        Arc::clone(&receiver),
        notify,
        failed,
    ));
    let mut tick = tokio::time::interval(STATS_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let end = loop {
        tokio::select! {
            biased;
            reason = cancelled(&mut cancel) => {
                close_now(&socket);
                break ShareServeEnd::Ended(reason);
            }
            incoming = socket.next() => match incoming {
                Some(Ok(record)) => match broker_record_of(&record) {
                    Some(ShareBrokerRecord::KeyframeRequest) => receiver.request_keyframe(),
                    Some(ShareBrokerRecord::Detach) => {
                        close_now(&socket);
                        break ShareServeEnd::Detached;
                    }
                    None => break ShareServeEnd::BrokerGone,
                },
                _ => break ShareServeEnd::BrokerGone,
            },
            _ = tick.tick() => {
                let snapshot = receiver.stats();
                *locked(&stats) = snapshot;
                // Best effort: a control lane that is not ready now skips this
                // sample (the next one is newer), and never delays a read.
                let _ = try_send_text(&mut socket, snapshot.message_for(&share_id).to_text());
            }
            _ = &mut writer_failed => {
                close_now(&socket);
                break ShareServeEnd::Failed;
            }
        }
    };
    *locked(&stats) = receiver.stats();
    end
}

#[cfg(test)]
mod tests;
