// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The local socket between the Pier's network service and its desktop agents.
//!
//! The service runs as `_arcen` from boot, owns UDP 18444 and the TLS key, and
//! has no desktop. Each graphical session runs an agent, as that session's
//! user, which has a desktop and nothing else: no key, no listener. When a Deck
//! is admitted the service hands its session to the agent of the session on
//! the console and relays it, one QUIC lane per role, until either side
//! leaves ([`relay_lanes`]).
//!
//! The exchange itself is [`arcen_session::agent_relay`]. What lives here is
//! the macOS half: Unix sockets, the kernel's peer credentials, and which
//! executable the peer actually is.

#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arcen_session::agent_relay::{
    AgentMessage, AgentRegistration, AgentSignInClaim, ConsoleHolder, DesktopSessionKind,
    MAX_RELAY_LINE_BYTES, ParkedAgent, RouteRefusal, ServiceMessage, select_agent,
    validate_registration,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};

/// Directory holding the service's socket. Created by the installer, owned by
/// the service account, so nobody else can put a socket there.
///
/// Persistent rather than under `/var/run`, which is emptied at every boot:
/// the service runs unprivileged and could not recreate a directory there,
/// and a helper daemon that exists only to `mkdir` is a second thing to fail.
pub const SOCKET_DIRECTORY: &str = "/Library/Application Support/Arcen/run";
/// The socket agents connect to.
pub const AGENT_SOCKET: &str = "/Library/Application Support/Arcen/run/agent.sock";

/// How long a connecting agent has to say what it is.
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a parked agent has to accept a Deck it was offered.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the service looks again for an agent that is not there yet.
const AGENT_POLL: Duration = Duration::from_millis(250);
/// Copy buffer for the relay, in each direction.
///
/// Small on purpose. Every byte buffered between the agent and QUIC is a byte
/// the agent believes was sent: at 256 KiB this relay alone could hold half a
/// second of a 4 Mbit/s stream, invisible to the one process that can tell
/// audio from a stale picture.
const RELAY_BUFFER: usize = 16 * 1024;

/// Why the relay could not be used.
#[derive(Debug)]
pub enum RelayError {
    /// The socket failed.
    Io(std::io::Error),
    /// The peer sent something that is not this exchange.
    Protocol(String),
    /// The peer is not who it must be.
    Untrusted(String),
    /// The service refused this agent.
    Refused(String),
    /// The service went away.
    ServiceGone,
    /// The service asked this parked agent to sign its session out, and the
    /// request was made (`status`); the agent parks again.
    SignOutRequested(i32),
    /// The service asked this parked agent to hold the hand-over of a
    /// sign-in a Deck typed through the streamed login window
    /// ([`ServiceMessage::HoldSignIn`]): the agent holds it, answers
    /// ([`SignInHoldRequest::answer`]) and parks again.
    SignInHold(SignInHoldRequest),
    /// The service asked this parked agent whether the Pier is in use
    /// ([`ServiceMessage::UseQuery`]): the agent answers
    /// ([`UseQueryRequest::answer`]) and parks again.
    UseQuery(UseQueryRequest),
}

/// A parked agent's [`ServiceMessage::HoldSignIn`], to be answered once the
/// agent has decided.
#[derive(Debug)]
pub struct SignInHoldRequest {
    /// What is left of the hand-over's guard.
    pub time_left: Duration,
    stream: UnixStream,
}

impl SignInHoldRequest {
    /// Tells the service whether the hand-over is held.
    ///
    /// # Errors
    ///
    /// Returns the socket error.
    pub async fn answer(mut self, held: bool) -> Result<(), RelayError> {
        write_line(&mut self.stream, &AgentMessage::SignInHeld { held }).await
    }
}

/// A parked agent's [`ServiceMessage::UseQuery`], to be answered from the
/// agent's own admission runtime.
#[derive(Debug)]
pub struct UseQueryRequest {
    stream: UnixStream,
}

impl UseQueryRequest {
    /// Tells the service whether this agent's session slot is held.
    ///
    /// # Errors
    ///
    /// Returns the socket error.
    pub async fn answer(mut self, in_use: bool) -> Result<(), RelayError> {
        write_line(&mut self.stream, &AgentMessage::UseAnswer { in_use }).await
    }
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "agent socket: {error}"),
            Self::Protocol(detail) => write!(formatter, "agent relay protocol: {detail}"),
            Self::Untrusted(detail) => write!(formatter, "untrusted peer: {detail}"),
            Self::Refused(reason) => {
                write!(formatter, "the Pier service refused this agent: {reason}")
            }
            Self::ServiceGone => formatter.write_str("the Pier service closed the agent socket"),
            Self::SignOutRequested(status) => {
                write!(
                    formatter,
                    "asked for this session's logout (status {status})"
                )
            }
            Self::SignInHold(request) => write!(
                formatter,
                "asked to hold a streamed sign-in's hand-over ({} ms left)",
                request.time_left.as_millis()
            ),
            Self::UseQuery(_) => formatter.write_str("asked whether the Pier is in use"),
        }
    }
}

impl std::error::Error for RelayError {}

impl From<std::io::Error> for RelayError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Reads one control line, byte by byte.
///
/// Unbuffered on purpose: the byte after the newline belongs to the Deck's
/// stream, and a buffered reader would swallow it. The lines are short and
/// sent once per session, so the cost is nothing.
///
/// Returns `None` when the peer closed before sending anything.
async fn read_line(stream: &mut UnixStream) -> Result<Option<String>, RelayError> {
    let mut line = Vec::with_capacity(128);
    loop {
        let mut byte = [0_u8; 1];
        if stream.read(&mut byte).await? == 0 {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(RelayError::Protocol(
                    "line ended without a newline".to_owned(),
                ))
            };
        }
        if byte[0] == b'\n' {
            return String::from_utf8(line)
                .map(Some)
                .map_err(|_| RelayError::Protocol("line is not UTF-8".to_owned()));
        }
        line.push(byte[0]);
        if line.len() >= MAX_RELAY_LINE_BYTES {
            return Err(RelayError::Protocol("line is too long".to_owned()));
        }
    }
}

async fn write_line<T: serde::Serialize>(
    stream: &mut UnixStream,
    value: &T,
) -> Result<(), RelayError> {
    let mut line = serde_json::to_vec(value)
        .map_err(|error| RelayError::Protocol(format!("encode: {error}")))?;
    line.push(b'\n');
    stream.write_all(&line).await?;
    stream.flush().await?;
    Ok(())
}

/// How many Decks an agent will hold in sign-in at once: the slots it parks
/// with the service.
///
/// More than one, so a peer that connects and says nothing cannot keep
/// everyone else out for the length of the sign-in timeout. Only one of them
/// can go on to hold the session: the slot is taken after the password.
pub const AGENT_SIGN_IN_SLOTS: usize = 3;

/// The most sockets one account's agents of one kind may keep parked: the
/// slots of a running agent and of one restarted beside it before the old
/// one's close is seen (#712 R5-22).
pub const MAX_PARKED_PER_AGENT: usize = 2 * AGENT_SIGN_IN_SLOTS;

/// The most sockets the service keeps parked for every account together.
pub const MAX_PARKED: usize = 64;

/// The most agent connections one account registers at once; each is
/// bounded in time by [`REGISTRATION_TIMEOUT`]. Counted per account (the
/// kernel's uid of the peer, read before any slot is taken), so one
/// account's connections can never hold up another's, nor the login
/// window's (#712 R5-22).
pub const MAX_REGISTERING_PER_ACCOUNT: usize = 2 * AGENT_SIGN_IN_SLOTS;

/// The most connections of one account that wait for a place to register;
/// one past it is closed at once.
pub const MAX_WAITING_PER_ACCOUNT: usize = MAX_REGISTERING_PER_ACCOUNT;

/// How long a connection waits for its account's place to register.
const REGISTRATION_QUEUE_WAIT: Duration = Duration::from_secs(1);

/// Agent registrations under way, per account.
#[derive(Debug, Default)]
struct RegistrationGate {
    accounts: Mutex<std::collections::HashMap<u32, AccountRegistrations>>,
}

/// One account's places: those registering, and those registering or
/// waiting to.
#[derive(Debug, Clone)]
struct AccountRegistrations {
    registering: Arc<tokio::sync::Semaphore>,
    admitted: Arc<tokio::sync::Semaphore>,
}

impl RegistrationGate {
    /// A place in `uid`'s queue, taken at once, or `None` when the account
    /// already has [`MAX_REGISTERING_PER_ACCOUNT`] registering and
    /// [`MAX_WAITING_PER_ACCOUNT`] waiting.
    fn queue(&self, uid: u32) -> Option<QueuedRegistration> {
        let account = {
            let mut accounts = self.accounts.lock().ok()?;
            accounts
                .entry(uid)
                .or_insert_with(|| AccountRegistrations {
                    registering: Arc::new(tokio::sync::Semaphore::new(MAX_REGISTERING_PER_ACCOUNT)),
                    admitted: Arc::new(tokio::sync::Semaphore::new(
                        MAX_REGISTERING_PER_ACCOUNT + MAX_WAITING_PER_ACCOUNT,
                    )),
                })
                .clone()
        };
        let queued = Arc::clone(&account.admitted).try_acquire_owned().ok()?;
        Some(QueuedRegistration {
            registering: account.registering,
            _queued: queued,
        })
    }
}

/// A connection in its account's queue.
struct QueuedRegistration {
    registering: Arc<tokio::sync::Semaphore>,
    _queued: tokio::sync::OwnedSemaphorePermit,
}

impl QueuedRegistration {
    /// Waits, up to [`REGISTRATION_QUEUE_WAIT`], for a place to register;
    /// the returned places are held for the registration.
    async fn place(self) -> Option<(tokio::sync::OwnedSemaphorePermit, Self)> {
        let place = tokio::time::timeout(
            REGISTRATION_QUEUE_WAIT,
            Arc::clone(&self.registering).acquire_owned(),
        )
        .await
        .ok()?
        .ok()?;
        Some((place, self))
    }
}

/// How often the service forgets parked agents whose socket has closed, so
/// an idle service does not keep the sockets of agents that are gone.
const PARKED_SWEEP: Duration = Duration::from_secs(30);

/// The longest the service waits for the agents' answers to a status
/// question.
const USE_QUERY_TIMEOUT: Duration = Duration::from_secs(1);

/// Asks the parked agent on `stream` whether its slot is held; `None` when
/// it did not answer as asked.
async fn ask_use(stream: &mut UnixStream) -> Option<bool> {
    write_line(stream, &ServiceMessage::UseQuery).await.ok()?;
    let line = read_line(stream).await.ok()??;
    match serde_json::from_str(&line) {
        Ok(AgentMessage::UseAnswer { in_use }) => Some(in_use),
        _ => None,
    }
}

/// A parked agent and its socket.
struct Parked {
    agent: ParkedAgent,
    stream: UnixStream,
    pid: Option<i32>,
}

/// The agents the service can hand a Deck to.
/// An attached session waiting for, or holding, its agent's audio channel.
struct AudioChannelSlot {
    uid: u32,
    deliver: tokio::sync::oneshot::Sender<UnixStream>,
}

pub struct AgentRegistry {
    parked: Mutex<Vec<Parked>>,
    sequence: AtomicU64,
    /// Attached sessions whose agent may still open an audio side channel.
    audio_channels: Mutex<std::collections::HashMap<u64, AudioChannelSlot>>,
    active_sessions: Arc<Mutex<std::collections::HashMap<u64, u32>>>,
    /// Each relayed session's Deck connection, so an agent can ask whether
    /// the Deck holding its session slot is still there
    /// ([`Self::prove_incumbent`]).
    carriers: Mutex<std::collections::HashMap<u64, quinn::Connection>>,
    /// Relayed sessions that ended, newest last, with the account their
    /// agent runs as: their Deck has gone even while the agent is still
    /// tearing the session down. Bounded by [`ENDED_SESSIONS_KEPT`].
    ended_sessions: Mutex<std::collections::VecDeque<(u64, u32)>>,
    /// The service's own account, which is never handed a Deck.
    service_uid: Option<u32>,
    /// The only executable allowed to register, when known.
    expected_program: Option<PathBuf>,
    /// Whether a registering agent must also be the Agent Helper as Arcen
    /// signs it for release: set by an installed service that is itself
    /// release-signed ([`Self::require_release_signed_agents`]).
    release_signed_agents: std::sync::atomic::AtomicBool,
    /// This desktop's change-of-account ledger and attachment epoch.
    handover: Arc<crate::handover::HandoverDesk>,
    /// Where `SESSION_HANDOVER` records go, once the service has a sink.
    telemetry: std::sync::OnceLock<crate::observability::HostTelemetry>,
    /// Relayed sessions to the login window's agent whose lanes were
    /// granted: a Deck that proved an account and could sign one in there
    /// ([`Self::login_window_detached`]).
    login_window_attachments: Mutex<std::collections::HashSet<u64>>,
    /// The worst state any attached session committed in the minute, as its
    /// agent reported it ([`AgentMessage::CommittedHealth`]), for the
    /// service's `HEALTH_SNAPSHOT` ([`Self::emit_service_health_snapshot`]).
    service_health: arcen_observability::ServiceHealth,
}

impl std::fmt::Debug for AgentRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentRegistry")
            .field("parked", &self.parked_count())
            .field("expected_program", &self.expected_program)
            .finish_non_exhaustive()
    }
}

impl AgentRegistry {
    /// Creates an empty registry.
    ///
    /// `expected_program` pins the executable an agent must be. `None` accepts
    /// any program running as a permitted account, which is only for a service
    /// run by hand out of a build tree.
    #[must_use]
    pub fn new(service_uid: Option<u32>, expected_program: Option<PathBuf>) -> Arc<Self> {
        std::sync::Arc::new(Self {
            parked: Mutex::new(Vec::new()),
            sequence: AtomicU64::new(1),
            audio_channels: Mutex::new(std::collections::HashMap::new()),
            active_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
            carriers: Mutex::new(std::collections::HashMap::new()),
            ended_sessions: Mutex::new(std::collections::VecDeque::new()),
            release_signed_agents: std::sync::atomic::AtomicBool::new(false),
            service_uid,
            expected_program,
            handover: Arc::new(crate::handover::HandoverDesk::new()),
            telemetry: std::sync::OnceLock::new(),
            login_window_attachments: Mutex::new(std::collections::HashSet::new()),
            service_health: arcen_observability::ServiceHealth::new(),
        })
    }

    /// What the service's minute `HEALTH_SNAPSHOT` reads: the shared
    /// worst-committed-state rule, fed by the agents' own committed health.
    #[must_use]
    pub const fn service_health(&self) -> &arcen_observability::ServiceHealth {
        &self.service_health
    }

    /// Emits the service-wide `HEALTH_SNAPSHOT` for the minute just ended
    /// and starts the next one, as the Linux and Windows Piers do
    /// (`ServiceHealth`). The minute is read even when no sink is set, so
    /// one that started late does not report a stale worst state.
    pub fn emit_service_health_snapshot(&self) {
        let fields = self.service_health.take_snapshot_fields();
        let Some(telemetry) = self.telemetry.get() else {
            return;
        };
        telemetry.emit(
            arcen_telemetry::LifecycleEventKind::HealthSnapshot,
            &crate::observability::SessionScope::service(
                arcen_telemetry::CorrelationId::from_uuid_v4_bytes(
                    crate::observability::random_correlation_bytes(),
                ),
            ),
            fields,
            arcen_telemetry::names::target::HEALTH,
            "service health snapshot",
        );
    }

    /// This desktop's change-of-account ledger.
    #[must_use]
    pub fn handover(&self) -> &Arc<crate::handover::HandoverDesk> {
        &self.handover
    }

    /// Sends `SESSION_HANDOVER` records through `telemetry` from now on.
    pub fn set_telemetry(&self, telemetry: crate::observability::HostTelemetry) {
        let _ = self.telemetry.set(telemetry);
    }

    /// Records how a relayed Deck ended before it signed in (#632 B3, which
    /// closed GAP-066): the service owns the QUIC connection and sees the
    /// Deck's side of the relay end, so it alone knows a connection test
    /// from a close, a loss or a broken lane ([`before_sign_in_record`]):
    /// `SESSION_PREAUTH_END` (1110) for a departure, `SESSION_AUTH_FAIL`
    /// (1101) for a lane that carried no session record, a lane failure, or
    /// a sign-in the service throttled itself. A Deck that answered, or a
    /// relay the agent's side ended, is the agent's to record.
    pub fn record_before_sign_in(
        &self,
        progress: &SignInProgressReader,
        connection: &quinn::Connection,
        peer: &str,
    ) {
        let Some(telemetry) = self.telemetry.get() else {
            return;
        };
        let scope = crate::observability::SessionScope {
            sid: arcen_telemetry::CorrelationId::from_uuid_v4_bytes(
                crate::observability::random_correlation_bytes(),
            ),
            user: None,
            peer: Some(peer.to_owned()),
        };
        let close = connection.close_reason();
        match before_sign_in_record(progress.get(), progress.deck_left(), close.as_ref()) {
            Some(BeforeSignIn::Departed(stage, end)) => {
                if let Some(fields) =
                    arcen_telemetry::lifecycle_fields::session_preauth_end(stage, end)
                {
                    telemetry.emit(
                        arcen_telemetry::LifecycleEventKind::SessionPreauthEnd,
                        &scope,
                        fields,
                        arcen_telemetry::names::target::AUTH,
                        "session ended before sign-in",
                    );
                }
            }
            Some(failed @ (BeforeSignIn::Throttled | BeforeSignIn::Failed(..))) => {
                let (stage, reason_class) =
                    if let BeforeSignIn::Failed(stage, reason_class) = failed {
                        (stage, reason_class)
                    } else {
                        let record = arcen_telemetry::session_failure::classify(
                            arcen_telemetry::session_failure::CommonFailure::Throttled,
                        );
                        (record.stage(), record.reason_class())
                    };
                if let Some(fields) = arcen_telemetry::lifecycle_fields::session_auth_fail(
                    arcen_telemetry::session_failure::AuthMethod::Pam.token(),
                    stage,
                    reason_class,
                ) {
                    telemetry.emit(
                        arcen_telemetry::LifecycleEventKind::SessionAuthFail,
                        &scope,
                        fields,
                        arcen_telemetry::names::target::AUTH,
                        "session auth fail",
                    );
                }
            }
            None => {}
        }
    }

    /// Records a change-of-account step for `peer`.
    fn handover_event(
        &self,
        reason: arcen_session::session_handover::HandoverReason,
        kind: Option<arcen_session::session_handover::displays::AttachmentKind>,
        client: Option<arcen_session::session_handover::RemoteClient>,
        peer: &str,
    ) {
        tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            "session handover: {} ({peer})",
            reason.token()
        );
        let (Some(telemetry), Some(fields)) = (self.telemetry.get(), reason.fields(kind, client))
        else {
            return;
        };
        telemetry.emit(
            arcen_telemetry::LifecycleEventKind::SessionHandover,
            &crate::observability::SessionScope {
                sid: arcen_telemetry::CorrelationId::from_uuid_v4_bytes(
                    crate::observability::random_correlation_bytes(),
                ),
                user: None,
                peer: Some(peer.to_owned()),
            },
            fields,
            arcen_telemetry::names::target::SESSION,
            "session handover",
        );
    }

    /// Whether an agent of `uid`'s own session is parked, so it can be
    /// asked for its logout.
    #[must_use]
    pub fn has_parked_user_agent(&self, uid: u32) -> bool {
        self.parked.lock().is_ok_and(|mut parked| {
            parked.retain(|entry| still_connected(&entry.stream));
            parked
                .iter()
                .any(|entry| entry.agent.uid == uid && entry.agent.kind == DesktopSessionKind::User)
        })
    }

    /// Asks a parked agent of `uid`'s own session to request that
    /// session's graceful logout ([`ServiceMessage::SignOut`]). Returns the
    /// native status of the request (0: delivered), never proof of a
    /// logout.
    ///
    /// # Errors
    ///
    /// Returns why no agent of that account could be asked.
    pub async fn request_sign_out(&self, uid: u32, session: u64) -> Result<i32, String> {
        let Some(mut entry) = self.take_parked_user(uid) else {
            return Err(format!(
                "no parked agent of uid {uid} to sign its session out"
            ));
        };
        write_line(&mut entry.stream, &ServiceMessage::SignOut { session })
            .await
            .map_err(|error| error.to_string())?;
        let line = tokio::time::timeout(ATTACH_TIMEOUT, read_line(&mut entry.stream))
            .await
            .map_err(|_| "no answer to the sign-out request".to_owned())?
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "the agent left without answering".to_owned())?;
        match serde_json::from_str::<AgentMessage>(&line) {
            Ok(AgentMessage::SignOutRequested { status }) => Ok(status),
            Ok(other) => Err(format!(
                "unexpected answer to the sign-out request: {other:?}"
            )),
            Err(error) => Err(format!("sign-out answer: {error}")),
        }
    }

    /// Takes a parked agent of `uid`'s own session, to ask it something
    /// while it is parked; it parks again afterwards.
    fn take_parked_user(&self, uid: u32) -> Option<Parked> {
        self.parked.lock().ok().and_then(|mut parked| {
            parked.retain(|entry| still_connected(&entry.stream));
            let index = parked.iter().position(|entry| {
                entry.agent.uid == uid && entry.agent.kind == DesktopSessionKind::User
            })?;
            Some(parked.swap_remove(index))
        })
    }

    /// The lanes of relayed session `session`, to the login window's agent,
    /// were granted: its Deck proved an account and can sign one in.
    fn login_window_attached(&self, session: u64) {
        if let Ok(mut attachments) = self.login_window_attachments.lock() {
            attachments.insert(session);
        }
    }

    /// Relayed session `session` ended. When it was a Deck attached to the
    /// login window, the account the console moves to was signed in by
    /// that Deck, which may never come back for it (#595): the service
    /// follows the sign-in and hands the account's desktop agent its
    /// hand-over, which locks the session unless a Deck of the account
    /// takes it over ([`Self::follow_streamed_sign_in`], shared
    /// `console_session::streamed_sign_in`).
    pub fn login_window_detached(self: &Arc<Self>, session: u64) {
        let granted = self
            .login_window_attachments
            .lock()
            .is_ok_and(|mut attachments| attachments.remove(&session));
        if !granted {
            return;
        }
        let registry = Arc::clone(self);
        tokio::spawn(async move {
            registry
                .follow_streamed_sign_in(crate::console::console_holder)
                .await;
        });
    }

    /// Follows a Deck's attachment to the login window that just ended,
    /// reading the console with `console`: when an account signs in within
    /// the shared attribution window, the first parked agent of that
    /// account is handed the hand-over with what is left of its guard.
    /// Returns the account and whether its agent holds the hand-over, once
    /// one was asked; `None` when nobody signed in, or the account's agent
    /// never came.
    pub async fn follow_streamed_sign_in(
        &self,
        console: impl Fn() -> ConsoleHolder,
    ) -> Option<(u32, bool)> {
        use arcen_session::console_session::streamed_sign_in::{
            HOLD_DELIVERY, SIGN_IN_POLL, SignInStep, StreamedSignIn,
        };
        let started = tokio::time::Instant::now();
        let mut sign_in = StreamedSignIn::ended(Duration::ZERO);
        loop {
            match sign_in.step(started.elapsed(), console()) {
                SignInStep::Wait(wait) => tokio::time::sleep(wait).await,
                SignInStep::Hold { uid, time_left } => {
                    let Some(held) = self.hand_sign_in_hold(uid, time_left).await else {
                        crate::service::wake_agents();
                        tokio::time::sleep(SIGN_IN_POLL).await;
                        continue;
                    };
                    sign_in.handed_over();
                    tracing::info!(
                        target: arcen_telemetry::names::target::SESSION,
                        uid,
                        held,
                        time_left_ms = u64::try_from(time_left.as_millis()).unwrap_or(u64::MAX),
                        "an account was signed in through the streamed login window: its \
                         desktop agent holds the hand-over, locked unless a Deck of the \
                         account takes it over"
                    );
                    return Some((uid, held));
                }
                SignInStep::Done => return None,
                SignInStep::Undelivered { uid } => {
                    tracing::error!(
                        target: arcen_telemetry::names::target::SESSION,
                        uid,
                        waited_secs = HOLD_DELIVERY.as_secs(),
                        "an account signed in through the streamed login window, and its \
                         desktop agent never came to hold the hand-over; the session may stay \
                         unlocked"
                    );
                    return None;
                }
            }
        }
    }

    /// Asks a parked agent of `uid` to hold a streamed sign-in's hand-over
    /// ([`ServiceMessage::HoldSignIn`]). Returns its answer, or `None` when
    /// no agent of that account is parked or it did not answer.
    async fn hand_sign_in_hold(&self, uid: u32, time_left: Duration) -> Option<bool> {
        let mut entry = self.take_parked_user(uid)?;
        let message = ServiceMessage::HoldSignIn {
            time_left_ms: u64::try_from(time_left.as_millis()).unwrap_or(u64::MAX),
        };
        if let Err(error) = write_line(&mut entry.stream, &message).await {
            tracing::warn!(target: "arcen::relay", uid, %error, "the sign-in hand-over was not delivered");
            return None;
        }
        let answer = tokio::time::timeout(ATTACH_TIMEOUT, read_line(&mut entry.stream)).await;
        let Ok(Ok(Some(line))) = answer else {
            tracing::warn!(
                target: "arcen::relay",
                uid,
                "the agent did not answer the sign-in hand-over"
            );
            return None;
        };
        match serde_json::from_str::<AgentMessage>(&line) {
            Ok(AgentMessage::SignInHeld { held }) => Some(held),
            other => {
                tracing::warn!(
                    target: "arcen::relay",
                    uid,
                    ?other,
                    "unexpected answer to the sign-in hand-over"
                );
                None
            }
        }
    }

    /// Whether any agent's session slot is held, as each agent's own
    /// `SessionAdmissionRuntime::observe_use` says (ADR 0033): one parked
    /// slot of every agent process is asked ([`ServiceMessage::UseQuery`]),
    /// and nothing is started or woken to ask. A relayed session whose
    /// account has no agent that answered in [`USE_QUERY_TIMEOUT`] counts as
    /// in use, as does an agent that could not be read while it serves one;
    /// the attachment `asking` is the question's own and is not counted.
    /// The asked slot is spent; its agent parks another.
    pub async fn observe_use(&self, asking: u64) -> bool {
        let mut asked = tokio::task::JoinSet::new();
        for mut entry in self.take_one_parked_per_agent() {
            asked.spawn(async move { (entry.agent.uid, ask_use(&mut entry.stream).await) });
        }
        let mut in_use = false;
        let mut answered = std::collections::HashSet::new();
        let _ = tokio::time::timeout(USE_QUERY_TIMEOUT, async {
            while let Some(Ok((uid, answer))) = asked.join_next().await {
                if let Some(held) = answer {
                    answered.insert(uid);
                    in_use |= held;
                }
            }
        })
        .await;
        in_use
            || self.active_sessions.lock().map_or(true, |sessions| {
                sessions
                    .iter()
                    .any(|(id, uid)| *id != asking && !answered.contains(uid))
            })
    }

    /// Takes one parked slot of each agent process, to ask it something; the
    /// agent parks again afterwards.
    fn take_one_parked_per_agent(&self) -> Vec<Parked> {
        let Ok(mut parked) = self.parked.lock() else {
            return Vec::new();
        };
        parked.retain(|entry| still_connected(&entry.stream));
        let mut seen = std::collections::HashSet::new();
        let mut taken = Vec::new();
        let mut index = 0;
        while index < parked.len() {
            match parked[index].pid {
                Some(pid) if !seen.insert(pid) => index += 1,
                _ => taken.push(parked.swap_remove(index)),
            }
        }
        taken
    }

    /// How many agents are parked.
    #[must_use]
    pub fn parked_count(&self) -> usize {
        self.parked.lock().map_or(0, |parked| parked.len())
    }

    /// Binds the agent socket, replacing a stale one left by a crash.
    ///
    /// # Errors
    ///
    /// Returns the filesystem or socket error.
    pub fn bind(path: &Path) -> Result<UnixListener, RelayError> {
        use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};

        if let Some(parent) = path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755))?;
            }
        }
        // Only a socket is removed. Anything else at this path is not ours to
        // delete, and refusing to start says so.
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path)?,
            Ok(_) => {
                return Err(RelayError::Protocol(format!(
                    "{} exists and is not a socket",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = UnixListener::bind(path)?;
        // Every session's agent must be able to connect. Who it is gets
        // decided from the kernel's credentials, not from who could open it.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
        Ok(listener)
    }

    /// Accepts agents until the listener fails. Each account registers at
    /// most [`MAX_REGISTERING_PER_ACCOUNT`] at once, by the kernel's uid of
    /// the peer read before any place is taken, and parked agents whose
    /// socket closed are forgotten every [`PARKED_SWEEP`] (#712 R5-22).
    pub async fn run(self: std::sync::Arc<Self>, listener: UnixListener) {
        let gate = RegistrationGate::default();
        let mut sweep = tokio::time::interval(PARKED_SWEEP);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = sweep.tick() => {
                    self.forget_closed();
                    continue;
                }
            };
            match accepted {
                Ok((stream, _)) => {
                    let Ok(uid) = stream.peer_cred().map(|credentials| credentials.uid()) else {
                        continue;
                    };
                    let Some(queued) = gate.queue(uid) else {
                        tracing::warn!(
                            target: "arcen::relay",
                            uid,
                            "too many agents of this account registering at once; a connection \
                             was closed"
                        );
                        continue;
                    };
                    let registry = std::sync::Arc::clone(&self);
                    tokio::spawn(async move {
                        let Some(_places) = queued.place().await else {
                            tracing::warn!(
                                target: "arcen::relay",
                                uid,
                                "an agent connection found no place to register in time; closed"
                            );
                            return;
                        };
                        if let Err(error) = registry.register(stream).await {
                            tracing::warn!(target: "arcen::relay", %error, "refused an agent");
                        }
                    });
                }
                Err(error) => {
                    tracing::error!(target: "arcen::relay", %error, "agent socket accept failed");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    /// Forgets parked agents whose socket has closed.
    fn forget_closed(&self) {
        if let Ok(mut parked) = self.parked.lock() {
            parked.retain(|entry| still_connected(&entry.stream));
        }
    }

    /// Whether `agent` may park one more socket: the closed ones are
    /// forgotten first, then [`MAX_PARKED_PER_AGENT`] for its account and
    /// kind and [`MAX_PARKED`] in all are kept.
    fn room_to_park(&self, agent: &ParkedAgent) -> bool {
        self.parked.lock().is_ok_and(|mut parked| {
            parked.retain(|entry| still_connected(&entry.stream));
            parked_within_bounds(parked.iter().map(|entry| &entry.agent), agent)
        })
    }

    /// Requires every agent that registers from now on to be the Agent
    /// Helper as Arcen signs it for release, checked against the process
    /// behind the socket's audit token (#712 R5-06).
    pub fn require_release_signed_agents(&self) {
        self.release_signed_agents
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Challenges the agent on `stream` (account `uid`) to prove it is the
    /// release-signed Agent Helper, and waits until `deadline` for its Mach
    /// proof (`crate::agent_identity`).
    async fn prove_identity(
        &self,
        stream: &mut UnixStream,
        uid: u32,
        deadline: tokio::time::Instant,
    ) -> Result<(), RelayError> {
        use arcen_session::agent_relay::ProofOutcome;
        let socket = self.sequence.fetch_add(1, Ordering::Relaxed);
        let Some(nonce) = crate::agent_identity::issue(socket, uid) else {
            return Err(refuse_untrusted(
                stream,
                "no identity challenge could be issued".to_owned(),
            )
            .await);
        };
        let asked = write_line(
            stream,
            &ServiceMessage::ProveIdentity {
                nonce: nonce.to_hex(),
            },
        )
        .await;
        let deadline = if asked.is_ok() {
            deadline
        } else {
            tokio::time::Instant::now()
        };
        match crate::agent_identity::await_proof(nonce, socket, deadline).await {
            ProofOutcome::Proven => Ok(()),
            refused => {
                asked?;
                Err(refuse_untrusted(
                    stream,
                    format!("uid {uid}: no valid identity proof ({refused:?})"),
                )
                .await)
            }
        }
    }

    async fn register(&self, mut stream: UnixStream) -> Result<(), RelayError> {
        // The whole registration, identity proof included, within one
        // bound; it holds only this account's place (`RegistrationGate`).
        let deadline = tokio::time::Instant::now() + REGISTRATION_TIMEOUT;
        let credentials = stream.peer_cred()?;
        let uid = credentials.uid();
        // The pid of the socket's last user (`LOCAL_PEERPID`, xnu's
        // `last_pid`), not of whoever connected: a hint for the path pin,
        // never an identity. A process that forks a child to keep the socket
        // and then executes the helper passes it; the identity is the Mach
        // proof below (`crate::agent_identity`).
        let pid = credentials.pid();
        if let Some(expected) = self.expected_program.as_deref() {
            let actual = pid.and_then(process_path);
            if actual.as_deref() != Some(expected) {
                let detail = format!(
                    "pid {pid:?} is {}, not {}",
                    actual
                        .as_deref()
                        .map_or_else(|| "unknown".to_owned(), |p| p.display().to_string()),
                    expected.display()
                );
                return Err(refuse_untrusted(&mut stream, detail).await);
            }
        }

        let line = tokio::time::timeout_at(deadline, read_line(&mut stream))
            .await
            .map_err(|_| RelayError::Protocol("no registration in time".to_owned()))??
            .ok_or(RelayError::ServiceGone)?;
        let registration: AgentRegistration = serde_json::from_str(&line)
            .map_err(|error| RelayError::Protocol(format!("registration: {error}")))?;
        // Another install's agent is told so before anything else, in the
        // words it already reads (`refused_for_version`).
        if registration.version != arcen_session::agent_relay::AGENT_RELAY_VERSION {
            let reason = arcen_session::agent_relay::RegistrationError::VersionMismatch {
                agent: registration.version,
            }
            .to_string();
            let _ = write_line(
                &mut stream,
                &ServiceMessage::Refused {
                    reason: reason.clone(),
                },
            )
            .await;
            return Err(RelayError::Refused(reason));
        }
        if self
            .release_signed_agents
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.prove_identity(&mut stream, uid, deadline).await?;
        }
        if let Some(session) = registration.audio_for_session {
            return self.accept_audio_channel(stream, uid, session).await;
        }
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let agent = match validate_registration(&registration, uid, self.service_uid, sequence) {
            Ok(agent) => agent,
            Err(error) => {
                let reason = error.to_string();
                let _ = write_line(
                    &mut stream,
                    &ServiceMessage::Refused {
                        reason: reason.clone(),
                    },
                )
                .await;
                return Err(RelayError::Refused(reason));
            }
        };
        if !self.room_to_park(&agent) {
            let reason = "too many agent sockets are parked for this session".to_owned();
            let _ = write_line(
                &mut stream,
                &ServiceMessage::Refused {
                    reason: reason.clone(),
                },
            )
            .await;
            return Err(RelayError::Refused(reason));
        }
        write_line(
            &mut stream,
            &ServiceMessage::Registered {
                version: arcen_session::agent_relay::AGENT_RELAY_VERSION,
            },
        )
        .await?;
        tracing::info!(
            target: "arcen::relay",
            uid,
            pid = ?pid,
            kind = ?agent.kind,
            agent_version = %registration.agent_version,
            "desktop agent parked"
        );
        if let Ok(mut parked) = self.parked.lock() {
            // Checked again: another registration may have parked meanwhile.
            if parked_within_bounds(parked.iter().map(|entry| &entry.agent), &agent) {
                parked.push(Parked { agent, stream, pid });
            }
        }
        Ok(())
    }

    /// Hands an audio side channel to the session it names.
    ///
    /// Only the account the session's agent runs as may open it, so a local
    /// process cannot inject sound into somebody else's session.
    async fn accept_audio_channel(
        &self,
        mut stream: UnixStream,
        uid: u32,
        session: u64,
    ) -> Result<(), RelayError> {
        let slot = self.audio_channels.lock().ok().and_then(|mut slots| {
            let belongs = slots.get(&session).is_some_and(|slot| slot.uid == uid);
            if belongs {
                slots.remove(&session)
            } else {
                None
            }
        });
        let Some(slot) = slot else {
            let _ = write_line(
                &mut stream,
                &ServiceMessage::Refused {
                    reason: "no such session for this account".to_owned(),
                },
            )
            .await;
            return Err(RelayError::Untrusted(format!(
                "uid {uid} asked for the audio channel of session {session}"
            )));
        };
        write_line(
            &mut stream,
            &ServiceMessage::Registered {
                version: arcen_session::agent_relay::AGENT_RELAY_VERSION,
            },
        )
        .await?;
        let _ = slot.deliver.send(stream);
        Ok(())
    }

    /// Forgets a session's side channels once its relay ends.
    pub fn end_session(&self, session: u64) {
        crate::hid_grant::detached(session);
        if let Ok(mut slots) = self.audio_channels.lock() {
            slots.remove(&session);
        }
        let uid = self
            .active_sessions
            .lock()
            .ok()
            .and_then(|mut sessions| sessions.remove(&session));
        let tracked = self
            .carriers
            .lock()
            .ok()
            .and_then(|mut carriers| carriers.remove(&session))
            .is_some();
        if let (Some(uid), true, Ok(mut ended)) = (uid, tracked, self.ended_sessions.lock()) {
            if ended.len() >= ENDED_SESSIONS_KEPT {
                ended.pop_front();
            }
            ended.push_back((session, uid));
        }
    }

    /// Records the Deck connection relayed as `session`.
    fn track_carrier(&self, session: u64, connection: quinn::Connection) {
        if let Ok(mut carriers) = self.carriers.lock() {
            carriers.insert(session, connection);
        }
    }

    /// The relayed session `carrier`, for the agent that serves the relayed
    /// session `asking`: only when both are (or were) relayed to agents of
    /// one account, so an agent asks only about its own sessions.
    fn carrier_for(&self, asking: u64, carrier: u64) -> Carrier {
        if asking == carrier {
            return Carrier::Unknown;
        }
        let Some((asker, holder)) =
            self.active_sessions.lock().ok().and_then(|sessions| {
                Some((*sessions.get(&asking)?, sessions.get(&carrier).copied()))
            })
        else {
            return Carrier::Unknown;
        };
        match holder {
            Some(holder) if holder == asker => self
                .carriers
                .lock()
                .ok()
                .and_then(|carriers| carriers.get(&carrier).cloned())
                .map_or(Carrier::Unknown, Carrier::Relayed),
            // Its relay ended: the Deck has gone, though its agent may still
            // be tearing the session down.
            None if self
                .ended_sessions
                .lock()
                .is_ok_and(|ended| ended.contains(&(carrier, asker))) =>
            {
                Carrier::Ended
            }
            _ => Carrier::Unknown,
        }
    }

    /// Answers [`AgentMessage::IncumbentCheck`] from the agent serving the
    /// relayed session `asking`: proves the Deck of the relayed session
    /// `carrier` alive or silent (shared `arcen_transport::liveness`), and
    /// closes a silent one as lost so its session ends and gives the slot
    /// up. A live Deck is never touched; a session this service does not
    /// relay to the same account is [`IncumbentProof::Unknown`].
    ///
    /// [`IncumbentProof::Unknown`]: arcen_session::session_admission::IncumbentProof::Unknown
    pub async fn prove_incumbent(
        &self,
        asking: u64,
        carrier: u64,
    ) -> arcen_session::session_admission::IncumbentProof {
        use arcen_session::session_admission::IncumbentProof;
        use arcen_transport::liveness::{PEER_SILENCE_PROOF, PeerLivenessVerdict};
        let connection = match self.carrier_for(asking, carrier) {
            Carrier::Relayed(connection) => connection,
            Carrier::Ended => return IncumbentProof::Gone,
            Carrier::Unknown => return IncumbentProof::Unknown,
        };
        match arcen_transport::quic::prove_peer_liveness(&connection, PEER_SILENCE_PROOF).await {
            PeerLivenessVerdict::Alive => IncumbentProof::Alive,
            PeerLivenessVerdict::Silent { silent_for } => {
                tracing::warn!(
                    target: arcen_telemetry::names::target::SESSION,
                    carrier,
                    silent_ms = u64::try_from(silent_for.as_millis()).unwrap_or(u64::MAX),
                    "the Deck holding the session slot is silent; its connection is closed as lost for a new Deck of the same account"
                );
                connection.close(
                    quinn::VarInt::from_u32(arcen_transport::quic::PEER_SILENT_CLOSE_CODE),
                    arcen_transport::quic::PEER_SILENT_CLOSE_REASON.as_bytes(),
                );
                IncumbentProof::Gone
            }
            PeerLivenessVerdict::Closed => IncumbentProof::Gone,
        }
    }

    /// Takes the agent for the session on the console, discarding any that
    /// have gone away while parked.
    fn take(
        &self,
        console: ConsoleHolder,
    ) -> Result<(UnixStream, ParkedAgent, Option<i32>), RouteRefusal> {
        let Ok(mut parked) = self.parked.lock() else {
            return Err(match console {
                ConsoleHolder::User(uid) => RouteRefusal::UserAgentMissing { uid },
                ConsoleHolder::LoginWindow => RouteRefusal::LoginWindowAgentMissing,
            });
        };
        parked.retain(|entry| still_connected(&entry.stream));
        let agents: Vec<ParkedAgent> = parked.iter().map(|entry| entry.agent).collect();
        let index = select_agent(&agents, console)?;
        let entry = parked.swap_remove(index);
        Ok((entry.stream, entry.agent, entry.pid))
    }

    /// Hands a Deck to the agent of the session on the console.
    ///
    /// Waits up to `wait` for one to appear, because a Deck arriving seconds
    /// after a login, or after the service restarted, would otherwise be
    /// refused for a gap that closes by itself.
    ///
    /// # Errors
    ///
    /// Returns the reason no agent took the Deck, in words for the Deck.
    pub async fn attach(
        &self,
        console: impl Fn() -> ConsoleHolder,
        peer: &str,
        wait: Duration,
    ) -> Result<AttachedAgent, String> {
        self.attach_checking(console, peer, wait, false).await
    }

    /// [`Self::attach`], telling a signed-in account's agent, when
    /// `checks_sign_in` (`platform.service_checks_sign_in`), that the service
    /// checks the Deck's password itself and gives it a grant instead
    /// ([`SignInGate::checking`], #712 R5-03). The login window's agent,
    /// which signs the account in at `loginwindow`, is always given the
    /// credential.
    ///
    /// # Errors
    ///
    /// Returns the reason no agent took the Deck, in words for the Deck.
    pub async fn attach_checking(
        &self,
        console: impl Fn() -> ConsoleHolder,
        peer: &str,
        wait: Duration,
        checks_sign_in: bool,
    ) -> Result<AttachedAgent, String> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match self.take(console()) {
                Ok((mut stream, agent, pid)) => {
                    let session = self.sequence.fetch_add(1, Ordering::Relaxed);
                    let (deliver, audio_channel) = tokio::sync::oneshot::channel();
                    if let Ok(mut slots) = self.audio_channels.lock() {
                        slots.insert(
                            session,
                            AudioChannelSlot {
                                uid: agent.uid,
                                deliver,
                            },
                        );
                    }
                    let checks_sign_in = checks_sign_in && agent.kind == DesktopSessionKind::User;
                    match offer(&mut stream, peer, session, checks_sign_in).await {
                        Ok(()) => {
                            if let Ok(mut sessions) = self.active_sessions.lock() {
                                sessions.insert(session, agent.uid);
                            }
                            // Its agent may now start device owners for it.
                            crate::hid_grant::attached(session, agent.uid);
                            return Ok(AttachedAgent {
                                stream,
                                agent,
                                session,
                                audio_channel,
                                checks_sign_in,
                            });
                        }
                        Err(error) => {
                            tracing::warn!(
                                target: "arcen::relay",
                                uid = agent.uid,
                                pid = ?pid,
                                %error,
                                "a parked agent did not take the Deck; trying another"
                            );
                            self.end_session(session);
                        }
                    }
                }
                Err(refusal) => {
                    if matches!(refusal, RouteRefusal::UserAgentMissing { .. }) {
                        crate::service::wake_agents();
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Err(refusal.to_string());
                    }
                    tokio::time::sleep(AGENT_POLL).await;
                }
            }
        }
    }
}

/// Ended relayed sessions the service remembers, for an agent that asks
/// about the Deck of one while it still tears that session down.
const ENDED_SESSIONS_KEPT: usize = 64;

/// What the service knows of a relayed session an agent asks about.
enum Carrier {
    /// Relayed now, over this Deck connection.
    Relayed(quinn::Connection),
    /// Its relay has ended.
    Ended,
    /// Not one of the asking agent's account's sessions, or never relayed.
    Unknown,
}

/// An agent that took a Deck.
pub struct AttachedAgent {
    /// The session socket.
    pub stream: UnixStream,
    /// Who it is.
    pub agent: ParkedAgent,
    /// The session's id, which its audio side channel names.
    pub session: u64,
    /// Resolves when the agent opens that side channel.
    pub audio_channel: tokio::sync::oneshot::Receiver<UnixStream>,
    /// The agent was told the service checks the Deck's password
    /// ([`AgentRegistry::attach_checking`]); its gate must then check it.
    pub checks_sign_in: bool,
}

impl std::fmt::Debug for AttachedAgent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AttachedAgent")
            .field("agent", &self.agent)
            .field("session", &self.session)
            .field("checks_sign_in", &self.checks_sign_in)
            .finish_non_exhaustive()
    }
}

async fn offer(
    stream: &mut UnixStream,
    peer: &str,
    session: u64,
    checks_sign_in: bool,
) -> Result<(), RelayError> {
    write_line(
        stream,
        &ServiceMessage::Attach {
            peer: peer.to_owned(),
            session,
            checks_sign_in,
        },
    )
    .await?;
    let line = tokio::time::timeout(ATTACH_TIMEOUT, read_line(stream))
        .await
        .map_err(|_| RelayError::Protocol("no answer to the offer".to_owned()))??
        .ok_or(RelayError::ServiceGone)?;
    match serde_json::from_str::<AgentMessage>(&line) {
        Ok(AgentMessage::Attached) => Ok(()),
        Ok(other) => Err(RelayError::Protocol(format!(
            "attach answer: unexpected {other:?}"
        ))),
        Err(error) => Err(RelayError::Protocol(format!("attach answer: {error}"))),
    }
}

/// Whether one more socket of `agent`'s account and kind may be parked
/// beside `parked`.
fn parked_within_bounds<'a>(
    parked: impl Iterator<Item = &'a ParkedAgent>,
    agent: &ParkedAgent,
) -> bool {
    let (mut all, mut same) = (0_usize, 0_usize);
    for entry in parked {
        all += 1;
        if entry.uid == agent.uid && entry.kind == agent.kind {
            same += 1;
        }
    }
    // The login window's agent (root) is never kept out by other accounts.
    (all < MAX_PARKED || agent.uid == 0) && same < MAX_PARKED_PER_AGENT
}

/// Whether a parked socket is still open.
///
/// A parked agent sends nothing, so anything readable is either its close or
/// a protocol violation, and either way it is no longer a usable agent.
fn still_connected(stream: &UnixStream) -> bool {
    let mut probe = [0_u8; 1];
    match stream.try_read(&mut probe) {
        Err(error) => error.kind() == std::io::ErrorKind::WouldBlock,
        Ok(_) => false,
    }
}

/// Relays a Deck's stream to the agent that took it, until either leaves.
///
/// # Errors
///
/// Returns the error that ended the relay, when it was not a clean close.
pub async fn relay<D>(deck: &mut D, agent: &mut UnixStream) -> std::io::Result<(u64, u64)>
where
    D: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + ?Sized,
{
    tokio::io::copy_bidirectional_with_sizes(deck, agent, RELAY_BUFFER, RELAY_BUFFER).await
}

/// What a lane relay carried.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaRelayStats {
    /// Messages forwarded from the Deck to the agent.
    pub to_agent: u64,
    /// Messages the agent sent toward the Deck (every lane).
    pub to_deck: u64,
    /// Audio frames that arrived on the agent's audio side channel.
    pub side_channel_audio: u64,
    /// Per-lane relay counters, once the attachment was granted.
    pub lanes: arcen_transport::quic::LaneRelayStats,
}

/// Relays a Deck's session to its agent, one lane per role (ADR 0014).
///
/// The agent speaks the session over one local WebSocket (it is the server,
/// so this side reads it as a client) and, optionally, sends audio on its
/// own side channel. This relay is the network half: control messages stay
/// on the Deck's control lane, and once the agent has authenticated the Deck
/// (`auth_result` with `success`) it grants the attachment and hands every
/// other message to [`arcen_transport::quic::PierLaneRelay`], which puts
/// video, audio, cursor and bulk traffic on their own lanes and never lets
/// one wait for another. Deck input, microphone and bulk lanes come back to
/// the agent in order.
///
/// `path_signal` sends the connection's path truth to the agent once a
/// session has started; an in-process session samples the connection itself.
/// With it, the agent's `health_stats` also leave here carrying this
/// connection's measured path, which the agent cannot see.
///
/// `refine_allowed` is whether this host may refine at all (the build
/// contains the producer and `video.lossless_refinement` is on): the grant
/// then includes the `refine` lane for a Deck whose `auth_response` asked
/// for Y′CbCr tiles (ADR 0016 R7), and the relay carries refinement.
///
/// # Errors
///
/// Returns the first transport error when it was not a clean close.
pub async fn relay_lanes<A>(
    deck: arcen_transport::quic::SessionLaneSocket,
    agent: A,
    session: u64,
    audio_channel: Option<tokio::sync::oneshot::Receiver<UnixStream>>,
    path_signal: bool,
    refine_allowed: bool,
) -> Result<MediaRelayStats, String>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    relay_lanes_gated(
        deck,
        agent,
        session,
        audio_channel,
        path_signal,
        refine_allowed,
        None,
    )
    .await
}

/// Serves a share connection the service admitted into a pre-sign-in place
/// (`held`). The place bounds the first record's check only: once the share is
/// attached its life is the registry's, so `held` is given back and a Deck and
/// its second display do not compete for the source's places.
pub async fn serve_share_admitted<H>(
    deck: arcen_transport::quic::SessionLaneSocket,
    paired: &Arc<PairedPeers>,
    source: std::net::IpAddr,
    held: H,
) {
    let Some(book) = paired.book() else {
        // No book to check against: the shared refusal path (the floor, the
        // event, silence on the wire).
        let _ = paired.shares().refuse_share_connection(deck).await;
        return;
    };
    // The hub's event sink logs how the connection ended.
    let _ = paired
        .shares()
        .serve_share_connection(deck, &book, source, move || drop(held))
        .await;
}

/// The network service's own back-off on failed sign-ins.
///
/// The password is checked in the desktop agent, and the login window and
/// each signed-in account have their own agent process; a throttle in each
/// let a guesser who failed against one count afresh against the next. The
/// service relays every sign-in, so it keeps the one throttle for the whole
/// Mac (the shared policy, keyed by source and account), as the Linux and
/// Windows Piers do in their one network process. An agent still keeps its
/// own, for `serve`, where there is no service.
pub static SERVICE_AUTH_THROTTLE: std::sync::LazyLock<
    arcen_session::auth_throttle::HostAuthThrottle,
> = std::sync::LazyLock::new(arcen_session::auth_throttle::HostAuthThrottle::default);

/// The service's paired peers: the certificate directory and the material
/// being served, which a reload may replace with another key, so the book is
/// built for the identity served at each use.
pub struct PairedPeers {
    tls: Arc<crate::tls_material::TlsLifecycle>,
    directory: std::path::PathBuf,
    /// The shares of displays through the paired broker (ADR 0037): the
    /// shared driver's hub, which every session and every share connection of
    /// the service uses.
    shares: arcen_session::share_driver::ShareHub,
    snapshots: Arc<arcen_session::share_driver::ShareSnapshotCell>,
    /// Reads an account's session from the console (a test gives its own).
    console: std::sync::Mutex<crate::share::ConsoleProbe>,
    /// Reads the `sharing` key and the paired-broker file off the relay.
    _refresher: arcen_session::share_driver::SnapshotRefresher,
}

impl std::fmt::Debug for PairedPeers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PairedPeers")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

impl PairedPeers {
    /// The paired peers of the Pier serving `tls`, kept in `directory`.
    #[must_use]
    pub fn new(tls: Arc<crate::tls_material::TlsLifecycle>, directory: std::path::PathBuf) -> Self {
        Self::with_sharing_source(
            tls,
            directory,
            arcen_session::pier_config::SharingPolicy::default(),
            None,
        )
    }

    /// These peers with the administrator's `sharing` key `policy`, read
    /// again from `source` every [`crate::share::SNAPSHOT_EVERY`] by a thread
    /// of its own; a read that fails keeps the last good policy.
    #[must_use]
    pub fn with_sharing(
        self,
        policy: arcen_session::pier_config::SharingPolicy,
        source: Option<crate::share::PolicySource>,
    ) -> Self {
        let Self { tls, directory, .. } = self;
        Self::with_sharing_source(tls, directory, policy, source)
    }

    fn with_sharing_source(
        tls: Arc<crate::tls_material::TlsLifecycle>,
        directory: std::path::PathBuf,
        policy: arcen_session::pier_config::SharingPolicy,
        source: Option<crate::share::PolicySource>,
    ) -> Self {
        let snapshots = arcen_session::share_driver::ShareSnapshotCell::new();
        let refresher = snapshots.spawn_refresher(
            crate::share::SNAPSHOT_EVERY,
            crate::share::snapshot_reader(Arc::clone(&tls), directory.clone(), policy, source),
        );
        let shares = arcen_session::share_driver::ShareHub::new(Arc::clone(&snapshots));
        shares.set_event_sink(crate::share::log_event);
        Self {
            tls,
            directory,
            shares,
            snapshots,
            console: std::sync::Mutex::new(crate::share::real_console()),
            _refresher: refresher,
        }
    }

    fn console_probe(&self) -> crate::share::ConsoleProbe {
        Arc::clone(
            &self
                .console
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Replaces how the console is read (tests).
    #[cfg(test)]
    pub fn set_console_probe(&self, probe: crate::share::ConsoleProbe) {
        *self
            .console
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = probe;
    }

    /// The service's shares.
    #[must_use]
    pub fn shares(&self) -> &arcen_session::share_driver::ShareHub {
        &self.shares
    }

    /// Reads the paired broker now instead of at the refresher's next turn
    /// (a test pairs a broker and wants the offer at once).
    #[cfg(test)]
    pub fn refresh_shares_now(&self) {
        let policy = self.snapshots.load().policy;
        self.snapshots
            .store(arcen_session::share_driver::ShareSnapshot {
                paired: self.book().and_then(|book| book.paired_broker()),
                policy,
            });
    }

    /// The book for the key served now; `None` when its identity cannot be
    /// read, which answers and issues nothing.
    #[must_use]
    pub fn book(
        &self,
    ) -> Option<arcen_session::paired_status::PairedPeerBook<arcen_session::paired_status::FileStore>>
    {
        let identity = self.tls.material().host_identity().ok()?;
        Some(arcen_session::paired_status::PairedPeerBook::in_directory(
            &self.directory,
            identity.as_str(),
        ))
    }
}

/// One relayed sign-in, as the service's throttle sees it: the account the
/// Deck named (never its credential) and how the agent answered.
///
/// It also keeps the credential from an agent that may not see it: an
/// agent that runs as a person is given only its own account's
/// `auth_response` (shared `credential_route`, #712 R5-03).
#[derive(Debug)]
pub struct SignInGate {
    throttle: &'static arcen_session::auth_throttle::HostAuthThrottle,
    source: Option<std::net::IpAddr>,
    served: Option<ServedBy>,
    attempt: Option<arcen_session::auth_throttle::AuthAttempt<'static>>,
    decided: bool,
    /// The service checks the password itself ([`Self::checking`]).
    checks: bool,
    /// A change of account may follow a proved sign-in of another account
    /// (the service runs the hand-over, `crate::handover`).
    switch_route: bool,
    /// The Deck's `auth_response` says it can confirm a change of account.
    deck_switch: bool,
    seen: Arc<std::sync::atomic::AtomicU8>,
    left: Arc<std::sync::atomic::AtomicU8>,
    /// The paired peers (ADR 0033), and whether the service may check a
    /// password for a pairing-only sign-in (`platform.service_checks_sign_in`).
    paired: Option<(Arc<PairedPeers>, bool)>,
    /// The sign-in is a pairing-only one: nothing is claimed or started.
    pairing: bool,
    /// This gate serves a connection whose purpose is pairing (ADR 0033).
    pairing_allowed: bool,
    /// The Deck's session sign-in asked for a status token.
    token_wanted: bool,
    /// The broker the Deck named (`via_broker`), as the shared note read it.
    via: std::sync::Mutex<Option<String>>,
}

/// The account an agent that runs as a person serves, as the gate compares
/// a Deck's claimed name with it.
#[derive(Debug, Clone)]
pub struct ServedBy {
    account: arcen_session::credential_route::ServedAccount,
    /// Its short name, which a refused Deck is told (the lock screen at the
    /// desk shows it already).
    owner: Option<String>,
}

impl ServedBy {
    /// The account `uid`, whose record is named `short_name`.
    #[must_use]
    pub fn new(uid: u32, short_name: Option<String>) -> Self {
        Self {
            account: arcen_session::credential_route::ServedAccount::new(uid, short_name.clone()),
            owner: short_name,
        }
    }

    /// The account `uid`, named by the directory.
    #[must_use]
    pub fn resolve(uid: u32) -> Self {
        Self::new(uid, crate::handover::account_name(uid))
    }
}

/// How the Deck's side of a relay ended, as the relay saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckLeft {
    /// Its control lane ended cleanly, or it sent a close record: the Deck
    /// closed its sign-in or quit, even while QUIC is still closing.
    Cleanly,
    /// Its control lane failed; how, by the shared classification.
    Lane(arcen_transport::quic::ControlLaneEnd),
    /// The sign-in prompt could not be sent to it: it had already gone.
    BeforePrompt,
    /// It sent a message only the service may send (a protocol failure).
    ServiceOnlyMessage,
}

impl DeckLeft {
    const fn code(self) -> u8 {
        use arcen_transport::quic::ControlLaneEnd;
        match self {
            Self::Cleanly => 1,
            Self::Lane(ControlLaneEnd::ConnectionLost) => 2,
            Self::Lane(ControlLaneEnd::Malformed) => 3,
            Self::Lane(ControlLaneEnd::Failed) => 4,
            Self::BeforePrompt => 5,
            Self::ServiceOnlyMessage => 6,
        }
    }

    const fn of(code: u8) -> Option<Self> {
        use arcen_transport::quic::ControlLaneEnd;
        match code {
            1 => Some(Self::Cleanly),
            2 => Some(Self::Lane(ControlLaneEnd::ConnectionLost)),
            3 => Some(Self::Lane(ControlLaneEnd::Malformed)),
            4 => Some(Self::Lane(ControlLaneEnd::Failed)),
            5 => Some(Self::BeforePrompt),
            6 => Some(Self::ServiceOnlyMessage),
            _ => None,
        }
    }
}

/// How far a relayed Deck got with its sign-in, as the service saw it
/// ([`SignInGate::progress`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInProgress {
    /// No sign-in answer reached the service.
    Unanswered,
    /// The Deck answered and the agent was given it.
    Answered,
    /// The service refused the answer itself: too many attempts.
    Throttled,
    /// The service refused the answer itself, without forwarding it: the
    /// agent may not see that account's credential.
    Refused(crate::auth::AuthFailure),
}

impl SignInProgress {
    const fn code(self) -> u8 {
        use crate::auth::AuthFailure;
        match self {
            Self::Unanswered => 0,
            Self::Answered => 1,
            Self::Throttled => 2,
            Self::Refused(AuthFailure::NotConsoleOwner) => 3,
            Self::Refused(AuthFailure::InvalidCredentials) => 4,
            Self::Refused(_) => 5,
        }
    }

    const fn of(code: u8) -> Self {
        use crate::auth::AuthFailure;
        match code {
            0 => Self::Unanswered,
            2 => Self::Throttled,
            3 => Self::Refused(AuthFailure::NotConsoleOwner),
            4 => Self::Refused(AuthFailure::InvalidCredentials),
            5 => Self::Refused(AuthFailure::SignInServiceUnavailable),
            _ => Self::Answered,
        }
    }
}

/// What [`SignInGate::progress`] reads, after the relay took the gate.
#[derive(Debug, Clone)]
pub struct SignInProgressReader(
    Arc<std::sync::atomic::AtomicU8>,
    Arc<std::sync::atomic::AtomicU8>,
);

impl SignInProgressReader {
    /// How the Deck's side ended, when the relay ended from it; `None` when
    /// the agent's side ended first.
    #[must_use]
    pub fn deck_left(&self) -> Option<DeckLeft> {
        DeckLeft::of(self.1.load(std::sync::atomic::Ordering::Acquire))
    }

    /// How far the Deck got.
    #[must_use]
    pub fn get(&self) -> SignInProgress {
        SignInProgress::of(self.0.load(std::sync::atomic::Ordering::Acquire))
    }
}

impl SignInGate {
    /// A gate for sign-ins from `source` against `throttle`.
    #[must_use]
    pub fn new(
        throttle: &'static arcen_session::auth_throttle::HostAuthThrottle,
        source: Option<std::net::IpAddr>,
    ) -> Self {
        Self {
            throttle,
            source,
            served: None,
            attempt: None,
            decided: false,
            checks: false,
            switch_route: false,
            deck_switch: false,
            seen: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            left: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            paired: None,
            pairing: false,
            pairing_allowed: false,
            token_wanted: false,
            via: std::sync::Mutex::new(None),
        }
    }

    /// The gate of a Pier that keeps paired peers (ADR 0033): it answers a
    /// status question, issues a token to a sign-in that asks for one and
    /// pairs a peer that only signs in to pair, which needs the service to
    /// check passwords (`service_checks`).
    #[must_use]
    pub fn paired(mut self, peers: Arc<PairedPeers>, service_checks: bool) -> Self {
        self.paired = Some((peers, service_checks));
        self
    }

    /// The gate of an agent that runs as `served`'s person, which is given
    /// only that account's credential; `None` for an agent that runs as the
    /// system (the login window's), which may sign any account in.
    #[must_use]
    pub fn serving(mut self, served: Option<ServedBy>) -> Self {
        self.served = served;
        self
    }

    /// The gate of a signed-in account's agent that was told the service
    /// checks the Deck's password (`checks`,
    /// [`AgentRegistry::attach_checking`], #712 R5-03): the service runs
    /// PAM itself as `_arcen`, and the agent is relayed the `auth_response`
    /// without its credential and answered with an `AuthGrant` for its own
    /// challenge. A Deck that proves another account and can confirm a
    /// change of account is handed to the hand-over when `switch_route`,
    /// and that account's credential never reaches this agent. Has no
    /// effect on the login window's gate (`served` `None`).
    #[must_use]
    pub fn checking(mut self, checks: bool, switch_route: bool) -> Self {
        self.checks = checks;
        self.switch_route = switch_route;
        self
    }

    /// The service checks this sign-in's password itself.
    const fn checks_here(&self) -> bool {
        self.checks && self.served.is_some()
    }

    /// The gate of a replayed sign-in (`replayed`): after a sign-out the
    /// service gives the Deck's first `auth_response` to the login window's
    /// agent itself, so the Deck has answered. Any `auth_response` it sends
    /// on this pass is a second sign-in on one connection and ends the
    /// relay unforwarded, as on the first pass.
    #[must_use]
    pub fn replayed(mut self, replayed: bool) -> Self {
        if replayed {
            self.decided = true;
            self.set_progress(SignInProgress::Answered);
        }
        self
    }

    fn set_progress(&self, progress: SignInProgress) {
        self.seen
            .store(progress.code(), std::sync::atomic::Ordering::Release);
    }

    /// The relay ended from the Deck's side, this way.
    fn deck_left(&self, left: DeckLeft) {
        self.left
            .store(left.code(), std::sync::atomic::Ordering::Release);
    }

    /// A reader of how far the Deck got with its sign-in, kept by the
    /// service while the relay owns the gate.
    #[must_use]
    pub fn progress(&self) -> SignInProgressReader {
        SignInProgressReader(Arc::clone(&self.seen), Arc::clone(&self.left))
    }

    /// Serves a connection whose opening preface said it is for pairing: a
    /// pairing-only sign-in is then the gate's, not a refusal.
    #[must_use]
    pub const fn for_pairing(mut self) -> Self {
        self.pairing_allowed = true;
        self
    }

    /// Records the broker a signed-in Deck names (`via_broker`, ADR 0036) as
    /// pending. `true` when `text` is such a message, so the relay does not
    /// forward it to the agent.
    #[must_use]
    pub fn note_via_broker(&self, text: &str) -> bool {
        if arcen_protocol::lanes::session_text_type(text).as_deref()
            != Some(arcen_protocol::broker_pairing::VIA_BROKER)
        {
            return false;
        }
        if let (Some((peers, _)), Some(source)) = (self.paired.as_ref(), self.source)
            && let Some(book) = peers.book()
        {
            let note = arcen_session::paired_status::ViaBrokerNote::new(Arc::new(book), source);
            let _ = note.offer(text);
            if let Some(fingerprint) = note.via_fingerprint() {
                *self
                    .via
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fingerprint);
            }
        }
        true
    }

    /// The broker fingerprint the Deck named last, a claim the share
    /// decision compares with the paired broker's.
    fn via_fingerprint(&self) -> Option<String> {
        self.via
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The paired peers and the Deck's address, when both are known.
    fn share_context(&self) -> Option<(Arc<PairedPeers>, std::net::IpAddr)> {
        let (peers, _) = self.paired.as_ref()?;
        Some((Arc::clone(peers), self.source?))
    }

    /// Reads a Deck message before the attachment: whether to forward it,
    /// answer it with a refusal instead, ask the directory whose the name is
    /// first ([`Self::after_lookup`]), or end the relay (a second sign-in on
    /// one connection, which only a client probing the gate sends).
    fn on_deck_text(&mut self, text: &str) -> DeckVerdict {
        use arcen_session::credential_route::{CredentialRoute, route_credential};
        #[derive(serde::Deserialize)]
        struct Account {
            #[serde(default)]
            username: String,
            #[serde(default, rename = "account_switch_v1")]
            switch_v1: bool,
            #[serde(default)]
            purpose: arcen_protocol::paired_status::SignInPurpose,
            #[serde(default)]
            status_token_requested: bool,
        }
        // Classified by its type first, as the agent reads it (shared
        // `session_text_type`): a type written with JSON escapes is the same
        // message to the agent. Only an `auth_response` is the gate's.
        let kind = arcen_protocol::lanes::session_text_type(text);
        if kind.is_none_or(|kind| kind != arcen_protocol::messages::AUTH_RESPONSE) {
            return DeckVerdict::Forward;
        }
        if self.decided {
            return DeckVerdict::Close;
        }
        self.decided = true;
        self.set_progress(SignInProgress::Answered);
        // Only the account is read; the credential beside it is skipped
        // unparsed and never copied here. An `auth_response` whose account
        // the gate cannot read is refused here: never forwarded with its
        // credential to an agent the gate could not route it to.
        let Ok(account) = serde_json::from_str::<Account>(text) else {
            return self.refuse(crate::auth::AuthFailure::InvalidCredentials);
        };
        self.deck_switch = account.switch_v1;
        let plan = arcen_session::paired_status::PairingPlan::of(
            account.purpose,
            account.status_token_requested,
        );
        self.token_wanted = plan.issues_token;
        if !plan.claims_slot {
            // A pairing-only sign-in belongs to a connection that said so in
            // its opening preface (`serve_peer_purpose`); on a session it is
            // refused here, before any agent is told.
            if !self.pairing_allowed {
                return DeckVerdict::Close;
            }
            return self.begin_pairing(&account.username);
        }
        // A name no account has is refused before it is looked up, routed
        // or remembered by the throttle (#712 R1-02).
        if account.username.len() > arcen_session::auth_throttle::MAX_ACCOUNT_NAME_BYTES {
            return self.refuse(crate::auth::AuthFailure::InvalidCredentials);
        }
        match route_credential(
            self.served.as_ref().map(|served| &served.account),
            &account.username,
        ) {
            CredentialRoute::Forward => self.admit_named(&account.username),
            CredentialRoute::Lookup => DeckVerdict::Lookup(account.username),
            refused => self.refuse_route(refused),
        }
    }

    /// The directory's answer for the name [`Self::on_deck_text`] asked
    /// about: forward the Deck's message, or refuse it.
    fn after_lookup(
        &mut self,
        username: &str,
        lookup: arcen_session::credential_route::AccountLookup,
    ) -> DeckVerdict {
        use arcen_session::credential_route::{CredentialRoute, route_resolved};
        let Some(served) = &self.served else {
            return DeckVerdict::Close;
        };
        match route_resolved(&served.account, lookup) {
            CredentialRoute::Forward => self.admit_named(username),
            // Another account's (or no account's) name, from a Deck that can
            // confirm a change of account: the service proves the password
            // itself, so this agent never sees it, and only then says whose
            // the screen is (`after_check`).
            CredentialRoute::OtherAccount
                if self.checks_here() && self.switch_route && self.deck_switch =>
            {
                self.admit_named(username)
            }
            refused => self.refuse_route(refused),
        }
    }

    /// A pairing-only sign-in (ADR 0033): the same throttle and the same
    /// service-side password check a session sign-in gets, and no agent, no
    /// slot. Without the service's check there is no verification to use,
    /// and the peer is refused.
    fn begin_pairing(&mut self, username: &str) -> DeckVerdict {
        use crate::auth::AuthFailure;
        if !self.paired.as_ref().is_some_and(|(_, checks)| *checks) {
            return DeckVerdict::Pair(false);
        }
        if username.is_empty() {
            return self.refuse(AuthFailure::InvalidCredentials);
        }
        self.pairing = true;
        match self.begin_attempt(username) {
            Ok(()) => DeckVerdict::Check,
            Err(refused) => refused,
        }
    }

    /// The sign-in may reach this agent: the service's throttle decides.
    fn admit_named(&mut self, username: &str) -> DeckVerdict {
        // The agent checks no password for an empty name.
        if username.is_empty() {
            return DeckVerdict::Forward;
        }
        match self.begin_attempt(username) {
            Ok(()) if self.checks_here() => DeckVerdict::Check,
            Ok(()) => DeckVerdict::Forward,
            Err(refused) => refused,
        }
    }

    /// Starts the throttle's attempt for `username`, or the refusal it
    /// answers with.
    fn begin_attempt(&mut self, username: &str) -> Result<(), DeckVerdict> {
        match self.throttle.begin(self.source, username) {
            Ok(attempt) => {
                self.attempt = Some(attempt);
                Ok(())
            }
            Err(refusal) => {
                tracing::warn!(
                    target: arcen_telemetry::names::target::AUTH,
                    peer = ?self.source,
                    retry_after_secs = refusal.retry_after.as_secs(),
                    "sign-in refused by the service without asking the agent: too many recent \
                     failures"
                );
                self.set_progress(SignInProgress::Throttled);
                Err(refusal_result(
                    crate::auth::AuthFailure::TooManyAttempts.to_string(),
                ))
            }
        }
    }

    /// Refuses a sign-in this agent may not be given, without forwarding
    /// its credential. Nothing was checked, so the throttle counts nothing.
    fn refuse_route(
        &mut self,
        route: arcen_session::credential_route::CredentialRoute,
    ) -> DeckVerdict {
        use crate::auth::AuthFailure;
        use arcen_session::credential_route::CredentialRoute;
        let failure = match route {
            // No password is proved yet: name no one, the same for another
            // account's name and for no account's (#921). The owner is named
            // only after the password (`after_check`).
            CredentialRoute::OtherAccount => {
                return match self.refuse(AuthFailure::NotConsoleOwner) {
                    DeckVerdict::Refuse(_) => {
                        refusal_result(crate::console::other_user_refusal(None))
                    }
                    verdict => verdict,
                };
            }
            CredentialRoute::NoAccount => AuthFailure::InvalidCredentials,
            CredentialRoute::LookupUnavailable => AuthFailure::SignInServiceUnavailable,
            CredentialRoute::Forward | CredentialRoute::Lookup => return DeckVerdict::Close,
        };
        self.refuse(failure)
    }

    /// Refuses the sign-in with `failure`, without forwarding its
    /// credential.
    fn refuse(&mut self, failure: crate::auth::AuthFailure) -> DeckVerdict {
        use crate::auth::AuthFailure;
        tracing::warn!(
            target: arcen_telemetry::names::target::AUTH,
            peer = ?self.source,
            reason = failure.as_str(),
            "sign-in refused by the service before its credential reached an agent"
        );
        self.set_progress(SignInProgress::Refused(failure));
        // Worded as the agent words the same refusals.
        let message = match failure {
            AuthFailure::NotConsoleOwner => crate::console::other_user_refusal(
                self.served
                    .as_ref()
                    .and_then(|served| served.owner.as_deref()),
            ),
            failure => failure.to_string(),
        };
        refusal_result(message)
    }

    /// What the service's own password check ([`DeckVerdict::Check`])
    /// decides: a grant for the served account's agent, the hand-over for
    /// another proved account whose Deck can confirm it, or a refusal. The
    /// throttle learns the answer here; the agent never sees a credential.
    fn after_check(
        &mut self,
        checked: Result<crate::auth::Authenticated, crate::auth::AuthFailure>,
    ) -> DeckVerdict {
        use crate::auth::AuthFailure;
        if let Some(attempt) = self.attempt.take() {
            attempt.finish(crate::auth::throttle_outcome(&checked));
        }
        if self.pairing {
            return match checked {
                Ok(_) => DeckVerdict::Pair(true),
                Err(failure) => self.refuse(failure),
            };
        }
        let Some(served) = self.served.as_ref().map(|served| served.account.uid()) else {
            return DeckVerdict::Close;
        };
        match checked {
            Ok(authenticated) => match authenticated.uid {
                Some(uid) if uid == served => DeckVerdict::Grant {
                    account: authenticated.user,
                    uid,
                },
                Some(uid) if self.switch_route && self.deck_switch => DeckVerdict::Switch {
                    uid,
                    user: authenticated.user,
                },
                // Proved, then told the screen is someone else's: the order
                // an agent keeps, so nothing is learnt without the password.
                _ => self.refuse(AuthFailure::NotConsoleOwner),
            },
            Err(failure) => self.refuse(failure),
        }
    }

    /// The agent proved the Deck's password, for another account than its
    /// own: a sign-in the throttle counts as accepted.
    fn on_switch_candidate(&mut self) {
        if let Some(attempt) = self.attempt.take() {
            attempt.finish(arcen_session::auth_throttle::AttemptOutcome::Accepted);
        }
    }

    /// The agent's accepted `auth_result` with the status token this Deck
    /// asked for (ADR 0033), issued now that the sign-in succeeded; `None`
    /// leaves the result as it is (no token asked for, none issued).
    fn with_status_token(&self, result: &arcen_protocol::messages::AuthResult) -> Option<String> {
        if !self.token_wanted || !result.success {
            return None;
        }
        let book = self.paired.as_ref()?.0.book()?;
        let token = book
            .issue(arcen_session::paired_status::epoch_secs())
            .inspect_err(|refusal| {
                tracing::warn!(
                    target: arcen_telemetry::names::target::AUTH,
                    reason = refusal.token(),
                    "status token not issued"
                );
            })
            .ok()?;
        let mut result = result.clone();
        result.status_token = Some(token);
        serde_json::to_string(&result).ok()
    }

    /// Reads an agent's `auth_result` before the attachment, decoded once
    /// as the Deck and the admission read it ([`agent_sign_in`]): it ends
    /// the attempt with what the agent learnt.
    fn on_agent_result(&mut self, result: &arcen_protocol::messages::AuthResult) {
        if let Some(attempt) = self.attempt.take() {
            attempt.finish(sign_in_outcome(result));
        }
    }
}

/// The record the service owes a Deck that did not sign in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeforeSignIn {
    /// It left before answering (`stage`); how, from the connection's own
    /// close.
    Departed(&'static str, arcen_telemetry::lifecycle_fields::PreauthEnd),
    /// Its control lane failed while it had not answered: a failed sign-in
    /// (`stage`, `reason_class`), as on the Linux Pier.
    Failed(&'static str, &'static str),
    /// The service refused its answer: too many attempts.
    Throttled,
}

/// Which record, if any, the service owes a Deck, as the Linux Pier records
/// the same ends (#632 B3):
/// - unanswered, and the relay ended from the Deck's side: a clean end or a
///   close record is a departure (`close` may still be `None` while QUIC
///   closes, which is a client that closed); a lane that ended with the
///   connection is a departure classified by its close; a client that sent
///   no session record, or a lane that failed with the connection up, is a
///   failed sign-in;
/// - unanswered, and the agent's side ended first: nothing here (the agent
///   records its own failure);
/// - throttled by the service: a failed sign-in; answered: the agent's.
#[must_use]
pub fn before_sign_in_record(
    progress: SignInProgress,
    deck_left: Option<DeckLeft>,
    close: Option<&quinn::ConnectionError>,
) -> Option<BeforeSignIn> {
    use arcen_transport::quic::ControlLaneEnd;
    match (progress, deck_left) {
        (SignInProgress::Throttled, _) => Some(BeforeSignIn::Throttled),
        (SignInProgress::Refused(failure), _) => {
            let (stage, reason_class) = failure.failure_class();
            Some(BeforeSignIn::Failed(stage, reason_class))
        }
        (SignInProgress::Answered, _) | (SignInProgress::Unanswered, None) => None,
        (
            SignInProgress::Unanswered,
            Some(DeckLeft::Cleanly | DeckLeft::Lane(ControlLaneEnd::ConnectionLost)),
        ) => Some(BeforeSignIn::Departed(
            "await_auth_response",
            arcen_transport::quic::preauth_end(close),
        )),
        (SignInProgress::Unanswered, Some(DeckLeft::BeforePrompt)) => Some(BeforeSignIn::Departed(
            "send_auth_request",
            arcen_transport::quic::preauth_end(close),
        )),
        (
            SignInProgress::Unanswered,
            Some(DeckLeft::Lane(ControlLaneEnd::Malformed) | DeckLeft::ServiceOnlyMessage),
        ) => Some(BeforeSignIn::Failed(
            "await_auth_response",
            "protocol_error",
        )),
        (SignInProgress::Unanswered, Some(DeckLeft::Lane(ControlLaneEnd::Failed))) => Some(
            BeforeSignIn::Failed("await_auth_response", "transport_error"),
        ),
    }
}

/// What the service does with a Deck message before the attachment.
#[derive(Debug, PartialEq, Eq)]
enum DeckVerdict {
    /// Pass it to the agent.
    Forward,
    /// Answer with this `auth_result` and end the relay.
    Refuse(String),
    /// End the relay without an answer.
    Close,
    /// Ask the directory whose this name is, then
    /// [`SignInGate::after_lookup`].
    Lookup(String),
    /// Check the password here (the service's own PAM), then
    /// [`SignInGate::after_check`].
    Check,
    /// The password was proved for the served account: relay the
    /// `auth_response` without its credential, and answer the agent's
    /// challenge with a grant for this account.
    Grant {
        /// The account PAM accepted, by its short name.
        account: String,
        /// Its uid, the served account's.
        uid: u32,
    },
    /// A pairing-only sign-in (ADR 0033): the password was proved (`true`),
    /// or this Pier cannot pair a peer (`false`). No agent is involved.
    Pair(bool),
    /// The password was proved for another account, whose Deck can confirm
    /// a change of account: the hand-over decides (`run_switch`).
    Switch {
        /// The proved account's uid.
        uid: u32,
        /// Its short name.
        user: String,
    },
}

/// How long the service waits to send a paired peer its answer.
const PAIRED_SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the service waits for the first record of a peer purpose.
pub const PEER_RECORD_WAIT: Duration = Duration::from_secs(5);

/// How long it waits for the answer to the prompt of a pairing.
pub const PAIRING_ANSWER_WAIT: Duration = Duration::from_secs(30);

/// Serves a connection that stated a peer purpose in its opening preface
/// (`LanePurpose`: a status question, a pairing-only sign-in or a broker
/// proving its key), before anything is attached, started or woken for a
/// session (ADR 0033, ADR 0036). Returns `true` when it did: the connection
/// is finished. For an ordinary session, `false`, at once: nothing is read,
/// no timer runs, and the Deck attaches as always.
///
/// A purpose is stated before any prompt, so there is no race with the first
/// record and no wait that a slow peer can miss: the record is waited for as
/// long as [`PEER_RECORD_WAIT`], whenever it comes.
pub async fn serve_peer_purpose(
    deck: &mut arcen_transport::quic::SessionLaneSocket,
    paired: &(Arc<PairedPeers>, bool),
    registry: &AgentRegistry,
    source: std::net::IpAddr,
    purpose: arcen_protocol::lanes::LanePurpose,
) -> bool {
    use arcen_protocol::lanes::LanePurpose;
    use arcen_protocol::lanes::SessionRecord;
    use futures_util::{SinkExt as _, StreamExt as _};
    let expected = match purpose {
        LanePurpose::Session => return false,
        LanePurpose::Pair => {
            pair_in_service(deck, paired, source).await;
            return true;
        }
        LanePurpose::Status => arcen_protocol::paired_status::STATUS_QUERY,
        LanePurpose::BrokerPair => arcen_protocol::broker_pairing::BROKER_PAIR_BEGIN,
        // A share connection is served before this (`serve_share_admitted`,
        // with its pre-sign-in place); one that gets here is closed unanswered.
        LanePurpose::Share => return true,
    };
    let first = tokio::time::timeout(PEER_RECORD_WAIT, deck.next()).await;
    match first {
        Ok(Some(Ok(SessionRecord::Text(text)))) => {
            // The record may carry a bearer token: held in storage that is
            // wiped when dropped from the moment it is received, whatever it
            // turns out to be and however this ends (a hold that is
            // cancelled included).
            let text = PeerText::new(text);
            if arcen_protocol::lanes::session_text_type(&text).as_deref() == Some(expected) {
                if purpose == LanePurpose::Status {
                    // No attachment of this connection exists: nothing is excluded.
                    answer_status_query(deck, Some(paired), Some(registry), u64::MAX, &text).await;
                } else {
                    answer_broker_pairing(deck, paired, source, &text).await;
                }
            } else {
                // Not the message the purpose names.
                let _ = tokio::time::timeout(
                    PAIRED_SEND_TIMEOUT,
                    deck.send(SessionRecord::Close(None)),
                )
                .await;
            }
        }
        // Closed, failed or silent for the whole wait: nothing to answer.
        Ok(Some(Ok(SessionRecord::Close(_)) | Err(_)) | None) | Err(_) => {}
        // Not text: not the message the purpose names.
        Ok(Some(Ok(_))) => {
            let _ =
                tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.send(SessionRecord::Close(None)))
                    .await;
        }
    }
    true
}

/// A peer's received text, wiped when dropped.
struct PeerText(String);

impl PeerText {
    fn new(text: String) -> Self {
        Self(text)
    }
}

impl std::ops::Deref for PeerText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl Drop for PeerText {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
        #[cfg(test)]
        PEER_TEXT_WIPES.with(|wipes| wipes.set(wipes.get() + 1));
    }
}

#[cfg(test)]
thread_local! {
    /// How many received peer texts were wiped on this thread (tests only).
    static PEER_TEXT_WIPES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A pairing-only sign-in, served here without an agent (ADR 0033): the
/// service prompts as an agent would (the macOS Pier carries no disclaimer),
/// takes the sign-in through its own throttle and password check, and issues
/// the token. It claims no slot and starts, wakes and attaches nothing.
async fn pair_in_service(
    deck: &mut arcen_transport::quic::SessionLaneSocket,
    paired: &(Arc<PairedPeers>, bool),
    source: std::net::IpAddr,
) {
    use arcen_protocol::lanes::SessionRecord;
    use arcen_protocol::messages::{AUTH_REQUEST, AuthRequest};
    use futures_util::{SinkExt as _, StreamExt as _};
    #[derive(serde::Deserialize)]
    struct Purpose {
        #[serde(default)]
        purpose: arcen_protocol::paired_status::SignInPurpose,
    }
    let prompt = AuthRequest {
        msg_type: AUTH_REQUEST.to_owned(),
        auth_methods: arcen_protocol::auth::offered_sign_in_methods(),
        challenge: String::new(),
        salt: String::new(),
        auth_mode: Some("pam".to_owned()),
        disclaimer: None,
        sign_in_disclaimer: None,
        multi_monitor_v1: None,
    };
    let Ok(prompt) = serde_json::to_string(&prompt) else {
        return;
    };
    let sent =
        tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.send(SessionRecord::Text(prompt))).await;
    if !matches!(sent, Ok(Ok(()))) {
        return;
    }
    let Ok(Some(Ok(SessionRecord::Text(text)))) =
        tokio::time::timeout(PAIRING_ANSWER_WAIT, deck.next()).await
    else {
        return;
    };
    let text = zeroize::Zeroizing::new(text);
    // Only a pairing-only sign-in is served on a pairing connection.
    let is_pair = arcen_protocol::lanes::session_text_type(&text).as_deref()
        == Some(arcen_protocol::messages::AUTH_RESPONSE)
        && serde_json::from_str::<Purpose>(&text)
            .is_ok_and(|read| read.purpose == arcen_protocol::paired_status::SignInPurpose::Pair);
    if !is_pair {
        let _ =
            tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.send(SessionRecord::Close(None))).await;
        return;
    }
    let mut gate = SignInGate::new(&SERVICE_AUTH_THROTTLE, Some(source))
        .paired(Arc::clone(&paired.0), paired.1)
        .for_pairing();
    let mut verdict = gate.on_deck_text(&text);
    if verdict == DeckVerdict::Check {
        let checked = check_sign_in(&text).await;
        verdict = gate.after_check(checked);
    }
    drop(text);
    match verdict {
        DeckVerdict::Pair(proved) => answer_pairing(deck, Some(paired), proved).await,
        DeckVerdict::Refuse(refusal) => {
            let _ =
                tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.send(SessionRecord::Text(refusal)))
                    .await;
        }
        _ => {
            let _ =
                tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.send(SessionRecord::Close(None)))
                    .await;
        }
    }
}

/// Answers a peer's status question in place of its sign-in (ADR 0033): the
/// agents are read for "in use" whatever the token, held for the shared
/// floor, then a valid token gets the reply and every connection is closed
/// with no message and no reason. Nothing is logged that names the token.
async fn answer_status_query(
    deck: &mut arcen_transport::quic::SessionLaneSocket,
    paired: Option<&(Arc<PairedPeers>, bool)>,
    registry: Option<&AgentRegistry>,
    session: u64,
    text: &str,
) {
    use arcen_protocol::lanes::SessionRecord;
    use arcen_session::paired_status::StatusAnswer;
    use arcen_session::session_admission::PierUse;
    use futures_util::SinkExt as _;
    let started = std::time::Instant::now();
    let book = paired.and_then(|(peers, _)| peers.book());
    let in_use = match registry {
        Some(registry) => registry.observe_use(session).await,
        None => true,
    };
    let answer = book.map_or(StatusAnswer { reply: None }, |book| {
        book.answer(text, arcen_session::paired_status::epoch_secs(), || {
            if in_use {
                PierUse::InUse
            } else {
                PierUse::Free
            }
        })
    });
    tokio::time::sleep(StatusAnswer::remaining_hold(started.elapsed())).await;
    if let Some(reply) = answer.reply_text() {
        let _ =
            tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.send(SessionRecord::Text(reply))).await;
    }
    let _ = tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.send(SessionRecord::Close(None))).await;
}

/// Pairs with a broker that proves its key (ADR 0036): the shared decisions
/// and floor, a challenge and one more record. The connection ends the same
/// way whatever happens, with no reason.
async fn answer_broker_pairing(
    deck: &mut arcen_transport::quic::SessionLaneSocket,
    paired: &(Arc<PairedPeers>, bool),
    source: std::net::IpAddr,
    text: &str,
) {
    use arcen_protocol::lanes::SessionRecord;
    use arcen_session::paired_status::{StatusAnswer, epoch_secs};
    use futures_util::{SinkExt as _, StreamExt as _};
    let mut started = std::time::Instant::now();
    let book = paired.0.book();
    let challenge = book
        .as_ref()
        .and_then(|book| book.begin_broker_pairing(text, source, epoch_secs()));
    let mut reply = None;
    if let (Some(book), Some(challenge)) = (book.as_ref(), challenge) {
        let sent = tokio::time::timeout(
            PAIRED_SEND_TIMEOUT,
            deck.send(SessionRecord::Text(challenge.text())),
        )
        .await;
        if matches!(sent, Ok(Ok(()))) {
            // The service has not prompted: the broker's next record is its proof.
            if let Ok(Some(Ok(SessionRecord::Text(proof)))) =
                tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.next()).await
            {
                started = std::time::Instant::now();
                reply = book.finish_broker_pairing(&challenge, &proof, epoch_secs());
            }
        }
    }
    tokio::time::sleep(StatusAnswer::remaining_hold(started.elapsed())).await;
    if let Some(reply) = reply {
        let _ = tokio::time::timeout(
            PAIRED_SEND_TIMEOUT,
            deck.send(SessionRecord::Text(String::clone(&reply))),
        )
        .await;
    }
    let _ = tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.send(SessionRecord::Close(None))).await;
}

/// Answers a pairing-only sign-in whose password the service proved
/// (`proved`): a status token, and a close. Nothing was claimed, started or
/// touched. A Pier that cannot pair, or issue, says so and issues nothing.
async fn answer_pairing(
    deck: &mut arcen_transport::quic::SessionLaneSocket,
    paired: Option<&(Arc<PairedPeers>, bool)>,
    proved: bool,
) {
    use arcen_protocol::lanes::SessionRecord;
    use futures_util::SinkExt as _;
    let token = if proved {
        paired.and_then(|(peers, _)| peers.book()).and_then(|book| {
            book.issue(arcen_session::paired_status::epoch_secs())
                .inspect_err(|refusal| {
                    tracing::warn!(
                        target: arcen_telemetry::names::target::AUTH,
                        reason = refusal.token(),
                        "pairing refused"
                    );
                })
                .ok()
        })
    } else {
        None
    };
    let paired_ok = token.is_some();
    let result = arcen_protocol::messages::AuthResult {
        msg_type: arcen_protocol::messages::AUTH_RESULT.to_owned(),
        success: paired_ok,
        message: if paired_ok {
            "Paired".to_owned()
        } else {
            "This Pier cannot pair a peer".to_owned()
        },
        resume_grant: None,
        resume_window_secs: None,
        resumed: false,
        error_code: None,
        session_setup_failed: false,
        status_token: token,
    };
    if let Ok(text) = serde_json::to_string(&result) {
        let _ =
            tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.send(SessionRecord::Text(text))).await;
    }
    let _ = tokio::time::timeout(PAIRED_SEND_TIMEOUT, deck.send(SessionRecord::Close(None))).await;
    tracing::info!(
        target: arcen_telemetry::names::target::AUTH,
        paired = paired_ok,
        "pairing-only sign-in ended"
    );
}

/// The failed `auth_result` the service answers with `message`.
fn refusal_result(message: String) -> DeckVerdict {
    serde_json::to_string(&arcen_protocol::messages::AuthResult {
        msg_type: arcen_protocol::messages::AUTH_RESULT.to_owned(),
        success: false,
        message,
        resume_grant: None,
        resume_window_secs: None,
        resumed: false,
        error_code: None,
        session_setup_failed: false,
        status_token: None,
    })
    .map_or(DeckVerdict::Close, DeckVerdict::Refuse)
}

/// One directory lookup at a time; a second reads as unavailable and is
/// refused (fail closed), never forwarded.
static ACCOUNT_LOOKUP: crate::blocking::BlockingSlot = crate::blocking::BlockingSlot::new();

/// How long the directory may take to say whose a name is.
const ACCOUNT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Asks the directory whose `name` is, off the async runtime.
async fn lookup_account(name: String) -> arcen_session::credential_route::AccountLookup {
    use arcen_session::credential_route::AccountLookup;
    let lookup = crate::blocking::run_exclusive(
        "arcen-macos-account-lookup",
        &ACCOUNT_LOOKUP,
        |_| AccountLookup::Unavailable,
        move || {
            crate::auth::resolve_account(&name).map_or(AccountLookup::NotFound, |account| {
                AccountLookup::Found(account.uid)
            })
        },
    );
    match tokio::time::timeout(ACCOUNT_LOOKUP_TIMEOUT, lookup).await {
        Ok(Ok(lookup) | Err(lookup)) => lookup,
        Err(_) => AccountLookup::Unavailable,
    }
}

/// One password check at a time in the service, as in each agent before
/// (`crate::session`); a second reads as unavailable and is refused, never
/// forwarded.
static SERVICE_AUTHENTICATION: crate::blocking::BlockingSlot = crate::blocking::BlockingSlot::new();

/// Checks the password in the Deck's `auth_response` `text` here, as the
/// service account, through the same PAM conversation an agent runs
/// (`crate::auth::authenticate`: service `arcen`, `pam_authenticate` and
/// `pam_acct_mgmt`), off the async runtime and bounded by the shared
/// `CREDENTIAL_CHECK_TIMEOUT` (#712 R5-03). The credential is wiped once
/// checked.
async fn check_sign_in(text: &str) -> Result<crate::auth::Authenticated, crate::auth::AuthFailure> {
    use crate::auth::AuthFailure;
    let Ok(mut response) = arcen_protocol::messages::read_auth_response(text) else {
        return Err(AuthFailure::InvalidCredentials);
    };
    let credential = zeroize::Zeroizing::new(std::mem::take(&mut response.credential));
    // As an agent reads it (`crate::session::credentials_from`): only the
    // password method is offered, and a name no account has is refused.
    if response.method != arcen_protocol::auth::PASSWORD_SIGN_IN
        || !arcen_session::auth_throttle::account_name_admissible(&response.username)
    {
        return Err(AuthFailure::InvalidCredentials);
    }
    let username = std::mem::take(&mut response.username);
    let check = crate::blocking::run_exclusive(
        "arcen-macos-service-authentication",
        &SERVICE_AUTHENTICATION,
        |_| AuthFailure::PolicyUnavailable,
        move || service_authenticate(&username, &credential),
    );
    let Ok(checked) = tokio::time::timeout(
        arcen_session::session_admission::CREDENTIAL_CHECK_TIMEOUT,
        check,
    )
    .await
    else {
        tracing::warn!(
            target: arcen_telemetry::names::target::AUTH,
            "the service's password check did not finish in time"
        );
        return Err(AuthFailure::PolicyUnavailable);
    };
    checked.and_then(std::convert::identity)
}

#[cfg(not(test))]
fn service_authenticate(
    username: &str,
    credential: &str,
) -> Result<crate::auth::Authenticated, crate::auth::AuthFailure> {
    crate::auth::authenticate(username, credential)
}

/// No PAM in unit tests: "valid" is the right password, for an account the
/// directory resolves.
#[cfg(test)]
fn service_authenticate(
    username: &str,
    credential: &str,
) -> Result<crate::auth::Authenticated, crate::auth::AuthFailure> {
    if credential != "valid" {
        return Err(crate::auth::AuthFailure::InvalidCredentials);
    }
    Ok(crate::auth::Authenticated {
        user: username.to_owned(),
        uid: crate::auth::resolve_account(username).map(|account| account.uid),
    })
}

/// The Deck's `auth_response` `text` without its credential: what the agent
/// of an account the service proved is relayed. Every other field is kept,
/// as the agent reads them.
fn without_credential(text: &str) -> Option<String> {
    let mut response = arcen_protocol::messages::read_auth_response(text).ok()?;
    drop(zeroize::Zeroizing::new(std::mem::take(
        &mut response.credential,
    )));
    serde_json::to_string(&response).ok()
}

/// What an agent's `auth_result` taught the throttle. The agent words a
/// refused credential exactly as [`crate::auth::AuthFailure`] does (same
/// binary); any other refusal said nothing about the credential.
fn sign_in_outcome(
    result: &arcen_protocol::messages::AuthResult,
) -> arcen_session::auth_throttle::AttemptOutcome {
    use crate::auth::AuthFailure;
    use arcen_session::auth_throttle::AttemptOutcome;
    if result.success || result.session_setup_failed {
        return AttemptOutcome::Accepted;
    }
    let refused = [
        AuthFailure::InvalidCredentials,
        AuthFailure::AccountNotPermitted,
    ]
    .iter()
    .any(|failure| failure.to_string() == result.message);
    if refused {
        AttemptOutcome::Refused
    } else {
        AttemptOutcome::Undecided
    }
}

/// [`relay_lanes`], with the service's sign-in throttle in front of the
/// agent (`gate`).
///
/// # Errors
///
/// Returns the first transport error when it was not a clean close.
pub async fn relay_lanes_gated<A>(
    deck: arcen_transport::quic::SessionLaneSocket,
    agent: A,
    session: u64,
    audio_channel: Option<tokio::sync::oneshot::Receiver<UnixStream>>,
    path_signal: bool,
    refine_allowed: bool,
    gate: Option<SignInGate>,
) -> Result<MediaRelayStats, String>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match relay_lanes_handover(
        deck,
        agent,
        session,
        audio_channel,
        path_signal,
        refine_allowed,
        gate,
        None,
    )
    .await
    {
        RelayOutcome::Ended(result) => result,
        RelayOutcome::SignIn { .. } => Ok(MediaRelayStats::default()),
    }
}

/// The service's part in a relayed Deck's change of account
/// (`crate::handover`): the desktop's ledger, the agent the Deck reached,
/// and the connection the ledger knows the Deck by.
pub struct HandoverRelay {
    /// The registry, its ledger and its parked agents.
    pub registry: Arc<AgentRegistry>,
    /// The account the agent serves; `None` for the login window's.
    pub agent_uid: Option<u32>,
    /// The Deck's connection, kept across its hand-over to the login window.
    pub connection: u64,
    /// The Deck's address, for the records.
    pub peer: String,
    /// The Deck's own `auth_response`, given again to the login window's
    /// agent after a completed sign-out. It carries the password and is
    /// wiped when dropped.
    pub replay: Option<zeroize::Zeroizing<String>>,
}

impl std::fmt::Debug for HandoverRelay {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HandoverRelay")
            .field("agent_uid", &self.agent_uid)
            .field("connection", &self.connection)
            .field("peer", &self.peer)
            .field("replay", &self.replay.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

/// How a relayed Deck ended.
pub enum RelayOutcome {
    /// The relay ended.
    Ended(Result<MediaRelayStats, String>),
    /// The other account was signed out: the Deck signs in at the login
    /// window next, with the `auth_response` it already sent.
    SignIn {
        /// The Deck, still connected.
        deck: arcen_transport::quic::SessionLaneSocket,
        /// Its `auth_response`.
        auth_response: zeroize::Zeroizing<String>,
    },
}

impl std::fmt::Debug for RelayOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ended(result) => formatter.debug_tuple("Ended").field(result).finish(),
            Self::SignIn { .. } => formatter.write_str("SignIn { .. }"),
        }
    }
}

/// [`relay_lanes_gated`], with the service's part in a change of account
/// (`handover`): an agent's `switch_candidate` is answered by the service
/// (offer, confirmation, the target's own graceful logout, the exit
/// proof), and every sign-in an agent accepts is checked against the
/// desktop's ledger before the Deck is attached.
///
/// # Errors
///
/// Returns the first transport error when it was not a clean close.
#[allow(clippy::too_many_arguments)]
pub async fn relay_lanes_handover<A>(
    deck: arcen_transport::quic::SessionLaneSocket,
    agent: A,
    session: u64,
    audio_channel: Option<tokio::sync::oneshot::Receiver<UnixStream>>,
    path_signal: bool,
    refine_allowed: bool,
    gate: Option<SignInGate>,
    handover: Option<HandoverRelay>,
) -> RelayOutcome
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    relay_lanes_with(
        deck,
        agent,
        session,
        audio_channel,
        path_signal,
        refine_allowed,
        gate,
        handover,
        LaneGrant::AfterSignIn,
    )
    .await
}

/// When the relay grants a Deck its lanes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaneGrant {
    /// After the agent's successful `auth_result` (which the desktop's
    /// ledger admitted, when there is one), before its `server_hello`. A
    /// hello before that is refused (#712 R5-07). Every product path.
    AfterSignIn,
    /// At the session's `server_hello`, with no sign-in: only
    /// [`relay_lanes_without_sign_in`], for a harness that streams without a
    /// password.
    AtHello,
}

/// Relays a Deck to a session that greets it without asking for a
/// password: the lanes are granted at its `server_hello`. Never a product
/// path (every Pier session asks first, `crate::session`); it exists for
/// harnesses, such as the end-to-end tests, that stream without PAM.
///
/// # Errors
///
/// Returns the first transport error when it was not a clean close.
pub async fn relay_lanes_without_sign_in<A>(
    deck: arcen_transport::quic::SessionLaneSocket,
    agent: A,
    refine_allowed: bool,
) -> Result<MediaRelayStats, String>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match relay_lanes_with(
        deck,
        agent,
        0,
        None,
        false,
        refine_allowed,
        None,
        None,
        LaneGrant::AtHello,
    )
    .await
    {
        RelayOutcome::Ended(result) => result,
        RelayOutcome::SignIn { .. } => Ok(MediaRelayStats::default()),
    }
}

/// Whether the agent is owed a clean close: the relay ended well and the
/// Deck did not leave by being lost (#994).
fn owes_agent_close(result: &Result<(), String>, deck_lost: bool) -> bool {
    result.is_ok() && !deck_lost
}

/// The relay's teardown of the agent leg: a close frame only when
/// [`owes_agent_close`].
async fn end_agent_leg<S>(agent_tx: &mut S, result: &Result<(), String>, deck_lost: bool)
where
    S: futures_util::Sink<tokio_tungstenite::tungstenite::Message> + Unpin,
{
    use futures_util::SinkExt as _;
    if owes_agent_close(result, deck_lost) {
        let _ = agent_tx.close().await;
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn relay_lanes_with<A>(
    mut deck: arcen_transport::quic::SessionLaneSocket,
    agent: A,
    session: u64,
    audio_channel: Option<tokio::sync::oneshot::Receiver<UnixStream>>,
    path_signal: bool,
    refine_allowed: bool,
    mut gate: Option<SignInGate>,
    mut handover: Option<HandoverRelay>,
    grant: LaneGrant,
) -> RelayOutcome
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use arcen_protocol::lanes::SessionRecord;
    use arcen_transport::quic::{LaneRelayEvent, PierLaneRelay, RelayRoute};
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    let lanes = deck.lanes().clone();
    let connection = lanes.connection().clone();
    if let Some(handover) = handover.as_ref() {
        handover.registry.track_carrier(session, connection.clone());
    }
    // The agent is local and trusted to send large frames: a keyframe is
    // megabytes. Tungstenite's defaults already bound it.
    let agent_ws = WebSocketStream::from_raw_socket(agent, Role::Client, None).await;
    let (mut agent_tx, mut agent_rx) = agent_ws.split();
    let mut stats = MediaRelayStats::default();
    let mut relay: Option<PierLaneRelay> = None;

    // The agent's own audio channel, when it opens one: audio that never
    // shares a socket with video on the way here.
    let (side_tx, mut side_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    let mut side_open = true;
    let side_channel = audio_channel.map(|channel| {
        tokio::spawn(async move {
            if let Ok(channel) = channel.await {
                read_audio_channel(channel, side_tx).await;
            }
        })
    });

    let mut path_state = arcen_telemetry::PathSignalState::default();
    let mut path_quality = arcen_transport::PathQualityTracker::default();
    let path_started = tokio::time::Instant::now();
    let mut path_tick = tokio::time::interval(std::time::Duration::from_secs(1));
    path_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The agent authenticates the Deck over the control lane and takes
    // nothing but the Deck's own `auth_response` until that is done, so path
    // truth waits for the Deck's `client_hello`, which only follows a
    // successful authentication.
    let mut session_started = false;
    // Whether an agent's sign-in was accepted on this connection.
    let mut signed_in = false;
    // Whether the grant carries the refine lane, from the Deck's own
    // `auth_response` (it travels through here to the agent).
    let mut refine_grant = false;
    // The relay's running count of video frames it is done with, reported
    // to the agent once it streams (`ServiceMessage::VideoReleased`), so the
    // agent knows when video still waits here (`RateHints::video_backlog`).
    let mut video_released: Option<tokio::sync::watch::Receiver<u64>> = None;
    let mut video_released_reported = 0_u64;
    // The Deck's `auth_response`, kept only while a change of account may
    // still need it, and whether it can confirm one.
    let mut credentials = SwitchCredentials::default();
    let mut deck_account_switch = false;
    let mut resend_auth = handover
        .as_mut()
        .and_then(|handover| handover.replay.take());
    let replayed_sign_in = resend_auth.is_some();
    let mut signed_out = false;
    // The account the service proved the Deck's password for, which the
    // agent's one challenge may be answered with (`SignInGate::checking`).
    let mut pending_grant: Option<(String, u32)> = None;
    // The Deck answers once on this connection (a replayed pass already
    // has), and with the service checking the sign-in an agent's success
    // counts only after the service issued its grant for this attachment
    // (shared `ConnectionSignIn`).
    let mut connection_sign_in = arcen_session::agent_relay::ConnectionSignIn::new(
        gate.as_ref().is_some_and(SignInGate::checks_here),
        replayed_sign_in,
    );

    let mut deck_lost = false;
    let (sign_out_tx, sign_out_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let mut sign_out_watch: Option<arcen_session::share_driver::ScopedTask> = None;
    // The shares of this session's displays (ADR 0037): for a signed-in
    // account's agent, over a Deck whose address and paired peers are known.
    // The driver taps the operator's own lanes, after their final enqueue.
    let shares = match (
        gate.as_ref().and_then(SignInGate::share_context),
        handover.as_ref().and_then(|handover| handover.agent_uid),
    ) {
        (Some((peers, source)), Some(uid)) => {
            let opened = peers.shares().open_session(session, &lanes, source);
            // No share starts before the agent's first native-state report.
            opened.require_native_state();
            // The account's own sign-out, seen independently of the agent's
            // connection: the agent may keep running while it logs out.
            let probe = peers.console_probe();
            sign_out_watch = Some(arcen_session::share_driver::ScopedTask::spawn(
                crate::share::watch_sign_out(
                    Arc::downgrade(&opened.handle()),
                    probe,
                    uid,
                    sign_out_tx,
                ),
            ));
            Some(opened)
        }
        _ => None,
    };
    let mut sign_out_rx = sign_out_rx;
    let share_wake = shares.as_ref().map(|shares| shares.wake());
    let mut share_poll = tokio::time::interval(crate::share::SHARE_POLL);
    share_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The operator asked for a key frame since the last poll: a share's need
    // is met by it (`ShareSession::key_frame_due`).
    let mut operator_key_frame = false;
    let mut served_monitors: Vec<u16> = Vec::new();
    // The agent's last report of its session's screen lock (the service adds
    // a sign-out to it).
    let mut native_locked = false;
    let mut native_epoch = 0_u64;
    let mut shares_finished = false;
    let mut share_out = crate::share::ShareOut::default();
    // The account signed out: terminal for this bound login, whatever the
    // agent reports afterwards.
    let mut signed_out_native = false;
    let mut agent_gone = false;
    let result = loop {
        tokio::select! {
            biased;
            event = async {
                match relay.as_mut() {
                    Some(relay) => relay.next_event().await,
                    None => std::future::pending().await,
                }
            } => match event {
                LaneRelayEvent::ToSession(record) => {
                    operator_key_frame |= is_text_type(&record, arcen_protocol::messages::REQUEST_FULL_FRAME);
                    if let Err(error) = agent_tx.send(record_message(record)).await {
                        break Err(format!("to agent: {error}"));
                    }
                    stats.to_agent += 1;
                }
                LaneRelayEvent::ToDeckControl(record) => {
                    if let Err(error) = deck.send(record).await {
                        break Err(format!("to Deck: {error}"));
                    }
                }
                LaneRelayEvent::Ended(terminal) => break Err(format!("lanes ended: {terminal}")),
            },
            message = deck.next() => {
                let mut record = match message {
                    None => {
                        if let Some(gate) = gate.as_ref() {
                            gate.deck_left(DeckLeft::Cleanly);
                        }
                        break Ok(());
                    }
                    Some(Ok(record)) => record,
                    Some(Err(exit)) => {
                        if let Some(gate) = gate.as_ref() {
                            gate.deck_left(DeckLeft::Lane(arcen_transport::quic::control_lane_end(
                                &exit,
                            )));
                        }
                        break Err(arcen_transport::quic::control_exit_detail(
                            &exit,
                            deck.lanes().close_cause(),
                        ));
                    }
                };
                // An `auth_response` after the connection's first, or any
                // once the Deck is attached, ends the relay and reaches no
                // agent.
                if is_text_type(&record, arcen_protocol::messages::AUTH_RESPONSE)
                    && let Err(refused) = connection_sign_in.deck_answer()
                {
                    credentials.release();
                    if let SessionRecord::Text(answer) = record {
                        drop(zeroize::Zeroizing::new(answer));
                    }
                    tracing::warn!(target: "arcen::relay", %refused, "Deck sign-in refused");
                    break Err(refused.to_string());
                }
                // The Deck's `auth_response` without its credential, when the
                // service proved it here.
                let mut checked_answer: Option<String> = None;
                if let SessionRecord::Text(text) = &record {
                    // Only the type is read: the Deck's `auth_response`
                    // passes here, and no JSON tree of its password is built.
                    // A message that is not a plain object (an array, a
                    // repeated `type`) could be read by the agent as a
                    // service message this check did not see: refused too.
                    if deck_text_is_refused(text) {
                        // Not a message a Deck sends: a failed sign-in, as
                        // another message at the prompt is on every Pier.
                        if let Some(gate) = gate.as_ref() {
                            gate.deck_left(DeckLeft::ServiceOnlyMessage);
                        }
                        break Err("Deck sent a service-only or ambiguous message".to_string());
                    }
                    // A signed-in Deck names the broker it came through; the
                    // service records it and the agent never sees it.
                    if signed_in
                        && gate.as_ref().is_some_and(|gate| gate.note_via_broker(text))
                    {
                        if let (Some(shares), Some(gate)) = (shares.as_ref(), gate.as_ref()) {
                            shares.note_via_fingerprint(gate.via_fingerprint());
                        }
                        continue;
                    }
                    // The Deck's `share_start` and `share_stop` are the
                    // service's: the agent never sees them. No share starts
                    // while locked or before the first native-state report
                    // (the driver refuses it).
                    if signed_in
                        && let Some(shares) = shares.as_ref()
                        && shares.on_deck_text(text)
                    {
                        continue;
                    }
                    session_started |= is_client_hello(text);
                    if relay.is_none()
                        && handover.is_some()
                        && let Some(switch) = credentials
                            .on_deck_text(text, crate::handover::GRACEFUL_LOGOUT_ROUTE)
                    {
                        deck_account_switch = switch;
                    }
                    if relay.is_none() {
                        refine_grant |= refine_allowed && asks_for_ycbcr_refinement(text);
                        let mut verdict =
                            gate.as_mut().map_or(DeckVerdict::Forward, |gate| gate.on_deck_text(text));
                        if let DeckVerdict::Lookup(name) = verdict {
                            let lookup = lookup_account(name.clone()).await;
                            verdict = gate
                                .as_mut()
                                .map_or(DeckVerdict::Close, |gate| gate.after_lookup(&name, lookup));
                        }
                        if verdict == DeckVerdict::Check {
                            let checked = check_sign_in(text).await;
                            verdict = gate
                                .as_mut()
                                .map_or(DeckVerdict::Close, |gate| gate.after_check(checked));
                        }
                        match verdict {
                            DeckVerdict::Forward => {}
                            DeckVerdict::Grant { account, uid } => {
                                let Some(answer) = without_credential(text) else {
                                    credentials.release();
                                    break Ok(());
                                };
                                checked_answer = Some(answer);
                                pending_grant = Some((account, uid));
                            }
                            DeckVerdict::Switch { uid, user } => {
                                let Some(handover) = handover.as_ref() else {
                                    credentials.release();
                                    break Ok(());
                                };
                                // Built by the service from its own check, so
                                // the console's agent never saw the password.
                                // It claims no logout route: only the signed-out
                                // session's own agent could prove one.
                                signed_out = run_switch(
                                    &mut deck,
                                    handover,
                                    session,
                                    (uid, user, false),
                                    deck_account_switch,
                                )
                                .await;
                                break Ok(());
                            }
                            DeckVerdict::Refuse(refusal) => {
                                credentials.release();
                                let _ = deck.send(SessionRecord::Text(refusal)).await;
                                break Ok(());
                            }
                            DeckVerdict::Pair(proved) => {
                                credentials.release();
                                answer_pairing(
                                    &mut deck,
                                    gate.as_ref().and_then(|gate| gate.paired.as_ref()),
                                    proved,
                                )
                                .await;
                                break Ok(());
                            }
                            DeckVerdict::Close | DeckVerdict::Lookup(_) | DeckVerdict::Check => {
                                credentials.release();
                                break Ok(());
                            }
                        }
                    }
                }
                if let Some(answer) = checked_answer
                    && let SessionRecord::Text(original) =
                        std::mem::replace(&mut record, SessionRecord::Text(answer))
                {
                    drop(zeroize::Zeroizing::new(original));
                }
                operator_key_frame |= is_text_type(&record, arcen_protocol::messages::REQUEST_FULL_FRAME);
                let closing = matches!(record, SessionRecord::Close(_));
                if let Err(error) = agent_tx.send(record_message(record)).await {
                    break Err(format!("to agent: {error}"));
                }
                stats.to_agent += 1;
                if closing {
                    if let Some(gate) = gate.as_ref() {
                        gate.deck_left(DeckLeft::Cleanly);
                    }
                    break Ok(());
                }
            }
            message = agent_rx.next() => {
                let message = match message {
                    None => {
                        agent_gone = true;
                        break Ok(());
                    }
                    Some(Ok(message)) => message,
                    Some(Err(error)) => {
                        agent_gone = true;
                        break Err(format!("from agent: {error}"));
                    }
                };
                let Some(mut record) = message_record(message) else {
                    continue;
                };
                if path_signal
                    && let SessionRecord::Text(text) = &record
                    && let Some(filled) = arcen_observability::health_stats_with_path(text, || {
                        path_quality.sample(path_started.elapsed(), &connection)
                    })
                {
                    record = SessionRecord::Text(filled);
                }
                // A lane attachment is the transport's grant, which the Deck
                // acts on as its authorization: only this relay issues one,
                // never the agent, before or after the attachment.
                if let SessionRecord::Text(text) = &record
                    && arcen_protocol::lanes::may_read_as_transport_grant(text)
                {
                    tracing::warn!(
                        target: "arcen::relay",
                        "the agent sent a transport grant; refused"
                    );
                    break Err("the agent sent a grant only the transport issues".to_string());
                }
                // The agent's native-state report (its session's lock) is the
                // service's, for its shares: never the Deck's.
                if let SessionRecord::Text(text) = &record
                    && arcen_protocol::lanes::session_text_type(text).as_deref()
                        == Some(arcen_session::native_state::NATIVE_STATE)
                {
                    if !signed_out_native
                        && let Some(report) = arcen_session::native_state::NativeStateReport::read(text)
                    {
                        native_locked = report.locked;
                        native_epoch = native_epoch.max(report.lock_epoch);
                        if let Some(shares) = shares.as_ref() {
                            shares.apply_native_state(&report);
                        }
                    }
                    continue;
                }
                // The agent's committed health is the service's to keep, for
                // the minute's `HEALTH_SNAPSHOT`: never the Deck's. A relay
                // with no registry (a hand run in one process) has no service
                // snapshot to feed and drops it the same way.
                if let SessionRecord::Text(text) = &record
                    && let Some(committed) = committed_health(text)
                {
                    if let Some(handover) = handover.as_ref() {
                        handover.registry.service_health().record(committed);
                    }
                    continue;
                }
                // The agent's challenge for the sign-in the service proved
                // goes to the service alone, and is answered once.
                if relay.is_none()
                    && let SessionRecord::Text(text) = &record
                    && let Some(nonce) = grant_challenge(text)
                {
                    let (Some(nonce), Some((account, uid))) = (nonce, pending_grant.take()) else {
                        break Err(
                            "the agent asked for a sign-in grant the service did not owe it"
                                .to_string(),
                        );
                    };
                    let answer = match serde_json::to_string(&ServiceMessage::AuthGranted {
                        grant: arcen_session::credential_route::AuthGrant::issue(
                            account, uid, session, nonce,
                        ),
                    }) {
                        Ok(answer) => answer,
                        Err(error) => break Err(format!("sign-in grant encode: {error}")),
                    };
                    if let Err(error) = agent_tx
                        .send(tokio_tungstenite::tungstenite::Message::Text(answer))
                        .await
                    {
                        break Err(format!("to agent: {error}"));
                    }
                    connection_sign_in.grant_issued();
                    continue;
                }
                // Decoded once by its type, as the Deck reads it: the grant,
                // the admission, the throttle and the forwarding below all
                // act on it.
                let (claim, auth_result) = if relay.is_none() {
                    agent_sign_in(&record)
                } else {
                    (AgentSignInClaim::Other, None)
                };
                if let Err(refused) = connection_sign_in.agent_claim(claim) {
                    tracing::warn!(target: "arcen::relay", %refused, "agent claim refused");
                    break Err(refused.to_string());
                }
                signed_in |= claim == AgentSignInClaim::Accepted;
                stats.to_deck += 1;
                if relay.is_none()
                    && let (Some(handover), SessionRecord::Text(text)) = (handover.as_ref(), &record)
                {
                    // The login window's agent asks for the credentials the
                    // Deck already gave: it gets them, and the Deck, which
                    // waits for `auth_result`, sees no second prompt.
                    if is_text_type(&record, arcen_protocol::messages::AUTH_REQUEST)
                        && let Some(stored) = resend_auth.take()
                    {
                        // Only the login window's agent, which runs as the
                        // system, is given them again: a person's agent
                        // never sees another account's credentials (#712
                        // R5-03). The desk changed hands; the Deck starts
                        // again.
                        if handover.agent_uid.is_some() {
                            drop(stored);
                            let _ = handover
                                .registry
                                .handover()
                                .login_finished(handover.connection, false);
                            let refused = handover_refusal_result(
                                arcen_session::session_handover::HandoverRefusal::SigningOut,
                                deck_account_switch,
                                None,
                            );
                            let _ = deck.send(SessionRecord::Text(refused)).await;
                            break Ok(());
                        }
                        let resend = tokio_tungstenite::tungstenite::Message::Text(
                            stored.as_str().to_owned(),
                        );
                        drop(stored);
                        if let Err(error) = agent_tx.send(resend).await {
                            break Err(format!("to agent: {error}"));
                        }
                        continue;
                    }
                    // The agent asks whether the Deck holding its slot is
                    // still there; the answer goes to the agent alone.
                    if let Some(carrier) = incumbent_check(text) {
                        let proof = handover.registry.prove_incumbent(session, carrier).await;
                        let answer = match serde_json::to_string(
                            &ServiceMessage::IncumbentProof { carrier, proof },
                        ) {
                            Ok(answer) => answer,
                            Err(error) => break Err(format!("incumbent proof encode: {error}")),
                        };
                        if let Err(error) = agent_tx
                            .send(tokio_tungstenite::tungstenite::Message::Text(answer))
                            .await
                        {
                            break Err(format!("to agent: {error}"));
                        }
                        continue;
                    }
                    if let Some(candidate) = switch_candidate(text) {
                        if let Some(gate) = gate.as_mut() {
                            gate.on_switch_candidate();
                        }
                        signed_out =
                            run_switch(&mut deck, handover, session, candidate, deck_account_switch)
                                .await;
                        break Ok(());
                    }
                    // The sign-in ended another way: the credentials are not
                    // needed again.
                    if is_text_type(&record, arcen_protocol::messages::AUTH_RESULT) {
                        credentials.release();
                    }
                    if claim == AgentSignInClaim::Accepted {
                        let admitted = handover
                            .registry
                            .handover()
                            .admit(handover.connection, handover.agent_uid);
                        if replayed_sign_in {
                            let _ = handover
                                .registry
                                .handover()
                                .login_finished(handover.connection, admitted.is_ok());
                        }
                        if let Err(refusal) = admitted {
                            handover.registry.handover_event(
                                refusal.reason(),
                                None,
                                None,
                                &handover.peer,
                            );
                            let refused =
                                handover_refusal_result(refusal, deck_account_switch, None);
                            let _ = deck.send(SessionRecord::Text(refused)).await;
                            break Ok(());
                        }
                    } else if replayed_sign_in && is_text_type(&record, arcen_protocol::messages::AUTH_RESULT) {
                        let _ = handover
                            .registry
                            .handover()
                            .login_finished(handover.connection, false);
                    }
                }
                if claim == AgentSignInClaim::Accepted
                    && let (Some(gate), Some(result)) = (gate.as_ref(), auth_result.as_ref())
                    && let Some(with_token) = gate.with_status_token(result)
                {
                    record = SessionRecord::Text(with_token);
                }
                if let (Some(gate), Some(result)) = (gate.as_mut(), auth_result.as_ref()) {
                    gate.on_agent_result(result);
                }
                let control = match relay.as_mut() {
                    Some(relay) => match relay.route_to_deck(record) {
                        RelayRoute::Control(record) => record,
                        RelayRoute::Queued(_) | RelayRoute::Dropped(_) => continue,
                    },
                    None if is_pre_attachment_control(&record) => record,
                    None => {
                        tracing::debug!(
                            target: "arcen::relay",
                            "agent sent lane traffic before the attachment; dropped"
                        );
                        continue;
                    }
                };
                if let (Some(shares), SessionRecord::Text(text)) = (shares.as_ref(), &control)
                    && is_text_type(&control, SERVER_HELLO)
                {
                    if let Some(served) = arcen_protocol::share::served_monitors_of_hello_text(text) {
                        shares.set_served_monitors(&served);
                        served_monitors = served;
                    }
                }
                // The lanes are granted only after a successful
                // `auth_result`, which the ledger admitted above, and before
                // the `server_hello` that follows it. A hello before any
                // admitted sign-in is an agent that skipped it: refused, and
                // nothing is granted or marked attached (#712 R5-07). Only a
                // harness relay without sign-in grants at the hello.
                if relay.is_none() && is_text_type(&control, SERVER_HELLO) {
                    if grant == LaneGrant::AfterSignIn {
                        tracing::warn!(
                            target: "arcen::relay",
                            "the agent sent server_hello before a sign-in was admitted; refused"
                        );
                        break Err(
                            "agent sent server_hello before a sign-in was admitted".to_string()
                        );
                    }
                    match grant_lanes(&mut deck, refine_grant).await {
                        Ok(()) => {
                            let started = PierLaneRelay::start_with(&lanes, refine_grant);
                            video_released = Some(started.video_released());
                            relay = Some(started);
                            connection_sign_in.attach();
                            credentials.release();
                        }
                        Err(error) => break Err(error),
                    }
                }
                let grant_after = relay.is_none() && claim == AgentSignInClaim::Accepted;
                // The agent's own Close ends the session: the shares end and the
                // Deck is told while its control lane is open, before the Close.
                if matches!(control, SessionRecord::Close(_)) {
                    agent_gone = true;
                    if let Some(shares) = shares.as_ref() {
                        crate::share::finish_shares(
                            shares,
                            &mut share_out,
                            &mut deck,
                            &connection,
                            arcen_protocol::share::ShareEndReason::SessionEnded,
                        )
                        .await;
                        shares_finished = true;
                    }
                }
                let closing = matches!(control, SessionRecord::Close(_));
                let prompt = relay.is_none()
                    && is_text_type(&control, arcen_protocol::messages::AUTH_REQUEST);
                if let Err(error) = deck.send(control).await {
                    // The sign-in prompt could not reach the Deck: it left
                    // before it was asked, as the Linux Pier records it.
                    if relay.is_none() && let Some(gate) = gate.as_ref() {
                        gate.deck_left(if prompt {
                            DeckLeft::BeforePrompt
                        } else {
                            DeckLeft::Lane(arcen_transport::quic::ControlLaneEnd::ConnectionLost)
                        });
                    }
                    break Err(format!("to Deck: {error}"));
                }
                if closing {
                    // The agent ended the session in order.
                    agent_gone = true;
                    break Ok(());
                }
                if grant_after {
                    match grant_lanes(&mut deck, refine_grant).await {
                        Ok(()) => {
                            let started = PierLaneRelay::start_with(&lanes, refine_grant);
                            video_released = Some(started.video_released());
                            relay = Some(started);
                            connection_sign_in.attach();
                            credentials.release();
                            attached_to_desktop(handover.as_ref(), session);
                        }
                        Err(error) => break Err(error),
                    }
                }
            }
            // A closed channel (none opened, or it ended) is ready at once
            // forever: polled first it would spin this loop and starve the
            // arms below it.
            frame = side_rx.recv(), if side_open => {
                let Some(frame) = frame else {
                    side_open = false;
                    continue;
                };
                stats.side_channel_audio += 1;
                if let Some(relay) = relay.as_mut() {
                    let _ = relay.route_to_deck(SessionRecord::Binary(frame));
                }
            }
            // What the shares have to say reaches the Deck once its lanes are
            // granted, best effort: share text is never the operator's failure.
            () = async {
                match share_wake.as_ref() {
                    Some(wake) => wake.notified().await,
                    None => std::future::pending().await,
                }
            }, if relay.is_some() => {
                if let Some(shares) = shares.as_ref() {
                    shares.deliver(|text| share_out.send(&mut deck, text));
                }
            }
            // The account's session is signing out (agent still running).
            Some(()) = async {
                match sign_out_watch.as_ref() {
                    Some(_) => sign_out_rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                signed_out_native = true;
                if let Some(shares) = shares.as_ref() {
                    shares.apply_native_state(&arcen_session::native_state::NativeStateReport::new(
                        native_locked,
                        true,
                        false,
                        native_epoch,
                    ));
                    // Terminal for this login: a later agent report cannot
                    // undo it, and nothing starts again on this owner (the
                    // offer is withdrawn; the Deck binds a new one).
                    shares.close();
                }
            }
            // Polled for the whole session: a guard is read once per wake-up,
            // and an idle desktop wakes nothing.
            _ = share_poll.tick(), if shares.is_some() => {
                let Some(shares) = shares.as_ref() else {
                    continue;
                };
                // The in-flight share write is driven every poll, then stats
                // once a second (the driver paces them) and anything a full
                // control sender refused is offered again.
                if relay.is_some() {
                    share_out.drive(&mut deck);
                    shares.deliver(|text| share_out.send(&mut deck, text));
                }
                let operator_asked = std::mem::take(&mut operator_key_frame);
                // Per display, re-evaluated each poll: a display's need is
                // whatever its own shares say now, so a display that stopped
                // or detached asks nothing, whatever another one needs, and a
                // busy agent is retried with a fresh look, not a stale ticket.
                if operator_asked {
                    // The operator's own request is already on its way and
                    // meets every share's need: their pacing commits with it.
                    for monitor in &served_monitors {
                        shares.commit_key_frame(shares.key_frame_ticket(*monitor, true));
                    }
                } else {
                    let due: Vec<_> = served_monitors
                        .iter()
                        .map(|monitor| shares.key_frame_ticket(*monitor, false))
                        .filter(arcen_session::share_driver::ShareKeyFrameTicket::is_due)
                        .collect();
                    // Written only when the agent's socket takes it now: a slow
                    // agent costs the shares a retry, never the operator a
                    // wait, and a failed write is theirs, not the relay's. The
                    // pacing of the displays asked commits here, at the write.
                    if !due.is_empty()
                        && let Ok(text) = serde_json::to_string(
                            &arcen_protocol::messages::RequestFullFrameMsg::default(),
                        )
                        && crate::share::try_send_nowait(
                            &mut agent_tx,
                            tokio_tungstenite::tungstenite::Message::Text(text),
                        )
                    {
                        for ticket in due {
                            shares.commit_key_frame(ticket);
                        }
                    }
                }
            }
            _ = path_tick.tick(), if path_signal => {
                if connection.close_reason().is_some() {
                    // The Deck's connection ended before its lane said so.
                    if let Some(gate) = gate.as_ref() {
                        gate.deck_left(DeckLeft::Lane(
                            arcen_transport::quic::ControlLaneEnd::ConnectionLost,
                        ));
                    }
                    deck_lost = true;
                    break Ok(());
                }
                if !session_started {
                    continue;
                }
                let signal = arcen_transport::observe_quinn_path_signal(
                    &mut path_state,
                    path_started.elapsed(),
                    &connection,
                );
                let message = ServiceMessage::PathSignal { session, signal };
                let text = match serde_json::to_string(&message) {
                    Ok(text) => text,
                    Err(error) => break Err(format!("path signal encode: {error}")),
                };
                if let Err(error) = agent_tx
                    .send(tokio_tungstenite::tungstenite::Message::Text(text))
                    .await
                {
                    break Err(format!("to agent path signal: {error}"));
                }
            }
            changed = async {
                match video_released.as_mut() {
                    Some(released) => released.changed().await,
                    None => std::future::pending().await,
                }
            }, if session_started => {
                let (Ok(()), Some(released)) = (changed, video_released.as_mut()) else {
                    video_released = None;
                    continue;
                };
                let total = *released.borrow_and_update();
                if total <= video_released_reported {
                    continue;
                }
                video_released_reported = total;
                let message = ServiceMessage::VideoReleased { session, released: total };
                let text = match serde_json::to_string(&message) {
                    Ok(text) => text,
                    Err(error) => break Err(format!("video released encode: {error}")),
                };
                if let Err(error) = agent_tx
                    .send(tokio_tungstenite::tungstenite::Message::Text(text))
                    .await
                {
                    break Err(format!("to agent video released: {error}"));
                }
            }
        }
    };
    if let Some(side_channel) = side_channel {
        side_channel.abort();
    }
    // Every share of the session ends with it, for the reason that ended it,
    // and the Deck is told while its control lane still takes it; a Deck that
    // is already gone is not waited for.
    if let Some(watch) = sign_out_watch.take() {
        drop(watch);
    }
    if let Some(shares) = shares.as_ref() {
        let reason = if signed_out {
            arcen_protocol::share::ShareEndReason::SignedOut
        } else if agent_gone {
            arcen_protocol::share::ShareEndReason::SessionEnded
        } else {
            arcen_protocol::share::ShareEndReason::Disconnected
        };
        if shares_finished {
            shares.close();
        } else if agent_gone || signed_out {
            crate::share::finish_shares(shares, &mut share_out, &mut deck, &connection, reason)
                .await;
        } else {
            shares.end(reason);
            shares.close();
        }
    }
    if let Some(relay) = relay.as_ref() {
        stats.lanes = relay.stats();
    }
    // Only a Deck that left in order earns the agent a close frame; a lost
    // Deck ends the local socket without one, so the agent reads a lost
    // transport and not a departure. The path tick can see a lost Deck and
    // end the loop successfully, so success alone does not say it left.
    end_agent_leg(&mut agent_tx, &result, deck_lost).await;
    drop((agent_tx, agent_rx));
    if let Some(handover) = handover.as_ref() {
        let ledger_desk = handover.registry.handover();
        ledger_desk.detached(session);
        if !signed_out && let Some(reason) = ledger_desk.requester_left(handover.connection) {
            handover
                .registry
                .handover_event(reason, None, None, &handover.peer);
        }
    }
    match (signed_out, credentials.take()) {
        (true, Some(auth_response)) => RelayOutcome::SignIn {
            deck,
            auth_response,
        },
        _ => RelayOutcome::Ended(result.map(|()| stats)),
    }
}

/// A Deck's lanes were granted: one more attachment to this desktop.
fn attached_to_desktop(handover: Option<&HandoverRelay>, session: u64) {
    let Some(handover) = handover else {
        return;
    };
    if handover.agent_uid.is_none() {
        handover.registry.login_window_attached(session);
    }
    if let Some(returned) = handover.registry.handover().attached(session)
        && returned != arcen_session::session_handover::consent::ClientReturn::NoOffer
    {
        tracing::info!(
            target: arcen_telemetry::names::target::SESSION,
            ?returned,
            "a Deck attached while a change of account was open"
        );
    }
}

/// The Deck's `auth_response`, which carries its password, held only while
/// a change of account may still need it: when this Pier offers one
/// (`route`) and the Deck can confirm it (`account_switch_v1`), and only
/// until the sign-in ends another way.
#[derive(Default)]
struct SwitchCredentials {
    held: Option<zeroize::Zeroizing<String>>,
}

impl SwitchCredentials {
    /// Reads a Deck message before the attachment. For its `auth_response`,
    /// keeps it when a change of account could follow and returns whether
    /// the Deck can confirm one.
    fn on_deck_text(&mut self, text: &str, route: bool) -> Option<bool> {
        let switch = account_switch_request(text)?;
        self.held = (route && switch).then(|| zeroize::Zeroizing::new(text.to_owned()));
        Some(switch)
    }

    /// The sign-in ended without a change of account: an `auth_result`, a
    /// refusal or granted lanes.
    fn release(&mut self) {
        self.held = None;
    }

    /// Hands the credentials to the sign-in at the login window.
    fn take(&mut self) -> Option<zeroize::Zeroizing<String>> {
        self.held.take()
    }
}

/// Whether `text` is the Deck's `auth_response`, and then whether it can
/// confirm a change of account. Only those two fields are read.
fn account_switch_request(text: &str) -> Option<bool> {
    #[derive(serde::Deserialize)]
    struct Request {
        #[serde(rename = "type")]
        msg_type: String,
        #[serde(default)]
        account_switch_v1: bool,
    }
    serde_json::from_str::<Request>(text)
        .ok()
        .filter(|request| request.msg_type == arcen_protocol::messages::AUTH_RESPONSE)
        .map(|request| request.account_switch_v1)
}

/// The nonce of an agent's [`AgentMessage::GrantChallenge`], when `text` is
/// one (`Some(None)`: one whose nonce is malformed).
#[allow(
    clippy::option_option,
    reason = "not a challenge, and a challenge with a malformed nonce, are answered differently"
)]
fn grant_challenge(text: &str) -> Option<Option<arcen_session::agent_relay::IdentityNonce>> {
    match arcen_protocol::lanes::plain_session_message::<AgentMessage>(text, |kind| {
        kind == "grant_challenge"
    }) {
        Some(AgentMessage::GrantChallenge { nonce }) => {
            Some(arcen_session::agent_relay::IdentityNonce::parse_hex(&nonce))
        }
        _ => None,
    }
}

/// The state an agent's [`AgentMessage::CommittedHealth`] reports, when
/// `text` is one (`Some(None)`: a session that has not settled yet, which
/// is also how a malformed report of this type reads: it is the service's
/// to consume, never the Deck's).
#[allow(
    clippy::option_option,
    reason = "not a health report, and one that has not settled, are handled differently"
)]
fn committed_health(text: &str) -> Option<Option<arcen_telemetry::HealthState>> {
    use arcen_protocol::lanes::{SessionText, classify_session_text};
    let SessionText::Typed(kind) = classify_session_text(text) else {
        return None;
    };
    (kind == AgentMessage::COMMITTED_HEALTH).then(|| {
        match serde_json::from_str::<AgentMessage>(text) {
            Ok(AgentMessage::CommittedHealth { committed }) => committed,
            _ => None,
        }
    })
}

/// The agent's [`AgentMessage::SwitchCandidate`], when `text` is one.
/// The relayed session an agent's [`AgentMessage::IncumbentCheck`] asks
/// about, when `text` is one.
fn incumbent_check(text: &str) -> Option<u64> {
    match arcen_protocol::lanes::plain_session_message::<AgentMessage>(text, |kind| {
        kind == "incumbent_check"
    }) {
        Some(AgentMessage::IncumbentCheck { carrier }) => Some(carrier),
        _ => None,
    }
}

fn switch_candidate(text: &str) -> Option<(u32, String, bool)> {
    match arcen_protocol::lanes::plain_session_message::<AgentMessage>(text, |kind| {
        kind == AgentMessage::SWITCH_CANDIDATE
    })? {
        AgentMessage::SwitchCandidate {
            uid,
            user,
            logout_route,
        } => Some((uid, user, logout_route)),
        AgentMessage::Attached
        | AgentMessage::SignOutRequested { .. }
        | AgentMessage::SignInHeld { .. }
        | AgentMessage::UseAnswer { .. }
        | AgentMessage::IncumbentCheck { .. }
        | AgentMessage::GrantChallenge { .. }
        | AgentMessage::CommittedHealth { .. } => None,
    }
}

/// The `auth_result` that refuses a sign-in for `refusal`, worded by the
/// shared code (`console_refusal`): a Deck without `account_switch_v1`
/// never sees a code that came with it. Another account's session is
/// named, as this Pier always did.
fn handover_refusal_result(
    refusal: arcen_session::session_handover::HandoverRefusal,
    deck_account_switch: bool,
    owner: Option<&str>,
) -> String {
    use arcen_session::console_session::{ConsoleOrigin, ConsoleRefusal};
    // LoginWindow is the macOS display manager: every session is its.
    let code = refusal.console_refusal(ConsoleOrigin::DisplayManager, deck_account_switch);
    let message = if code == ConsoleRefusal::OtherUser {
        crate::console::other_user_refusal(owner)
    } else {
        code.deck_reason().to_owned()
    };
    serde_json::to_string(&arcen_protocol::messages::AuthResult {
        msg_type: arcen_protocol::messages::AUTH_RESULT.to_owned(),
        success: false,
        message,
        resume_grant: None,
        resume_window_secs: None,
        resumed: false,
        error_code: None,
        session_setup_failed: false,
        status_token: None,
    })
    .unwrap_or_default()
}

/// Sends `message` to the Deck as one control text.
async fn send_deck_json<T: serde::Serialize>(
    deck: &mut arcen_transport::quic::SessionLaneSocket,
    message: &T,
) -> bool {
    use futures_util::SinkExt as _;
    match serde_json::to_string(message) {
        Ok(text) => deck
            .send(arcen_protocol::lanes::SessionRecord::Text(text))
            .await
            .is_ok(),
        Err(_) => false,
    }
}

/// The one native read of the desktop's facts at a time; a second waits
/// for nothing and reads as unknown, which refuses (fail closed).
static HANDOVER_FACTS: crate::blocking::BlockingSlot = crate::blocking::BlockingSlot::new();

/// How long a read of the facts may take before it counts as unknown.
const FACTS_TIMEOUT: Duration = Duration::from_secs(10);

/// Reads the desktop's facts off the async runtime.
async fn read_occupant(
    desk: &Arc<crate::handover::HandoverDesk>,
    session: u64,
) -> (
    arcen_session::session_handover::ConsoleOccupant,
    Option<crate::handover::ConsoleRecord>,
) {
    let desk = Arc::clone(desk);
    let unknown = || {
        (
            arcen_session::session_handover::ConsoleOccupant::Unknown,
            None,
        )
    };
    tokio::time::timeout(
        FACTS_TIMEOUT,
        crate::blocking::run_exclusive(
            "arcen-handover-facts",
            &HANDOVER_FACTS,
            |_| (),
            move || desk.read_occupant(session),
        ),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_else(unknown)
}

/// Reads whether `target` still exists, off the async runtime.
async fn read_presence(
    target: &arcen_session::session_handover::NativeSessionIdentity,
) -> arcen_session::session_handover::logout::SessionPresence {
    let target = target.clone();
    tokio::time::timeout(
        FACTS_TIMEOUT,
        crate::blocking::run_exclusive(
            "arcen-handover-facts",
            &HANDOVER_FACTS,
            |_| (),
            move || {
                let records = crate::handover::console_records();
                crate::handover::presence_in(
                    records.as_deref(),
                    crate::handover::boot_id().as_ref(),
                    &target,
                )
            },
        ),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or(arcen_session::session_handover::logout::SessionPresence::Unknown)
}

/// The service's half of a change of account (ADR 0025 §13), after the
/// agent proved the Deck's account and found it is not its own: decide,
/// offer, read the answer, have the target's own agent ask for its
/// graceful logout, and prove the exact session ended. Returns whether it
/// did, and the Deck signs in at the login window next; otherwise the Deck
/// has been told why not.
#[allow(clippy::too_many_lines)]
async fn run_switch(
    deck: &mut arcen_transport::quic::SessionLaneSocket,
    handover: &HandoverRelay,
    session: u64,
    (uid, user, logout_route): (u32, String, bool),
    deck_account_switch: bool,
) -> bool {
    use arcen_protocol::lanes::SessionRecord;
    use arcen_protocol::messages::{
        ACCOUNT_SWITCH_REPLY, AccountSwitchChoiceMsg, AccountSwitchOfferMsg,
        AccountSwitchOutcomeMsg, AccountSwitchReplyMsg, AccountSwitchResultMsg,
    };
    use arcen_session::session_handover::consent::{
        ConnectionId, DEFAULT_OFFER_LIFETIME_SECS, ReplyRejection, SwitchNonce,
    };
    use arcen_session::session_handover::logout::{
        LOGOUT_COMPLETION_TIMEOUT, LogoutBlock, LogoutOutcome, LogoutVerdict, SessionExitProof,
        SessionPresence,
    };
    use arcen_session::session_handover::{
        AuthenticatedPrincipal, HandoverDecision, HandoverReason, HandoverRefusal, SwitchRoute,
    };
    use futures_util::{SinkExt as _, StreamExt as _};

    let registry = &handover.registry;
    let switch_desk = registry.handover();
    let connection = ConnectionId::new(handover.connection);
    let peer = handover.peer.as_str();
    let refuse = |refusal: HandoverRefusal, owner: Option<&str>| {
        registry.handover_event(refusal.reason(), None, None, peer);
        handover_refusal_result(refusal, deck_account_switch, owner)
    };
    // Only a user's agent proves another account, and never its own.
    let Some(agent_uid) = handover.agent_uid.filter(|agent| *agent != uid) else {
        return false;
    };
    let Some(requester) = crate::handover::principal(uid)
        .filter(|_| crate::handover::account_name(uid).as_deref() == Some(user.as_str()))
        .map(AuthenticatedPrincipal::after_authentication)
    else {
        let text = refuse(HandoverRefusal::OccupantUnknown, None);
        let _ = deck.send(SessionRecord::Text(text)).await;
        return false;
    };
    let (occupant, record) = read_occupant(switch_desk, session).await;
    let owner = record.as_ref().map(|record| record.name.clone());
    // The agent that proved the Deck must be the desktop's own.
    if record
        .as_ref()
        .is_some_and(|record| record.uid != agent_uid)
    {
        let text = refuse(HandoverRefusal::OccupantUnknown, None);
        let _ = deck.send(SessionRecord::Text(text)).await;
        return false;
    }
    let route = SwitchRoute::from_capabilities(
        deck_account_switch,
        logout_route
            && crate::handover::GRACEFUL_LOGOUT_ROUTE
            && registry.has_parked_user_agent(agent_uid),
    );
    let now = switch_desk.now();
    let Some(decided) = switch_desk
        .with_ledger(|ledger| ledger.decide(connection, &requester, &occupant, route, now))
    else {
        return false;
    };
    if let Some(lapsed) = decided.lapsed {
        registry.handover_event(lapsed.reason(), None, None, peer);
    }
    let candidate = match decided.decision {
        HandoverDecision::OfferSwitch(candidate) => candidate,
        HandoverDecision::Refuse(refusal) => {
            let client = match refusal {
                HandoverRefusal::Busy(client) => Some(client),
                _ => None,
            };
            registry.handover_event(refusal.reason(), None, client, peer);
            let text = handover_refusal_result(refusal, deck_account_switch, owner.as_deref());
            let _ = deck.send(SessionRecord::Text(text)).await;
            return false;
        }
        // The console changed under the agent (the login window, or the
        // account itself): this Deck starts again.
        HandoverDecision::SignInFresh
        | HandoverDecision::JoinOwnSession { .. }
        | HandoverDecision::JoinOwnSessionAfterIncumbent(_) => {
            let text = refuse(HandoverRefusal::SigningOut, None);
            let _ = deck.send(SessionRecord::Text(text)).await;
            return false;
        }
    };
    let target_uid = agent_uid;

    let mut entropy = [0_u8; arcen_session::session_handover::consent::SWITCH_NONCE_BYTES];
    let Some(nonce) = getrandom::getrandom(&mut entropy)
        .ok()
        .and_then(|()| SwitchNonce::from_random(entropy))
    else {
        return false;
    };
    let opened = switch_desk.with_ledger(|ledger| {
        ledger.open(
            candidate,
            connection,
            nonce,
            switch_desk.now(),
            DEFAULT_OFFER_LIFETIME_SECS,
        )
    });
    let ticket = match opened {
        Some(Ok(opened)) => {
            if let Some(lapsed) = opened.lapsed {
                registry.handover_event(lapsed.reason(), None, None, peer);
            }
            opened.ticket
        }
        Some(Err(refusal)) => {
            registry.handover_event(refusal.reason(), None, None, peer);
            if let Some(refusal) = refusal.handover_refusal() {
                let text = handover_refusal_result(refusal, deck_account_switch, None);
                let _ = deck.send(SessionRecord::Text(text)).await;
            }
            return false;
        }
        None => return false,
    };
    let offer_id = ticket.nonce.to_hex();
    let Ok(offer) = AccountSwitchOfferMsg::new(offer_id.clone(), ticket.expires_in_secs) else {
        let _ = switch_desk.with_ledger(|ledger| ledger.requester_left(connection));
        return false;
    };
    if !send_deck_json(deck, &offer).await {
        let _ = switch_desk.with_ledger(|ledger| ledger.requester_left(connection));
        return false;
    }
    registry.handover_event(HandoverReason::SwitchOffered, None, None, peer);
    let result =
        |outcome: AccountSwitchOutcomeMsg| AccountSwitchResultMsg::new(offer_id.clone(), outcome);

    // The answer, before the offer expires.
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(u64::from(ticket.expires_in_secs));
    let (nonce, choice) = loop {
        let next = tokio::time::timeout_at(deadline, deck.next()).await;
        let record = match next {
            Err(_) => {
                let lapsed = switch_desk
                    .with_ledger(|ledger| ledger.expire(switch_desk.now()))
                    .flatten();
                registry.handover_event(
                    lapsed.map_or(
                        HandoverReason::SwitchExpired,
                        arcen_session::session_handover::consent::Lapse::reason,
                    ),
                    None,
                    None,
                    peer,
                );
                let _ = send_deck_json(deck, &result(AccountSwitchOutcomeMsg::Expired)).await;
                return false;
            }
            Ok(None | Some(Err(_))) => {
                if let Some(reason) = switch_desk
                    .with_ledger(|ledger| ledger.requester_left(connection))
                    .flatten()
                {
                    registry.handover_event(reason, None, None, peer);
                }
                return false;
            }
            Ok(Some(Ok(record))) => record,
        };
        let SessionRecord::Text(text) = record else {
            continue;
        };
        let Ok(reply) = serde_json::from_str::<AccountSwitchReplyMsg>(&text) else {
            continue;
        };
        if reply.msg_type != ACCOUNT_SWITCH_REPLY {
            continue;
        }
        let Some(nonce) = reply
            .validate()
            .ok()
            .and_then(|()| SwitchNonce::parse_hex(&reply.offer_id))
        else {
            registry.handover_event(HandoverReason::SwitchRejected, None, None, peer);
            let _ = send_deck_json(deck, &result(AccountSwitchOutcomeMsg::Rejected)).await;
            let _ = switch_desk.with_ledger(|ledger| ledger.requester_left(connection));
            return false;
        };
        break (nonce, reply.choice);
    };

    let rejected = |rejection: ReplyRejection| match rejection {
        ReplyRejection::Expired => AccountSwitchOutcomeMsg::Expired,
        ReplyRejection::Stale(_) => AccountSwitchOutcomeMsg::Stale,
        ReplyRejection::NoOffer
        | ReplyRejection::Replayed
        | ReplyRejection::WrongConnection
        | ReplyRejection::Mismatched => AccountSwitchOutcomeMsg::Rejected,
    };
    if choice == AccountSwitchChoiceMsg::Cancel {
        let cancelled =
            switch_desk.with_ledger(|ledger| ledger.cancel(connection, &nonce, switch_desk.now()));
        let outcome = match cancelled {
            Some(Ok(())) => {
                registry.handover_event(HandoverReason::SwitchCancelled, None, None, peer);
                AccountSwitchOutcomeMsg::Cancelled
            }
            Some(Err(rejection)) => {
                registry.handover_event(rejection.reason(), None, None, peer);
                rejected(rejection)
            }
            None => AccountSwitchOutcomeMsg::Rejected,
        };
        let _ = send_deck_json(deck, &result(outcome)).await;
        return false;
    }

    // Confirmed: the facts again, immediately before anything changes.
    let (fresh, _) = read_occupant(switch_desk, session).await;
    let confirmed = switch_desk
        .with_ledger(|ledger| ledger.confirm(connection, &nonce, switch_desk.now(), &fresh));
    let authority = match confirmed {
        Some(Ok(authority)) => authority,
        Some(Err(rejection)) => {
            registry.handover_event(rejection.reason(), None, None, peer);
            let _ = send_deck_json(deck, &result(rejected(rejection))).await;
            return false;
        }
        None => return false,
    };
    registry.handover_event(HandoverReason::LogoutRequested, None, None, peer);
    let target = authority.target().clone();
    let outcome = match registry.request_sign_out(target_uid, session).await {
        Ok(0) => {
            let deadline = tokio::time::Instant::now() + LOGOUT_COMPLETION_TIMEOUT;
            let mut requester_here = true;
            loop {
                let presence = read_presence(&target).await;
                if let Some(proof) = SessionExitProof::read_back(&target, presence) {
                    break LogoutOutcome::Completed(proof);
                }
                if tokio::time::Instant::now() >= deadline {
                    // Still there at the deadline: an application or the
                    // person at the desk kept it. Never forced.
                    break if presence == SessionPresence::Present {
                        LogoutOutcome::Vetoed
                    } else {
                        LogoutOutcome::TimedOut
                    };
                }
                // The logout runs on whether or not the requester stays;
                // one who left is never signed in afterwards.
                if requester_here {
                    tokio::select! {
                        next = deck.next() => if matches!(next, None | Some(Err(_))) {
                            requester_here = false;
                            let _ = switch_desk
                                .with_ledger(|ledger| ledger.requester_left(connection));
                        },
                        () = tokio::time::sleep(crate::handover::EXIT_POLL) => {}
                    }
                } else {
                    tokio::time::sleep(crate::handover::EXIT_POLL).await;
                }
            }
        }
        Ok(status) => {
            eprintln!("the target session's agent could not ask for its logout: status {status}");
            LogoutOutcome::Failed
        }
        Err(error) => {
            eprintln!("the target session's agent could not be asked for its logout: {error}");
            LogoutOutcome::Failed
        }
    };
    let verdict = switch_desk
        .with_ledger(|ledger| ledger.finish_logout(authority, outcome, switch_desk.now()));
    let Some(verdict) = verdict else {
        return false;
    };
    registry.handover_event(verdict.reason(), None, None, peer);
    match verdict {
        LogoutVerdict::Completed { permit, .. } => {
            switch_desk.hold_permit(permit);
            if send_deck_json(deck, &result(AccountSwitchOutcomeMsg::SignedOut)).await {
                true
            } else {
                let _ = switch_desk.login_finished(handover.connection, false);
                false
            }
        }
        LogoutVerdict::CompletedRequesterGone { .. } => false,
        LogoutVerdict::Blocked(block) => {
            let outcome = match block {
                LogoutBlock::Vetoed => AccountSwitchOutcomeMsg::LogoutVetoed,
                LogoutBlock::TimedOut => AccountSwitchOutcomeMsg::LogoutTimedOut,
                LogoutBlock::Failed | LogoutBlock::ExitUnproven | LogoutBlock::NotCommitting => {
                    AccountSwitchOutcomeMsg::LogoutFailed
                }
            };
            let _ = send_deck_json(deck, &result(outcome)).await;
            false
        }
    }
}

/// Authorizes the attachment's lanes and tells the Deck, on the control
/// lane, before anything the agent sends after authentication.
async fn grant_lanes(
    deck: &mut arcen_transport::quic::SessionLaneSocket,
    refine: bool,
) -> Result<(), String> {
    use futures_util::SinkExt as _;

    let grant = arcen_transport::quic::grant_attachment(
        deck.lanes(),
        arcen_transport::quic::next_attachment_generation(),
        arcen_protocol::lanes::LaneRoleSet::for_grant(refine),
    )
    .map_err(|error| format!("lane attachment: {error}"))?;
    let record = arcen_protocol::lanes::session_text_record(&grant)
        .ok_or_else(|| "lane attachment encode".to_owned())?;
    deck.send(record)
        .await
        .map_err(|error| format!("to Deck: {error}"))?;
    tracing::info!(target: "arcen::relay", "session runs on isolated lanes");
    Ok(())
}

/// Whether a Deck's `auth_response` asked for exact still image in the
/// Y′CbCr domain this host refines in (`lossless_refine_v1`).
/// Only the two fields are read: the credentials beside them are skipped
/// unparsed, never copied here.
fn asks_for_ycbcr_refinement(text: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct RefineAsk {
        #[serde(rename = "type")]
        msg_type: String,
        #[serde(default)]
        lossless_refine_v1: Option<arcen_protocol::refine::LosslessRefineCapability>,
    }
    if !text.contains("lossless_refine_v1") {
        return false;
    }
    serde_json::from_str::<RefineAsk>(text)
        .ok()
        .filter(|ask| ask.msg_type == arcen_protocol::messages::AUTH_RESPONSE)
        .and_then(|ask| ask.lossless_refine_v1)
        .is_some_and(|capability| capability.accepts(arcen_protocol::refine::RefineDomain::YCbCr))
}

/// Before the grant only the control lane exists: authentication, its
/// result, refusals and liveness.
fn is_pre_attachment_control(record: &arcen_protocol::lanes::SessionRecord) -> bool {
    use arcen_protocol::lanes::{LaneRole, SessionRecord, lane_for_session_text};
    match record {
        SessionRecord::Text(text) => lane_for_session_text(text) == LaneRole::Control,
        SessionRecord::Binary(_) => false,
        SessionRecord::Close(_) | SessionRecord::Ping(_) | SessionRecord::Pong(_) => true,
    }
}

const SERVER_HELLO: &str = arcen_protocol::messages::SERVER_HELLO;

/// Whether the relay refuses a Deck's text instead of forwarding it: a
/// message only the service may send, or one that is not a plain object,
/// which the agent could read as one (shared `classify_session_text`).
fn deck_text_is_refused(text: &str) -> bool {
    use arcen_protocol::lanes::SessionText;
    match arcen_protocol::lanes::classify_session_text(text) {
        SessionText::Typed(kind) => ServiceMessage::is_service_type(&kind),
        SessionText::NotAPlainObject => true,
        SessionText::Untyped | SessionText::Unreadable => false,
    }
}

/// Whether `record` is a text message of `msg_type`, by its decoded type
/// (shared `session_text_type`), never by its raw text. Only the type is
/// read; no JSON tree of the rest is built.
fn is_text_type(record: &arcen_protocol::lanes::SessionRecord, msg_type: &str) -> bool {
    let arcen_protocol::lanes::SessionRecord::Text(text) = record else {
        return false;
    };
    // A type equal to `msg_type` is written out in the text unless it uses a
    // JSON escape: anything else is not one, and is not decoded.
    (text.contains(msg_type) || text.contains('\\'))
        && arcen_protocol::lanes::session_text_type(text).is_some_and(|kind| kind == msg_type)
}

/// What an agent's message before the attachment claims about the sign-in
/// (shared `AgentSignInClaim`), decoded by its type and, for an
/// `auth_result`, read as the Deck reads it (the protocol's
/// `read_auth_result`): its success is the point at which the attachment's
/// lanes are granted, and one the Deck cannot read is refused. The
/// `auth_result` so read is returned too: the throttle learns from that
/// same reading, never from a second parse of the text (b1 re-review
/// R4-08).
fn agent_sign_in(
    record: &arcen_protocol::lanes::SessionRecord,
) -> (
    AgentSignInClaim,
    Option<arcen_protocol::messages::AuthResult>,
) {
    use arcen_protocol::lanes::SessionText;
    let arcen_protocol::lanes::SessionRecord::Text(text) = record else {
        return (AgentSignInClaim::Other, None);
    };
    match arcen_protocol::lanes::classify_session_text(text) {
        SessionText::Typed(kind) if kind == arcen_protocol::messages::AUTH_RESULT => {
            match arcen_protocol::messages::read_auth_result(text) {
                Ok(result) if result.success => (AgentSignInClaim::Accepted, Some(result)),
                Ok(result) => (AgentSignInClaim::Other, Some(result)),
                Err(_) => (AgentSignInClaim::Malformed, None),
            }
        }
        SessionText::Typed(kind) if kind == AgentMessage::SWITCH_CANDIDATE => {
            (AgentSignInClaim::SwitchCandidate, None)
        }
        SessionText::NotAPlainObject => (AgentSignInClaim::Ambiguous, None),
        SessionText::Typed(_) | SessionText::Untyped | SessionText::Unreadable => {
            (AgentSignInClaim::Other, None)
        }
    }
}

fn message_record(
    message: tokio_tungstenite::tungstenite::Message,
) -> Option<arcen_protocol::lanes::SessionRecord> {
    use arcen_protocol::lanes::{SessionClose, SessionRecord};
    use tokio_tungstenite::tungstenite::Message;
    Some(match message {
        Message::Text(text) => SessionRecord::Text(text),
        Message::Binary(bytes) => SessionRecord::Binary(bytes),
        Message::Ping(bytes) => SessionRecord::Ping(bytes),
        Message::Pong(bytes) => SessionRecord::Pong(bytes),
        Message::Close(frame) => SessionRecord::Close(frame.map(|frame| SessionClose {
            code: u16::from(frame.code),
            reason: frame.reason.into_owned(),
        })),
        Message::Frame(_) => return None,
    })
}

fn record_message(
    record: arcen_protocol::lanes::SessionRecord,
) -> tokio_tungstenite::tungstenite::Message {
    use arcen_protocol::lanes::SessionRecord;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    match record {
        SessionRecord::Text(text) => Message::Text(text),
        SessionRecord::Binary(bytes) => Message::Binary(bytes),
        SessionRecord::Ping(bytes) => Message::Ping(bytes),
        SessionRecord::Pong(bytes) => Message::Pong(bytes),
        SessionRecord::Close(close) => Message::Close(close.map(|close| CloseFrame {
            code: CloseCode::from(close.code),
            reason: close.reason.into(),
        })),
    }
}

/// Whether a Deck text message is a `client_hello`.
fn is_client_hello(text: &str) -> bool {
    text.contains(arcen_protocol::messages::CLIENT_HELLO)
        && arcen_protocol::lanes::session_text_type(text)
            .is_some_and(|kind| kind == arcen_protocol::messages::CLIENT_HELLO)
}

/// Which agent executable the service accepts.
///
/// The installed service pairs with the installed helper under
/// `/Library/PrivilegedHelperTools`. A bundle anywhere else (a build output
/// such as `dist/macos/`) pairs with the helper beside it. Returns `None` when
/// the service is not running from a bundle, which is a build tree.
#[must_use]
pub fn expected_agent_program(service_executable: &Path) -> Option<PathBuf> {
    if service_executable == Path::new(crate::service::PIER_PROGRAM) {
        return Some(PathBuf::from(crate::service::AGENT_PROGRAM));
    }
    let macos = service_executable.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    if bundle.extension()? != "app" || contents.file_name()? != "Contents" {
        return None;
    }
    Some(
        bundle
            .parent()?
            .join("Arcen Agent Helper.app/Contents/MacOS/arcen-agent-helper"),
    )
}

/// Tells an agent that is not the installed Agent Helper so, and returns
/// the error that names why (`detail`, never sent).
async fn refuse_untrusted(stream: &mut UnixStream, detail: String) -> RelayError {
    let _ = write_line(
        stream,
        &ServiceMessage::Refused {
            reason: "only the installed Arcen Agent Helper may serve a desktop".to_owned(),
        },
    )
    .await;
    RelayError::Untrusted(detail)
}

/// The executable a process is running.
#[cfg(target_os = "macos")]
fn process_path(pid: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;

    // `PROC_PIDPATHINFO_MAXSIZE` in `<libproc.h>`.
    const MAX_PATH: usize = 4 * 1024;
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidpath(pid: i32, buffer: *mut std::ffi::c_void, size: u32) -> i32;
    }
    let mut buffer = vec![0_u8; MAX_PATH];
    // SAFETY: `buffer` is `MAX_PATH` bytes and the kernel writes at most that.
    let written = unsafe {
        proc_pidpath(
            pid,
            buffer.as_mut_ptr().cast(),
            u32::try_from(buffer.len()).unwrap_or(u32::MAX),
        )
    };
    let written = usize::try_from(written).ok().filter(|&length| length > 0)?;
    buffer.truncate(written);
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buffer)))
}

#[cfg(not(target_os = "macos"))]
fn process_path(_pid: i32) -> Option<PathBuf> {
    None
}

/// Parks this agent with the service and waits for a Deck.
///
/// Refuses a service that is not the Pier's own account: the socket path is in
/// a directory only that account can write, and checking the peer as well is
/// what stops a process that raced the service to the path from collecting
/// somebody's password.
///
/// Returns the Deck's stream and its network address.
///
/// # Errors
///
/// Returns [`RelayError`] when the service is absent, untrusted, refuses this
/// agent, or goes away while it waits.
pub async fn park(
    path: &Path,
    kind: DesktopSessionKind,
    service_uid: Option<u32>,
) -> Result<AttachedDeck, RelayError> {
    let mut stream = UnixStream::connect(path).await?;
    let credentials = stream.peer_cred()?;
    let trusted = credentials.uid() == 0 || Some(credentials.uid()) == service_uid;
    if !trusted {
        return Err(RelayError::Untrusted(format!(
            "the agent socket is served by uid {}, not the Pier service",
            credentials.uid()
        )));
    }
    write_line(&mut stream, &AgentRegistration::new(kind, crate::VERSION)).await?;
    match registration_answer(&mut stream).await? {
        ServiceMessage::Registered { .. } => {}
        ServiceMessage::ProveIdentity { .. } => {
            return Err(RelayError::Protocol("asked to prove twice".to_owned()));
        }
        ServiceMessage::PathSignal { .. }
        | ServiceMessage::VideoReleased { .. }
        | ServiceMessage::IncumbentProof { .. }
        | ServiceMessage::AuthGranted { .. } => {}
        ServiceMessage::Refused { reason } => return Err(RelayError::Refused(reason)),
        ServiceMessage::Attach { .. }
        | ServiceMessage::SignOut { .. }
        | ServiceMessage::HoldSignIn { .. }
        | ServiceMessage::UseQuery => {
            return Err(RelayError::Protocol(
                "offered a Deck before registering".to_owned(),
            ));
        }
    }
    match read_service_message(&mut stream).await? {
        ServiceMessage::Attach {
            peer,
            session,
            checks_sign_in,
        } => {
            write_line(&mut stream, &AgentMessage::Attached).await?;
            Ok(AttachedDeck {
                stream,
                peer,
                session,
                checks_sign_in,
            })
        }
        ServiceMessage::SignOut { session } => {
            let status = crate::handover::sign_out_on_request();
            eprintln!(
                "a confirmed change of account asked for this session's logout (Deck {session}, \
                 status {status})"
            );
            write_line(&mut stream, &AgentMessage::SignOutRequested { status }).await?;
            Err(RelayError::SignOutRequested(status))
        }
        ServiceMessage::HoldSignIn { time_left_ms } => {
            Err(RelayError::SignInHold(SignInHoldRequest {
                time_left: Duration::from_millis(time_left_ms),
                stream,
            }))
        }
        ServiceMessage::UseQuery => Err(RelayError::UseQuery(UseQueryRequest { stream })),
        ServiceMessage::Refused { reason } => Err(RelayError::Refused(reason)),
        ServiceMessage::PathSignal { .. } => Err(RelayError::Protocol(
            "received path signal before Deck attachment".to_owned(),
        )),
        ServiceMessage::VideoReleased { .. } => Err(RelayError::Protocol(
            "received a video release before Deck attachment".to_owned(),
        )),
        ServiceMessage::IncumbentProof { .. } => Err(RelayError::Protocol(
            "received an incumbent proof before Deck attachment".to_owned(),
        )),
        ServiceMessage::AuthGranted { .. } => Err(RelayError::Protocol(
            "received a sign-in grant before Deck attachment".to_owned(),
        )),
        ServiceMessage::Registered { .. } => {
            Err(RelayError::Protocol("registered twice".to_owned()))
        }
        ServiceMessage::ProveIdentity { .. } => Err(RelayError::Protocol(
            "asked to prove its identity after registering".to_owned(),
        )),
    }
}

/// The service's answer to this agent's registration line. When the
/// service asks for an identity proof first, it is made over Mach
/// (`crate::agent_identity::prove`) and the answer after it is returned.
async fn registration_answer(stream: &mut UnixStream) -> Result<ServiceMessage, RelayError> {
    match read_service_message(stream).await? {
        ServiceMessage::ProveIdentity { nonce } => {
            let nonce = arcen_session::agent_relay::IdentityNonce::parse_hex(&nonce)
                .ok_or_else(|| RelayError::Protocol("malformed identity challenge".to_owned()))?;
            crate::agent_identity::prove(nonce)
                .await
                .map_err(RelayError::Untrusted)?;
            read_service_message(stream).await
        }
        other => Ok(other),
    }
}

/// A Deck this agent was handed.
#[derive(Debug)]
pub struct AttachedDeck {
    /// The Deck's session stream, relayed by the service.
    pub stream: UnixStream,
    /// The Deck's network address.
    pub peer: String,
    /// The session id the service assigned, which the audio side channel names.
    pub session: u64,
    /// The service checks this Deck's password and answers a challenge with
    /// a grant instead of relaying the credential
    /// (`ServiceMessage::Attach::checks_sign_in`).
    pub checks_sign_in: bool,
}

/// Opens the audio side channel for an attached session.
///
/// Audio sent here reaches the Deck's audio lane without waiting behind
/// video on the session socket. Frames are u32-big-endian length prefixed.
///
/// # Errors
///
/// Returns [`RelayError`] when the service is absent, untrusted, or refuses.
pub async fn open_audio_channel(
    path: &Path,
    kind: DesktopSessionKind,
    service_uid: Option<u32>,
    session: u64,
) -> Result<UnixStream, RelayError> {
    let mut stream = UnixStream::connect(path).await?;
    let credentials = stream.peer_cred()?;
    if !(credentials.uid() == 0 || Some(credentials.uid()) == service_uid) {
        return Err(RelayError::Untrusted(format!(
            "the agent socket is served by uid {}, not the Pier service",
            credentials.uid()
        )));
    }
    write_line(
        &mut stream,
        &AgentRegistration::audio_channel(kind, crate::VERSION, session),
    )
    .await?;
    match registration_answer(&mut stream).await? {
        ServiceMessage::Registered { .. } => Ok(stream),
        ServiceMessage::ProveIdentity { .. } => {
            Err(RelayError::Protocol("asked to prove twice".to_owned()))
        }
        ServiceMessage::PathSignal { .. }
        | ServiceMessage::VideoReleased { .. }
        | ServiceMessage::IncumbentProof { .. }
        | ServiceMessage::AuthGranted { .. } => Ok(stream),
        ServiceMessage::Refused { reason } => Err(RelayError::Refused(reason)),
        ServiceMessage::Attach { .. }
        | ServiceMessage::SignOut { .. }
        | ServiceMessage::HoldSignIn { .. }
        | ServiceMessage::UseQuery => Err(RelayError::Protocol(
            "offered a Deck on an audio channel".to_owned(),
        )),
    }
}

/// Reads an agent's audio side channel (u32 big-endian length-prefixed
/// frames) into the relay. A full queue drops the frame: newer audio is
/// worth more than older audio.
async fn read_audio_channel(mut channel: UnixStream, frames: tokio::sync::mpsc::Sender<Vec<u8>>) {
    loop {
        let mut length = [0_u8; 4];
        if channel.read_exact(&mut length).await.is_err() {
            return;
        }
        let length = usize::try_from(u32::from_be_bytes(length)).unwrap_or(usize::MAX);
        if length > arcen_protocol::AUDIO_PRIORITY_MAX_FRAME_BYTES {
            tracing::warn!(target: "arcen::relay", length, "oversized audio frame; channel closed");
            return;
        }
        let mut frame = vec![0_u8; length];
        if channel.read_exact(&mut frame).await.is_err() {
            return;
        }
        if !arcen_protocol::wire::is_audio_frame(&frame) {
            tracing::warn!(target: "arcen::relay", "non-audio frame on the audio channel; closed");
            return;
        }
        match frames.try_send(frame) {
            Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
        }
    }
}

async fn read_service_message(stream: &mut UnixStream) -> Result<ServiceMessage, RelayError> {
    let line = read_line(stream).await?.ok_or(RelayError::ServiceGone)?;
    serde_json::from_str(&line)
        .map_err(|error| RelayError::Protocol(format!("service line: {error}")))
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    fn agent_sign_in_claim(record: &arcen_protocol::lanes::SessionRecord) -> AgentSignInClaim {
        agent_sign_in(record).0
    }

    /// An agent's message read as the relay reads it: decoded once, and
    /// that reading handed to the gate.
    fn agent_says(gate: &mut SignInGate, text: &str) {
        let record = arcen_protocol::lanes::SessionRecord::Text(text.to_owned());
        if let (_, Some(result)) = agent_sign_in(&record) {
            gate.on_agent_result(&result);
        }
    }

    /// What the relay refuses from a Deck: the service's own messages, and
    /// any message that is not a plain object, which the agent could read
    /// as one of them.
    #[test]
    fn a_deck_message_that_is_not_a_plain_object_is_refused() {
        for refused in [
            r#"{"type":"video_released","session":1,"released":9}"#,
            r#"{"type":"health_ping","type":"video_released","released":9}"#,
            r#"{"type":"health_ping","t\u0079pe":"path_signal"}"#,
            r#"["video_released",1,9]"#,
            r#""path_signal""#,
        ] {
            assert!(deck_text_is_refused(refused), "{refused}");
        }
        for forwarded in [
            r#"{"type":"health_ping","sequence":1}"#,
            r#"{"type":"auth_response","username":"a","credential":"path_signal"}"#,
            r#"{"no_type":1}"#,
            "not json",
        ] {
            assert!(!deck_text_is_refused(forwarded), "{forwarded}");
        }
    }

    /// The relay reads a Deck's messages, its `auth_response` with the
    /// password among them, by their type alone (shared
    /// `session_text_type`): no JSON tree of any message is built outside
    /// these tests (#740 review).
    #[test]
    fn the_relay_reads_messages_by_type_without_a_json_tree() {
        let source = include_str!("relay.rs");
        let production = &source[..source
            .find("#[cfg(test)]\n#[allow(clippy::expect_used")
            .unwrap()];
        assert!(!production.contains("serde_json::Value"));
        let record = |text: &str| arcen_protocol::lanes::SessionRecord::Text(text.to_owned());
        assert_eq!(
            agent_sign_in_claim(&record(
                r#"{"type":"auth_result","success":true,"message":"Authenticated"}"#
            )),
            AgentSignInClaim::Accepted
        );
        assert_eq!(
            agent_sign_in_claim(&record(
                r#"{"type":"auth_result","success":false,"message":"no"}"#
            )),
            AgentSignInClaim::Other
        );
        assert_eq!(
            agent_sign_in_claim(&record(r#"{"type":"server_hello","success":true}"#)),
            AgentSignInClaim::Other
        );
        assert!(is_text_type(
            &record(r#"{"credential":"auth_request","type":"auth_request"}"#),
            arcen_protocol::messages::AUTH_REQUEST
        ));
        assert!(!is_text_type(
            &record(r#"{"type":"auth_response","credential":"auth_request"}"#),
            arcen_protocol::messages::AUTH_REQUEST
        ));
    }

    #[test]
    fn the_service_throttles_sign_ins_across_every_agent_it_relays_to() {
        let throttle: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(
            Box::new(arcen_session::auth_throttle::HostAuthThrottle::default()),
        );
        let ask = r#"{"type":"auth_response","method":"pam","username":"guessed","credential":"nope","screen_width":1,"screen_height":1}"#;
        let refused = serde_json::to_string(&arcen_protocol::messages::AuthResult {
            msg_type: arcen_protocol::messages::AUTH_RESULT.to_owned(),
            success: false,
            message: crate::auth::AuthFailure::InvalidCredentials.to_string(),
            resume_grant: None,
            resume_window_secs: None,
            resumed: false,
            error_code: None,
            session_setup_failed: false,
            status_token: None,
        })
        .unwrap();
        let source: std::net::IpAddr = "203.0.113.7".parse().unwrap();
        // Each sign-in is its own relay, whichever agent (login window or a
        // signed-in account) answers it; the free failures are spent once.
        let policy = arcen_session::auth_throttle::AuthThrottlePolicy::default();
        for _ in 0..policy.free_failures {
            let mut gate = SignInGate::new(throttle, Some(source));
            assert_eq!(gate.on_deck_text(ask), DeckVerdict::Forward);
            agent_says(&mut gate, &refused);
        }
        let mut gate = SignInGate::new(throttle, Some(source));
        assert_eq!(gate.on_deck_text(ask), DeckVerdict::Forward);
        agent_says(&mut gate, &refused);
        // Backing off now: refused by the service, from another address too
        // (the account is a key of its own), without reaching an agent.
        let other: std::net::IpAddr = "203.0.113.8".parse().unwrap();
        // Written with an escape, the type is still the agent's
        // `auth_response`.
        let escaped = ask.replace("auth_response", "auth\\u005fresponse");
        let DeckVerdict::Refuse(refusal) =
            SignInGate::new(throttle, Some(other)).on_deck_text(&escaped)
        else {
            panic!("throttled");
        };
        let refusal: arcen_protocol::messages::AuthResult = serde_json::from_str(&refusal).unwrap();
        assert!(!refusal.success);
        assert_eq!(
            refusal.message,
            arcen_session::auth_throttle::THROTTLED_MESSAGE
        );
        // A refusal with a field twice is read once, as the Deck and the
        // admission read it (the last value): the throttle counts the
        // refusal the agent's admission saw (b1 re-review R4-08).
        let twice: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(Box::new(
            arcen_session::auth_throttle::HostAuthThrottle::default(),
        ));
        let duplicated = format!(
            r#"{{"type":"auth_result","success":true,"message":"Authenticated","success":false,"message":"{}"}}"#,
            crate::auth::AuthFailure::InvalidCredentials
        );
        let record = arcen_protocol::lanes::SessionRecord::Text(duplicated.clone());
        assert_eq!(agent_sign_in_claim(&record), AgentSignInClaim::Other);
        for _ in 0..=policy.free_failures {
            let mut gate = SignInGate::new(twice, Some(source));
            assert_eq!(gate.on_deck_text(ask), DeckVerdict::Forward);
            agent_says(&mut gate, &duplicated);
        }
        assert!(
            matches!(
                SignInGate::new(twice, Some(other)).on_deck_text(ask),
                DeckVerdict::Refuse(_)
            ),
            "the duplicated refusals were counted"
        );
        // One sign-in per connection: a second ends the relay.
        let fresh: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(Box::new(
            arcen_session::auth_throttle::HostAuthThrottle::default(),
        ));
        let mut gate = SignInGate::new(fresh, Some(source));
        assert_eq!(gate.on_deck_text(ask), DeckVerdict::Forward);
        assert_eq!(gate.on_deck_text(ask), DeckVerdict::Close);
    }

    /// A person's agent is never handed another account's credential
    /// (#712 R5-03): the service refuses it, naming no one before a
    /// password is proved (#921), and the record names the same
    /// fact. Its exact short name is forwarded at once; any other name (its
    /// short name in another case, its full name, an alias) only once the
    /// directory says it is that account, so a full name that is another
    /// account's short name, or that two accounts share, is refused when it
    /// resolves elsewhere. The login window's agent is given any account's.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_persons_agent_is_given_only_its_own_accounts_credential() {
        use arcen_session::credential_route::AccountLookup;
        let throttle: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(
            Box::new(arcen_session::auth_throttle::HostAuthThrottle::default()),
        );
        let source: std::net::IpAddr = "203.0.113.10".parse().unwrap();
        let alice = || Some(ServedBy::new(501, Some("alice".to_owned())));
        let ask = |username: &str| {
            format!(
                r#"{{"type":"auth_response","method":"pam","username":"{username}","credential":"secret","screen_width":1,"screen_height":1}}"#
            )
        };
        let refusal = |verdict: DeckVerdict| match verdict {
            DeckVerdict::Refuse(text) => {
                serde_json::from_str::<arcen_protocol::messages::AuthResult>(&text)
                    .unwrap()
                    .message
            }
            other => panic!("expected a refusal, got {other:?}"),
        };

        let mut gate = SignInGate::new(throttle, Some(source)).serving(alice());
        assert_eq!(gate.on_deck_text(&ask("alice")), DeckVerdict::Forward);
        // Her short name in another case, or her full name: forwarded once
        // the directory resolves it to her.
        for own in ["ALICE", "Alice Example"] {
            let mut gate = SignInGate::new(throttle, Some(source)).serving(alice());
            assert_eq!(
                gate.on_deck_text(&ask(own)),
                DeckVerdict::Lookup(own.to_owned())
            );
            assert_eq!(
                gate.after_lookup(own, AccountLookup::Found(501)),
                DeckVerdict::Forward
            );
        }
        // Her full name is "bob", another account's short name; or a full
        // name two accounts share; or a look-alike of her name (the Kelvin
        // sign folds to "k"): refused unless the directory resolves it to
        // her, and nothing is forwarded.
        let kim = || Some(ServedBy::new(501, Some("kim".to_owned())));
        for (served, claimed, lookup) in [
            (alice(), "bob", AccountLookup::Found(502)),
            (alice(), "John Smith", AccountLookup::Found(502)),
            (kim(), "\u{212A}im", AccountLookup::NotFound),
        ] {
            let mut gate = SignInGate::new(throttle, Some(source)).serving(served);
            assert_eq!(
                gate.on_deck_text(&ask(claimed)),
                DeckVerdict::Lookup(claimed.to_owned())
            );
            assert!(
                matches!(gate.after_lookup(claimed, lookup), DeckVerdict::Refuse(_)),
                "{claimed}"
            );
        }
        for anyone in ["bob", ""] {
            let mut gate = SignInGate::new(throttle, Some(source));
            assert_eq!(gate.on_deck_text(&ask(anyone)), DeckVerdict::Forward);
        }

        // Another account: the directory is asked, and its answer refuses
        // without forwarding, naming no one before a password is proved.
        let mut gate = SignInGate::new(throttle, Some(source)).serving(alice());
        let progress = gate.progress();
        assert_eq!(
            gate.on_deck_text(&ask("bob")),
            DeckVerdict::Lookup("bob".to_owned())
        );
        let message = refusal(gate.after_lookup("bob", AccountLookup::Found(502)));
        assert_eq!(message, crate::console::other_user_refusal(None));
        assert_eq!(
            progress.get(),
            SignInProgress::Refused(crate::auth::AuthFailure::NotConsoleOwner)
        );
        assert_eq!(
            before_sign_in_record(progress.get(), Some(DeckLeft::Cleanly), None),
            Some(BeforeSignIn::Failed("authenticate", "not_console_owner"))
        );
        // A second sign-in on the connection still ends the relay.
        assert_eq!(gate.on_deck_text(&ask("alice")), DeckVerdict::Close);

        // No such account reads the same as another account's.
        let mut gate = SignInGate::new(throttle, Some(source)).serving(alice());
        assert!(matches!(
            gate.on_deck_text(&ask("nobody")),
            DeckVerdict::Lookup(_)
        ));
        assert_eq!(
            refusal(gate.after_lookup("nobody", AccountLookup::NotFound)),
            message
        );

        // An alias of the served account is forwarded.
        let mut gate = SignInGate::new(throttle, Some(source)).serving(alice());
        assert!(matches!(
            gate.on_deck_text(&ask("al")),
            DeckVerdict::Lookup(_)
        ));
        assert_eq!(
            gate.after_lookup("al", AccountLookup::Found(501)),
            DeckVerdict::Forward
        );
        assert_eq!(gate.progress().get(), SignInProgress::Answered);

        // A directory that did not answer: refused, as a check that could
        // not be made.
        let mut gate = SignInGate::new(throttle, Some(source)).serving(alice());
        let progress = gate.progress();
        assert!(matches!(
            gate.on_deck_text(&ask("bob")),
            DeckVerdict::Lookup(_)
        ));
        assert_eq!(
            refusal(gate.after_lookup("bob", AccountLookup::Unavailable)),
            arcen_session::credential_check::SIGN_IN_SERVICE_UNAVAILABLE
        );
        assert_eq!(
            before_sign_in_record(progress.get(), None, None),
            Some(BeforeSignIn::Failed(
                "credential_verification",
                "sign_in_service_unavailable"
            ))
        );

        // A name longer than any account's: refused as a wrong password
        // before it is looked up or remembered, by any agent's gate
        // (#712 R1-02).
        let long = "a".repeat(arcen_session::auth_throttle::MAX_ACCOUNT_NAME_BYTES + 1);
        for served in [alice(), None] {
            let mut gate = SignInGate::new(throttle, Some(source)).serving(served);
            let progress = gate.progress();
            assert_eq!(
                refusal(gate.on_deck_text(&ask(&long))),
                crate::auth::AuthFailure::InvalidCredentials.to_string()
            );
            assert_eq!(
                progress.get(),
                SignInProgress::Refused(crate::auth::AuthFailure::InvalidCredentials)
            );
            assert!(gate.attempt.is_none());
        }

        // No name: refused as a wrong password, without forwarding.
        let mut gate = SignInGate::new(throttle, Some(source)).serving(alice());
        assert_eq!(
            refusal(gate.on_deck_text(&ask(""))),
            crate::auth::AuthFailure::InvalidCredentials.to_string()
        );
    }

    /// Before a password is proved, a refusal names no one: not the
    /// console owner, and not whether the name is an account (#921).
    #[test]
    fn an_unproved_sign_in_is_not_told_who_holds_the_console() {
        use arcen_session::credential_route::AccountLookup;
        let throttle: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(
            Box::new(arcen_session::auth_throttle::HostAuthThrottle::default()),
        );
        let source: std::net::IpAddr = "203.0.113.12".parse().unwrap();
        let mut answers = Vec::new();
        for (claimed, lookup) in [
            ("bob", AccountLookup::Found(502)),
            ("nobody", AccountLookup::NotFound),
        ] {
            let mut gate = SignInGate::new(throttle, Some(source))
                .serving(Some(ServedBy::new(501, Some("alice".to_owned()))));
            let ask = format!(
                r#"{{"type":"auth_response","method":"pam","username":"{claimed}","credential":"wrong","screen_width":1,"screen_height":1}}"#
            );
            assert_eq!(
                gate.on_deck_text(&ask),
                DeckVerdict::Lookup(claimed.to_owned())
            );
            let DeckVerdict::Refuse(text) = gate.after_lookup(claimed, lookup) else {
                panic!("{claimed} was not refused");
            };
            let message = serde_json::from_str::<arcen_protocol::messages::AuthResult>(&text)
                .unwrap()
                .message;
            assert!(!message.contains("alice"), "{message}");
            answers.push(message);
        }
        assert_eq!(answers[0], answers[1]);
    }

    /// The directory is asked off the runtime, and says whose a name is.
    /// With `platform.service_checks_sign_in`, a signed-in account's agent
    /// is never relayed a credential: the service checks it, relays the
    /// answer without it and owes the agent one grant; another proved
    /// account goes to the hand-over, and the login window's agent is still
    /// given the credential (#712 R5-03).
    #[test]
    fn a_checking_gate_proves_the_password_and_grants_instead_of_forwarding() {
        use crate::auth::{AuthFailure, Authenticated};
        use arcen_session::credential_route::AccountLookup;
        let throttle: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(
            Box::new(arcen_session::auth_throttle::HostAuthThrottle::default()),
        );
        let source: std::net::IpAddr = "203.0.113.11".parse().unwrap();
        let alice = || Some(ServedBy::new(501, Some("alice".to_owned())));
        let ask = |username: &str, switch: bool| {
            format!(
                r#"{{"type":"auth_response","method":"pam","username":"{username}","credential":"secret","screen_width":1,"screen_height":1,"account_switch_v1":{switch}}}"#
            )
        };
        let proved = |user: &str, uid| -> Result<Authenticated, AuthFailure> {
            Ok(Authenticated {
                user: user.to_owned(),
                uid: Some(uid),
            })
        };
        let checking = |served| {
            SignInGate::new(throttle, Some(source))
                .serving(served)
                .checking(true, true)
        };

        // Her own account: checked here, then granted.
        let mut gate = checking(alice());
        assert_eq!(gate.on_deck_text(&ask("alice", false)), DeckVerdict::Check);
        assert_eq!(
            gate.after_check(proved("alice", 501)),
            DeckVerdict::Grant {
                account: "alice".to_owned(),
                uid: 501,
            }
        );
        assert!(gate.attempt.is_none(), "the throttle learnt the answer");
        assert_eq!(gate.progress().get(), SignInProgress::Answered);

        // A wrong password is refused and recorded by the service.
        let mut gate = checking(alice());
        let progress = gate.progress();
        assert_eq!(gate.on_deck_text(&ask("alice", false)), DeckVerdict::Check);
        assert!(matches!(
            gate.after_check(Err(AuthFailure::InvalidCredentials)),
            DeckVerdict::Refuse(_)
        ));
        assert_eq!(
            progress.get(),
            SignInProgress::Refused(AuthFailure::InvalidCredentials)
        );

        // Another account, from a Deck that can confirm a change: proved
        // here, then the hand-over; never forwarded.
        let mut gate = checking(alice());
        assert_eq!(
            gate.on_deck_text(&ask("bob", true)),
            DeckVerdict::Lookup("bob".to_owned())
        );
        assert_eq!(
            gate.after_lookup("bob", AccountLookup::Found(502)),
            DeckVerdict::Check
        );
        assert_eq!(
            gate.after_check(proved("bob", 502)),
            DeckVerdict::Switch {
                uid: 502,
                user: "bob".to_owned(),
            }
        );
        // From a Deck that cannot, it is refused unchecked, as before.
        let mut gate = checking(alice());
        assert!(matches!(
            gate.on_deck_text(&ask("bob", false)),
            DeckVerdict::Lookup(_)
        ));
        assert!(matches!(
            gate.after_lookup("bob", AccountLookup::Found(502)),
            DeckVerdict::Refuse(_)
        ));
        // A proved account that is neither, or whose uid is unknown: told
        // the screen is someone else's, only after the password.
        let mut gate = SignInGate::new(throttle, Some(source))
            .serving(alice())
            .checking(true, false);
        assert_eq!(gate.on_deck_text(&ask("alice", true)), DeckVerdict::Check);
        assert!(matches!(
            gate.after_check(proved("bob", 502)),
            DeckVerdict::Refuse(_)
        ));
        let mut gate = checking(alice());
        assert_eq!(gate.on_deck_text(&ask("alice", false)), DeckVerdict::Check);
        assert!(matches!(
            gate.after_check(Ok(Authenticated {
                user: "alice".to_owned(),
                uid: None,
            })),
            DeckVerdict::Refuse(_)
        ));

        // The login window's agent is still given the credential; a gate
        // that does not check forwards as before.
        assert_eq!(
            checking(None).on_deck_text(&ask("bob", true)),
            DeckVerdict::Forward
        );
        assert_eq!(
            SignInGate::new(throttle, Some(source))
                .serving(alice())
                .on_deck_text(&ask("alice", false)),
            DeckVerdict::Forward
        );
    }

    #[test]
    fn a_checked_answer_reaches_the_agent_without_its_credential() {
        let ask = r#"{"type":"auth_response","method":"pam","username":"alice","credential":"secret","screen_width":1920,"screen_height":1080,"account_switch_v1":true}"#;
        let relayed = without_credential(ask).expect("re-encoded");
        assert!(!relayed.contains("secret"), "{relayed}");
        let read = arcen_protocol::messages::read_auth_response(&relayed).expect("an answer");
        assert_eq!(read.username, "alice");
        assert!(read.credential.is_empty());
        assert_eq!((read.screen_width, read.screen_height), (1920, 1080));
        assert!(read.account_switch_v1);
        assert_eq!(without_credential(r#"{"type":"client_hello"}"#), None);
    }

    /// An `auth_response` whose account the gate cannot read is refused by
    /// the service and never forwarded with its credential, whichever agent
    /// it would reach and whether or not the service checks the password
    /// (b1 review B-03). Other messages still pass.
    #[test]
    fn an_unreadable_sign_in_is_refused_and_never_forwarded() {
        let throttle: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(
            Box::new(arcen_session::auth_throttle::HostAuthThrottle::default()),
        );
        let source: std::net::IpAddr = "203.0.113.12".parse().unwrap();
        let alice = || Some(ServedBy::new(501, Some("alice".to_owned())));
        for malformed in [
            r#"{"type":"auth_response","method":"pam","username":7,"credential":"secret"}"#,
            r#"{"type":"auth_response","method":"pam","username":"bob","credential":"secret","account_switch_v1":"yes"}"#,
            r#"{"type":"auth\u005fresponse","method":"pam","username":["bob"],"credential":"secret"}"#,
        ] {
            for (served, checks) in [(alice(), false), (alice(), true), (None, false)] {
                let mut gate = SignInGate::new(throttle, Some(source))
                    .serving(served)
                    .checking(checks, true);
                let progress = gate.progress();
                let DeckVerdict::Refuse(refusal) = gate.on_deck_text(malformed) else {
                    panic!("{malformed} was not refused (checks {checks})");
                };
                assert!(!refusal.contains("secret"));
                assert_eq!(
                    progress.get(),
                    SignInProgress::Refused(crate::auth::AuthFailure::InvalidCredentials)
                );
                assert_eq!(gate.on_deck_text(malformed), DeckVerdict::Close);
            }
        }
        let mut gate = SignInGate::new(throttle, Some(source)).serving(alice());
        for other in [
            r#"{"type":"health_ping","username":7}"#,
            r#"{"no_type":1}"#,
            "not json",
        ] {
            assert_eq!(gate.on_deck_text(other), DeckVerdict::Forward, "{other}");
        }
    }

    #[test]
    fn only_an_agents_grant_challenge_is_read_as_one() {
        let nonce = arcen_session::agent_relay::IdentityNonce::from_bytes([3; 16]);
        let challenge = serde_json::to_string(&AgentMessage::GrantChallenge {
            nonce: nonce.to_hex(),
        })
        .unwrap();
        assert_eq!(grant_challenge(&challenge), Some(Some(nonce)));
        let malformed = serde_json::to_string(&AgentMessage::GrantChallenge {
            nonce: "nope".to_owned(),
        })
        .unwrap();
        assert_eq!(grant_challenge(&malformed), Some(None));
        assert_eq!(grant_challenge(r#"{"type":"auth_result"}"#), None);
        // The grant is the service's alone: a Deck that sends one is refused.
        assert!(ServiceMessage::is_service_type("auth_granted"));
    }

    #[tokio::test]
    async fn the_directory_says_whose_a_claimed_name_is() {
        use arcen_session::credential_route::AccountLookup;
        assert_eq!(
            lookup_account("root".to_owned()).await,
            AccountLookup::Found(0)
        );
        // The directory resolves another case and the full name itself, so
        // the gate need not fold or match them.
        assert_eq!(
            lookup_account("ROOT".to_owned()).await,
            AccountLookup::Found(0)
        );
        assert_eq!(
            lookup_account("System Administrator".to_owned()).await,
            AccountLookup::Found(0)
        );
        assert_eq!(
            lookup_account("arcen-no-such-account-r5-03".to_owned()).await,
            AccountLookup::NotFound
        );
    }

    /// How far a relayed Deck got, and how its side ended, decide the one
    /// record the service owes (#632 B3), as the Linux Pier records them:
    /// an orderly close while QUIC is still closing is a client that closed.
    #[test]
    fn the_service_records_a_deck_that_did_not_sign_in_once_as_linux_does() {
        use arcen_telemetry::lifecycle_fields::PreauthEnd;
        use arcen_transport::quic::ControlLaneEnd;
        let throttle: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(
            Box::new(arcen_session::auth_throttle::HostAuthThrottle::default()),
        );
        let source: std::net::IpAddr = "203.0.113.9".parse().unwrap();
        let mut gate = SignInGate::new(throttle, Some(source));
        let progress = gate.progress();
        assert_eq!(progress.get(), SignInProgress::Unanswered);
        assert_eq!(progress.deck_left(), None);
        let unanswered = SignInProgress::Unanswered;
        assert_eq!(
            before_sign_in_record(unanswered, Some(DeckLeft::Cleanly), None),
            Some(BeforeSignIn::Departed(
                "await_auth_response",
                PreauthEnd::ClientClosed
            )),
            "an orderly close at the prompt, QUIC still closing"
        );
        assert_eq!(
            before_sign_in_record(
                unanswered,
                Some(DeckLeft::Lane(ControlLaneEnd::ConnectionLost)),
                Some(&quinn::ConnectionError::TimedOut)
            ),
            Some(BeforeSignIn::Departed(
                "await_auth_response",
                PreauthEnd::ConnectionLost
            ))
        );
        assert_eq!(
            before_sign_in_record(
                unanswered,
                Some(DeckLeft::BeforePrompt),
                Some(&quinn::ConnectionError::TimedOut)
            ),
            Some(BeforeSignIn::Departed(
                "send_auth_request",
                PreauthEnd::ConnectionLost
            )),
            "the prompt could not be sent: the Deck had gone"
        );
        assert_eq!(
            before_sign_in_record(unanswered, Some(DeckLeft::ServiceOnlyMessage), None),
            Some(BeforeSignIn::Failed(
                "await_auth_response",
                "protocol_error"
            )),
            "a service-only message from the Deck is a failed sign-in, never silence"
        );
        assert_eq!(
            before_sign_in_record(
                unanswered,
                Some(DeckLeft::Lane(ControlLaneEnd::Malformed)),
                Some(&quinn::ConnectionError::Reset)
            ),
            Some(BeforeSignIn::Failed(
                "await_auth_response",
                "protocol_error"
            )),
            "no session record is a failed sign-in even once the connection closed"
        );
        assert_eq!(
            before_sign_in_record(
                unanswered,
                Some(DeckLeft::Lane(ControlLaneEnd::Failed)),
                None
            ),
            Some(BeforeSignIn::Failed(
                "await_auth_response",
                "transport_error"
            ))
        );
        assert_eq!(
            before_sign_in_record(unanswered, None, Some(&quinn::ConnectionError::TimedOut)),
            None,
            "the agent's side ended first: the agent records it"
        );
        gate.deck_left(DeckLeft::Lane(ControlLaneEnd::Malformed));
        assert_eq!(
            progress.deck_left(),
            Some(DeckLeft::Lane(ControlLaneEnd::Malformed))
        );
        let ask = r#"{"type":"auth_response","method":"pam","username":"u","credential":"c","screen_width":1,"screen_height":1}"#;
        assert_eq!(gate.on_deck_text(ask), DeckVerdict::Forward);
        assert_eq!(progress.get(), SignInProgress::Answered);
        assert_eq!(
            before_sign_in_record(progress.get(), Some(DeckLeft::Cleanly), None),
            None,
            "a Deck that answered is the agent's to record"
        );
        assert_eq!(
            before_sign_in_record(SignInProgress::Throttled, None, None),
            Some(BeforeSignIn::Throttled)
        );
    }

    #[test]
    fn the_service_reads_only_the_switch_capability_and_never_forwards_a_candidate() {
        use arcen_protocol::messages::AuthResponse;
        let response = |switch| {
            serde_json::to_string(
                &AuthResponse::password("someone", "secret").with_account_switch_v1(switch),
            )
            .expect("encode")
        };
        assert_eq!(account_switch_request(&response(true)), Some(true));
        assert_eq!(account_switch_request(&response(false)), Some(false));
        assert_eq!(account_switch_request(r#"{"type":"client_hello"}"#), None);
        let candidate = serde_json::to_string(&AgentMessage::SwitchCandidate {
            uid: 502,
            user: "someone".to_owned(),
            logout_route: true,
        })
        .expect("encode");
        assert_eq!(
            switch_candidate(&candidate),
            Some((502, "someone".to_owned(), true))
        );
        assert_eq!(switch_candidate(r#"{"type":"auth_result"}"#), None);
        // A Deck can never forge the service's request to sign out.
        assert!(ServiceMessage::is_service_type("sign_out"));
    }

    #[test]
    fn the_password_is_kept_only_for_a_change_of_account_the_pier_offers() {
        use arcen_protocol::messages::AuthResponse;
        let response = |switch| {
            serde_json::to_string(
                &AuthResponse::password("someone", "secret").with_account_switch_v1(switch),
            )
            .expect("encode")
        };
        // The route off, or a Deck that cannot confirm: nothing is kept,
        // and the Deck's capability is still read.
        let mut credentials = SwitchCredentials::default();
        assert_eq!(credentials.on_deck_text(&response(true), false), Some(true));
        assert!(credentials.take().is_none());
        assert_eq!(
            credentials.on_deck_text(&response(false), true),
            Some(false)
        );
        assert!(credentials.take().is_none());
        assert_eq!(
            credentials.on_deck_text(r#"{"type":"client_hello"}"#, true),
            None
        );
        assert!(credentials.take().is_none());
        // Kept for a possible change of account, gone once the sign-in
        // ended another way.
        assert_eq!(credentials.on_deck_text(&response(true), true), Some(true));
        credentials.release();
        assert!(credentials.take().is_none());
        assert_eq!(credentials.on_deck_text(&response(true), true), Some(true));
        assert!(
            credentials
                .take()
                .is_some_and(|kept| kept.contains("secret"))
        );
        assert!(credentials.take().is_none());
    }

    #[test]
    fn an_older_deck_never_sees_a_code_that_came_with_the_switch() {
        use arcen_session::session_handover::HandoverRefusal;
        let message =
            |refusal, switch| {
                serde_json::from_str::<arcen_protocol::messages::AuthResult>(
                    &handover_refusal_result(refusal, switch, Some("alice")),
                )
                .expect("auth_result")
                .message
            };
        assert!(message(HandoverRefusal::SigningOut, true).starts_with("console_signing_out"));
        assert!(message(HandoverRefusal::SigningOut, false).starts_with("console_session_changed"));
        assert!(
            message(HandoverRefusal::SwitchInProgress, true)
                .starts_with("console_switch_in_progress")
        );
        // Another account's session is named, as this Pier always did.
        let other = message(HandoverRefusal::PierCannotSignOut, true);
        assert!(other.starts_with("console_other_user: alice"), "{other}");
        assert!(
            message(HandoverRefusal::AttachmentUnknown, false).starts_with("console_other_user:")
        );
    }

    #[test]
    fn only_a_refused_credential_counts_against_a_sign_in() {
        use arcen_session::auth_throttle::AttemptOutcome;
        let result = |success, setup, message: String| arcen_protocol::messages::AuthResult {
            msg_type: arcen_protocol::messages::AUTH_RESULT.to_owned(),
            success,
            message,
            resume_grant: None,
            resume_window_secs: None,
            resumed: false,
            error_code: None,
            session_setup_failed: setup,
            status_token: None,
        };
        use crate::auth::AuthFailure;
        assert_eq!(
            sign_in_outcome(&result(true, false, "Authenticated".into())),
            AttemptOutcome::Accepted
        );
        // A session the host could not start: the password was right.
        assert_eq!(
            sign_in_outcome(&result(false, true, "video_request_refused: x".into())),
            AttemptOutcome::Accepted
        );
        for counted in [
            AuthFailure::InvalidCredentials,
            AuthFailure::AccountNotPermitted,
        ] {
            assert_eq!(
                sign_in_outcome(&result(false, false, counted.to_string())),
                AttemptOutcome::Refused
            );
        }
        for not_counted in [
            AuthFailure::PolicyUnavailable,
            AuthFailure::SignInServiceUnavailable,
            AuthFailure::NotConsoleOwner,
            AuthFailure::HostBusy,
            AuthFailure::HostLockRefused,
            AuthFailure::HostStillEnding,
            AuthFailure::TooManyAttempts,
        ] {
            assert_eq!(
                sign_in_outcome(&result(false, false, not_counted.to_string())),
                AttemptOutcome::Undecided
            );
        }
    }

    #[test]
    fn the_refine_lane_is_granted_only_to_a_deck_asking_for_ycbcr_tiles() {
        let ask = |domains: &str| {
            format!(
                r#"{{"type":"auth_response","username":"u","password":"p","lossless_refine_v1":{{"domains":{domains},"codecs":["delta-zstd1"]}}}}"#
            )
        };
        assert!(asks_for_ycbcr_refinement(&ask(r#"["rgb","ycbcr"]"#)));
        assert!(!asks_for_ycbcr_refinement(&ask(r#"["rgb"]"#)));
        assert!(!asks_for_ycbcr_refinement(
            r#"{"type":"auth_response","username":"u","password":"p"}"#
        ));
        assert!(!asks_for_ycbcr_refinement(
            &ask(r#"["ycbcr"]"#).replace("auth_response", "client_hello")
        ));
    }

    fn scratch_socket(name: &str) -> PathBuf {
        // Short: a Unix socket path is limited to about a hundred bytes.
        PathBuf::from(format!(
            "/tmp/arcen-relay-{}-{name}.sock",
            std::process::id()
        ))
    }

    /// A Deck, the service's listener and a fake agent behind the relay.
    struct LaneRig {
        deck: arcen_transport::quic::LaneConnection,
        deck_control: arcen_transport::quic::SessionLane,
        agent: tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
        _endpoints: (crate::net::Listener, quinn::Endpoint),
        dir: PathBuf,
        silence: Arc<std::sync::atomic::AtomicBool>,
        /// The task running the relay, for a test that cancels it.
        relay: tokio::task::JoinHandle<()>,
    }

    async fn lane_rig(name: &str) -> LaneRig {
        lane_rig_with(name, false).await
    }

    async fn lane_rig_with(name: &str, path_signal: bool) -> LaneRig {
        lane_rig_relayed(name, path_signal, None, None).await
    }

    /// [`lane_rig_with`], relayed as the service relays a Deck: as
    /// `session` of `registry`, with its part in a change of account.
    async fn lane_rig_relayed(
        name: &str,
        path_signal: bool,
        relayed: Option<(Arc<AgentRegistry>, u64)>,
        gate: Option<SignInGate>,
    ) -> LaneRig {
        let relayed = relayed.map(|(registry, session)| {
            (
                session,
                HandoverRelay {
                    registry,
                    agent_uid: None,
                    connection: session,
                    peer: "203.0.113.7:50000".to_owned(),
                    replay: None,
                },
            )
        });
        lane_rig_handover(name, path_signal, relayed, gate).await
    }

    /// [`lane_rig_relayed`], with the service's whole part in a change of
    /// account: the agent's account and any credentials given again.
    async fn lane_rig_handover(
        name: &str,
        path_signal: bool,
        relayed: Option<(u64, HandoverRelay)>,
        gate: Option<SignInGate>,
    ) -> LaneRig {
        lane_rig_wired(name, path_signal, relayed, gate, None, false).await
    }

    /// [`lane_rig_handover`], with the Deck's side of the wire under the
    /// test's hand: `idle` is a short QUIC idle timeout the Deck proposes
    /// (the transport takes the lower of the two), and `blackhole` routes
    /// the Deck through a UDP forwarder the test can silence, so the Deck
    /// goes quiet without closing.
    /// A Deck connected to a Pier over loopback QUIC, before anything relays it.
    #[allow(clippy::type_complexity)]
    async fn lane_rig_connected(
        name: &str,
        idle: Option<Duration>,
        blackhole: bool,
    ) -> (
        arcen_transport::quic::SessionLaneSocket,
        arcen_transport::quic::LaneConnection,
        arcen_transport::quic::SessionLane,
        (crate::net::Listener, quinn::Endpoint),
        PathBuf,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        lane_rig_connected_for(
            name,
            idle,
            blackhole,
            arcen_protocol::lanes::LanePurpose::Session,
        )
        .await
    }

    /// [`lane_rig_connected`] for a Deck whose opening preface states `purpose`.
    async fn lane_rig_connected_for(
        name: &str,
        idle: Option<Duration>,
        blackhole: bool,
        purpose: arcen_protocol::lanes::LanePurpose,
    ) -> (
        arcen_transport::quic::SessionLaneSocket,
        arcen_transport::quic::LaneConnection,
        arcen_transport::quic::SessionLane,
        (crate::net::Listener, quinn::Endpoint),
        PathBuf,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        use arcen_protocol::lanes::LaneEndpoint;
        arcen_transport::tls::install_default_provider();
        let dir = std::env::current_dir()
            .expect("current dir")
            .join("target")
            .join(format!("arcen-relay-lanes-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test dir");
        let key_pair = rcgen::KeyPair::generate().expect("key");
        let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
            .expect("params")
            .self_signed(&key_pair)
            .expect("cert");
        std::fs::write(dir.join("host.crt"), certificate.pem()).expect("write cert");
        std::fs::write(dir.join("host.key"), key_pair.serialize_pem()).expect("write key");
        std::fs::set_permissions(
            dir.join("host.key"),
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
        )
        .expect("key mode");
        let listener = crate::net::Listener::bind(
            "127.0.0.1:0".parse().expect("addr"),
            crate::net::server_config(&dir.join("host.crt"), &dir.join("host.key"))
                .expect("config"),
        )
        .expect("listener");
        let address = listener.local_addr().expect("address");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.der().clone()).expect("root");
        let mut crypto =
            rustls::ClientConfig::builder_with_provider(arcen_transport::tls::crypto_provider())
                .with_safe_default_protocol_versions()
                .expect("versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
        crypto.alpn_protocols = vec![arcen_transport::quic::DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
        let mut client_config = quinn::ClientConfig::new(Arc::new(
            arcen_transport::quic::client_crypto(crypto).expect("crypto"),
        ));
        let mut deck_transport = arcen_transport::quic::lane_transport_config(
            &arcen_transport::BoundedTransportPolicy::default(),
            LaneEndpoint::Deck,
        );
        if let Some(idle) = idle {
            deck_transport.max_idle_timeout(Some(idle.try_into().expect("idle timeout")));
        }
        client_config.transport_config(Arc::new(deck_transport));
        let silence = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let address = if blackhole {
            forward_udp(address, silence.clone()).await
        } else {
            address
        };
        let client = quinn::Endpoint::client("127.0.0.1:0".parse().expect("addr")).expect("client");
        let connect = arcen_transport::quic::connect_session_lanes(
            arcen_transport::quic::DirectQuicDialParams {
                endpoint: client.clone(),
                client_config,
                remote_addr: address,
                server_name: "localhost",
            },
            arcen_transport::quic::LaneRuntimeConfig::new(LaneEndpoint::Deck).with_purpose(purpose),
        );
        let (accepted, connected) = tokio::join!(listener.accept_raw(), connect);
        let (pier, _peer) = accepted.expect("accept");
        let (deck, deck_control) = connected.expect("connect");
        (pier, deck, deck_control, (listener, client), dir, silence)
    }

    async fn lane_rig_wired(
        name: &str,
        path_signal: bool,
        relayed: Option<(u64, HandoverRelay)>,
        gate: Option<SignInGate>,
        idle: Option<Duration>,
        blackhole: bool,
    ) -> LaneRig {
        let (pier, deck, deck_control, endpoints, dir, silence) =
            lane_rig_connected(name, idle, blackhole).await;
        let (agent_end, relay_end) = tokio::io::duplex(64 * 1024);
        let relay_task = match relayed {
            None => {
                let relay = relay_lanes_gated(pier, relay_end, 1, None, path_signal, false, gate);
                tokio::spawn(async move {
                    let _ = relay.await;
                })
            }
            Some((session, handover)) => tokio::spawn(async move {
                let _ = relay_lanes_handover(
                    pier,
                    relay_end,
                    session,
                    None,
                    path_signal,
                    false,
                    gate,
                    Some(handover),
                )
                .await;
            }),
        };
        let agent = tokio_tungstenite::WebSocketStream::from_raw_socket(
            agent_end,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        LaneRig {
            deck,
            deck_control,
            agent,
            _endpoints: endpoints,
            dir,
            silence,
            relay: relay_task,
        }
    }

    /// A UDP forwarder between a Deck and the Pier that drops every packet
    /// once `silence` is set: a Deck that vanished without a close.
    async fn forward_udp(
        pier: std::net::SocketAddr,
        silence: Arc<std::sync::atomic::AtomicBool>,
    ) -> std::net::SocketAddr {
        use std::sync::atomic::Ordering::Relaxed;
        let front = Arc::new(
            tokio::net::UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("front"),
        );
        let back = Arc::new(
            tokio::net::UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("back"),
        );
        let address = front.local_addr().expect("front address");
        let deck = Arc::new(std::sync::Mutex::new(None));
        let (up_front, up_back, up_silence, up_deck) =
            (front.clone(), back.clone(), silence.clone(), deck.clone());
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 65_536];
            while let Ok((len, from)) = up_front.recv_from(&mut buffer).await {
                *up_deck.lock().expect("deck") = Some(from);
                if !up_silence.load(Relaxed) {
                    let _ = up_back.send_to(&buffer[..len], pier).await;
                }
            }
        });
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 65_536];
            while let Ok((len, _)) = back.recv_from(&mut buffer).await {
                let to = *deck.lock().expect("deck");
                if let (Some(to), false) = (to, silence.load(Relaxed)) {
                    let _ = front.send_to(&buffer[..len], to).await;
                }
            }
        });
        address
    }

    /// The Deck answers the sign-in, and the agent reads the answer.
    async fn deck_answers(rig: &mut LaneRig) {
        use futures_util::StreamExt as _;
        rig.deck_control
            .sender
            .send(arcen_transport::quic::session_record_bytes(
                &arcen_protocol::lanes::SessionRecord::Text(
                    r#"{"type":"auth_response","method":"pam","username":"alice","credential":"secret","screen_width":1,"screen_height":1}"#
                        .to_owned(),
                ),
            ))
            .await
            .expect("auth_response");
        let answer = tokio::time::timeout(Duration::from_secs(5), rig.agent.next())
            .await
            .expect("in time");
        assert!(
            matches!(
                &answer,
                Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text)))
                    if text.contains("auth_response")
            ),
            "{answer:?}"
        );
    }

    async fn deck_text(rig: &mut LaneRig) -> String {
        match tokio::time::timeout(
            Duration::from_secs(5),
            rig.deck_control.reader.next_record(),
        )
        .await
        .expect("in time")
        .expect("record")
        {
            arcen_protocol::lanes::SessionRecord::Text(text) => text,
            other => panic!("expected text, got {other:?}"),
        }
    }

    fn video(keyframe: bool) -> Vec<u8> {
        use arcen_protocol::wire::{
            ChromaSubsampling, FrameType, VIDEO_KEYFRAME_FLAG, VideoCodec, VideoHeader,
            encode_video_header,
        };
        let mut frame = encode_video_header(VideoHeader {
            frame_type: FrameType::VideoH265,
            codec: VideoCodec::H265,
            chroma: ChromaSubsampling::Yuv420,
            flags: if keyframe { VIDEO_KEYFRAME_FLAG } else { 0 },
            timestamp_ms: 0,
            monitor_id: 0,
            topology_generation: 0,
            stream_epoch: 0,
        });
        frame.resize(frame.len() + 256 * 1024, 0x42);
        frame
    }

    /// Every Deck-side end the relay can note survives its stored code and,
    /// before an answer, is recorded: none is silent.
    #[test]
    fn every_deck_side_end_before_an_answer_is_recorded() {
        use arcen_transport::quic::ControlLaneEnd;
        for left in [
            DeckLeft::Cleanly,
            DeckLeft::Lane(ControlLaneEnd::ConnectionLost),
            DeckLeft::Lane(ControlLaneEnd::Malformed),
            DeckLeft::Lane(ControlLaneEnd::Failed),
            DeckLeft::BeforePrompt,
            DeckLeft::ServiceOnlyMessage,
        ] {
            assert_eq!(DeckLeft::of(left.code()), Some(left));
            assert!(
                before_sign_in_record(SignInProgress::Unanswered, Some(left), None).is_some(),
                "{left:?}"
            );
        }
    }

    /// Every way the Deck's side ends the relay before an answer leaves a
    /// record: a service-only message from an unauthenticated Deck ends its
    /// sign-in as a failed one, never silently (#632 B3). A message the
    /// agent could read as a service message although its type is not one
    /// (a repeated `type`, whose last one a JSON tree keeps; an array, which
    /// a tagged enum reads by its first element) is refused the same way,
    /// and the agent never sees any of them (#753 review).
    #[tokio::test]
    async fn a_deck_that_sends_a_service_only_message_before_signing_in_is_recorded() {
        use arcen_protocol::lanes::SessionRecord;
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;
        let throttle: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(
            Box::new(arcen_session::auth_throttle::HostAuthThrottle::default()),
        );
        for (name, forged) in [
            ("service-only", r#"{"type":"path_signal","session":1}"#),
            (
                "service-duplicate",
                r#"{"type":"health_ping","type":"video_released","session":1,"released":99}"#,
            ),
            ("service-array", r#"["video_released",1,99]"#),
        ] {
            let gate = SignInGate::new(throttle, Some("203.0.113.10".parse().unwrap()));
            let progress = gate.progress();
            let mut rig = lane_rig_relayed(name, false, None, Some(gate)).await;
            rig.agent
                .send(Message::Text(
                    r#"{"type":"auth_request","auth_methods":["pam"]}"#.into(),
                ))
                .await
                .expect("auth_request");
            assert!(deck_text(&mut rig).await.contains("auth_request"));
            rig.deck_control
                .sender
                .send(arcen_transport::quic::session_record_bytes(
                    &SessionRecord::Text(forged.to_owned()),
                ))
                .await
                .expect("send");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while progress.deck_left().is_none() && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(
                progress.deck_left(),
                Some(DeckLeft::ServiceOnlyMessage),
                "{name}"
            );
            assert_eq!(
                before_sign_in_record(progress.get(), progress.deck_left(), None),
                Some(BeforeSignIn::Failed(
                    "await_auth_response",
                    "protocol_error"
                ))
            );
            let to_agent = tokio::time::timeout(Duration::from_secs(5), rig.agent.next()).await;
            assert!(
                !matches!(&to_agent, Ok(Some(Ok(Message::Text(text)))) if text.as_str() == forged),
                "{name} reached the agent"
            );
            let _ = std::fs::remove_dir_all(&rig.dir);
        }
    }

    /// The lanes are granted only after a successful sign-in: an agent
    /// that sends `server_hello` without one, or after a refused one, gets
    /// no grant, the Deck gets no hello and no lane, and the relay ends
    /// (#712 R5-07).
    #[tokio::test]
    async fn a_hello_before_an_admitted_sign_in_grants_nothing() {
        use arcen_protocol::lanes::LaneRole;
        use futures_util::SinkExt as _;
        use tokio_tungstenite::tungstenite::Message;
        for (name, before) in [
            ("hello-first", None),
            (
                "hello-after-refusal",
                Some(r#"{"type":"auth_result","success":false,"message":"no"}"#),
            ),
        ] {
            let mut rig = lane_rig(name).await;
            rig.agent
                .send(Message::Text(
                    r#"{"type":"auth_request","auth_methods":["pam"]}"#.into(),
                ))
                .await
                .expect("auth_request");
            assert!(deck_text(&mut rig).await.contains("auth_request"));
            if let Some(refused) = before {
                rig.agent
                    .send(Message::Text(refused.into()))
                    .await
                    .expect("auth_result");
                assert!(deck_text(&mut rig).await.contains("auth_result"));
            }
            rig.agent
                .send(Message::Text(r#"{"type":"server_hello"}"#.into()))
                .await
                .expect("server_hello");
            let next = tokio::time::timeout(
                Duration::from_secs(5),
                rig.deck_control.reader.next_record(),
            )
            .await
            .expect("the relay ends in time");
            assert!(
                !matches!(&next, Ok(arcen_protocol::lanes::SessionRecord::Text(_))),
                "{name}: the Deck was sent {next:?}"
            );
            assert!(
                rig.deck.open_lane(LaneRole::InputCursor).await.is_err(),
                "{name}"
            );
            let _ = std::fs::remove_dir_all(&rig.dir);
        }
    }

    /// With the service checking the sign-in, an agent's success counts
    /// only after the service issued its grant for this attachment: an
    /// agent that reports one without it gets no admission and no lanes,
    /// and the Deck never sees the success (b1 review B-02).
    #[tokio::test]
    async fn a_checking_relay_grants_nothing_for_an_unearned_success() {
        use arcen_protocol::lanes::LaneRole;
        use futures_util::SinkExt as _;
        use tokio_tungstenite::tungstenite::Message;
        let throttle: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(
            Box::new(arcen_session::auth_throttle::HostAuthThrottle::default()),
        );
        let gate = SignInGate::new(throttle, Some("203.0.113.13".parse().unwrap()))
            .serving(Some(ServedBy::new(501, Some("alice".to_owned()))))
            .checking(true, true);
        let mut rig = lane_rig_relayed("unearned", false, None, Some(gate)).await;
        rig.agent
            .send(Message::Text(
                r#"{"type":"auth_request","auth_methods":["pam"]}"#.into(),
            ))
            .await
            .expect("auth_request");
        assert!(deck_text(&mut rig).await.contains("auth_request"));
        rig.agent
            .send(Message::Text(
                r#"{"type":"auth_result","success":true}"#.into(),
            ))
            .await
            .expect("auth_result");
        let _ = rig
            .agent
            .send(Message::Text(r#"{"type":"server_hello"}"#.into()))
            .await;
        let next = tokio::time::timeout(
            Duration::from_secs(5),
            rig.deck_control.reader.next_record(),
        )
        .await
        .expect("the relay ends in time");
        assert!(
            !matches!(&next, Ok(arcen_protocol::lanes::SessionRecord::Text(_))),
            "the Deck was sent {next:?}"
        );
        assert!(rig.deck.open_lane(LaneRole::InputCursor).await.is_err());
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    /// An agent accepts only a sign-in the Deck answered on this
    /// connection: a success before any `auth_response` gets no lanes, and
    /// the Deck never sees it (b1 re-review R3-10).
    #[tokio::test]
    async fn an_agent_accepts_no_sign_in_the_deck_never_answered() {
        use arcen_protocol::lanes::LaneRole;
        use futures_util::SinkExt as _;
        use tokio_tungstenite::tungstenite::Message;
        let mut rig = lane_rig("unanswered").await;
        rig.agent
            .send(Message::Text(
                r#"{"type":"auth_request","auth_methods":["pam"]}"#.into(),
            ))
            .await
            .expect("auth_request");
        assert!(deck_text(&mut rig).await.contains("auth_request"));
        for text in [
            r#"{"type":"auth_result","success":true}"#,
            r#"{"type":"server_hello"}"#,
        ] {
            let _ = rig.agent.send(Message::Text(text.into())).await;
        }
        let next = tokio::time::timeout(
            Duration::from_secs(5),
            rig.deck_control.reader.next_record(),
        )
        .await
        .expect("the relay ends in time");
        assert!(
            !matches!(&next, Ok(arcen_protocol::lanes::SessionRecord::Text(_))),
            "the Deck was sent {next:?}"
        );
        assert!(rig.deck.open_lane(LaneRole::InputCursor).await.is_err());
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    /// A lane attachment is the transport's grant: one the agent sends,
    /// before or after the Deck's attachment, ends the relay and never
    /// reaches the Deck (b1 re-review R3-12).
    #[tokio::test]
    async fn the_agent_never_grants_the_deck_a_lane_attachment() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;
        let forged = r#"{"type":"lane_attachment","lane_protocol_version":1,"generation":99}"#;
        for (name, attached) in [("forged-grant-early", false), ("forged-grant-late", true)] {
            let mut rig = lane_rig(name).await;
            rig.agent
                .send(Message::Text(
                    r#"{"type":"auth_request","auth_methods":["pam"]}"#.into(),
                ))
                .await
                .expect("auth_request");
            assert!(deck_text(&mut rig).await.contains("auth_request"));
            if attached {
                deck_answers(&mut rig).await;
                for text in [
                    r#"{"type":"auth_result","success":true}"#,
                    r#"{"type":"server_hello"}"#,
                ] {
                    rig.agent
                        .send(Message::Text(text.into()))
                        .await
                        .expect("agent control");
                }
                assert!(deck_text(&mut rig).await.contains("auth_result"));
                let grant = deck_text(&mut rig).await;
                arcen_transport::quic::accept_attachment(
                    &rig.deck,
                    &serde_json::from_str(&grant).expect("grant"),
                )
                .expect("accepted");
                assert!(deck_text(&mut rig).await.contains("server_hello"));
            }
            let _ = rig.agent.send(Message::Text(forged.into())).await;
            loop {
                match tokio::time::timeout(Duration::from_secs(5), rig.agent.next()).await {
                    Ok(Some(Ok(_))) => {}
                    Ok(None | Some(Err(_))) => break,
                    Err(elapsed) => panic!("{name}: the relay did not end ({elapsed})"),
                }
            }
            let next = tokio::time::timeout(
                Duration::from_secs(2),
                rig.deck_control.reader.next_record(),
            )
            .await;
            assert!(
                !matches!(
                    &next,
                    Ok(Ok(arcen_protocol::lanes::SessionRecord::Text(text)))
                        if text.contains("lane_attachment")
                ),
                "{name}: the Deck was sent {next:?}"
            );
            std::fs::remove_dir_all(&rig.dir).ok();
        }
    }

    /// The relay decides on the agent's message by its decoded type and
    /// fields, as the Deck reads them, never on raw text: a success with an
    /// escaped type is a success, a type only named in another field is
    /// not, and a message readers disagree about is refused (b1 re-review
    /// R2-02). With the service checking, the shared admission refuses an
    /// ungranted success and any agent's change of account.
    #[test]
    fn a_checking_relay_refuses_what_only_its_own_check_may_claim() {
        use arcen_session::agent_relay::{ConnectionSignIn, SignInRefusal};
        let record = |text: &str| arcen_protocol::lanes::SessionRecord::Text(text.to_owned());
        let claim = |text: &str| agent_sign_in_claim(&record(text));
        let candidate = serde_json::to_string(&AgentMessage::SwitchCandidate {
            uid: 502,
            user: "bob".to_owned(),
            logout_route: false,
        })
        .unwrap();
        assert_eq!(claim(&candidate), AgentSignInClaim::SwitchCandidate);
        for success in [
            r#"{"type":"auth_result","success":true}"#,
            r#"{"type":"auth\u005fresult","success":true}"#,
            r#"{"success":true,"type":"auth_result","message":"auth_request"}"#,
        ] {
            assert_eq!(claim(success), AgentSignInClaim::Accepted, "{success}");
        }
        for other in [
            r#"{"type":"auth_result","success":false,"message":"no"}"#,
            r#"{"type":"health_ping","note":"auth_result","success":true}"#,
            r#"{"kind":"auth_result","success":true}"#,
        ] {
            assert_eq!(claim(other), AgentSignInClaim::Other, "{other}");
        }
        // An `auth_result` the Deck cannot read is never forwarded as
        // something else (b1 re-review R3-11).
        for malformed in [
            r#"{"type":"auth_result","success":"true"}"#,
            r#"{"type":"auth_result","message":"Authenticated"}"#,
            r#"{"type":"auth\u005fresult","success":1}"#,
        ] {
            assert_eq!(claim(malformed), AgentSignInClaim::Malformed, "{malformed}");
        }
        for ambiguous in [
            r#"{"type":"auth_result","type":"auth_result","success":true}"#,
            r#"["auth_result",true]"#,
        ] {
            assert_eq!(claim(ambiguous), AgentSignInClaim::Ambiguous, "{ambiguous}");
        }
        let mut checked = ConnectionSignIn::new(true, false);
        assert_eq!(checked.deck_answer(), Ok(()));
        assert_eq!(
            checked.agent_claim(claim(r#"{"type":"auth\u005fresult","success":true}"#)),
            Err(SignInRefusal::UngrantedAcceptance)
        );
        assert_eq!(
            checked.agent_claim(claim(&candidate)),
            Err(SignInRefusal::UnprovedSwitch)
        );
        checked.grant_issued();
        assert_eq!(
            checked.agent_claim(claim(r#"{"type":"auth_result","success":true}"#)),
            Ok(())
        );
        // The default path is the agent's own check, once the Deck answered.
        let mut unchecked = ConnectionSignIn::new(false, false);
        assert_eq!(
            unchecked.agent_claim(claim(&candidate)),
            Err(SignInRefusal::UnansweredClaim)
        );
        assert_eq!(unchecked.deck_answer(), Ok(()));
        assert_eq!(unchecked.agent_claim(claim(&candidate)), Ok(()));
        assert_eq!(
            unchecked.agent_claim(claim(r#"["auth_result",true]"#)),
            Err(SignInRefusal::AmbiguousMessage)
        );
        assert_eq!(
            unchecked.agent_claim(claim(r#"{"type":"auth_result","success":"true"}"#)),
            Err(SignInRefusal::MalformedResult)
        );
    }

    /// The relay without sign-in is a harness path: no product code calls
    /// it, and no module but the relay and the listener names it.
    #[test]
    fn no_product_path_grants_lanes_without_a_sign_in() {
        for (name, source) in [
            ("main.rs", include_str!("main.rs")),
            ("session.rs", include_str!("session.rs")),
            ("stream.rs", include_str!("stream.rs")),
        ] {
            assert!(!source.contains("without_sign_in"), "{name}");
        }
        let net = include_str!("net.rs");
        assert_eq!(net.matches("relay_lanes_without_sign_in(").count(), 1);
    }

    /// A Deck answers once per connection: an `auth_response` it sends after
    /// the attachment, with its type escaped or not, ends the relay and
    /// never reaches the agent (b1 re-review R2-03).
    #[tokio::test]
    async fn a_sign_in_after_the_attachment_never_reaches_the_agent() {
        use arcen_protocol::lanes::SessionRecord;
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;
        let first = r#"{"type":"auth_response","method":"pam","username":"alice","credential":"first-secret","screen_width":1,"screen_height":1}"#;
        for (name, second) in [
            (
                "late-sign-in",
                r#"{"type":"auth_response","method":"pam","username":"bob","credential":"late-secret","screen_width":1,"screen_height":1}"#,
            ),
            (
                "late-sign-in-escaped",
                r#"{"type":"auth\u005fresponse","method":"pam","username":"bob","credential":"late-secret","screen_width":1,"screen_height":1}"#,
            ),
        ] {
            let mut rig = lane_rig(name).await;
            rig.agent
                .send(Message::Text(
                    r#"{"type":"auth_request","auth_methods":["pam"]}"#.into(),
                ))
                .await
                .expect("auth_request");
            assert!(deck_text(&mut rig).await.contains("auth_request"));
            rig.deck_control
                .sender
                .send(arcen_transport::quic::session_record_bytes(
                    &SessionRecord::Text(first.to_owned()),
                ))
                .await
                .expect("first answer");
            let answered = tokio::time::timeout(Duration::from_secs(5), rig.agent.next())
                .await
                .expect("in time");
            assert!(
                matches!(&answered, Some(Ok(Message::Text(text))) if text.contains("first-secret")),
                "{name}: {answered:?}"
            );
            rig.agent
                .send(Message::Text(
                    r#"{"type":"auth_result","success":true}"#.into(),
                ))
                .await
                .expect("auth_result");
            rig.agent
                .send(Message::Text(r#"{"type":"server_hello"}"#.into()))
                .await
                .expect("server_hello");
            assert!(deck_text(&mut rig).await.contains("auth_result"));
            let grant = deck_text(&mut rig).await;
            arcen_transport::quic::accept_attachment(
                &rig.deck,
                &serde_json::from_str(&grant).expect("grant"),
            )
            .expect("accepted");
            assert!(deck_text(&mut rig).await.contains("server_hello"));
            rig.deck_control
                .sender
                .send(arcen_transport::quic::session_record_bytes(
                    &SessionRecord::Text(second.to_owned()),
                ))
                .await
                .expect("second answer");
            loop {
                match tokio::time::timeout(Duration::from_secs(5), rig.agent.next()).await {
                    Ok(Some(Ok(Message::Text(text)))) => {
                        assert!(!text.contains("late-secret"), "{name} reached the agent");
                    }
                    Ok(Some(Ok(_))) => {}
                    Ok(None | Some(Err(_))) => break,
                    Err(elapsed) => panic!("{name}: the relay did not end ({elapsed})"),
                }
            }
            std::fs::remove_dir_all(&rig.dir).ok();
        }
    }

    #[tokio::test]
    async fn the_relay_grants_lanes_after_authentication_and_audio_outruns_a_stalled_video_lane() {
        use arcen_protocol::lanes::{LaneRole, SessionRecord};
        use arcen_transport::quic::{PeerLaneEvent, PeerLaneReader, SessionLane};
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;

        let mut rig = lane_rig("grant").await;
        rig.agent
            .send(Message::Text(
                r#"{"type":"auth_request","auth_methods":["pam"]}"#.into(),
            ))
            .await
            .expect("auth_request");
        assert!(deck_text(&mut rig).await.contains("auth_request"));
        // No lane exists before authentication: the attachment is not granted.
        assert!(rig.deck.open_lane(LaneRole::InputCursor).await.is_err());
        deck_answers(&mut rig).await;

        rig.agent
            .send(Message::Text(
                r#"{"type":"auth_result","success":true}"#.into(),
            ))
            .await
            .expect("auth_result");
        rig.agent
            .send(Message::Text(r#"{"type":"server_hello"}"#.into()))
            .await
            .expect("server_hello");
        assert!(deck_text(&mut rig).await.contains("auth_result"));
        let grant = deck_text(&mut rig).await;
        assert!(grant.contains("lane_attachment"), "{grant}");
        arcen_transport::quic::accept_attachment(
            &rig.deck,
            &serde_json::from_str(&grant).expect("grant"),
        )
        .expect("accepted");
        assert!(deck_text(&mut rig).await.contains("server_hello"));

        // Deck input reaches the agent on its own lane.
        let input = SessionLane::split(
            rig.deck
                .open_lane(LaneRole::InputCursor)
                .await
                .expect("input"),
        )
        .expect("session lane");
        input
            .sender
            .send(arcen_transport::quic::session_record_bytes(
                &SessionRecord::Text(r#"{"type":"key_event","key":4,"down":true}"#.to_owned()),
            ))
            .await
            .expect("key");
        let delivered = tokio::time::timeout(Duration::from_secs(5), rig.agent.next())
            .await
            .expect("in time")
            .expect("message")
            .expect("valid");
        assert!(matches!(&delivered, Message::Text(text) if text.contains("key_event")));

        // The Deck never reads video; audio still arrives, frame after frame.
        let mut audio = PeerLaneReader::new(&rig.deck, LaneRole::AudioOutput);
        rig.agent
            .send(Message::Binary(video(true)))
            .await
            .expect("video");
        for index in 0..120_u32 {
            rig.agent
                .send(Message::Binary(video(false)))
                .await
                .expect("video");
            if index % 6 == 0 {
                let mut frame =
                    arcen_protocol::wire::encode_audio_header(arcen_protocol::wire::AudioHeader {
                        codec: arcen_protocol::wire::AudioCodec::Opus,
                        timestamp_ms: index,
                    })
                    .to_vec();
                frame.extend_from_slice(&[7; 60]);
                rig.agent.send(Message::Binary(frame)).await.expect("audio");
                let event = loop {
                    match tokio::time::timeout(Duration::from_secs(2), audio.next())
                        .await
                        .expect("audio is not held behind video")
                        .expect("audio lane")
                    {
                        PeerLaneEvent::Frame(frame) => break frame,
                        PeerLaneEvent::Opened { .. } | PeerLaneEvent::Lost { .. } => {}
                    }
                };
                assert!(arcen_protocol::wire::is_audio_frame(&event));
            }
        }
        // The relay asked the agent for a keyframe after dropping video.
        let mut asked = false;
        while let Ok(Some(Ok(message))) =
            tokio::time::timeout(Duration::from_millis(500), rig.agent.next()).await
        {
            if matches!(&message, Message::Text(text) if text.contains("request_full_frame")) {
                asked = true;
                break;
            }
        }
        assert!(asked, "a dropped video frame must ask for a keyframe");
        std::fs::remove_dir_all(&rig.dir).ok();
    }

    /// What the service answers the agent of `rig` about `carrier`.
    async fn ask_incumbent(
        rig: &mut LaneRig,
        carrier: u64,
    ) -> arcen_session::session_admission::IncumbentProof {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;

        rig.agent
            .send(Message::Text(
                serde_json::to_string(&AgentMessage::IncumbentCheck { carrier }).expect("check"),
            ))
            .await
            .expect("check sent");
        let answer = tokio::time::timeout(Duration::from_secs(8), rig.agent.next())
            .await
            .expect("answered in time")
            .expect("message")
            .expect("valid");
        let Message::Text(answer) = answer else {
            panic!("text answer, got {answer:?}");
        };
        match serde_json::from_str::<ServiceMessage>(&answer).expect("service message") {
            ServiceMessage::IncumbentProof {
                carrier: answered,
                proof,
            } if answered == carrier => proof,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Credentials given again after a sign-out reach only the login
    /// window's agent, which runs as root: a person's agent attached in its
    /// place is never sent them, and the Deck is told to start again
    /// (#712 R5-03). The route is off today (`GRACEFUL_LOGOUT_ROUTE`).
    #[tokio::test]
    async fn saved_credentials_are_given_again_only_to_the_login_window() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;
        let stored = r#"{"type":"auth_response","method":"pam","username":"bob","credential":"secret","screen_width":1,"screen_height":1}"#;
        for (name, agent_uid) in [("resend-login-window", None), ("resend-person", Some(501))] {
            let registry = AgentRegistry::new(None, None);
            let handover = HandoverRelay {
                registry,
                agent_uid,
                connection: 1,
                peer: "203.0.113.7:50000".to_owned(),
                replay: Some(zeroize::Zeroizing::new(stored.to_owned())),
            };
            let mut rig = lane_rig_handover(name, false, Some((1, handover)), None).await;
            rig.agent
                .send(Message::Text(
                    r#"{"type":"auth_request","auth_methods":["pam"]}"#.into(),
                ))
                .await
                .expect("auth_request");
            let to_agent = tokio::time::timeout(Duration::from_secs(5), rig.agent.next())
                .await
                .expect("in time");
            if agent_uid.is_none() {
                let Some(Ok(Message::Text(text))) = to_agent else {
                    panic!("the login window's agent is given them: {to_agent:?}");
                };
                assert_eq!(text.as_str(), stored);
            } else {
                assert!(
                    !matches!(&to_agent, Some(Ok(Message::Text(text))) if text.contains("secret")),
                    "a person's agent was sent another account's password: {to_agent:?}"
                );
                let refused: arcen_protocol::messages::AuthResult =
                    serde_json::from_str(&deck_text(&mut rig).await).expect("auth_result");
                assert!(!refused.success);
            }
            std::fs::remove_dir_all(&rig.dir).ok();
        }
    }

    /// On a replayed sign-in the Deck has answered once: an `auth_response`
    /// it sends on that pass, before or after the agent's prompt, ends the
    /// relay and never reaches the agent, the login window's included,
    /// with the setting off too (b1 review B-03, its replay pass). The
    /// service builds that gate on every pass.
    #[tokio::test]
    async fn a_second_sign_in_on_a_replayed_pass_never_reaches_the_agent() {
        use arcen_protocol::lanes::SessionRecord;
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;
        let main = include_str!("main.rs");
        assert!(main.contains(".replayed(replay.is_some())"));
        assert!(!main.contains("replay.is_none().then"));
        let throttle: &'static arcen_session::auth_throttle::HostAuthThrottle = Box::leak(
            Box::new(arcen_session::auth_throttle::HostAuthThrottle::default()),
        );
        let stored = r#"{"type":"auth_response","method":"pam","username":"bob","credential":"secret","screen_width":1,"screen_height":1}"#;
        let second = r#"{"type":"auth_response","method":"pam","username":"carol","credential":"second-secret","screen_width":1,"screen_height":1}"#;
        let gate = |replayed| {
            SignInGate::new(throttle, Some("203.0.113.14".parse().unwrap()))
                .serving(None)
                .checking(false, true)
                .replayed(replayed)
        };
        assert_eq!(gate(true).on_deck_text(second), DeckVerdict::Close);
        assert_eq!(gate(true).progress().get(), SignInProgress::Answered);
        assert_eq!(gate(false).on_deck_text(second), DeckVerdict::Forward);
        for (name, prompted) in [("replay-unsolicited", false), ("replay-second", true)] {
            let handover = HandoverRelay {
                registry: AgentRegistry::new(None, None),
                agent_uid: None,
                connection: 1,
                peer: "203.0.113.14:50000".to_owned(),
                replay: Some(zeroize::Zeroizing::new(stored.to_owned())),
            };
            let mut rig =
                lane_rig_handover(name, false, Some((1, handover)), Some(gate(true))).await;
            if prompted {
                rig.agent
                    .send(Message::Text(
                        r#"{"type":"auth_request","auth_methods":["pam"]}"#.into(),
                    ))
                    .await
                    .expect("auth_request");
                let replayed = tokio::time::timeout(Duration::from_secs(5), rig.agent.next())
                    .await
                    .expect("in time");
                assert!(
                    matches!(&replayed, Some(Ok(Message::Text(text))) if text.as_str() == stored),
                    "{name}: {replayed:?}"
                );
            }
            rig.deck_control
                .sender
                .send(arcen_transport::quic::session_record_bytes(
                    &SessionRecord::Text(second.to_owned()),
                ))
                .await
                .expect("send");
            loop {
                match tokio::time::timeout(Duration::from_secs(5), rig.agent.next()).await {
                    Ok(Some(Ok(Message::Text(text)))) => {
                        assert!(!text.contains("second-secret"), "{name} reached the agent");
                    }
                    Ok(Some(Ok(_))) => {}
                    Ok(None | Some(Err(_))) | Err(_) => break,
                }
            }
            std::fs::remove_dir_all(&rig.dir).ok();
        }
    }

    #[tokio::test]
    async fn an_agent_learns_whether_the_deck_holding_its_slot_is_still_there() {
        use arcen_session::session_admission::IncumbentProof;
        use futures_util::SinkExt as _;
        use tokio_tungstenite::tungstenite::Message;

        let registry = AgentRegistry::new(None, None);
        // Sessions 1 and 2 relayed to the login window's agent, 3 to a
        // user's.
        for (session, uid) in [(1, 0), (2, 0), (3, 501)] {
            registry
                .active_sessions
                .lock()
                .expect("sessions")
                .insert(session, uid);
        }
        let mut holder =
            lane_rig_relayed("holder", false, Some((Arc::clone(&registry), 1)), None).await;
        let mut asker =
            lane_rig_relayed("asker", false, Some((Arc::clone(&registry), 2)), None).await;
        for rig in [&mut holder, &mut asker] {
            rig.agent
                .send(Message::Text(
                    r#"{"type":"auth_request","auth_methods":["pam"]}"#.into(),
                ))
                .await
                .expect("auth_request");
            assert!(deck_text(rig).await.contains("auth_request"));
        }
        // A live Deck is heard and left alone.
        assert_eq!(ask_incumbent(&mut asker, 1).await, IncumbentProof::Alive);
        assert!(holder.deck.connection().close_reason().is_none());
        // Never about itself, another account's session or one not relayed.
        assert_eq!(ask_incumbent(&mut asker, 2).await, IncumbentProof::Unknown);
        assert_eq!(ask_incumbent(&mut asker, 3).await, IncumbentProof::Unknown);
        assert_eq!(ask_incumbent(&mut asker, 99).await, IncumbentProof::Unknown);
        // A Deck that has gone is gone, and stays gone once its relay ended
        // while its agent may still be tearing the session down.
        holder
            .deck
            .connection()
            .close(quinn::VarInt::from_u32(0), b"left");
        assert_eq!(ask_incumbent(&mut asker, 1).await, IncumbentProof::Gone);
        registry.end_session(1);
        assert_eq!(ask_incumbent(&mut asker, 1).await, IncumbentProof::Gone);
        // The Deck saw none of it: its next message is its answer.
        asker
            .agent
            .send(Message::Text(
                r#"{"type":"auth_result","success":false,"message":"x"}"#.into(),
            ))
            .await
            .expect("auth_result");
        assert!(deck_text(&mut asker).await.contains("auth_result"));
        std::fs::remove_dir_all(&holder.dir).ok();
        std::fs::remove_dir_all(&asker.dir).ok();
    }

    /// GAP-055: an agent's committed health feeds the service's one
    /// `ServiceHealth` and is never the Deck's; a malformed report is the
    /// service's too and reads as unsettled.
    #[tokio::test]
    async fn an_agent_s_committed_health_reaches_the_service_and_not_the_deck() {
        use arcen_telemetry::HealthState;
        use futures_util::SinkExt as _;
        use tokio_tungstenite::tungstenite::Message;

        let registry = AgentRegistry::new(None, None);
        let mut rig = lane_rig_relayed(
            "committed-health",
            false,
            Some((Arc::clone(&registry), 1)),
            None,
        )
        .await;
        for text in [
            serde_json::to_string(&AgentMessage::CommittedHealth {
                committed: Some(HealthState::Degraded),
            })
            .expect("degraded"),
            serde_json::to_string(&AgentMessage::CommittedHealth {
                committed: Some(HealthState::Ok),
            })
            .expect("ok"),
            r#"{"type":"committed_health","committed":"bogus"}"#.to_owned(),
            r#"{"type":"auth_request","auth_methods":["pam"]}"#.to_owned(),
        ] {
            rig.agent
                .send(Message::Text(text))
                .await
                .expect("agent text");
        }
        // The Deck's first message is the sign-in prompt: none of the three
        // reports reached it, and all three were read before it.
        assert!(deck_text(&mut rig).await.contains("auth_request"));
        assert_eq!(
            registry.service_health().take(),
            Some(HealthState::Degraded)
        );
        assert_eq!(registry.service_health().take(), None);
        std::fs::remove_dir_all(&rig.dir).ok();
    }

    #[test]
    fn the_service_snapshot_reads_the_worst_committed_minute_and_starts_the_next() {
        use arcen_telemetry::HealthState;

        let registry = AgentRegistry::new(None, None);
        registry
            .service_health()
            .record(Some(HealthState::Critical));
        registry.service_health().record(Some(HealthState::Ok));
        // What the minute emits is a valid canonical snapshot.
        let fields = registry.service_health().take_snapshot_fields();
        assert!(
            arcen_telemetry::ValidatedLifecycleEvent::new(
                arcen_telemetry::LifecycleEventKind::HealthSnapshot,
                arcen_telemetry::CorrelationId::from_uuid_v4_bytes([3; 16]),
                fields,
            )
            .is_ok()
        );
        registry
            .service_health()
            .record(Some(HealthState::Degraded));
        registry.emit_service_health_snapshot();
        assert_eq!(registry.service_health().take(), None);
    }

    #[tokio::test]
    async fn the_deck_receives_the_agent_s_health_stats_with_the_service_s_path() {
        use futures_util::SinkExt as _;
        use tokio_tungstenite::tungstenite::Message;

        let mut rig = lane_rig_with("health", true).await;
        deck_answers(&mut rig).await;
        for text in [
            r#"{"type":"auth_result","success":true}"#,
            r#"{"type":"server_hello"}"#,
        ] {
            rig.agent
                .send(Message::Text(text.into()))
                .await
                .expect("agent control");
        }
        assert!(deck_text(&mut rig).await.contains("auth_result"));
        let grant = deck_text(&mut rig).await;
        arcen_transport::quic::accept_attachment(
            &rig.deck,
            &serde_json::from_str(&grant).expect("grant"),
        )
        .expect("accepted");
        assert!(deck_text(&mut rig).await.contains("server_hello"));
        let agent_stats = arcen_protocol::messages::HealthStatsMsg {
            frames_sent: 57,
            ..Default::default()
        };
        assert!(agent_stats.path.is_none(), "the agent cannot see the path");
        rig.agent
            .send(Message::Text(
                serde_json::to_string(&agent_stats).expect("json").into(),
            ))
            .await
            .expect("health_stats");
        let received: arcen_protocol::messages::HealthStatsMsg =
            serde_json::from_str(&deck_text(&mut rig).await).expect("health_stats");
        assert_eq!(received.frames_sent, 57);
        let path = received.path.expect("the service measured the path");
        assert!(path.congestion_control_token().is_some(), "{path:?}");
        assert!(path.rtt_us > 0 && path.sent_packets > 0, "{path:?}");
        std::fs::remove_dir_all(&rig.dir).ok();
    }

    #[tokio::test]
    async fn the_agent_hears_how_many_video_frames_the_relay_is_done_with() {
        use arcen_protocol::lanes::{LaneRole, SessionRecord};
        use arcen_transport::quic::{PeerLaneEvent, PeerLaneReader};
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;

        let mut rig = lane_rig("released").await;
        deck_answers(&mut rig).await;
        for text in [
            r#"{"type":"auth_result","success":true}"#,
            r#"{"type":"server_hello"}"#,
        ] {
            rig.agent
                .send(Message::Text(text.into()))
                .await
                .expect("agent control");
        }
        assert!(deck_text(&mut rig).await.contains("auth_result"));
        let grant = deck_text(&mut rig).await;
        arcen_transport::quic::accept_attachment(
            &rig.deck,
            &serde_json::from_str(&grant).expect("grant"),
        )
        .expect("accepted");
        assert!(deck_text(&mut rig).await.contains("server_hello"));
        let hello = serde_json::to_string(&arcen_protocol::messages::ClientHelloMsg::default())
            .expect("hello");
        rig.deck_control
            .sender
            .send(arcen_transport::quic::session_record_bytes(
                &SessionRecord::Text(hello),
            ))
            .await
            .expect("client_hello");
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), rig.agent.next())
                .await
                .expect("in time")
                .expect("message")
                .expect("valid");
            if matches!(&message, Message::Text(text) if is_client_hello(text)) {
                break;
            }
        }

        let mut video_lane = PeerLaneReader::new(&rig.deck, LaneRole::Video);
        rig.agent
            .send(Message::Binary(video(true)))
            .await
            .expect("video");
        loop {
            match tokio::time::timeout(Duration::from_secs(5), video_lane.next())
                .await
                .expect("video in time")
                .expect("video lane")
            {
                PeerLaneEvent::Frame(_) => break,
                PeerLaneEvent::Opened { .. } | PeerLaneEvent::Lost { .. } => {}
            }
        }
        let released = loop {
            let message = tokio::time::timeout(Duration::from_secs(5), rig.agent.next())
                .await
                .expect("a release report in time")
                .expect("message")
                .expect("valid");
            if let Message::Text(text) = message
                && let Ok(ServiceMessage::VideoReleased { released, .. }) =
                    serde_json::from_str::<ServiceMessage>(&text)
            {
                break released;
            }
        };
        assert_eq!(released, 1, "the one frame the relay sent into the lane");
        std::fs::remove_dir_all(&rig.dir).ok();
    }

    #[test]
    fn path_truth_waits_for_an_authenticated_session() {
        let hello = serde_json::to_string(&arcen_protocol::messages::ClientHelloMsg::default())
            .expect("hello");
        assert!(is_client_hello(&hello));
        // The Deck's credentials must reach the agent before anything else.
        assert!(!is_client_hello(
            r#"{"type":"auth_response","username":"client_hello"}"#
        ));
        assert!(!is_client_hello("not json client_hello"));
    }

    #[test]
    fn the_agent_is_the_installed_helper_or_the_sibling_bundle() {
        assert_eq!(
            expected_agent_program(Path::new(
                "/Applications/Arcen Pier.app/Contents/MacOS/arcen-pier-macos"
            )),
            Some(PathBuf::from(
                "/Library/PrivilegedHelperTools/Arcen Agent Helper.app/Contents/MacOS/arcen-agent-helper"
            ))
        );
        assert_eq!(
            expected_agent_program(Path::new(
                "/Users/dev/arcen/dist/macos/Arcen Pier.app/Contents/MacOS/arcen-pier-macos"
            )),
            Some(PathBuf::from(
                "/Users/dev/arcen/dist/macos/Arcen Agent Helper.app/Contents/MacOS/arcen-agent-helper"
            ))
        );
        assert_eq!(
            expected_agent_program(Path::new(
                "/Users/dev/arcen/target/release/arcen-pier-macos"
            )),
            None,
            "a build tree has no bundle to pin"
        );
    }

    #[test]
    fn this_process_path_is_readable() {
        let path = process_path(i32::try_from(std::process::id()).unwrap()).expect("own path");
        assert_eq!(
            path,
            std::env::current_exe().unwrap().canonicalize().unwrap()
        );
    }

    /// One account flooding the agent socket fills only its own places:
    /// the login window's agent and another account still register at once,
    /// and the flooding account's extra connections wait briefly, then are
    /// closed (#712 R5-22).
    #[tokio::test]
    async fn one_accounts_flood_cannot_keep_another_from_registering() {
        let gate = RegistrationGate::default();
        let mut held = Vec::new();
        for _ in 0..MAX_REGISTERING_PER_ACCOUNT {
            let (place, queued) = gate
                .queue(501)
                .expect("queued")
                .place()
                .await
                .expect("place");
            held.push((place, queued));
        }
        let mut waiting = Vec::new();
        for _ in 0..MAX_WAITING_PER_ACCOUNT {
            waiting.push(gate.queue(501).expect("a place to wait"));
        }
        assert!(
            gate.queue(501).is_none(),
            "the flood's next connection is closed at once"
        );
        for uid in [0, 502] {
            let started = tokio::time::Instant::now();
            assert!(
                gate.queue(uid).expect("queued").place().await.is_some(),
                "{uid}"
            );
            assert!(
                started.elapsed() < Duration::from_millis(100),
                "{uid} waited"
            );
        }
        // A waiting connection of the flooding account gives up in time.
        let started = tokio::time::Instant::now();
        assert!(waiting.pop().expect("waiting").place().await.is_none());
        assert!(started.elapsed() >= REGISTRATION_QUEUE_WAIT);
        // Places freed are taken again.
        held.pop();
        assert!(waiting.pop().expect("waiting").place().await.is_some());
    }

    /// An idle service forgets the sockets of agents that are gone, and
    /// keeps at most [`MAX_PARKED_PER_AGENT`] for one account's agents of
    /// one kind and [`MAX_PARKED`] in all (#712 R5-22).
    #[tokio::test]
    async fn parked_agents_are_bounded_and_forgotten_when_they_close() {
        let registry = AgentRegistry::new(None, None);
        let agent = |uid, kind| ParkedAgent {
            uid,
            kind,
            sequence: 1,
        };
        let mut peers = Vec::new();
        let mut park = |entry: ParkedAgent| {
            let (ours, theirs) = UnixStream::pair().expect("pair");
            registry.parked.lock().expect("parked").push(Parked {
                agent: entry,
                stream: ours,
                pid: None,
            });
            peers.push(theirs);
        };
        for _ in 0..MAX_PARKED_PER_AGENT {
            park(agent(501, DesktopSessionKind::User));
        }
        // One more of that account's agents is refused; another account's,
        // or its login window, is not.
        assert!(!registry.room_to_park(&agent(501, DesktopSessionKind::User)));
        assert!(registry.room_to_park(&agent(502, DesktopSessionKind::User)));
        assert!(registry.room_to_park(&agent(0, DesktopSessionKind::LoginWindow)));
        // The agents go away: their sockets are forgotten by the sweep,
        // without a Deck asking for one.
        peers.clear();
        // The runtime notices the closes, as the service's own does.
        tokio::time::sleep(Duration::from_millis(50)).await;
        registry.forget_closed();
        assert_eq!(registry.parked_count(), 0);
        assert!(registry.room_to_park(&agent(501, DesktopSessionKind::User)));
        // The bound over every account.
        let others: Vec<ParkedAgent> = (0..MAX_PARKED)
            .map(|index| {
                agent(
                    1_000 + u32::try_from(index).expect("small"),
                    DesktopSessionKind::User,
                )
            })
            .collect();
        assert!(!parked_within_bounds(
            others.iter(),
            &agent(501, DesktopSessionKind::User)
        ));
        // The login window's agent is never kept out by other accounts.
        assert!(parked_within_bounds(
            others.iter(),
            &agent(0, DesktopSessionKind::LoginWindow)
        ));
        assert!(parked_within_bounds(
            others[1..].iter(),
            &agent(501, DesktopSessionKind::User)
        ));
    }

    /// A service that requires release-signed agents registers a socket only
    /// once a proof of the nonce it gave that socket arrived, from the
    /// socket's own account; one proven for another account, or never, is
    /// refused and nothing is parked. An agent of another install is told
    /// so before any challenge (#712 R5-06). The proof's Mach half (the
    /// sender's signature in the kernel's audit trailer) needs a signed
    /// install: here the test records the proof itself.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_socket_registers_only_with_a_proof_of_its_own_nonce() {
        use arcen_session::agent_relay::IdentityNonce;
        // SAFETY: no arguments; reads this process's effective uid.
        let own = unsafe { libc::geteuid() };
        let path = scratch_socket("prove");
        let listener = AgentRegistry::bind(&path).expect("bind");
        let registry = AgentRegistry::new(None, None);
        registry.require_release_signed_agents();
        tokio::spawn(std::sync::Arc::clone(&registry).run(listener));
        let challenged = |path: PathBuf| async move {
            let mut stream = UnixStream::connect(&path).await.expect("connect");
            write_line(
                &mut stream,
                &AgentRegistration::new(DesktopSessionKind::User, "test"),
            )
            .await
            .expect("register");
            let ServiceMessage::ProveIdentity { nonce } =
                read_service_message(&mut stream).await.expect("challenge")
            else {
                panic!("not challenged");
            };
            (stream, IdentityNonce::parse_hex(&nonce).expect("nonce"))
        };

        // Proven by its own account: registered and parked.
        let (mut stream, nonce) = challenged(path.clone()).await;
        assert!(crate::agent_identity::record_proof(nonce, own));
        assert!(matches!(
            read_service_message(&mut stream).await.expect("answer"),
            ServiceMessage::Registered { .. }
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while registry.parked_count() == 0 {
            assert!(tokio::time::Instant::now() < deadline, "parked");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Another socket's nonce, or a proof by another account: refused.
        let (mut first, first_nonce) = challenged(path.clone()).await;
        let (mut second, second_nonce) = challenged(path.clone()).await;
        assert_ne!(first_nonce, second_nonce);
        assert!(crate::agent_identity::record_proof(
            second_nonce,
            own.wrapping_add(1)
        ));
        assert!(matches!(
            read_service_message(&mut second).await.expect("answer"),
            ServiceMessage::Refused { .. }
        ));
        // A proof never comes: refused when the registration's time is up.
        let started = tokio::time::Instant::now();
        assert!(matches!(
            read_service_message(&mut first).await.expect("answer"),
            ServiceMessage::Refused { .. }
        ));
        assert!(started.elapsed() <= REGISTRATION_TIMEOUT + Duration::from_secs(1));
        assert!(
            !crate::agent_identity::record_proof(first_nonce, own),
            "the nonce is gone"
        );
        assert_eq!(registry.parked_count(), 1);

        // An agent of another install hears so, unchallenged.
        let mut old = UnixStream::connect(&path).await.expect("connect");
        let mut line =
            serde_json::to_string(&AgentRegistration::new(DesktopSessionKind::User, "old"))
                .expect("encode");
        line = line.replace(
            &format!(
                "\"version\":{}",
                arcen_session::agent_relay::AGENT_RELAY_VERSION
            ),
            "\"version\":1",
        );
        old.write_all(format!("{line}\n").as_bytes())
            .await
            .expect("send");
        let ServiceMessage::Refused { reason } =
            read_service_message(&mut old).await.expect("answer")
        else {
            panic!("an old agent is refused");
        };
        assert!(
            arcen_session::agent_relay::refused_for_version(&reason),
            "{reason}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_parked_agent_receives_the_deck_stream_verbatim() {
        let path = scratch_socket("verbatim");
        let listener = AgentRegistry::bind(&path).expect("bind");
        let own = crate::auth::resolve_account(
            &std::env::var("USER").unwrap_or_else(|_| "root".to_owned()),
        )
        .map(|account| account.uid);
        let registry = AgentRegistry::new(None, None);
        tokio::spawn(std::sync::Arc::clone(&registry).run(listener));

        let agent_path = path.clone();
        let agent = tokio::spawn(async move {
            let AttachedDeck {
                mut stream, peer, ..
            } = park(&agent_path, DesktopSessionKind::User, own)
                .await
                .expect("park");
            let mut greeting = [0_u8; 5];
            stream.read_exact(&mut greeting).await.expect("read");
            stream.write_all(b"world").await.expect("write");
            (peer, greeting)
        });

        let uid = own.expect("own uid");
        let AttachedAgent {
            stream: mut offered,
            agent: parked,
            ..
        } = registry
            .attach(
                || ConsoleHolder::User(uid),
                "203.0.113.7:50000",
                Duration::from_secs(5),
            )
            .await
            .expect("attach");
        assert_eq!(parked.uid, uid);
        offered.write_all(b"hello").await.expect("send");
        let mut reply = [0_u8; 5];
        offered.read_exact(&mut reply).await.expect("reply");
        assert_eq!(&reply, b"world");
        let (peer, greeting) = agent.await.expect("agent");
        assert_eq!(peer, "203.0.113.7:50000");
        assert_eq!(&greeting, b"hello");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_parked_agent_of_the_account_is_asked_for_its_logout_and_answers() {
        let path = scratch_socket("signout");
        let listener = AgentRegistry::bind(&path).expect("bind");
        let own = crate::auth::resolve_account(
            &std::env::var("USER").unwrap_or_else(|_| "root".to_owned()),
        )
        .map(|account| account.uid);
        let registry = AgentRegistry::new(None, None);
        tokio::spawn(std::sync::Arc::clone(&registry).run(listener));
        let uid = own.expect("own uid");
        // Another account's agent is never asked.
        assert!(registry.request_sign_out(uid + 1, 7).await.is_err());

        let agent_path = path.clone();
        let agent =
            tokio::spawn(async move { park(&agent_path, DesktopSessionKind::User, own).await });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !registry.has_parked_user_agent(uid) {
            assert!(tokio::time::Instant::now() < deadline, "the agent parked");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // While this Pier offers no change of account the agent refuses the
        // request itself and asks nobody.
        let expected = if crate::handover::GRACEFUL_LOGOUT_ROUTE {
            0
        } else {
            crate::handover::SIGN_OUT_REFUSED
        };
        assert_eq!(registry.request_sign_out(uid, 7).await, Ok(expected));
        assert!(matches!(
            agent.await.expect("agent"),
            Err(RelayError::SignOutRequested(status)) if status == expected
        ));
        // The slot was used up; the agent parks a new one.
        assert!(!registry.has_parked_user_agent(uid));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn an_account_signed_in_at_the_streamed_login_window_has_its_agent_hold_the_hand_over() {
        use arcen_session::console_session::lock_screen_sign_in::HANDOVER_GUARD;
        let path = scratch_socket("signin-hold");
        let listener = AgentRegistry::bind(&path).expect("bind");
        let own = crate::auth::resolve_account(
            &std::env::var("USER").unwrap_or_else(|_| "root".to_owned()),
        )
        .map(|account| account.uid);
        let registry = AgentRegistry::new(None, None);
        tokio::spawn(std::sync::Arc::clone(&registry).run(listener));
        let uid = own.expect("own uid");

        let agent_path = path.clone();
        let agent = tokio::spawn(async move {
            match park(&agent_path, DesktopSessionKind::User, own).await {
                Err(RelayError::SignInHold(request)) => {
                    let time_left = request.time_left;
                    request.answer(true).await.expect("answer");
                    Some(time_left)
                }
                _ => None,
            }
        });
        // The login window is on the console for a moment after the Deck's
        // attachment ended, then the account it signed in.
        let readings = std::sync::atomic::AtomicUsize::new(0);
        let console = || {
            if readings.fetch_add(1, Ordering::Relaxed) < 2 {
                ConsoleHolder::LoginWindow
            } else {
                ConsoleHolder::User(uid)
            }
        };
        let followed = tokio::time::timeout(
            Duration::from_secs(10),
            registry.follow_streamed_sign_in(console),
        )
        .await
        .expect("followed in time");
        assert_eq!(followed, Some((uid, true)));
        let time_left = agent.await.expect("agent").expect("asked to hold");
        assert!(!time_left.is_zero() && time_left < HANDOVER_GUARD);
        // The slot was used up; the agent parks a new one.
        assert!(!registry.has_parked_user_agent(uid));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn an_audio_channel_reaches_only_the_session_it_names() {
        let path = scratch_socket("audio");
        let listener = AgentRegistry::bind(&path).expect("bind");
        let own = crate::auth::resolve_account(
            &std::env::var("USER").unwrap_or_else(|_| "root".to_owned()),
        )
        .map(|account| account.uid);
        let uid = own.expect("own uid");
        let registry = AgentRegistry::new(None, None);
        tokio::spawn(std::sync::Arc::clone(&registry).run(listener));

        let agent_path = path.clone();
        let agent = tokio::spawn(async move {
            park(&agent_path, DesktopSessionKind::User, own)
                .await
                .expect("park")
        });
        let attached = registry
            .attach(
                || ConsoleHolder::User(uid),
                "203.0.113.7:1",
                Duration::from_secs(5),
            )
            .await
            .expect("attach");
        let deck = agent.await.expect("agent");
        assert_eq!(deck.session, attached.session);

        let wrong = open_audio_channel(
            &path,
            DesktopSessionKind::User,
            own,
            attached.session + 1000,
        )
        .await;
        assert!(matches!(wrong, Err(RelayError::Refused(_))), "{wrong:?}");

        let mut channel = open_audio_channel(&path, DesktopSessionKind::User, own, deck.session)
            .await
            .expect("own session");
        let mut delivered = tokio::time::timeout(Duration::from_secs(2), attached.audio_channel)
            .await
            .expect("in time")
            .expect("delivered");
        channel.write_all(b"ping").await.expect("write");
        let mut read = [0_u8; 4];
        delivered.read_exact(&mut read).await.expect("read");
        assert_eq!(&read, b"ping");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_deck_for_another_session_is_refused_by_name() {
        let path = scratch_socket("other");
        let listener = AgentRegistry::bind(&path).expect("bind");
        let registry = AgentRegistry::new(None, None);
        tokio::spawn(std::sync::Arc::clone(&registry).run(listener));
        let refused = registry
            .attach(
                || ConsoleHolder::User(u32::MAX - 1),
                "203.0.113.7:1",
                Duration::from_millis(300),
            )
            .await
            .expect_err("nobody parked for that account");
        assert!(refused.contains("no Arcen agent"), "{refused}");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn an_agent_that_left_is_not_offered_a_deck() {
        let path = scratch_socket("left");
        let listener = AgentRegistry::bind(&path).expect("bind");
        let own = crate::auth::resolve_account(
            &std::env::var("USER").unwrap_or_else(|_| "root".to_owned()),
        )
        .map(|account| account.uid)
        .expect("own uid");
        let registry = AgentRegistry::new(None, None);
        tokio::spawn(std::sync::Arc::clone(&registry).run(listener));

        // Register by hand and hang up while parked.
        let mut stream = UnixStream::connect(&path).await.expect("connect");
        write_line(
            &mut stream,
            &AgentRegistration::new(DesktopSessionKind::User, "test"),
        )
        .await
        .expect("register");
        let _ = read_line(&mut stream).await.expect("registered");
        drop(stream);
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(
            registry
                .attach(
                    || ConsoleHolder::User(own),
                    "203.0.113.7:1",
                    Duration::from_millis(300)
                )
                .await
                .is_err(),
            "a closed agent must be discarded, not offered"
        );
        assert_eq!(registry.parked_count(), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn an_agent_refuses_a_socket_served_by_somebody_else() {
        // Served by this test's own account, which is neither root nor the
        // service account the agent was told to expect.
        let path = scratch_socket("impostor");
        let listener = UnixListener::bind(&path).expect("bind");
        tokio::spawn(async move {
            let _held = listener.accept().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        if nix_is_root() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        let refused = park(&path, DesktopSessionKind::User, Some(u32::MAX - 2))
            .await
            .expect_err("impostor");
        assert!(matches!(refused, RelayError::Untrusted(_)), "{refused}");
        let _ = std::fs::remove_file(&path);
    }

    fn nix_is_root() -> bool {
        crate::service::is_root()
    }

    #[test]
    fn a_stale_non_socket_is_left_alone() {
        let path = scratch_socket("file");
        std::fs::write(&path, b"not a socket").expect("file");
        assert!(AgentRegistry::bind(&path).is_err());
        assert_eq!(std::fs::read(&path).expect("kept"), b"not a socket");
        let _ = std::fs::remove_file(&path);
    }

    /// What the agent's own stream loop makes of the local socket once the
    /// relay has ended (#994): the `reason_class` of its `SESSION_END`.
    async fn agent_end_class(rig: &mut LaneRig) -> &'static str {
        agent_end_class_of(&mut rig.agent).await
    }

    async fn agent_end_class_of(
        agent: &mut tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
    ) -> &'static str {
        use arcen_session::console_session::stream_end::StreamEndCause;
        use futures_util::StreamExt as _;
        let mut stats = crate::stream::StreamStats::default();
        loop {
            let message = tokio::time::timeout(Duration::from_secs(10), agent.next())
                .await
                .expect("the relay ended the agent's socket");
            match crate::stream::handle_incoming(
                message, &mut stats, None, None, None, None, None, None,
            ) {
                Ok(crate::stream::Incoming::PeerLeft) => {
                    return end_locks(StreamEndCause::Completed);
                }
                Ok(_) => {}
                Err(error) => return end_locks(error.end_cause()),
            }
        }
    }

    /// The `reason_class` of a stream that ended as `cause`, after checking
    /// the hand-back `main.rs` runs for it: the lock comes first, for the
    /// Deck's departure, and the guard stands down last, the same whether the
    /// Deck left in order or was lost.
    fn end_locks(
        cause: arcen_session::console_session::stream_end::StreamEndCause,
    ) -> &'static str {
        use arcen_session::console_session::stream_end::{
            LeaveStep, StreamEnd, leave_departure, leave_steps,
        };
        use arcen_session::console_session::{DETACH_STEPS, Departure, DetachStep};
        let end = StreamEnd::classify(cause, 1);
        assert_eq!(leave_departure(Some(end)), Departure::DeckLeft);
        let steps = leave_steps(Some(end), &DETACH_STEPS);
        assert!(steps.contains(&LeaveStep::Detach(DetachStep::LockSession)));
        assert!(steps.contains(&LeaveStep::Detach(DetachStep::AwaitLockScreen)));
        assert_eq!(steps.last(), Some(&LeaveStep::ReleaseGuard));
        end.reason_class()
    }

    /// #994: a Deck that finished its control lane left in order; a Deck
    /// whose connection was lost, or went silent and was closed as lost, did
    /// not. The agent's `SESSION_END` tells them apart.
    #[tokio::test]
    async fn the_agent_reads_how_the_deck_really_left() {
        let mut clean = lane_rig("departure-clean").await;
        clean.deck_control.sender.finish();
        assert_eq!(agent_end_class(&mut clean).await, "completed");

        let mut lost = lane_rig("departure-lost").await;
        lost.deck
            .connection()
            .close(quinn::VarInt::from_u32(7), b"gone");
        assert_eq!(agent_end_class(&mut lost).await, "transport_error");

        // The silent Deck the liveness proof closes as lost reaches the
        // relay as the same lost connection.
        let mut silent = lane_rig("departure-silent").await;
        silent
            .deck
            .connection()
            .close(quinn::VarInt::from_u32(0), b"silent");
        assert_eq!(agent_end_class(&mut silent).await, "transport_error");
        for rig in [&clean, &lost, &silent] {
            std::fs::remove_dir_all(&rig.dir).ok();
        }
    }

    /// #994: a Deck the path tick saw lost ends the loop successfully, and
    /// still earns the agent no close frame.
    #[test]
    fn a_deck_lost_to_the_path_tick_earns_no_agent_close() {
        assert!(owes_agent_close(&Ok(()), false));
        assert!(!owes_agent_close(&Ok(()), true));
        assert!(!owes_agent_close(&Err("lanes ended".to_owned()), false));
    }

    /// #994: the production teardown, with the tick outcome injected: a
    /// successful relay whose Deck was lost sends no Close; an orderly one does.
    #[tokio::test]
    async fn production_teardown_withholds_close_from_a_lost_deck() {
        use futures_util::StreamExt as _;
        use tokio_tungstenite::WebSocketStream;
        use tokio_tungstenite::tungstenite::protocol::Role;
        for (deck_lost, expected) in [(true, "transport_error"), (false, "completed")] {
            let (local, remote) = tokio::io::duplex(4096);
            let ws = WebSocketStream::from_raw_socket(local, Role::Client, None).await;
            let mut agent = WebSocketStream::from_raw_socket(remote, Role::Server, None).await;
            let (mut tx, rx) = ws.split();
            end_agent_leg(&mut tx, &Ok(()), deck_lost).await;
            drop((tx, rx));
            assert_eq!(agent_end_class_of(&mut agent).await, expected);
        }
    }

    /// #994, with the production path signal on: the path tick can see the
    /// QUIC close before the lane reports it. However the Deck is lost, the
    /// agent must read a lost transport, never a departure.
    #[tokio::test]
    async fn a_lost_deck_seen_by_the_path_tick_is_not_a_departure() {
        let mut abrupt = lane_rig_wired("tick-abrupt", true, None, None, None, false).await;
        abrupt
            .deck
            .connection()
            .close(quinn::VarInt::from_u32(7), b"gone");
        assert_eq!(agent_end_class(&mut abrupt).await, "transport_error");
        std::fs::remove_dir_all(&abrupt.dir).ok();

        // A Deck that goes quiet and is closed by the real idle expiry.
        let mut idle = lane_rig_wired(
            "tick-idle",
            true,
            None,
            None,
            Some(Duration::from_millis(1500)),
            true,
        )
        .await;
        idle.silence
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(agent_end_class(&mut idle).await, "transport_error");
        std::fs::remove_dir_all(&idle.dir).ok();

        let mut clean = lane_rig_wired("tick-clean", true, None, None, None, false).await;
        clean.deck_control.sender.finish();
        assert_eq!(agent_end_class(&mut clean).await, "completed");
        std::fs::remove_dir_all(&clean.dir).ok();
    }

    /// A Pier's paired peers over a certificate provisioned in a scratch
    /// directory (`tls_material`'s own test setup).
    fn paired_peers(name: &str) -> (Arc<PairedPeers>, PathBuf) {
        let directory = std::env::current_dir()
            .expect("current dir")
            .join("target")
            .join(format!("arcen-relay-paired-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("directory");
        crate::host_cert::provision(
            &directory,
            arcen_transport::cert_provisioning::ProvisioningRequest::Ensure,
            &["pier.example.internal".to_owned()],
            arcen_session::paired_status::epoch_secs(),
        )
        .expect("certificate");
        let paths = crate::host_cert::MaterialPaths::in_directory(&directory);
        let tls = Arc::new(
            crate::tls_material::TlsLifecycle::load(&paths.certificate, &paths.key)
                .expect("material"),
        );
        (
            Arc::new(PairedPeers::new(tls, directory.clone())),
            directory,
        )
    }

    fn leaked_throttle() -> &'static arcen_session::auth_throttle::HostAuthThrottle {
        Box::leak(Box::new(
            arcen_session::auth_throttle::HostAuthThrottle::default(),
        ))
    }

    /// What a rig's Deck receives next, as text; `None` when the Pier closed
    /// the connection or said nothing within `wait`.
    async fn next_text(
        control: &mut arcen_transport::quic::SessionLane,
        wait: Duration,
    ) -> Option<String> {
        use arcen_protocol::lanes::SessionRecord;
        match tokio::time::timeout(wait, control.reader.next_record()).await {
            Ok(Ok(SessionRecord::Text(text))) => Some(text),
            _ => None,
        }
    }

    async fn send_text(control: &arcen_transport::quic::SessionLane, text: String) {
        use arcen_protocol::lanes::SessionRecord;
        control
            .sender
            .send(arcen_transport::quic::session_record_bytes(
                &SessionRecord::Text(text),
            ))
            .await
            .expect("send");
    }

    /// Nothing was attached, started or changed for a session.
    fn assert_no_session(registry: &AgentRegistry, what: &str) {
        assert!(registry.audio_channels.lock().unwrap().is_empty(), "{what}");
        assert!(
            registry.active_sessions.lock().unwrap().is_empty(),
            "{what}"
        );
    }

    /// A broker's certificate and key, and its `via_broker` text.
    struct TestBroker {
        der: Vec<u8>,
        pkcs8: Vec<u8>,
    }

    impl TestBroker {
        fn new() -> Self {
            let key_pair = rcgen::KeyPair::generate().expect("key");
            let certificate =
                rcgen::CertificateParams::new(vec!["broker.example.internal".to_owned()])
                    .expect("params")
                    .self_signed(&key_pair)
                    .expect("cert");
            Self {
                der: certificate.der().to_vec(),
                pkcs8: key_pair.serialize_der(),
            }
        }

        fn fingerprint(&self) -> String {
            arcen_protocol::broker_pairing::to_hex(&arcen_transport::key_proof::certificate_sha256(
                &self.der,
            ))
        }
    }

    /// A received peer text is wiped on every way the service's handling of
    /// it ends: an answer, a hold that is cancelled, a wrong type.
    #[tokio::test]
    async fn a_received_peer_text_is_wiped_however_the_service_ends() {
        use arcen_protocol::lanes::LanePurpose;
        let (peers, directory) = paired_peers("wipe");
        let token = peers
            .book()
            .expect("book")
            .issue(arcen_session::paired_status::epoch_secs())
            .expect("issued")
            .token
            .to_string();
        let registry = AgentRegistry::new(None, None);
        let pair = (Arc::clone(&peers), false);
        let source: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let wipes = || PEER_TEXT_WIPES.with(std::cell::Cell::get);
        let query = serde_json::to_string(&arcen_protocol::paired_status::StatusQueryMsg::new(
            token.clone(),
        ))
        .expect("query");

        // Normal completion.
        let before = wipes();
        let (mut pier, _deck, control, _endpoints, dir, _silence) =
            lane_rig_connected_for("wipe-done", None, false, LanePurpose::Status).await;
        send_text(&control, query.clone()).await;
        assert!(serve_peer_purpose(&mut pier, &pair, &registry, source, LanePurpose::Status).await);
        assert_eq!(wipes(), before + 1, "answered");
        let _ = std::fs::remove_dir_all(&dir);

        // Cancellation during the hold: the answer waits for the shared
        // floor, and the future is dropped in the middle of it.
        let before = wipes();
        let (mut pier, _deck, control, _endpoints, dir, _silence) =
            lane_rig_connected_for("wipe-cancel", None, false, LanePurpose::Status).await;
        send_text(&control, query).await;
        let cancelled = tokio::time::timeout(
            Duration::from_millis(60),
            serve_peer_purpose(&mut pier, &pair, &registry, source, LanePurpose::Status),
        )
        .await;
        assert!(cancelled.is_err(), "the hold was still running");
        assert_eq!(wipes(), before + 1, "cancelled during the hold");
        let _ = std::fs::remove_dir_all(&dir);

        // A wrong type, which may still carry the token.
        let before = wipes();
        let (mut pier, _deck, control, _endpoints, dir, _silence) =
            lane_rig_connected_for("wipe-wrong", None, false, LanePurpose::BrokerPair).await;
        send_text(
            &control,
            serde_json::to_string(&arcen_protocol::paired_status::StatusQueryMsg::new(token))
                .expect("query"),
        )
        .await;
        assert!(
            serve_peer_purpose(&mut pier, &pair, &registry, source, LanePurpose::BrokerPair).await
        );
        assert_eq!(wipes(), before + 1, "wrong type");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// ADR 0033, ADR 0036: a peer that states its purpose in its opening
    /// preface is served by the service itself, wherever its first record
    /// falls (at once, or after a pause no timer waits for) and with a parked
    /// agent or none: nothing is attached, started or changed for a session,
    /// and no agent is offered the connection.
    #[tokio::test]
    async fn a_stated_peer_purpose_is_served_by_the_service_with_no_agent_attached() {
        use arcen_protocol::lanes::LanePurpose;
        let own = crate::auth::resolve_account(
            &std::env::var("USER").unwrap_or_else(|_| "root".to_owned()),
        )
        .map(|account| account.uid);
        let uid = own.expect("own uid");
        let (peers, directory) = paired_peers("purpose");
        let book = peers.book().expect("book");
        let token = book
            .issue(arcen_session::paired_status::epoch_secs())
            .expect("issued")
            .token
            .to_string();
        let identity = peers
            .tls
            .material()
            .host_identity()
            .expect("identity")
            .as_str()
            .to_owned();
        let source: std::net::IpAddr = "127.0.0.1".parse().unwrap();

        for parked in [false, true] {
            let name = if parked { "parked" } else { "empty" };
            let path = scratch_socket(&format!("purpose-{name}"));
            let listener = AgentRegistry::bind(&path).expect("bind");
            let registry = AgentRegistry::new(None, None);
            tokio::spawn(Arc::clone(&registry).run(listener));
            let agent = parked.then(|| {
                let agent_path = path.clone();
                tokio::spawn(async move {
                    // Parked: an `Attach` would return `Ok`; only a question is `Err`.
                    park(&agent_path, DesktopSessionKind::User, own).await
                })
            });
            if parked {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                while !registry.has_parked_user_agent(uid) {
                    assert!(tokio::time::Instant::now() < deadline, "the agent parked");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            let pair = (Arc::clone(&peers), false);

            // A direct sign-in: no read, no timer, no answer; the Deck
            // attaches as always.
            let (mut pier, _deck, _control, _endpoints, dir, _silence) = lane_rig_connected_for(
                &format!("direct-{name}"),
                None,
                false,
                LanePurpose::Session,
            )
            .await;
            assert_eq!(pier.lanes().peer_purpose(), Some(LanePurpose::Session));
            let started = tokio::time::Instant::now();
            let served = tokio::time::timeout(
                Duration::from_millis(500),
                serve_peer_purpose(&mut pier, &pair, &registry, source, LanePurpose::Session),
            )
            .await
            .expect("a session purpose never waits");
            assert!(!served);
            assert!(
                started.elapsed() < Duration::from_millis(100),
                "{name}: added delay"
            );
            assert!(
                registry.has_parked_user_agent(uid) == parked,
                "{name}: nobody was asked"
            );
            let _ = std::fs::remove_dir_all(&dir);

            // A status question, at once and after a pause longer than the
            // old timed peek; an unknown token gets the same close.
            for (label, delay, asked, replies) in [
                ("prompt", Duration::ZERO, token.clone(), true),
                ("delayed", Duration::from_millis(250), token.clone(), true),
                ("unknown", Duration::from_millis(250), "0".repeat(64), false),
            ] {
                if parked && label != "prompt" {
                    // The first question consumed the parked agent's slot
                    // (it was asked, never offered the Deck).
                    break;
                }
                let (mut pier, _deck, mut control, _endpoints, dir, _silence) =
                    lane_rig_connected_for(
                        &format!("status-{name}-{label}"),
                        None,
                        false,
                        LanePurpose::Status,
                    )
                    .await;
                assert_eq!(pier.lanes().peer_purpose(), Some(LanePurpose::Status));
                let query = serde_json::to_string(
                    &arcen_protocol::paired_status::StatusQueryMsg::new(asked),
                )
                .expect("query");
                let served =
                    serve_peer_purpose(&mut pier, &pair, &registry, source, LanePurpose::Status);
                let peer = async {
                    tokio::time::sleep(delay).await;
                    send_text(&control, query).await;
                };
                let (served, ()) = tokio::join!(served, peer);
                assert!(served, "{name}/{label}");
                let reply = next_text(&mut control, Duration::from_secs(5)).await;
                // A parked agent is only asked, and its test stream answers
                // nothing: its reading is not asserted, only that it was
                // never offered the Deck.
                if !parked {
                    assert_eq!(
                        reply.as_deref(),
                        replies.then_some(r#"{"type":"status","state":"ready"}"#),
                        "{name}/{label}"
                    );
                }
                assert_no_session(&registry, &format!("{name}/{label}"));
                let _ = std::fs::remove_dir_all(&dir);
            }
            if let Some(agent) = agent {
                let slot = tokio::time::timeout(Duration::from_secs(5), agent)
                    .await
                    .expect("the agent's slot was used to ask")
                    .expect("agent task");
                assert!(
                    matches!(slot, Err(RelayError::UseQuery(_))),
                    "the agent must only be asked, never offered the Deck"
                );
            }

            // A pairing: the service prompts and answers, delayed or not; this
            // service does not check passwords, so it refuses, and nothing
            // reaches an agent. A session sign-in on a pairing connection is
            // closed with no answer.
            for (label, delay, purpose_field, answers) in [
                ("prompt", Duration::ZERO, "pair", true),
                ("delayed", Duration::from_millis(250), "pair", true),
                ("wrong", Duration::ZERO, "session", false),
            ] {
                let parked_before = registry.has_parked_user_agent(uid);
                let (mut pier, _deck, mut control, _endpoints, dir, _silence) =
                    lane_rig_connected_for(
                        &format!("pair-{name}-{label}"),
                        None,
                        false,
                        LanePurpose::Pair,
                    )
                    .await;
                assert_eq!(pier.lanes().peer_purpose(), Some(LanePurpose::Pair));
                let served =
                    serve_peer_purpose(&mut pier, &pair, &registry, source, LanePurpose::Pair);
                let sign_in = format!(
                    r#"{{"type":"auth_response","method":"pam","username":"alice","credential":"x","purpose":"{purpose_field}","screen_width":1,"screen_height":1}}"#
                );
                let peer = async {
                    // Prompt first: the peer waits for it.
                    let prompt = next_text(&mut control, Duration::from_secs(5)).await;
                    assert!(prompt.is_some_and(|text| text.contains("auth_request")));
                    tokio::time::sleep(delay).await;
                    send_text(&control, sign_in).await;
                    next_text(&mut control, Duration::from_secs(5)).await
                };
                let (served, answer) = tokio::join!(served, peer);
                assert!(served, "{name}/{label}");
                assert_eq!(
                    answer.is_some_and(|text| text.contains("This Pier cannot pair a peer")),
                    answers,
                    "{name}/{label}"
                );
                assert_eq!(
                    registry.has_parked_user_agent(uid),
                    parked_before,
                    "{name}/{label}"
                );
                assert_no_session(&registry, &format!("{name}/{label}"));
                let _ = std::fs::remove_dir_all(&dir);
            }

            // A broker proving its key: the begin, at once or late, the
            // challenge, the proof, the token; and a begin for a broker nobody
            // named is closed with nothing.
            for (label, delay) in [
                ("prompt", Duration::ZERO),
                ("delayed", Duration::from_millis(250)),
            ] {
                let broker = TestBroker::new();
                let via = serde_json::to_string(
                    &arcen_protocol::broker_pairing::ViaBrokerMsg::new(broker.fingerprint()),
                )
                .expect("via");
                let book = peers.book().expect("book");
                let now = arcen_session::paired_status::epoch_secs();
                book.revoke_all().expect("free");
                assert_eq!(
                    book.note_via_broker(&via, source, now),
                    arcen_session::paired_status::ViaBrokerOutcome::Recorded
                );
                let (mut pier, _deck, mut control, _endpoints, dir, _silence) =
                    lane_rig_connected_for(
                        &format!("broker-{name}-{label}"),
                        None,
                        false,
                        LanePurpose::BrokerPair,
                    )
                    .await;
                assert_eq!(pier.lanes().peer_purpose(), Some(LanePurpose::BrokerPair));
                let served = serve_peer_purpose(
                    &mut pier,
                    &pair,
                    &registry,
                    source,
                    LanePurpose::BrokerPair,
                );
                let identity = identity.clone();
                let peer = async {
                    tokio::time::sleep(delay).await;
                    let begin = serde_json::to_string(
                        &arcen_protocol::broker_pairing::BrokerPairBeginMsg::new(
                            broker.fingerprint(),
                        ),
                    )
                    .expect("begin");
                    send_text(&control, begin).await;
                    let challenge = next_text(&mut control, Duration::from_secs(5)).await?;
                    let nonce =
                        arcen_protocol::broker_pairing::BrokerPairChallengeMsg::read(&challenge)?
                            .nonce_bytes()?;
                    let (scheme, signature) = arcen_transport::key_proof::sign_with_pkcs8(
                        &broker.pkcs8,
                        &arcen_protocol::broker_pairing::proof_message(&nonce, &identity),
                    )?;
                    let proof = serde_json::to_string(
                        &arcen_protocol::broker_pairing::BrokerPairProofMsg::new(
                            &broker.der,
                            scheme,
                            &signature,
                        ),
                    )
                    .ok()?;
                    send_text(&control, proof).await;
                    next_text(&mut control, Duration::from_secs(5)).await
                };
                let (served, paired_text) = tokio::join!(served, peer);
                assert!(served, "{name}/{label}");
                let paired_msg = paired_text
                    .and_then(|text| arcen_protocol::broker_pairing::BrokerPairedMsg::read(&text))
                    .unwrap_or_else(|| panic!("{name}/{label}: the broker was paired"));
                assert_eq!(paired_msg.status_token.token.len(), 64);
                assert_eq!(
                    book.list_brokers(arcen_session::paired_status::epoch_secs())
                        .unwrap()
                        .paired
                        .unwrap()
                        .fingerprint,
                    broker.fingerprint()
                );
                assert_no_session(&registry, &format!("{name}/{label}"));
                let _ = std::fs::remove_dir_all(&dir);
            }
            let stranger = TestBroker::new();
            let (mut pier, _deck, mut control, _endpoints, dir, _silence) = lane_rig_connected_for(
                &format!("broker-stranger-{name}"),
                None,
                false,
                LanePurpose::BrokerPair,
            )
            .await;
            let begin = serde_json::to_string(
                &arcen_protocol::broker_pairing::BrokerPairBeginMsg::new(stranger.fingerprint()),
            )
            .expect("begin");
            send_text(&control, begin).await;
            assert!(
                serve_peer_purpose(&mut pier, &pair, &registry, source, LanePurpose::BrokerPair)
                    .await
            );
            assert_eq!(next_text(&mut control, Duration::from_secs(5)).await, None);
            assert_no_session(&registry, name);
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_file(&path);
        }
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// ADR 0033: a pairing-only sign-in takes the service's own throttle and
    /// password check and never the agent's route; a refused credential is the
    /// failure a session sign-in gets; a Pier that does not check passwords
    /// itself cannot pair.
    #[test]
    fn a_pairing_sign_in_uses_the_service_check_and_never_the_agent() {
        let (peers, directory) = paired_peers("pair-gate");
        let pair = |purpose: &str| {
            format!(
                r#"{{"type":"auth_response","method":"password","username":"alice","credential":"x","purpose":"{purpose}","screen_width":1,"screen_height":1}}"#
            )
        };
        let source: std::net::IpAddr = "203.0.113.11".parse().unwrap();
        let mut gate = SignInGate::new(leaked_throttle(), Some(source))
            .paired(Arc::clone(&peers), true)
            .for_pairing();
        assert_eq!(gate.on_deck_text(&pair("pair")), DeckVerdict::Check);
        let proved = Ok(crate::auth::Authenticated {
            user: "alice".to_owned(),
            uid: Some(501),
        });
        assert_eq!(gate.after_check(proved), DeckVerdict::Pair(true));
        // The same refusal a session sign-in gets for the same failure.
        let mut gate = SignInGate::new(leaked_throttle(), Some(source))
            .paired(Arc::clone(&peers), true)
            .for_pairing();
        assert_eq!(gate.on_deck_text(&pair("pair")), DeckVerdict::Check);
        let refused = gate.after_check(Err(crate::auth::AuthFailure::InvalidCredentials));
        assert_eq!(
            refused,
            refusal_result(crate::auth::AuthFailure::InvalidCredentials.to_string())
        );
        // No service-side check, nothing to verify with.
        let mut gate = SignInGate::new(leaked_throttle(), Some(source))
            .paired(Arc::clone(&peers), false)
            .for_pairing();
        assert_eq!(gate.on_deck_text(&pair("pair")), DeckVerdict::Pair(false));
        // On a session connection a pairing-only sign-in is refused before
        // any agent is told.
        let mut gate = SignInGate::new(leaked_throttle(), Some(source)).paired(peers, true);
        assert_eq!(gate.on_deck_text(&pair("pair")), DeckVerdict::Close);
        // A session sign-in is not a pairing, and asks for a token only when
        // it says so.
        let mut gate = SignInGate::new(leaked_throttle(), Some(source));
        assert_eq!(gate.on_deck_text(&pair("session")), DeckVerdict::Forward);
        assert!(!gate.token_wanted);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// ADR 0033: the status token a session sign-in asked for is put on the
    /// agent's accepted `auth_result` by the service, only then.
    #[test]
    fn a_status_token_rides_only_an_accepted_sign_in_that_asked_for_one() {
        let (peers, directory) = paired_peers("token");
        let ask = |requested: bool| {
            format!(
                r#"{{"type":"auth_response","method":"password","username":"alice","credential":"x","status_token_requested":{requested},"screen_width":1,"screen_height":1}}"#
            )
        };
        let result = |success| arcen_protocol::messages::AuthResult {
            msg_type: arcen_protocol::messages::AUTH_RESULT.to_owned(),
            success,
            message: "Authenticated".to_owned(),
            resume_grant: None,
            resume_window_secs: None,
            resumed: false,
            error_code: None,
            session_setup_failed: false,
            status_token: None,
        };
        let source: std::net::IpAddr = "203.0.113.12".parse().unwrap();
        let mut asked =
            SignInGate::new(leaked_throttle(), Some(source)).paired(Arc::clone(&peers), false);
        assert_eq!(asked.on_deck_text(&ask(true)), DeckVerdict::Forward);
        let text = asked.with_status_token(&result(true)).expect("issued");
        let carried: arcen_protocol::messages::AuthResult =
            serde_json::from_str(&text).expect("auth_result");
        assert!(carried.status_token.is_some_and(|issued| {
            arcen_protocol::paired_status::is_status_token_shape(&issued.token)
        }));
        assert!(asked.with_status_token(&result(false)).is_none());
        let mut quiet = SignInGate::new(leaked_throttle(), Some(source)).paired(peers, false);
        assert_eq!(quiet.on_deck_text(&ask(false)), DeckVerdict::Forward);
        assert!(quiet.with_status_token(&result(true)).is_none());
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// ADR 0033: "in use" is each agent's own reading, asked of a parked slot;
    /// the service keeps no rule beyond which agents exist.
    #[tokio::test]
    async fn the_service_asks_the_parked_agents_whether_the_pier_is_in_use() {
        let own = crate::auth::resolve_account(
            &std::env::var("USER").unwrap_or_else(|_| "root".to_owned()),
        )
        .map(|account| account.uid);
        let uid = own.expect("own uid");
        let path = scratch_socket("use-query");
        let listener = AgentRegistry::bind(&path).expect("bind");
        let registry = AgentRegistry::new(None, None);
        tokio::spawn(Arc::clone(&registry).run(listener));
        // No agent and no session: free, and nothing was started to ask.
        assert!(!registry.observe_use(1).await);
        // A session whose agent cannot be asked is in use; its own
        // attachment, the question's, is not.
        registry.active_sessions.lock().unwrap().insert(2, uid);
        assert!(registry.observe_use(1).await);
        assert!(!registry.observe_use(2).await);
        for held in [true, false] {
            let agent_path = path.clone();
            let agent = tokio::spawn(async move {
                match park(&agent_path, DesktopSessionKind::User, own).await {
                    Err(RelayError::UseQuery(request)) => request.answer(held).await.is_ok(),
                    _ => false,
                }
            });
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !registry.has_parked_user_agent(uid) {
                assert!(tokio::time::Instant::now() < deadline, "the agent parked");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // The answering agent is the reading, whatever the sessions.
            assert_eq!(registry.observe_use(1).await, held);
            assert!(agent.await.expect("agent"));
            // The asked slot was used up; the agent parks another.
            assert!(!registry.has_parked_user_agent(uid));
        }
        let _ = std::fs::remove_file(&path);
    }

    mod share;
}
