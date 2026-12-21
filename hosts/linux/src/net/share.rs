// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Display share on the Linux Pier (ADR 0037): what only this Pier can do, on
//! top of the portable driver (`arcen_session::share_driver`).
//!
//! The driver offers, taps, serves and ends a share. It taps the operator's
//! lanes after their final enqueue, so this Pier has no tap, sender, notice
//! scheduling or cancellation of its own. What stays here, because the
//! operating system forces it:
//!
//! - reading `pier.json`'s `sharing` key and the paired-broker file, off the
//!   relay, into the driver's snapshot ([`start`], [`PolicyReader`]);
//! - [`ShareFeed`], one attachment's glue: delivering the driver's texts to the
//!   Deck (`try_send`, never waiting), the encoder's key-frame request through
//!   the slot's own arbitration, logind's lock of the bound desktop reported to
//!   the driver as a [`NativeStateReport`], and the end reason of an attachment;
//! - the driver's typed events, written to the log with reason tokens and a
//!   redacted share label only ([`log_event`]);
//! - the share connection's socket, and the refusal a Pier with no paired book
//!   gives.
//!
//! A single-monitor session without `multi_monitor_v1` is session monitor
//! [`arcen_protocol::share::SINGLE_STREAM_SESSION_MONITOR_ID`].

use std::future::Future;
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use arcen_protocol::share::ShareEndReason;
use arcen_session::native_state::NativeStateReport;
use arcen_session::paired_status::{FileStore, PairedPeerBook};
use arcen_session::share_driver::{
    ScopedTask, ShareEvent, ShareHub, ShareSession, ShareSessionOwner, ShareSnapshot,
    ShareSnapshotCell, SnapshotRefresher,
};
use arcen_session::share_registry::SharingPolicy;
use tokio::sync::mpsc;
use tracing::{debug, info};

use crate::logging::target::{NET, SESSION};

type PairedBook = PairedPeerBook<FileStore>;
type SharedNote = arcen_session::paired_status::ViaBrokerNote<FileStore>;

/// How often the Pier reads `sharing` and the paired broker again.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(2);
/// How often the encoder is asked whether a share needs a key frame.
const KEY_FRAME_POLL: Duration = Duration::from_millis(100);
/// How often the bound desktop's lock is read.
const LOCK_POLL: Duration = Duration::from_secs(2);
/// The longest one read of the desktop's lock may take.
const LOCK_PROBE_BOUND: Duration = Duration::from_secs(2);
/// How often the driver's texts go to the Deck, besides when it asks to be
/// sent.
const OUTBOX_EVERY: Duration = Duration::from_secs(1);

/// The session's record of the broker its Deck named (ADR 0036), with the
/// book and address a share decision reads.
#[derive(Debug)]
pub(crate) struct ViaBrokerNote {
    note: SharedNote,
}

impl ViaBrokerNote {
    pub(crate) fn new(book: Arc<PairedBook>, source: IpAddr) -> Self {
        Self {
            note: SharedNote::new(book, source),
        }
    }

    /// Reads `text` as a `via_broker`; `true` when it was one.
    pub(crate) fn offer(&self, text: &str) -> bool {
        self.note.offer(text)
    }

    fn via_fingerprint(&self) -> Option<String> {
        self.note.via_fingerprint()
    }
}

/// Reads the `sharing` key of the configuration again through the Pier's own
/// loader ([`crate::config::load`]: the schema, the platform checks, every key),
/// keeping the last valid policy when the file cannot be read or does not
/// load. A document the Pier would refuse at start changes nothing.
pub(crate) struct PolicyReader {
    path: Option<PathBuf>,
    last: SharingPolicy,
}

impl PolicyReader {
    pub(crate) fn new(path: Option<PathBuf>, loaded: SharingPolicy) -> Self {
        Self { path, last: loaded }
    }

    /// The policy in force now. Blocks on a small file: only the snapshot
    /// refresher's own thread calls it, never the operator's relay.
    pub(crate) fn read(&mut self) -> SharingPolicy {
        if let Some(path) = &self.path {
            if let Ok(Some(loaded)) = crate::config::load(Some(path.clone())) {
                self.last = loaded.value.sharing;
            }
        }
        self.last
    }
}

/// The Pier's share hub, and the thread that keeps its snapshot current.
pub(crate) struct ShareRuntime {
    hub: ShareHub,
    _refresher: Option<SnapshotRefresher>,
}

static RUNTIME: OnceLock<ShareRuntime> = OnceLock::new();

/// Starts the Pier's one hub, with a refresher that reads the configuration's
/// `sharing` key and the paired broker (`book`) every [`SNAPSHOT_EVERY`]. The
/// first call wins.
pub(crate) fn start(
    config_path: Option<PathBuf>,
    loaded: SharingPolicy,
    book: impl Fn() -> Option<Arc<PairedBook>> + Send + 'static,
) {
    let _ = RUNTIME.get_or_init(|| runtime(SNAPSHOT_EVERY, config_path, loaded, book));
}

/// A hub with a refresher of its own (`start` keeps one for the process).
pub(crate) fn runtime(
    every: Duration,
    config_path: Option<PathBuf>,
    loaded: SharingPolicy,
    book: impl Fn() -> Option<Arc<PairedBook>> + Send + 'static,
) -> ShareRuntime {
    let cell = ShareSnapshotCell::new();
    let mut policy = PolicyReader::new(config_path, loaded);
    let refresher = cell.spawn_refresher(every, move || {
        Some(ShareSnapshot {
            paired: book().and_then(|book| book.paired_broker()),
            policy: policy.read(),
        })
    });
    let hub = ShareHub::new(cell);
    hub.set_event_sink(log_event);
    ShareRuntime {
        hub,
        _refresher: Some(refresher),
    }
}

impl ShareRuntime {
    pub(crate) fn hub(&self) -> ShareHub {
        self.hub.clone()
    }
}

/// The Pier's hub: the one `start` made, or an idle one (nothing paired,
/// sharing allowed) when none was started.
pub(crate) fn hub() -> ShareHub {
    static IDLE: OnceLock<ShareHub> = OnceLock::new();
    RUNTIME.get().map_or_else(
        || {
            IDLE.get_or_init(|| {
                let hub = ShareHub::new(ShareSnapshotCell::new());
                hub.set_event_sink(log_event);
                hub
            })
            .clone()
        },
        ShareRuntime::hub,
    )
}

/// A key for the next attachment's shares.
pub(crate) fn next_session_key() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed).saturating_add(1)
}

/// The logind session whose lock a share follows: any bound desktop that has
/// one (a joined console, or a desktop Arcen created through logind and locks
/// when a Deck leaves). `None` for a session with no logind session.
pub(crate) fn lock_session_id(
    metadata: &crate::session::lifecycle::SessionMetadata,
) -> Option<&str> {
    Some(metadata.session_id.as_str()).filter(|id| !id.is_empty())
}

/// Asks logind whether the joined desktop is locked (`None`: no answer).
pub(crate) type LockProbe =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<bool>> + Send>> + Send + Sync>;

/// Sends each change of the bound desktop's lock to the sender as it happens
/// and returns when the source ends (the feed then retries).
pub(crate) type LockFollow = Arc<
    dyn Fn(mpsc::UnboundedSender<bool>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync,
>;

/// How long the feed waits before it follows logind's events again.
const FOLLOW_RETRY: Duration = Duration::from_secs(5);

/// What one attachment tells its share feed.
pub(crate) struct FeedInit {
    /// The session's shares; dropping the feed drops it, which closes them.
    pub(crate) owner: ShareSessionOwner,
    pub(crate) via: Option<Arc<ViaBrokerNote>>,
    /// The session monitors being served (`served_monitors_of_hello`).
    pub(crate) monitors: Vec<u16>,
    /// Offers a text to the Deck's control lane without waiting; `true` when
    /// the lane accepted it.
    pub(crate) send: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// Asks the encoder of a monitor for a key frame through its slot's own
    /// request arbitration; `true` when the encoder has the request (now, or
    /// already in flight), `false` when it refused it.
    pub(crate) request_key_frame: Arc<dyn Fn(u16) -> bool + Send + Sync>,
    /// Whether the bound desktop can lock, and how logind answers.
    pub(crate) lock_probe: Option<LockProbe>,
    /// logind's own lock and unlock events, so a lock over before the next
    /// poll is still seen; the poll stays for the first reading and recovery.
    pub(crate) lock_events: Option<LockFollow>,
}

/// One attachment's share glue over the driver's session. **The only holder
/// of the session's owner, and not cloneable**: it lives in the operator's
/// scope, so cancelling that scope drops it and closes the shares. Tasks that
/// only use the session take a [`ShareFeedHandle`].
pub(crate) struct ShareFeed {
    owner: ShareSessionOwner,
    handle: ShareFeedHandle,
    send: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// The timer task and the lock watcher, each on a task of its own so a
    /// slow logind never delays a text, a key-frame request or the operator's
    /// lanes. Aborted when the feed drops.
    tasks: Mutex<Vec<ScopedTask>>,
    /// What stops the attachment's media and input for a share ending late
    /// (set by the attachment, run by [`Self::begin_end`]).
    halt: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    gate: Arc<LockGate>,
}

/// Orders the lock watcher's reports against [`ShareFeed::begin_end`] (abort is not join).
#[derive(Default)]
struct LockGate {
    closed: std::sync::atomic::AtomicBool,
    section: Mutex<()>,
}

impl LockGate {
    fn report(&self, report: impl FnOnce()) {
        let _section = self.section.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.closed.load(Ordering::Acquire) {
            report();
        }
    }
}

/// The note of the broker a Deck names, only for an attachment that holds a
/// session lease: a share is offered only within a signed-in session (ADR 0037),
/// so one without a lease (the no-auth lab build) has no note to offer from.
pub(crate) fn via_broker_note(
    book: Option<Arc<PairedBook>>,
    source: Option<IpAddr>,
    leased: bool,
) -> Option<Arc<ViaBrokerNote>> {
    let (book, source) = book.zip(source).filter(|_| leased)?;
    Some(Arc::new(ViaBrokerNote::new(book, source)))
}

/// What a task that only uses the session holds: it cannot keep the shares
/// alive (the owner is the feed's alone).
#[derive(Clone)]
pub(crate) struct ShareFeedHandle {
    session: Arc<ShareSession>,
    via: Option<Arc<ViaBrokerNote>>,
}

impl ShareFeedHandle {
    /// The Deck named a broker (ADR 0036): the Share button follows.
    pub(crate) fn via_changed(&self) {
        if let Some(via) = &self.via {
            self.session.note_via_fingerprint(via.via_fingerprint());
        }
        self.session.wake().notify_one();
    }

    /// A control text from the Deck: `true` when it was a share message. In
    /// memory only, never awaits.
    pub(crate) fn on_deck_text(&self, text: &str) -> bool {
        self.session.on_deck_text(text)
    }
}

/// The longest the final share texts are given to reach the Deck's control
/// lane before the terminal Close follows them.
const FLUSH_BOUND: Duration = Duration::from_secs(1);

impl ShareFeed {
    /// Starts the feed's tasks; needs a tokio runtime and returns at once: it
    /// waits for nothing (the operator's lane writers start right after).
    pub(crate) fn start(init: FeedInit) -> Self {
        let FeedInit {
            owner,
            via,
            monitors,
            send,
            request_key_frame,
            lock_probe,
            lock_events,
        } = init;
        let session = owner.handle();
        session.set_served_monitors(&monitors);
        if lock_probe.is_some() {
            // No share starts until the watcher has read the desktop once: an
            // unanswered probe is unknown, never "unlocked".
            session.require_native_state();
        }
        let handle = ShareFeedHandle {
            session: Arc::clone(&session),
            via,
        };
        handle.via_changed();
        let gate = Arc::<LockGate>::default();
        let mut tasks = vec![ScopedTask::spawn(timers(
            Arc::clone(&session),
            monitors,
            Arc::clone(&send),
            request_key_frame,
        ))];
        if let Some(probe) = lock_probe {
            let (events_tx, events_rx) = mpsc::unbounded_channel();
            let follows = lock_events.is_some();
            if let Some(follow) = lock_events {
                tasks.push(ScopedTask::spawn(follow_lock(follow, events_tx)));
            }
            tasks.push(ScopedTask::spawn(watch_lock(
                session,
                probe,
                events_rx,
                follows,
                gate.clone(),
            )));
        }
        Self {
            owner,
            handle,
            send,
            tasks: Mutex::new(tasks),
            halt: Mutex::new(None),
            gate,
        }
    }

    /// A handle for the tasks that only use the session.
    pub(crate) fn handle(&self) -> ShareFeedHandle {
        self.handle.clone()
    }

    /// The attachment ended for `reason` and nothing will be written to the
    /// Deck after this: every share ends, and the Deck is offered what its
    /// control lane still accepts, once.
    pub(crate) fn finish(&self, reason: ShareEndReason) {
        self.end_shares(reason);
        let send = &self.send;
        let _ = self.handle.session.deliver(|text| send(text));
    }

    /// Live shares of this attachment.
    pub(crate) fn live_shares(&self) -> usize {
        self.handle.session.live_shares()
    }

    /// Sets what [`Self::begin_end`] stops besides the shares: the Deck's input.
    pub(crate) fn on_halt(&self, halt: impl Fn() + Send + Sync + 'static) {
        *self.halt.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(halt));
    }

    /// The attachment is ending but a share's final reason is still being
    /// settled: the lock watch and timers stop (nothing may finalise the
    /// cancelled batch meanwhile), every share is cancelled now (nothing
    /// starts, attaches or streams again; the Deck is told nothing yet) and
    /// the registered input stops. The reason follows with
    /// [`Self::finish_flushing`]. Returns the shares cancelled.
    pub(crate) fn begin_end(&self) -> usize {
        self.stop_tasks();
        self.gate.closed.store(true, Ordering::Release);
        drop(
            self.gate
                .section
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        if let Some(halt) = self
            .halt
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            halt();
        }
        self.handle.session.begin_end()
    }

    /// The attachment is about to send the terminal Close: every share ends
    /// now, and the final texts (`share_ended` for each) are handed to the
    /// control lane, in order, for as long as it accepts them (at most
    /// [`FLUSH_BOUND`]), so they reach a connected Deck before the Close does.
    pub(crate) async fn finish_flushing(&self, reason: ShareEndReason) {
        self.end_shares(reason);
        let session = &self.handle.session;
        let send = &self.send;
        let deadline = Instant::now() + FLUSH_BOUND;
        loop {
            let delivery = session.deliver(|text| send(text));
            if !delivery.pending && !session.has_pending() {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn end_shares(&self, reason: ShareEndReason) {
        self.stop_tasks();
        self.owner.end(reason);
        self.owner.close();
    }

    fn stop_tasks(&self) {
        // Dropping a scoped task aborts it.
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

impl Drop for ShareFeed {
    fn drop(&mut self) {
        // The owner drops with it, which closes the session even when the
        // operator's scope was cancelled before `finish`.
        self.stop_tasks();
    }
}

/// What the event follower tells the watcher.
enum LockEvent {
    /// A reading from logind's events; the first of each subscription is its
    /// reading taken after subscribing.
    Locked(bool),
    /// The subscription ended: nothing proves what happened since.
    Lost,
}

/// Follows the bound desktop's lock on a task of its own and reports it to the
/// driver. Without a follower the first answered probe is the `initial` report
/// that opens the share gate (an unanswered probe leaves it closed: unknown is
/// not unlocked). With a follower only its first reading after subscribing
/// opens the gate, so a poll answer can never stand in for events nobody was
/// listening to; losing the subscription suspends starts and ends the shares
/// until a fresh reading arrives;
/// `lock_epoch` rises on every lock seen, so a lock over by the next sample
/// still ended the shares.
async fn watch_lock(
    session: Arc<ShareSession>,
    probe: LockProbe,
    mut events: mpsc::UnboundedReceiver<LockEvent>,
    follows: bool,
    gate: Arc<LockGate>,
) {
    // Polls run on a task of their own, so a slow answer never holds up an
    // event. Each carries the number of events seen when it began: an answer
    // that an event overtook is older than what is known and is dropped.
    let seen = Arc::new(AtomicU64::new(0));
    let (answers_tx, mut answers) = mpsc::unbounded_channel::<(u64, bool)>();
    let _poller = ScopedTask::spawn({
        let seen = Arc::clone(&seen);
        async move {
            let mut tick = tokio::time::interval(LOCK_POLL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let began = seen.load(Ordering::Acquire);
                // A hung logind is "no answer", never "unlocked".
                if let Ok(Some(locked)) = tokio::time::timeout(LOCK_PROBE_BOUND, probe()).await {
                    if answers_tx.send((began, locked)).is_err() {
                        return;
                    }
                }
            }
        }
    });
    let mut state = LockState::default();
    let mut events_open = true;
    // Until the follower has a reading after subscribing, polls are not heard.
    let mut gated = follows;
    loop {
        tokio::select! {
            biased;
            event = events.recv(), if events_open => match event {
                Some(event) => {
                    seen.fetch_add(1, Ordering::AcqRel);
                    gate.report(|| state.event(&session, event, &mut gated));
                }
                None => events_open = false,
            },
            answer = answers.recv() => {
                let Some((began, locked)) = answer else { return };
                // Events already queued come first, in order.
                while let Ok(event) = events.try_recv() {
                    seen.fetch_add(1, Ordering::AcqRel);
                    gate.report(|| state.event(&session, event, &mut gated));
                }
                if !gated && began == seen.load(Ordering::Acquire) {
                    gate.report(|| state.apply(&session, locked));
                }
            }
        }
    }
}

/// What the lock watcher has reported so far.
#[derive(Default)]
struct LockState {
    previous: Option<bool>,
    epoch: u64,
}

impl LockState {
    /// One follower event. A reading opens the gate; a lost subscription
    /// closes it again, suspends starts and ends the shares (a lock may have
    /// come and gone unseen), and the next reading re-arms from scratch.
    fn event(&mut self, session: &ShareSession, event: LockEvent, gated: &mut bool) {
        match event {
            LockEvent::Locked(locked) => {
                *gated = false;
                self.apply(session, locked);
            }
            LockEvent::Lost => {
                *gated = true;
                self.previous = None;
                session.require_native_state();
                session.end(ShareEndReason::Locked);
            }
        }
    }

    /// Reports one reading; `lock_epoch` rises on every lock seen, so a lock
    /// that is over by the next reading still ended the shares.
    fn apply(&mut self, session: &ShareSession, locked: bool) {
        if locked && self.previous != Some(true) {
            self.epoch += 1;
        }
        session.apply_native_state(&NativeStateReport::new(
            locked,
            false,
            self.previous.is_none(),
            self.epoch,
        ));
        self.previous = Some(locked);
    }
}

/// Sends the session's `LockedHint` as logind announces it, in order, until the
/// receiver is gone. It reads each value from its own
/// `org.freedesktop.DBus.Properties.PropertiesChanged` signal, not from a
/// cached property, so a lock and an unlock raised back to back both arrive
/// even when this task runs late. The subscription is installed before the
/// first reading, which is sent too, so a change between the two is not lost.
/// A signal that only invalidates the hint makes it be read again.
///
/// # Errors
///
/// When the system bus or logind cannot be reached, the session is unknown, or
/// the stream ends; the caller then keeps polling and tries again.
#[cfg(target_os = "linux")]
pub(crate) async fn follow_locked_hint(
    session_id: &str,
    events: mpsc::UnboundedSender<bool>,
) -> zbus::Result<()> {
    use futures_util::StreamExt as _;
    use zbus::zvariant::{OwnedObjectPath, Value};
    const LOGIND: &str = "org.freedesktop.login1";
    const SESSION: &str = "org.freedesktop.login1.Session";
    const HINT: &str = "LockedHint";
    let connection = zbus::Connection::system().await?;
    let manager = zbus::Proxy::new(
        &connection,
        LOGIND,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    let path = manager
        .call::<_, _, OwnedObjectPath>("GetSession", &(session_id,))
        .await?;
    let properties = zbus::fdo::PropertiesProxy::builder(&connection)
        .destination(LOGIND)?
        .path(path.as_str().to_owned())?
        .build()
        .await?;
    let mut changes = properties.receive_properties_changed().await?;
    let read = || async {
        let interface = zbus::names::InterfaceName::try_from(SESSION)?;
        let value = properties
            .get(interface, HINT)
            .await
            .map_err(zbus::Error::from)?;
        bool::try_from(value).map_err(zbus::Error::from)
    };
    if events.send(read().await?).is_err() {
        return Ok(());
    }
    while let Some(change) = changes.next().await {
        let args = change.args()?;
        if args.interface_name.as_str() != SESSION {
            continue;
        }
        let locked = match args.changed_properties.get(HINT) {
            Some(Value::Bool(locked)) => *locked,
            Some(_) => continue,
            None if args.invalidated_properties.contains(&HINT) => read().await?,
            None => continue,
        };
        if events.send(locked).is_err() {
            return Ok(());
        }
    }
    Err(zbus::Error::Failure(
        "logind PropertiesChanged stream ended".to_string(),
    ))
}

/// Keeps following logind's lock events: when the source ends (the bus was not
/// reachable, the stream ended) the watcher is told the coverage is lost, and
/// it is tried again after a pause; starts wait for its next reading.
async fn follow_lock(follow: LockFollow, events: mpsc::UnboundedSender<LockEvent>) {
    loop {
        let (readings_tx, mut readings) = mpsc::unbounded_channel();
        let mut attempt = follow(readings_tx);
        loop {
            tokio::select! {
                () = &mut attempt => break,
                reading = readings.recv() => match reading {
                    Some(locked) => {
                        if events.send(LockEvent::Locked(locked)).is_err() {
                            return;
                        }
                    }
                    None => break,
                },
            }
        }
        // What was sent before the end still counts, in order; then the loss.
        while let Ok(locked) = readings.try_recv() {
            if events.send(LockEvent::Locked(locked)).is_err() {
                return;
            }
        }
        if events.send(LockEvent::Lost).is_err() {
            return;
        }
        tokio::time::sleep(FOLLOW_RETRY).await;
    }
}

async fn timers(
    session: Arc<ShareSession>,
    monitors: Vec<u16>,
    send: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    request_key_frame: Arc<dyn Fn(u16) -> bool + Send + Sync>,
) {
    let wake = session.wake();
    let mut outbox = tokio::time::interval(OUTBOX_EVERY);
    let mut short = tokio::time::interval(KEY_FRAME_POLL);
    for interval in [&mut outbox, &mut short] {
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    }
    let mut pending = false;
    loop {
        tokio::select! {
            () = wake.notified() => {}
            _ = outbox.tick() => {}
            _ = short.tick() => {
                for monitor in &monitors {
                    if session.attached_shares(*monitor) == 0 {
                        continue;
                    }
                    // Two steps: the pacing is committed only once the encoder
                    // has the request; one it refused is asked again at once.
                    let ticket = session.key_frame_ticket(*monitor, false);
                    if ticket.is_due() && request_key_frame(*monitor) {
                        session.commit_key_frame(ticket);
                    }
                }
                // A text the control lane refused is offered again soon.
                if !pending && !session.has_pending() {
                    continue;
                }
            }
        }
        let delivery = session.deliver(|text| send(text));
        pending = delivery.pending;
    }
}

/// Writes one driver event to the log: reason tokens and the redacted share
/// label (`ShareId::log_token`) only, never a token or a whole id.
pub(crate) fn log_event(event: &ShareEvent) {
    match event {
        ShareEvent::Started { share, monitor } => {
            info!(target: SESSION, share = %share, monitor, "share started");
        }
        ShareEvent::StartRefused { reason } => {
            info!(target: SESSION, reason, "share refused");
        }
        ShareEvent::Attached { share, monitor } => {
            info!(target: SESSION, share = %share, monitor, "share attached");
        }
        ShareEvent::AttachRefused { reason } => {
            info!(target: NET, reason, "share connection refused");
        }
        ShareEvent::Ended {
            share,
            reason,
            attached,
        } => {
            info!(
                target: SESSION,
                share = %share,
                cause = reason.token(),
                attached,
                "share ended"
            );
        }
        ShareEvent::ConnectionEnded { end } => {
            debug!(target: SESSION, end = ?end, "share connection closed");
        }
    }
}

/// The share end reason of an attachment ending for `reason`: the Deck left
/// (and the console is locked), the user signed out, the display's capture
/// ended, the desk lost its privacy (and the console was handed back locked),
/// or the session ended.
pub(super) fn end_reason_of(reason: super::SessionEndReason) -> ShareEndReason {
    use super::SessionEndReason as Ended;
    match reason {
        Ended::ClientClosed
        | Ended::ReadLivenessTimeout
        | Ended::TransportError
        | Ended::WriterEnded => ShareEndReason::Disconnected,
        Ended::SignedOut => ShareEndReason::SignedOut,
        Ended::DeskPrivacyLost => ShareEndReason::Locked,
        _ => ShareEndReason::SessionEnded,
    }
}

/// Serves a connection that stated `LanePurpose::Share` through the driver.
/// A Pier with no paired book reads the first record and refuses as every
/// refusal is: silent, after the floor. `admitted` runs when the attach is
/// accepted (the pre-sign-in place is released there).
pub(crate) async fn serve_share_connection(
    hub: &ShareHub,
    socket: arcen_transport::quic::SessionLaneSocket,
    book: Option<&PairedBook>,
    source: IpAddr,
    admitted: impl FnOnce(),
) {
    match book {
        Some(book) => {
            let _ = hub
                .serve_share_connection(socket, book, source, admitted)
                .await;
        }
        None => {
            // The shared no-book refusal: a guarded read, the floor, the event.
            let _ = hub.refuse_share_connection(socket).await;
        }
    }
}

#[cfg(test)]
#[path = "share_tests.rs"]
mod tests;
