// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Sharing a display through a paired broker, the Windows Pier's half
//! (ADR 0037, #1065): native observation and sockets only. Every rule, the
//! tap, the sender, the notices and the cancellation are the shared
//! [`arcen_session::share_driver`].
//!
//! - **Snapshots, off the relay.** [`hub`] starts one refresher thread that
//!   reads the `sharing` key of `pier.json` and the paired-broker file every
//!   two seconds. A config that cannot be read or parsed keeps the last valid
//!   policy; nothing on the operator's relay reads a file.
//! - **The tap** is installed on the operator connection's lanes by
//!   `ShareHub::open_session`, so every record the operator's lanes accept,
//!   in its final form (the picture and cursor on the video lane, audio on
//!   the audio-output lane, written by the same lane relay), is offered after
//!   the operator's own enqueue. This module only watches the agent's text
//!   (the served displays) and the canvas record's own monitor.
//! - **Key frames.** The encoder runs in the agent, so the broker asks for one
//!   the way its lane relay already does (`request_full_frame`, or a
//!   `canvas_reset_request` for the record's own monitor, which is 0 on a
//!   single stream: the encoder answers only for that), when the shared
//!   `key_frame_due` says a share needs one.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use arcen_protocol::canvas::CanvasControlMsg;
use arcen_protocol::lanes::session_text_type;
use arcen_protocol::messages::{RequestFullFrameMsg, REQUEST_FULL_FRAME, SERVER_HELLO};
use arcen_protocol::share::{
    served_monitors_of_hello_text, share_monitor_id, ShareEndReason, BROKER_SHARE_END,
    BROKER_SHARE_OFFER, BROKER_SHARE_WATCHER, BROKER_SHARE_WATCHER_DECISION,
    BROKER_SHARE_WATCHER_REMOVE, SHARE_ATTACH, SHARE_AVAILABLE, SHARE_DETACH, SHARE_ENDED,
    SHARE_KEYFRAME_REQUEST, SHARE_REFUSED, SHARE_STARTED, SHARE_STATS,
};
use arcen_protocol::wire::FrameType;
use arcen_session::native_state::NativeStateReport;
use arcen_session::paired_status::{FileStore, PairedPeerBook, ViaBrokerNote};
use arcen_session::share_driver::{
    ShareEvent, ShareHub, ShareSession, ShareSessionOwner, ShareSnapshot, ShareSnapshotCell,
    SnapshotRefresher,
};
use arcen_session::share_registry::{SessionKey, SharingPolicy};

use crate::logging::SESSION;

/// How often the policy and the paired broker are read, off the relay.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(2);

/// What the Pier was started with: the config file and its `sharing` key.
struct Configured {
    path: Option<PathBuf>,
    policy: SharingPolicy,
}

static CONFIGURED: OnceLock<Configured> = OnceLock::new();

/// The Pier's current direct-session identity, read afresh on every refresh
/// (a renewal keeps it, a key replacement changes it and the paired book with
/// it).
pub type IdentitySource = Arc<dyn Fn() -> Option<String> + Send + Sync>;

static IDENTITY: OnceLock<IdentitySource> = OnceLock::new();

/// Records the config file the Pier loaded and its `sharing` key (ADR 0037).
pub fn configure(path: Option<PathBuf>, policy: SharingPolicy) {
    let _ = CONFIGURED.set(Configured { path, policy });
}

/// Where the refresher reads the Pier's current host identity.
pub fn identity_source(source: IdentitySource) {
    let _ = IDENTITY.set(source);
}

/// The Pier's one hub, with its refresher thread.
struct Pier {
    hub: ShareHub,
    _refresher: SnapshotRefresher,
}

/// One refresh: the policy from the config file and the paired broker of the
/// book of `identity`, which is the identity the Pier serves now.
pub fn read_snapshot(
    policy: &mut PolicyReader,
    identity: &str,
    data_root: &std::path::Path,
) -> ShareSnapshot {
    let policy = policy.read();
    let book = PairedPeerBook::in_directory(data_root, identity);
    ShareSnapshot {
        paired: book.paired_broker(),
        policy,
    }
}

/// The Pier's hub, started on first use. `initial_identity` is used only until
/// the identity source answers.
pub fn hub(initial_identity: &arcen_identity::HostIdentity) -> &'static ShareHub {
    static PIER: OnceLock<Pier> = OnceLock::new();
    &PIER
        .get_or_init(|| {
            let (path, policy) = CONFIGURED
                .get()
                .map_or((None, SharingPolicy::default()), |configured| {
                    (configured.path.clone(), configured.policy)
                });
            let cell = ShareSnapshotCell::new();
            cell.store(ShareSnapshot {
                paired: None,
                policy,
            });
            let fallback = initial_identity.as_str().to_owned();
            let mut state = PolicyReader::new(path, policy);
            let refresher = cell.spawn_refresher(SNAPSHOT_EVERY, move || {
                let identity = IDENTITY
                    .get()
                    .and_then(|source| source())
                    .unwrap_or_else(|| fallback.clone());
                Some(read_snapshot(
                    &mut state,
                    &identity,
                    &crate::paths::arcen_data_root(),
                ))
            });
            let hub = ShareHub::new(cell);
            hub.set_event_sink(log_event);
            Pier {
                hub,
                _refresher: refresher,
            }
        })
        .hub
}

/// The share lifecycle in the Pier's log: reason tokens and the redacted
/// share label only, never a token or a whole share id. Never blocks.
fn log_event(event: &ShareEvent) {
    match event {
        ShareEvent::Started { share, monitor } => {
            tracing::info!(target: SESSION, %share, monitor, "share started");
        }
        ShareEvent::StartRefused { reason } => {
            tracing::info!(target: SESSION, reason, "share refused");
        }
        ShareEvent::Attached { share, monitor } => {
            tracing::info!(target: SESSION, %share, monitor, "share attached");
        }
        ShareEvent::AttachRefused { reason } => {
            tracing::info!(target: SESSION, reason, "share connection refused");
        }
        ShareEvent::Ended {
            share,
            reason,
            attached,
        } => {
            tracing::info!(
                target: SESSION,
                %share,
                reason = reason.token(),
                attached,
                "share ended"
            );
        }
        ShareEvent::ConnectionEnded { end } => {
            tracing::info!(target: SESSION, end = ?end, "share connection ended");
        }
    }
}

/// Reads `sharing` from the Pier's config file. A file that cannot be read or
/// parsed leaves the last valid policy: a bad edit never changes it.
pub struct PolicyReader {
    path: Option<PathBuf>,
    last: SharingPolicy,
    warned: bool,
}

impl PolicyReader {
    pub fn new(path: Option<PathBuf>, policy: SharingPolicy) -> Self {
        Self {
            path,
            last: policy,
            warned: false,
        }
    }

    pub fn read(&mut self) -> SharingPolicy {
        let Some(path) = self.path.clone() else {
            return self.last;
        };
        match crate::config::load(Some(path)) {
            Ok(Some(loaded)) => {
                self.last = loaded.value.sharing;
                self.warned = false;
            }
            Ok(None) => {}
            Err(error) => {
                if !self.warned {
                    self.warned = true;
                    tracing::warn!(
                        target: SESSION,
                        %error,
                        "sharing policy not re-read; kept as it was"
                    );
                }
            }
        }
        self.last
    }
}

/// A new key for an operator attachment's shares.
pub fn next_session_key() -> SessionKey {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One session's way to the paired broker: the note of the broker its Deck
/// names (ADR 0036), the address it came from and the Pier's hub.
pub struct BrokerSession {
    note: ViaBrokerNote<FileStore>,
    source: std::net::IpAddr,
    hub: &'static ShareHub,
}

impl BrokerSession {
    pub fn new(
        book: Arc<PairedPeerBook<FileStore>>,
        source: std::net::IpAddr,
        hub: &'static ShareHub,
    ) -> Self {
        Self {
            note: ViaBrokerNote::new(book, source),
            source,
            hub,
        }
    }

    /// A control message of the Deck: `true` when it was a `via_broker`,
    /// which the service keeps and the agent never sees.
    pub fn offer(&self, text: &str) -> bool {
        self.note.offer(text)
    }

    pub fn source(&self) -> std::net::IpAddr {
        self.source
    }

    pub fn hub(&self) -> &'static ShareHub {
        self.hub
    }

    pub fn via_fingerprint(&self) -> Option<String> {
        self.note.via_fingerprint()
    }
}

/// What the relay watches of one attachment for its shares: the displays the
/// agent's hello names, and the canvas record's own monitor. The shares
/// themselves are the driver's.
pub struct ShareObserver {
    session: ShareSessionOwner,
    served: Vec<u16>,
    /// Session monitor to the raw monitor its canvas records carry.
    canvas: HashMap<u16, u16>,
    via: Option<String>,
}

impl ShareObserver {
    /// The attachment's native state is known at its start (it is bound to an
    /// unlocked session, which the relay keeps observing and ends on a lock or
    /// a sign-out), so the first report is made here, before any share starts.
    pub fn new(session: ShareSessionOwner) -> Self {
        session.require_native_state();
        session.apply_native_state(&NativeStateReport::new(false, false, true, 0));
        Self {
            session,
            served: Vec::new(),
            canvas: HashMap::new(),
            via: None,
        }
    }

    pub fn session(&self) -> &ShareSession {
        &self.session
    }

    /// The Deck named a broker (or another one).
    pub fn note_via(&mut self, via: Option<String>) {
        if self.via != via {
            self.via.clone_from(&via);
            self.session.note_via_fingerprint(via);
        }
    }

    /// A text record of the agent on its way to the Deck. The hello names the
    /// displays served; a single stream is [`SINGLE_STREAM_SESSION_MONITOR_ID`].
    pub fn observe_agent_text(&mut self, text: &str) {
        if session_text_type(text).as_deref() != Some(SERVER_HELLO) {
            return;
        }
        let Some(served) = served_monitors_of_hello_text(text) else {
            return;
        };
        self.session.set_served_monitors(&served);
        self.served = served;
    }

    /// A binary record of the agent: only a canvas record's own monitor is
    /// kept (the encoder answers a reset request for that monitor, 0 on a
    /// single stream). The tap does the offering.
    pub fn observe_agent_binary(&mut self, bytes: &[u8]) {
        if bytes.first() == Some(&(FrameType::Canvas as u8)) && bytes.len() >= 6 {
            let raw = u16::from_be_bytes([bytes[4], bytes[5]]);
            self.canvas.insert(share_monitor_id(raw), raw);
        }
    }

    /// A control message of the Deck. `true` when it was a share message,
    /// which the agent never sees.
    pub fn on_deck_text(&self, text: &str) -> bool {
        if self.session.on_deck_text(text) {
            return true;
        }
        // The rest of this vocabulary is the broker's or the Pier's, never a
        // Deck's to send here.
        matches!(
            session_text_type(text).as_deref(),
            Some(
                SHARE_AVAILABLE
                    | SHARE_STARTED
                    | SHARE_REFUSED
                    | SHARE_ENDED
                    | SHARE_ATTACH
                    | SHARE_KEYFRAME_REQUEST
                    | SHARE_DETACH
                    | SHARE_STATS
                    | BROKER_SHARE_OFFER
                    | BROKER_SHARE_WATCHER
                    | BROKER_SHARE_WATCHER_DECISION
                    | BROKER_SHARE_WATCHER_REMOVE
                    | BROKER_SHARE_END
            )
        )
    }

    /// The operator asked the agent for a key frame (the Deck's own request,
    /// or the lane relay's after a drop): a share's wish is met by it.
    pub fn note_operator_key_frame_request(&self) {
        for monitor in &self.served {
            let _ = self.session.key_frame_due(*monitor, true);
        }
    }

    /// Sends the requests the shares need now to the agent, through the same
    /// arbitration the operator's own requests use. `send` says whether the
    /// agent's writer took the text; the pacing is committed only then, so a
    /// refused request is asked again at the next tick.
    pub fn key_frame_requests(&self, mut send: impl FnMut(String) -> bool) {
        let mut full_frame = Vec::new();
        for monitor in &self.served {
            if self.session.attached_shares(*monitor) == 0 {
                continue;
            }
            let ticket = self.session.key_frame_ticket(*monitor, false);
            if !ticket.is_due() {
                continue;
            }
            if let Some(raw) = self.canvas.get(monitor) {
                let reset = CanvasControlMsg::CanvasResetRequest {
                    monitor_id: *raw,
                    generation: 0,
                    reason: "share_joined".to_owned(),
                };
                if let Ok(text) = serde_json::to_string(&reset) {
                    if send(text) {
                        self.session.commit_key_frame(ticket);
                    }
                }
            } else {
                full_frame.push(ticket);
            }
        }
        // One full-frame request serves every monitor that needs one.
        if !full_frame.is_empty() {
            if let Ok(text) = serde_json::to_string(&RequestFullFrameMsg::default()) {
                if send(text) {
                    for ticket in full_frame {
                        self.session.commit_key_frame(ticket);
                    }
                }
            }
        }
    }

    /// What the session owes the Deck, offered to `try_send` (which must not
    /// wait and says whether the control lane accepted the text). A refused
    /// text stays queued for the next call.
    pub fn deliver(
        &self,
        try_send: impl FnMut(&str) -> bool,
    ) -> arcen_session::share_driver::Delivery {
        self.session.deliver(try_send)
    }

    /// The attachment ended for `reason`: its shares end, the session is
    /// closed, and what the Deck is still owed is returned for the caller to
    /// send while the control lane may still be writable.
    #[must_use = "send what the Deck is owed while its control lane is writable"]
    pub fn finish(self, reason: ShareEndReason) -> Vec<String> {
        self.session.end(reason);
        self.session.close();
        let mut owed = Vec::new();
        self.session.deliver(|text| {
            owed.push(text.to_owned());
            true
        });
        owed
    }
}

/// Whether `text` asks the agent for a key frame.
pub fn is_key_frame_request(text: &str) -> bool {
    session_text_type(text).as_deref() == Some(REQUEST_FULL_FRAME)
}

/// Why the shares of an attachment end with it, for a session the native
/// observation lost: a lock, or a sign-out.
pub fn end_reason_for_native_session(error: &str) -> ShareEndReason {
    if error.contains("unlocked") || error.contains("locked") {
        ShareEndReason::Locked
    } else {
        ShareEndReason::SignedOut
    }
}

#[cfg(test)]
mod tests;
