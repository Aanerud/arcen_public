// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::{RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use arcen_identity::{DisclaimerAcceptance, PreparedDisclaimer};
use arcen_input::{
    mutual_capability, negotiate_tablet_mode, CapabilityAvailability as InputCapabilityTruth,
    InputSequenceTracker, TabletMode as InputTabletMode,
};
use arcen_media::audio::{
    AudioPolicy, AudioProtocolMode, ConfiguredAudioPolicy, MicrophonePolicy, OpusEncoder,
    ResolvedAudioStream, MAX_OPUS_PACKET_BYTES,
};
use arcen_media::clipboard::ClipboardFlow;
use arcen_media::video::{
    color_contract_is_servable, resolve_client_color_request_with_matrix_caps, ClientColorRequest,
    ColorCeiling, ColorMatrixCapabilities, EncoderBackend, ResolvedMediaPlan,
};
use arcen_media::{BitDepth, ColorMatrix, ColorRange, EncodeIntent};
use arcen_outputs::{FairRoster, RosterError};
use arcen_protocol::fsm::ServerState;
use arcen_protocol::messages::{
    msg_type, supports_region_input_v1, AudioStreamResultMsg, AuthMultiMonitorOfferMsg,
    AuthRequest, AuthResponse, AuthResult, ClientHelloMsg, CursorMode, CursorModeReason,
    CursorModeResultMsg, DisplayUpdateMsg, DisplayUpdateResultMsg, GestureMagnifyMsg,
    HealthPingMsg, HealthPongMsg, HealthStatsMsg, InputCapabilitiesMsg,
    InputCapabilityAvailability, KeyEventMsg, KeyResetModifiersMsg, MicrophoneStreamStopMsg,
    MouseButtonMsg, MouseMoveMsg, MouseMoveRelativeMsg, MouseScrollMsg, MultiMonitorCarrierMsg,
    PenEventMsg, QualitySettings, RegionInputValidationError, RegionPenEventMsg,
    RegionPointerButtonMsg, RegionPointerEnterMsg, RegionPointerLeaveMsg, RegionPointerMotionMsg,
    RegionPointerScrollMsg, RequestFullFrameMsg, ResumeErrorCode, SequencedInput,
    ServedPipelineMsg, ServerColorCaps, ServerHelloMsg, ServerMultiMonitorMsg,
    TabletModeCapabilitiesMsg, TabletModeMsg, TabletModeReason, TabletModeResultMsg, TextCommitMsg,
    AUTH_METHOD_RESUME, AUTH_REQUEST, AUTH_RESPONSE, AUTH_RESULT, CLIENT_HELLO, CLIPBOARD_DATA,
    DISPLAY_UPDATE, GESTURE_MAGNIFY, GESTURE_ROTATE, GESTURE_SMART_ZOOM, GESTURE_SWIPE,
    HEALTH_PING, HEALTH_PONG, HEALTH_STATS, INPUT_PROTOCOL_VERSION, KEY_RESET_MODIFIERS,
    MICROPHONE_STREAM_STOP, MOUSE_MOVE_RELATIVE, MOUSE_SCROLL, PEN_EVENT,
    REGION_INPUT_PROTOCOL_VERSION, REGION_PEN_EVENT, REGION_POINTER_BUTTON, REGION_POINTER_ENTER,
    REGION_POINTER_LEAVE, REGION_POINTER_MOTION, REGION_POINTER_SCROLL, REQUEST_FULL_FRAME,
    SERVER_HELLO, TEXT_COMMIT,
};
use arcen_protocol::{
    decode_clipboard_chunk, encode_audio_header, encode_video_header, negotiate_transport,
    sanitize_transport_capabilities, AudioCodec, AudioHeader, ChromaSubsampling, FrameType,
    VideoCodec, VideoHeader, CAPABILITY_TRANSPORT_QUIC,
};
use arcen_session::console_session::held_lock::{
    held_resume, HeldReading, HeldResume, HoldStep, UnlockAuthority, HOLD_STEPS,
};
use arcen_session::console_session::lock_wait::{
    agent_end, AgentEnd, LockAttempt, LockFirstEnd, LockWait, LockWaitEnd, LockWaitVerdict,
    WaitingDesk, HELD_LOCK_RETRY,
};
use arcen_session::console_session::{ConsoleRefusal, Departure, DepartureScreen, DetachStep};
use arcen_session::deskside::{
    DesksideControl, DesksideEffect, DesksideEvent, DesksideLeaseSpec, DesksideProtection,
};
use arcen_session::direct_reconnect::{
    DirectReconnect, FreshAuthenticatedReconnectDecision, ReconnectEvent, ReconnectPolicy,
    ReconnectState, ResumeHoldEnd,
};
use arcen_session::restore_lease::{LeaseOwnerId, StateFingerprint};
use arcen_session::session_setup::SetupRefusal;
use arcen_telemetry::{CorrelationId, FieldValue, LifecycleEventKind, StructuredFields};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch, Notify, OwnedSemaphorePermit, Semaphore};
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tracing::Instrument;
use zeroize::Zeroize;

use crate::audio::{AudioCapture, AudioPacket, AudioTelemetry, AudioTelemetrySnapshot};
use crate::capenc::{Capenc, CapencConfig, CapencStartError};
use crate::clipboard::{
    ClipboardItem, ClipboardNegotiation, ClipboardWriterQueue, WindowsClipboardRuntime,
};
use crate::display::{
    DisplayLease, DisplayManager, DisplayReport, DisplayRequest, DisplaySize, MultiDisplayLease,
};
use crate::input::{Injector, PenInjector};
use crate::latest::{LatestQueue, VideoPushResult, VideoQueue};
use crate::logging::{AUDIO, CAPENC, DISPLAY, INPUT, SESSION};
use crate::multi_monitor_input::RegionInputAdapter;
use crate::windows_session::{
    AgentAttachmentAction, AgentAttachmentCommand, AgentAttachmentState, AgentAttachmentStatus,
    AgentControl, AgentHealth, AgentReady, AgentStart, AgentStreamingReady, WindowsSessionIdentity,
};
use crate::{HostConfig, LifecycleEmitter};
use arcen_session::session_admission::{
    DetachedTakeoverRefusal, AUTH_RESPONSE_TIMEOUT, CREDENTIAL_CHECK_TIMEOUT,
    HANDSHAKE_MESSAGE_TIMEOUT, INTERACTIVE_AUTH_RESPONSE_TIMEOUT,
};

/// Failed sign-ins, per source address and per account, shared by every
/// connection this Pier serves (the policy is `arcen_session::auth_throttle`,
/// the same on every Pier).
static AUTH_THROTTLE: std::sync::LazyLock<arcen_session::auth_throttle::HostAuthThrottle> =
    std::sync::LazyLock::new(arcen_session::auth_throttle::HostAuthThrottle::default);

const SERVER_NAME: &str = "Arcen Windows Host (Rust)";
const DISPLAY_UPDATE_MIN_INTERVAL: Duration = Duration::from_secs(1);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);
const CONTROL_QUEUE_CAPACITY: usize = 8;
const VIDEO_QUEUE_CAPACITY: usize = 4;
const AGENT_START_TIMEOUT: Duration = Duration::from_secs(10);
use arcen_session::setup_budget::SetupExtension;
/// This agent's setup deadline (one session per agent process); every setup
/// wait is bounded by it so the agent refuses before the broker gives up.
pub(crate) static AGENT_SETUP: arcen_session::setup_budget::SetupDeadline =
    arcen_session::setup_budget::SetupDeadline::new();
const AGENT_ATTACHMENT_TIMEOUT: Duration = Duration::from_secs(15);
/// Why an attachment ended when its agent reported
/// `AgentAttachmentState::HoldsDesk`.
const AGENT_HOLDS_DESK: &str =
    "the session agent's attachment ended on an error; it keeps the desk dark until the session locks";
const AUTHENTICATED_TAKEOVER_TIMEOUT: Duration = Duration::from_secs(30);
const PREVIOUS_TOPOLOGY_SETTLE_TIMEOUT: Duration = Duration::from_secs(12);
const PREVIOUS_TOPOLOGY_SETTLE_INTERVAL: Duration = Duration::from_millis(500);
const MICROPHONE_STATS_HEALTH_TICKS: u64 =
    arcen_media::audio::MICROPHONE_STATS_INTERVAL.as_secs() / 2;
const MAX_QUEUED_ATTACHMENT_FRAMES: usize = 256;
const INTERNAL_MAX_MESSAGE: usize = 64 * 1024 * 1024;
const AGENT_ERROR_TYPE: &str = "windows_session_agent_error";
/// An agent's claim of a setup extension
/// (`arcen_session::setup_budget::SetupExtension`), sent before its readiness.
const AGENT_SETUP_EXTENSION_TYPE: &str = "windows_session_agent_setup_extension";

#[derive(Debug, Default)]
struct RateLimitedMicrophoneWarning {
    last_emitted: Option<std::time::Instant>,
    suppressed: u64,
}

impl RateLimitedMicrophoneWarning {
    fn observe(&mut self) -> Option<u64> {
        self.observe_at(std::time::Instant::now())
    }

    fn observe_at(&mut self, now: std::time::Instant) -> Option<u64> {
        if self.last_emitted.is_none_or(|last| {
            now.duration_since(last) >= arcen_media::audio::MICROPHONE_STATS_INTERVAL
        }) {
            self.last_emitted = Some(now);
            return Some(std::mem::take(&mut self.suppressed));
        }
        self.suppressed = self.suppressed.saturating_add(1);
        None
    }
}

/// Machine-broker ownership for the single mutable Windows display/media plane.
///
/// This permit is acquired before a session agent is spawned and remains owned
/// by the broker until that agent has exited. The agent's own DisplayManager
/// semaphore is defense-in-depth only because process-local child semaphores
/// cannot serialize sibling agents.
pub struct BrokerAgentLease {
    slot: Arc<Semaphore>,
    admission: Arc<crate::session_admission::SessionAdmissionRuntime>,
    controls: watch::Sender<AgentControl>,
    active_log: RwLock<Option<ActiveAgentLogRegistration>>,
    /// The QUIC connection of the attachment that holds the display, so a
    /// same-user newcomer can prove it silent and displace it.
    incumbent: Arc<arcen_transport::quic::IncumbentAttachment>,
    /// Accounts (SIDs) whose fresh sign-in waits for the display while the
    /// departing broker hands the session back: that broker leaves the
    /// session unlocked for them instead of locking it under them.
    successors: Arc<std::sync::Mutex<Vec<String>>>,
    /// The worst committed health of the attachments since the service's
    /// last minute `HEALTH_SNAPSHOT`, reported by their agents
    /// ([`AgentHealth`]).
    service_health: arcen_observability::ServiceHealth,
    /// The desktop's change-of-account ledger and attachment epoch
    /// (`arcen_session::session_handover`), shared by every connection.
    handover: crate::session_handover::HandoverDesk,
}

/// A same-account sign-in waiting to take the session over; withdrawn when
/// dropped.
struct SuccessorWaiting {
    successors: Arc<std::sync::Mutex<Vec<String>>>,
    user_sid: String,
}

impl Drop for SuccessorWaiting {
    fn drop(&mut self) {
        if let Ok(mut successors) = self.successors.lock() {
            if let Some(index) = successors.iter().position(|sid| *sid == self.user_sid) {
                successors.swap_remove(index);
            }
        }
    }
}

struct BrokerAgentPermit {
    admission_runtime: Arc<crate::session_admission::SessionAdmissionRuntime>,
    admission: Option<crate::session_admission::SessionAdmissionLease>,
    _display: OwnedSemaphorePermit,
}

impl std::fmt::Debug for BrokerAgentPermit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BrokerAgentPermit(<redacted>)")
    }
}

impl BrokerAgentPermit {
    /// Marks the slot as held for a desk kept private because its session
    /// refuses to lock (`privacy.desk = "required"`): a Deck that finds the
    /// Pier busy meanwhile is told why ([`DESK_HELD_LOCK_REFUSED`]).
    fn set_lock_refused(&self, refused: bool) {
        if let Some(lease) = self.admission.as_ref() {
            let _ = self.admission_runtime.set_lock_refused(lease, refused);
        }
    }
}

/// Why a Deck finds the Pier busy while the last session's desk is held
/// private for a lock it refuses (shared `lock_wait::WaitingDesk::Required`).
/// It starts as every busy refusal does, so a Deck reads it as one.
const DESK_HELD_LOCK_REFUSED: &str = "Another session is already using this PC: the last one \
     would not lock when its Deck left, so its desk stays dark with its input blocked until \
     it locks (privacy.desk = \"required\"). Ask this PC's administrator to check that its \
     lock screen is not turned off by policy.";

impl Drop for BrokerAgentPermit {
    fn drop(&mut self) {
        if let Some(lease) = self.admission.take() {
            let _ = self.admission_runtime.complete(&lease);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AttachmentError {
    Stream(String),
    FatalCleanup(String),
}

impl std::fmt::Display for AttachmentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stream(error) => formatter.write_str(error),
            Self::FatalCleanup(error) => write!(formatter, "fatal attachment cleanup: {error}"),
        }
    }
}

impl From<String> for AttachmentError {
    fn from(error: String) -> Self {
        Self::Stream(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AttachmentDisposition {
    Finish(Result<(), String>),
    Reattach,
    Terminate(String),
}

fn attachment_disposition(
    detached: bool,
    result: Result<(), AttachmentError>,
) -> AttachmentDisposition {
    match result {
        Err(AttachmentError::FatalCleanup(error)) => AttachmentDisposition::Terminate(error),
        Err(AttachmentError::Stream(error)) => AttachmentDisposition::Finish(Err(error)),
        Ok(()) if detached => AttachmentDisposition::Reattach,
        Ok(()) => AttachmentDisposition::Finish(Ok(())),
    }
}

pub(crate) struct ActiveAgentLogRegistration {
    pub(crate) path: std::path::PathBuf,
    pub(crate) user_sid: String,
    pub(crate) ready: bool,
}

async fn shutdown_microphone(
    microphone: &mut Option<
        crate::microphone_input::MicrophoneIngress<crate::microphone_input::NativeMicrophoneDevice>,
    >,
    stop_reason: &'static str,
) -> Result<(), AttachmentError> {
    take_and_stop_microphone(microphone, |mut microphone| async move {
        microphone.shutdown_wait(stop_reason).await
    })
    .await
    .map_err(|error| AttachmentError::FatalCleanup(format!("microphone cleanup failed: {error:?}")))
}

fn microphone_failure_event(
    error: crate::microphone_input::MicrophoneIngressError,
) -> &'static str {
    match error {
        crate::microphone_input::MicrophoneIngressError::Device(error) => {
            microphone_device_failure_event(error)
        }
        _ => "mic_windows_feeder_failure",
    }
}

fn microphone_device_failure_event(
    error: crate::microphone_input::MicrophoneDeviceError,
) -> &'static str {
    match error {
        crate::microphone_input::MicrophoneDeviceError::Timeout => "mic_windows_feeder_timeout",
        crate::microphone_input::MicrophoneDeviceError::DeviceRemoved => {
            "mic_windows_device_removed"
        }
        _ => "mic_windows_feeder_failure",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthenticationRoute {
    ResumeRegistry,
    WindowsCredential,
}

/// Why a same-user sign-in is refused while its own live Deck holds the
/// display.
const SAME_USER_LIVE_ATTACHMENT_REASON: &str =
    arcen_session::session_admission::DesktopBusyRefusal::WindowsSameUserAttached.deck_reason();

/// Whether a same-user sign-in that found the display held may wait for it,
/// given what proving the incumbent attachment's peer found
/// (`IncumbentAttachment::displace_if_silent`). A silent or closed incumbent
/// hands the desktop over at once; a live one keeps it.
fn same_user_takeover_admission(
    incumbent: arcen_transport::quic::IncumbentOutcome,
) -> Result<(), &'static str> {
    if incumbent.slot_may_free() {
        Ok(())
    } else {
        Err(SAME_USER_LIVE_ATTACHMENT_REASON)
    }
}

/// Resolves when `incumbent` is marked displaced; never without one.
async fn wait_displaced(incumbent: Option<&arcen_transport::quic::IncumbentRegistration>) {
    match incumbent {
        Some(incumbent) => incumbent.wait_displaced().await,
        None => std::future::pending().await,
    }
}

fn authentication_route(response: &AuthResponse) -> AuthenticationRoute {
    if response.method == AUTH_METHOD_RESUME {
        AuthenticationRoute::ResumeRegistry
    } else {
        AuthenticationRoute::WindowsCredential
    }
}

fn clear_resume_secrets(response: &mut AuthResponse) {
    response.credential.zeroize();
    clear_resume_material(response);
}

fn clear_resume_material(response: &mut AuthResponse) {
    if let Some(holder_nonce) = &mut response.resume_holder_nonce {
        holder_nonce.zeroize();
    }
    if let Some(grant) = &mut response.resume_grant {
        grant.zeroize();
    }
    response.resume_holder_nonce = None;
    response.resume_grant = None;
    response.resume_requested = false;
}

fn build_auth_request(
    disclaimer: Option<&PreparedDisclaimer>,
    resume_supported: bool,
    detached_resume: bool,
    multi_monitor_v1: Option<AuthMultiMonitorOfferMsg>,
) -> AuthRequest {
    AuthRequest {
        msg_type: AUTH_REQUEST.to_string(),
        auth_methods: vec!["pam".to_string(), "token".to_string()],
        challenge: arcen_protocol::auth::generate_challenge(),
        salt: String::new(),
        auth_mode: Some("pam".to_string()),
        disclaimer: if detached_resume {
            None
        } else {
            disclaimer.map(|value| value.text().to_string())
        },
        multi_monitor_v1,
    }
    .with_resume_support(resume_supported)
}

impl BrokerAgentLease {
    pub fn new(
        profile: arcen_telemetry::OperationalProfile,
        qos_targets: arcen_telemetry::QosTargets,
    ) -> Self {
        let (controls, _) = watch::channel(AgentControl::new(0, profile, qos_targets, true, 0));
        Self {
            slot: Arc::new(Semaphore::new(1)),
            admission: crate::session_admission::SessionAdmissionRuntime::new(),
            controls,
            active_log: RwLock::new(None),
            incumbent: Arc::new(arcen_transport::quic::IncumbentAttachment::new()),
            successors: Arc::new(std::sync::Mutex::new(Vec::new())),
            service_health: arcen_observability::ServiceHealth::new(),
            handover: crate::session_handover::HandoverDesk::new(),
        }
    }

    /// What the service's minute `HEALTH_SNAPSHOT` reads.
    pub fn service_health(&self) -> &arcen_observability::ServiceHealth {
        &self.service_health
    }

    /// Records that a fresh sign-in of `user_sid` waits to take its session
    /// over, until the returned guard drops.
    fn announce_successor(&self, user_sid: &str) -> SuccessorWaiting {
        if let Ok(mut successors) = self.successors.lock() {
            successors.push(user_sid.to_string());
        }
        SuccessorWaiting {
            successors: Arc::clone(&self.successors),
            user_sid: user_sid.to_string(),
        }
    }

    /// Whether a fresh sign-in of `user_sid` waits to take its session over.
    fn successor_waiting(&self, user_sid: &str) -> bool {
        self.successors.lock().is_ok_and(|successors| {
            successors
                .iter()
                .any(|sid| sid.eq_ignore_ascii_case(user_sid))
        })
    }

    fn try_acquire(&self) -> Result<BrokerAgentPermit, String> {
        // Order matters. `BrokerAgentPermit::drop` releases the admission lease
        // and only then drops `_display`, so acquisition has to run in the same
        // order to avoid a window where one is held and the other is not.
        //
        // Taking admission first was a real defect: `SessionAdmissionLease` has
        // no `Drop` impl (the slot is freed only by an explicit `complete()`),
        // so when the display permit was unavailable the `?` below discarded the
        // lease without releasing it and the capacity-one gate stayed occupied
        // forever, refusing every later session until the service restarted.
        // Because `try_acquire` runs before credential verification, any peer
        // that completed the TLS handshake could drive that. Acquiring the
        // display permit first means the only fallible step after admission is
        // none at all. This matches the Linux Pier, which has always taken the
        // session slot before admission. (Credential verification and the
        // fresh-sign-in decision now run first: a detached holder of the same
        // account is pre-empted, never by an unauthenticated peer.)
        let display = self
            .slot
            .clone()
            .try_acquire_owned()
            // "retry after it disconnects" gave no indication of how long that
            // could be, and the answer used to be up to twenty minutes because
            // a disconnected session keeps its display authority for the whole
            // resume window. Name the setting, so an operator who hits this on
            // a shared machine can find out and change it instead of guessing.
            .map_err(|_| {
                if self.admission.holder_lock_refused() {
                    DESK_HELD_LOCK_REFUSED.to_string()
                } else {
                    arcen_session::session_admission::DesktopBusyRefusal::WindowsDisplayOwned
                        .deck_reason()
                        .to_string()
                }
            })?;
        let admission = self
            .admission
            .admit_new()
            .map_err(|error| format!("session admission denied: {error}"))?;
        Ok(BrokerAgentPermit {
            admission_runtime: Arc::clone(&self.admission),
            admission: Some(admission),
            _display: display,
        })
    }

    async fn acquire_after_authenticated_takeover(
        &self,
        timeout: Duration,
    ) -> Result<BrokerAgentPermit, String> {
        let display = tokio::time::timeout(timeout, self.slot.clone().acquire_owned())
            .await
            .map_err(|_| {
                if self.admission.holder_lock_refused() {
                    return DESK_HELD_LOCK_REFUSED.to_string();
                }
                format!(
                    "same-user detached-session takeover did not finish display restoration \
                     within {} seconds",
                    timeout.as_secs()
                )
            })?
            .map_err(|_| "shared Windows display gate closed".to_string())?;
        let admission = self
            .admission
            .admit_new()
            .map_err(|error| format!("session admission denied after takeover: {error}"))?;
        Ok(BrokerAgentPermit {
            admission_runtime: Arc::clone(&self.admission),
            admission: Some(admission),
            _display: display,
        })
    }

    fn active_log_matches_user(&self, user_sid: &str) -> Result<bool, String> {
        Ok(self
            .active_log
            .read()
            .map_err(|_| "active agent log lock is poisoned".to_string())?
            .as_ref()
            .is_some_and(|registration| registration.user_sid == user_sid))
    }

    pub fn request_profile(
        &self,
        profile: arcen_telemetry::OperationalProfile,
        qos_targets: arcen_telemetry::QosTargets,
        use_configured_filter: bool,
    ) {
        self.controls.send_modify(|control| {
            control.sequence = control.sequence.saturating_add(1);
            control.profile_level = profile.into();
            control.qos_targets = qos_targets;
            control.use_configured_filter = use_configured_filter;
        });
    }

    pub fn request_log_reopen(&self) {
        self.controls.send_modify(|control| {
            control.sequence = control.sequence.saturating_add(1);
            control.reopen_generation = control.reopen_generation.saturating_add(1);
        });
    }

    pub fn current_profile(&self) -> arcen_telemetry::OperationalProfile {
        arcen_telemetry::OperationalProfile::try_from(self.controls.borrow().profile_level)
            .expect("broker agent control always contains a validated operational profile")
    }

    pub fn current_qos_targets(&self) -> arcen_telemetry::QosTargets {
        self.controls.borrow().qos_targets
    }

    pub(crate) fn active_log(
        &self,
    ) -> Result<RwLockReadGuard<'_, Option<ActiveAgentLogRegistration>>, String> {
        self.active_log
            .read()
            .map_err(|_| "active agent log lock is poisoned".to_string())
    }

    fn subscribe(&self) -> watch::Receiver<AgentControl> {
        self.controls.subscribe()
    }

    fn register_active_log(
        self: &Arc<Self>,
        path: std::path::PathBuf,
        user_sid: String,
    ) -> Result<ActiveAgentLog, String> {
        *self
            .active_log
            .write()
            .map_err(|_| "active agent log lock is poisoned".to_string())? =
            Some(ActiveAgentLogRegistration {
                path: path.clone(),
                user_sid: user_sid.clone(),
                ready: false,
            });
        Ok(ActiveAgentLog {
            lease: Arc::clone(self),
            path,
            log_grant: None,
        })
    }
}

struct ActiveAgentLog {
    lease: Arc<BrokerAgentLease>,
    path: std::path::PathBuf,
    log_grant: Option<crate::windows_session::SessionLogGrant>,
}

impl ActiveAgentLog {
    fn attach_grant(
        &mut self,
        grant: crate::windows_session::SessionLogGrant,
    ) -> Result<(), String> {
        if self.log_grant.is_some() {
            return Err("active agent log grant was already attached".to_string());
        }
        let mut active = self
            .lease
            .active_log
            .write()
            .map_err(|_| "active agent log lock is poisoned".to_string())?;
        let registration = active
            .as_mut()
            .filter(|registration| registration.path == self.path)
            .ok_or_else(|| "active agent log reservation disappeared".to_string())?;
        self.log_grant = Some(grant);
        registration.ready = true;
        Ok(())
    }
}

impl Drop for ActiveAgentLog {
    fn drop(&mut self) {
        if let Ok(mut active) = self.lease.active_log.write() {
            if active.as_ref().map(|entry| &entry.path) == Some(&self.path) {
                drop(self.log_grant.take());
                *active = None;
            }
        }
        self.lease.handover.detached();
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    ws: crate::resume::DirectSessionSocket,
    cfg: HostConfig,
    disclaimer: Option<Arc<PreparedDisclaimer>>,
    peer: String,
    preauth_guard: Arc<crate::auth::PreauthGuard>,
    agent_lease: Arc<BrokerAgentLease>,
    cp_coordinator: Arc<crate::cp_pipe::CpCoordinator>,
    timezone_controller: Arc<crate::timezone::TimezoneController>,
    profile: arcen_telemetry::OperationalProfile,
    emitter: LifecycleEmitter,
    resume_registry: Arc<crate::resume::ResumeRegistry>,
    host_identity: arcen_identity::HostIdentity,
    session_shutdown: watch::Receiver<bool>,
) {
    if let Err(error) = run_broker(
        ws,
        cfg,
        disclaimer,
        &peer,
        preauth_guard,
        agent_lease,
        cp_coordinator,
        timezone_controller,
        profile,
        &emitter,
        resume_registry,
        host_identity,
        session_shutdown,
    )
    .await
    {
        tracing::warn!(target: SESSION, %peer, %error, "broker session failed");
    }
}

/// Classify the authenticated account against the machine's WTS sessions,
/// moving a safe disconnected session onto or away from the physical console
/// first if that is what stands between it and a desktop.
///
/// Windows serves one interactive desktop per station and the capture pipeline
/// can only duplicate the console's adapter, so an account whose desktop is
/// parked in another session — which is what every RDP user leaves behind when
/// they close the client — used to get a flat refusal it could not act on. The
/// move is the documented `WTSConnectSessionW` operation. The classifier proves
/// by token match that the source belongs to the account being admitted, and
/// will only target another account's console session once Windows reports it
/// disconnected rather than locked-or-active.
///
/// Exactly one move is attempted. If it does not produce a bindable console the
/// caller sees an ordinary rejection, never a retry loop against the display.
fn classify_bind_with_console_takeover(
    account: &crate::auth::AuthenticatedAccount,
    peer: &str,
) -> Result<crate::windows_session::BindStatus, String> {
    let status = crate::windows_session::classify_bind(account)?;
    let crate::windows_session::BindStatus::Reconnect { source, target } = status else {
        if matches!(status, crate::windows_session::BindStatus::Rejected(..)) {
            // The field report that motivated this path produced one terse
            // reason and nothing else, so the topology had to be guessed at.
            // Record the shape whenever a bind is refused.
            tracing::warn!(
                target: SESSION,
                %peer,
                topology = %crate::windows_session::topology_summary(),
                "console bind refused; recording WTS topology"
            );
        }
        return Ok(status);
    };
    tracing::info!(
        target: SESSION,
        %peer,
        source_session = source,
        console_session = target,
        topology = %crate::windows_session::topology_summary(),
        "moving the account's existing session onto the physical console"
    );
    if let Err(error) = crate::windows_session::move_to_console(source, target) {
        tracing::warn!(
            target: SESSION,
            %peer,
            source_session = source,
            console_session = target,
            %error,
            topology = %crate::windows_session::topology_summary(),
            "could not move the account's session onto the physical console"
        );
        return Ok(crate::windows_session::BindStatus::Rejected(
            "the account's existing session could not be moved to the physical console",
            None,
        ));
    }
    let status = crate::windows_session::classify_bind(account)?;
    if matches!(status, crate::windows_session::BindStatus::Reconnect { .. }) {
        // A second move would be a loop against the display. Refuse instead.
        tracing::warn!(
            target: SESSION,
            %peer,
            topology = %crate::windows_session::topology_summary(),
            "console move completed but the session is still not on the console"
        );
        return Ok(crate::windows_session::BindStatus::Rejected(
            "the account's session did not settle on the physical console",
            None,
        ));
    }
    tracing::info!(
        target: SESSION,
        %peer,
        source_session = source,
        topology = %crate::windows_session::topology_summary(),
        "account session is now on the physical console"
    );
    Ok(status)
}

fn rejected_console_client_message(reason: &str) -> String {
    format!("Remote sign-in is unavailable: {reason}.")
}

struct RejectedBindMessage {
    reason_class: &'static str,
    text: String,
}

/// What the Deck is told about a refused console bind: the typed refusal
/// (another account, or another remote-desktop service named as Windows
/// reports it) when there is one, else the classifier's reason.
fn rejected_bind_message(
    reason: &'static str,
    notice: Option<&arcen_session::console_session::ConsoleNotice>,
) -> RejectedBindMessage {
    let service = notice.and_then(arcen_session::console_session::ConsoleNotice::service);
    let reason_class = notice.map_or("ineligible_console_state", |notice| notice.token());
    tracing::warn!(
        target: SESSION,
        reason,
        reason_class,
        win_station = service.and_then(|service| service.pam_service()).unwrap_or(""),
        protocol = service.and_then(|service| service.process()).unwrap_or(""),
        "credential provider dispatch rejected for ambiguous console state"
    );
    RejectedBindMessage {
        reason_class,
        text: notice.map_or_else(
            || rejected_console_client_message(reason),
            arcen_session::console_session::ConsoleNotice::deck_reason,
        ),
    }
}

/// How long the requester's sign-in waits for Windows to show the sign-in
/// screen again after a confirmed sign-out ended the session.
const ENTRY_SETTLE: Duration = Duration::from_secs(30);

/// What a sign-in does after `arcen_session::session_handover` decided
/// (ADR 0025 §13).
enum HandoverGate {
    /// The account's own session, a fresh sign-in, or a refusal the console
    /// classifier words as before: carry on with it.
    Proceed,
    /// A confirmed change of account signed the other account out; the
    /// requester now signs in, holding the console's reservation.
    Entered(EntryGuard),
    /// The Deck was answered (a refusal, a cancelled, stale or blocked
    /// change of account); nothing more happens.
    Done,
}

/// The requester's reservation of the console after a completed sign-out
/// (`EntryPermit`); dropping it unfinished is a failed sign-in.
struct EntryGuard {
    lease: Arc<BrokerAgentLease>,
    permit: Option<arcen_session::session_handover::logout::EntryPermit>,
}

impl EntryGuard {
    fn finish(mut self, signed_in: bool) {
        self.release(signed_in);
    }

    fn release(&mut self, signed_in: bool) {
        let Some(permit) = self.permit.take() else {
            return;
        };
        if let Some(reason) = self
            .lease
            .handover
            .with_ledger(|ledger| ledger.login_finished(permit, signed_in))
        {
            tracing::warn!(
                target: SESSION,
                reason_class = reason.token(),
                "the sign-in after a change of account did not finish"
            );
        }
    }
}

impl Drop for EntryGuard {
    fn drop(&mut self) {
        self.release(false);
    }
}

fn emit_session_handover(
    emitter: &LifecycleEmitter,
    session_log_id: &CorrelationId,
    user: &str,
    peer: &str,
    reason: arcen_session::session_handover::HandoverReason,
    remote_client: Option<arcen_session::session_handover::RemoteClient>,
) {
    tracing::info!(
        target: SESSION,
        %peer,
        reason_class = reason.token(),
        remote_client = remote_client.map_or("", |client| client.token()),
        "session handover"
    );
    let Some(fields) = reason.fields(
        Some(arcen_session::session_handover::displays::AttachmentKind::Connect),
        remote_client,
    ) else {
        return;
    };
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::SessionHandover,
        session_log_id.clone(),
        fields,
        Some(user.to_owned()),
        local_hostname(),
        Some(peer.to_owned()),
        None,
    );
}

/// Who holds the desktop now, as the shared contract reads it.
fn read_occupant(
    agent_lease: &BrokerAgentLease,
    account: &crate::auth::AuthenticatedAccount,
) -> (
    arcen_session::session_handover::ConsoleOccupant,
    crate::windows_session::HolderReading,
) {
    let reading = crate::windows_session::read_desktop_holder(account).unwrap_or_else(|error| {
        tracing::info!(target: SESSION, %error, "who holds the desktop could not be read");
        crate::windows_session::HolderReading::Unknown
    });
    let boot = crate::owner_guard::boot_id()
        .map_err(|error| {
            tracing::info!(target: SESSION, %error, "the boot identifier could not be read");
        })
        .ok();
    let arcen_attached = match &reading {
        crate::windows_session::HolderReading::Session { owner, .. } => agent_lease
            .active_log_matches_user(&owner.sid)
            .unwrap_or(true),
        _ => false,
    };
    let occupant = crate::session_handover::occupant(
        &reading,
        boot.as_deref(),
        agent_lease.handover.epoch(),
        arcen_attached,
    );
    (occupant, reading)
}

/// Sends the shared refusal `refusal` (its code first) and logs it.
#[allow(clippy::too_many_arguments)]
async fn refuse_handover(
    ws: &mut crate::resume::DirectSessionSocket,
    refusal: arcen_session::session_handover::HandoverRefusal,
    deck_account_switch_v1: bool,
    emitter: &LifecycleEmitter,
    session_log_id: &CorrelationId,
    user: &str,
    peer: &str,
) -> Result<(), String> {
    let code = refusal.console_refusal(
        arcen_session::console_session::ConsoleOrigin::DisplayManager,
        deck_account_switch_v1,
    );
    emit_session_handover(emitter, session_log_id, user, peer, refusal.reason(), None);
    emit_session_auth_fail(
        emitter,
        session_log_id.clone(),
        Some(user),
        peer,
        "desktop",
        code.token(),
    );
    send_session_setup_failure(
        ws,
        &arcen_session::console_session::ConsoleNotice::from(code).deck_reason(),
    )
    .await
}

/// The shared change-of-account decision for an authenticated sign-in,
/// taken before any session is moved, unlocked or signed in: a confirmed
/// change of account in flight refuses everyone it holds off, and another
/// account's idle session is offered for a graceful sign-out to a Deck
/// that can confirm it.
#[allow(clippy::too_many_arguments)]
async fn handover_gate(
    ws: &mut crate::resume::DirectSessionSocket,
    agent_lease: &Arc<BrokerAgentLease>,
    connection: arcen_session::session_handover::consent::ConnectionId,
    account: &crate::auth::AuthenticatedAccount,
    deck_account_switch_v1: bool,
    emitter: &LifecycleEmitter,
    session_log_id: &CorrelationId,
    peer: &str,
) -> Result<HandoverGate, String> {
    use arcen_session::session_handover::{HandoverDecision, HandoverRefusal};
    let user = account.requested_name().to_string();
    let Some(requester) = account
        .string_sid()
        .ok()
        .and_then(|sid| crate::session_handover::principal(&sid))
        .map(arcen_session::session_handover::AuthenticatedPrincipal::after_authentication)
    else {
        return Ok(HandoverGate::Proceed);
    };
    let (occupant, reading) = read_occupant(agent_lease, account);
    let route = crate::session_handover::route(deck_account_switch_v1);
    let handover = &agent_lease.handover;
    let decided = handover.with_ledger(|ledger| {
        ledger.decide(connection, &requester, &occupant, route, handover.now())
    });
    if let Some(lapse) = decided.lapsed {
        emit_session_handover(emitter, session_log_id, &user, peer, lapse.reason(), None);
    }
    match decided.decision {
        HandoverDecision::Refuse(
            refusal @ (HandoverRefusal::SwitchInProgress | HandoverRefusal::SigningOut),
        ) => {
            refuse_handover(
                ws,
                refusal,
                deck_account_switch_v1,
                emitter,
                session_log_id,
                &user,
                peer,
            )
            .await?;
            Ok(HandoverGate::Done)
        }
        // The console classifier words these as it always has.
        HandoverDecision::Refuse(refusal) => {
            let remote_client = match refusal {
                HandoverRefusal::Busy(client) => Some(client),
                _ => None,
            };
            emit_session_handover(
                emitter,
                session_log_id,
                &user,
                peer,
                refusal.reason(),
                remote_client,
            );
            Ok(HandoverGate::Proceed)
        }
        HandoverDecision::SignInFresh => Ok(HandoverGate::Proceed),
        decision @ (HandoverDecision::JoinOwnSession { .. }
        | HandoverDecision::JoinOwnSessionAfterIncumbent(_)) => {
            // Before the slow attach: an open offer to sign this session out
            // is withdrawn now, not when the agent starts. The decided layout
            // is logged only: this Pier's display lease lays out the console
            // for every attachment and puts it back on leave (PD-032, PD-043).
            let returned = handover.with_ledger(|ledger| ledger.remote_client_returned());
            tracing::info!(
                target: SESSION,
                %peer,
                layout = ?decision.layout(),
                ledger = ?returned,
                "the account joins its own session"
            );
            emit_session_handover(
                emitter,
                session_log_id,
                &user,
                peer,
                arcen_session::session_handover::HandoverReason::ReusedDesktop,
                None,
            );
            Ok(HandoverGate::Proceed)
        }
        HandoverDecision::OfferSwitch(candidate) => {
            let crate::windows_session::HolderReading::Session { session_id, .. } = reading else {
                return Ok(HandoverGate::Proceed);
            };
            run_account_switch(
                ws,
                agent_lease,
                connection,
                candidate,
                session_id,
                account,
                &requester,
                emitter,
                session_log_id,
                peer,
            )
            .await
        }
    }
}

/// Offer, answer, read again, sign out gracefully, prove the exact session
/// ended: `arcen_session::session_handover::consent`, on Windows.
#[allow(clippy::too_many_arguments)]
async fn run_account_switch(
    ws: &mut crate::resume::DirectSessionSocket,
    agent_lease: &Arc<BrokerAgentLease>,
    connection: arcen_session::session_handover::consent::ConnectionId,
    candidate: arcen_session::session_handover::SwitchCandidate,
    target_session_id: u32,
    account: &crate::auth::AuthenticatedAccount,
    requester: &arcen_session::session_handover::AuthenticatedPrincipal,
    emitter: &LifecycleEmitter,
    session_log_id: &CorrelationId,
    peer: &str,
) -> Result<HandoverGate, String> {
    use arcen_protocol::messages::{
        AccountSwitchChoiceMsg, AccountSwitchOfferMsg, AccountSwitchOutcomeMsg,
        AccountSwitchReplyMsg, AccountSwitchResultMsg, ACCOUNT_SWITCH_REPLY,
    };
    use arcen_session::session_handover::consent::{
        ReplyRejection, SwitchNonce, DEFAULT_OFFER_LIFETIME_SECS,
    };
    use arcen_session::session_handover::logout::{
        LogoutBlock, LogoutOutcome, LogoutVerdict, SessionExitProof, SessionPresence,
        LOGOUT_COMPLETION_TIMEOUT,
    };
    use arcen_session::session_handover::HandoverReason;
    let user = account.requested_name().to_string();
    let handover = &agent_lease.handover;
    let mut bytes = [0u8; arcen_session::session_handover::consent::SWITCH_NONCE_BYTES];
    getrandom::getrandom(&mut bytes).map_err(|error| format!("offer nonce: {error}"))?;
    let nonce = SwitchNonce::from_random(bytes).ok_or("offer nonce was rejected")?;
    let opened = handover.with_ledger(|ledger| {
        ledger.open(
            candidate,
            connection,
            nonce,
            handover.now(),
            DEFAULT_OFFER_LIFETIME_SECS,
        )
    });
    let ticket = match opened {
        Ok(opened) => {
            if let Some(lapse) = opened.lapsed {
                emit_session_handover(emitter, session_log_id, &user, peer, lapse.reason(), None);
            }
            opened.ticket
        }
        Err(refusal) => {
            tracing::warn!(target: SESSION, %peer, ?refusal, "no change of account was offered");
            match refusal.handover_refusal() {
                Some(refusal) => {
                    refuse_handover(ws, refusal, true, emitter, session_log_id, &user, peer)
                        .await?;
                }
                None => {
                    send_session_setup_failure(ws, "A change of account could not be offered.")
                        .await?;
                }
            }
            return Ok(HandoverGate::Done);
        }
    };
    let offer_id = ticket.nonce.to_hex();
    let result = |outcome| AccountSwitchResultMsg::new(offer_id.clone(), outcome);
    let offer = AccountSwitchOfferMsg::new(offer_id.clone(), ticket.expires_in_secs)
        .map_err(|error| format!("account switch offer: {error}"))?;
    send_json(ws, &offer, "account_switch_offer").await?;
    emit_session_handover(
        emitter,
        session_log_id,
        &user,
        peer,
        HandoverReason::SwitchOffered,
        None,
    );
    let reply: Result<AccountSwitchReplyMsg, String> = recv_typed(
        ws,
        ACCOUNT_SWITCH_REPLY,
        Duration::from_secs(u64::from(ticket.expires_in_secs) + 1),
    )
    .await;
    let reply = match reply.and_then(|reply| {
        reply
            .validate()
            .map(|()| reply)
            .map_err(|error| error.to_string())
    }) {
        Ok(reply) => reply,
        Err(error) => {
            let now = handover.now();
            let reason = handover.with_ledger(|ledger| {
                ledger
                    .expire(now)
                    .map(|lapse| lapse.reason())
                    .or_else(|| ledger.requester_left(connection))
            });
            tracing::info!(target: SESSION, %peer, %error, "no answer to the change of account");
            if let Some(reason) = reason {
                emit_session_handover(emitter, session_log_id, &user, peer, reason, None);
            }
            let outcome = if reason == Some(HandoverReason::SwitchExpired) {
                AccountSwitchOutcomeMsg::Expired
            } else {
                AccountSwitchOutcomeMsg::Rejected
            };
            let _ = send_json(ws, &result(outcome), "account_switch_result").await;
            return Ok(HandoverGate::Done);
        }
    };
    let presented = SwitchNonce::parse_hex(&reply.offer_id);
    let rejected = |rejection: ReplyRejection| match rejection {
        ReplyRejection::Expired => AccountSwitchOutcomeMsg::Expired,
        ReplyRejection::Stale(_) => AccountSwitchOutcomeMsg::Stale,
        _ => AccountSwitchOutcomeMsg::Rejected,
    };
    let Some(presented) = presented else {
        let reason = handover.with_ledger(|ledger| ledger.requester_left(connection));
        if let Some(reason) = reason {
            emit_session_handover(emitter, session_log_id, &user, peer, reason, None);
        }
        send_json(
            ws,
            &result(AccountSwitchOutcomeMsg::Rejected),
            "account_switch_result",
        )
        .await?;
        return Ok(HandoverGate::Done);
    };
    if reply.choice == AccountSwitchChoiceMsg::Cancel {
        let cancelled =
            handover.with_ledger(|ledger| ledger.cancel(connection, &presented, handover.now()));
        let (reason, outcome) = match cancelled {
            Ok(()) => (
                HandoverReason::SwitchCancelled,
                AccountSwitchOutcomeMsg::Cancelled,
            ),
            Err(rejection) => (rejection.reason(), rejected(rejection)),
        };
        emit_session_handover(emitter, session_log_id, &user, peer, reason, None);
        send_json(ws, &result(outcome), "account_switch_result").await?;
        return Ok(HandoverGate::Done);
    }
    // Read the facts again immediately before asking for the sign-out.
    let (fresh, reading) = read_occupant(agent_lease, account);
    let authority = match handover
        .with_ledger(|ledger| ledger.confirm(connection, &presented, handover.now(), &fresh))
    {
        Ok(authority) => authority,
        Err(rejection) => {
            tracing::info!(target: SESSION, %peer, ?rejection, "the change of account was not confirmed");
            emit_session_handover(
                emitter,
                session_log_id,
                &user,
                peer,
                rejection.reason(),
                None,
            );
            send_json(ws, &result(rejected(rejection)), "account_switch_result").await?;
            return Ok(HandoverGate::Done);
        }
    };
    let crate::windows_session::HolderReading::Session {
        session_id, owner, ..
    } = reading
    else {
        // `confirm` matched the exact identity, so this cannot be.
        return Err("the confirmed session was not read".to_string());
    };
    debug_assert_eq!(session_id, target_session_id);
    emit_session_handover(
        emitter,
        session_log_id,
        &user,
        peer,
        HandoverReason::LogoutRequested,
        None,
    );
    tracing::info!(
        target: SESSION,
        %peer,
        windows_session_id = session_id,
        "asking Windows for the ordinary sign-out of the confirmed session"
    );
    let target = authority.target().clone();
    let sign_out = tokio::task::spawn_blocking(move || {
        if let Err(error) = crate::windows_session::request_sign_out(session_id, &owner) {
            tracing::warn!(
                target: SESSION,
                windows_session_id = session_id,
                %error,
                "the sign-out could not be asked for"
            );
            return LogoutOutcome::Failed;
        }
        let deadline = std::time::Instant::now() + LOGOUT_COMPLETION_TIMEOUT;
        let last = loop {
            let presence = crate::windows_session::session_presence(session_id, &owner);
            if let Some(proof) = SessionExitProof::read_back(&target, presence) {
                return LogoutOutcome::Completed(proof);
            }
            if std::time::Instant::now() >= deadline {
                break presence;
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        // Still signed in when the time ran out: an application refused.
        if last == SessionPresence::Present {
            LogoutOutcome::Vetoed
        } else {
            LogoutOutcome::TimedOut
        }
    });
    // The sign-out runs to its end whatever the requester does; a requester
    // that leaves meanwhile is noticed at once and is not signed in after it.
    tokio::pin!(sign_out);
    let mut requester_gone = false;
    let outcome = loop {
        tokio::select! {
            outcome = &mut sign_out => break outcome.unwrap_or(LogoutOutcome::Failed),
            message = ws.next(), if !requester_gone => {
                if matches!(message, None | Some(Err(_)) | Some(Ok(Message::Close(_)))) {
                    requester_gone = true;
                    handover.with_ledger(|ledger| ledger.requester_left(connection));
                    tracing::info!(
                        target: SESSION,
                        %peer,
                        "the requester left while the confirmed session signs out"
                    );
                }
            }
        }
    };
    let verdict =
        handover.with_ledger(|ledger| ledger.finish_logout(authority, outcome, handover.now()));
    emit_session_handover(emitter, session_log_id, &user, peer, verdict.reason(), None);
    match verdict {
        LogoutVerdict::Completed { permit, ended } => {
            debug_assert_eq!(permit.requester(), requester);
            tracing::info!(
                target: SESSION,
                %peer,
                ended_session = ended.session().as_str(),
                "the confirmed session ended; the requester signs in"
            );
            send_json(
                ws,
                &result(AccountSwitchOutcomeMsg::SignedOut),
                "account_switch_result",
            )
            .await?;
            // Windows takes a moment to bring the sign-in screen back to the
            // console once the session ended.
            let settle = std::time::Instant::now() + ENTRY_SETTLE;
            while std::time::Instant::now() < settle
                && matches!(
                    crate::windows_session::classify_bind(account),
                    Ok(crate::windows_session::BindStatus::Rejected(..)) | Err(_)
                )
            {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(500)) => {}
                    message = ws.next() => {
                        if matches!(message, None | Some(Err(_)) | Some(Ok(Message::Close(_)))) {
                            if let Some(reason) =
                                handover.with_ledger(|ledger| ledger.requester_left(connection))
                            {
                                emit_session_handover(
                                    emitter, session_log_id, &user, peer, reason, None,
                                );
                            }
                            drop(permit);
                            return Ok(HandoverGate::Done);
                        }
                    }
                }
            }
            Ok(HandoverGate::Entered(EntryGuard {
                lease: Arc::clone(agent_lease),
                permit: Some(permit),
            }))
        }
        LogoutVerdict::CompletedRequesterGone { .. } => Ok(HandoverGate::Done),
        LogoutVerdict::Blocked(block) => {
            let outcome = match block {
                LogoutBlock::Vetoed => AccountSwitchOutcomeMsg::LogoutVetoed,
                LogoutBlock::TimedOut => AccountSwitchOutcomeMsg::LogoutTimedOut,
                LogoutBlock::Failed | LogoutBlock::ExitUnproven | LogoutBlock::NotCommitting => {
                    AccountSwitchOutcomeMsg::LogoutFailed
                }
            };
            tracing::warn!(target: SESSION, %peer, ?block, "the change of account stopped");
            send_json(ws, &result(outcome), "account_switch_result").await?;
            Ok(HandoverGate::Done)
        }
    }
}

/// Session 0 cannot read the outputs while Windows shows its sign-in or lock
/// screen; the offer stands and the user's session reads them. Said once at
/// info, then at debug: it recurs on every sign-in at that screen.
fn log_outputs_read_after_sign_in(
    error: &crate::multi_monitor_gate::OutputInventoryError,
    nvidia_headless: bool,
) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let message = if nvidia_headless {
        "Windows multi-monitor offered without attached outputs before sign-in; NVIDIA headless provisioning creates them in the user's session"
    } else {
        "Windows multi-monitor offered although the outputs cannot be read before sign-in; the user's session reads them and serves what they can show"
    };
    if LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::debug!(target: DISPLAY, %error, "{message}");
    } else {
        tracing::info!(target: DISPLAY, %error, "{message}");
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_broker(
    mut ws: crate::resume::DirectSessionSocket,
    mut cfg: HostConfig,
    disclaimer: Option<Arc<PreparedDisclaimer>>,
    peer: &str,
    preauth_guard: Arc<crate::auth::PreauthGuard>,
    agent_lease: Arc<BrokerAgentLease>,
    cp_coordinator: Arc<crate::cp_pipe::CpCoordinator>,
    timezone_controller: Arc<crate::timezone::TimezoneController>,
    profile: arcen_telemetry::OperationalProfile,
    emitter: &LifecycleEmitter,
    resume_registry: Arc<crate::resume::ResumeRegistry>,
    host_identity: arcen_identity::HostIdentity,
    session_shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    cfg.debug_diagnostics = profile.includes(arcen_telemetry::OperationalProfile::Debug);
    log_state(peer, ServerState::Authenticating);
    let resume_supported = cfg.reconnect_window_secs > 0;
    let mut multi_monitor_gate =
        crate::multi_monitor_gate::MultiMonitorGate::from_config(&cfg.multi_monitor, cfg.encoder);
    if cfg.iddcx.enabled {
        if let Err(error) = crate::iddcx::probe_strict_readiness(&cfg.iddcx) {
            tracing::warn!(
                target: DISPLAY,
                %error,
                "IddCx strict capability gate withheld multi_monitor_v1"
            );
            multi_monitor_gate = crate::multi_monitor_gate::MultiMonitorGate::disabled();
            cfg.multi_monitor.advertise_enabled = false;
        }
    }
    if cfg.multi_monitor.advertise_enabled && !cfg.iddcx.enabled {
        let allowed = cfg.multi_monitor.allowed_adapters.clone();
        let read = tokio::task::spawn_blocking(move || {
            crate::gpu_probe::read_physical_output_inventory(&allowed)
        })
        .await
        .map_err(|error| format!("join multi-monitor inventory probe: {error}"))?;
        let (gate, verdict) = crate::multi_monitor_gate::gate_after_preauth_read(
            multi_monitor_gate,
            read.as_ref(),
            cfg.multi_monitor.nvidia_headless_effective(),
        );
        multi_monitor_gate = gate;
        match (verdict, read.as_ref().err()) {
            (arcen_outputs::admission::PreauthOutputsVerdict::Withhold, error) => {
                cfg.multi_monitor.advertise_enabled = false;
                tracing::warn!(
                    target: DISPLAY,
                    error = ?error.map(ToString::to_string),
                    "Windows multi-monitor advertisement withheld: selected adapter has no attached or provisionable outputs; single-display sessions remain available"
                );
            }
            (
                arcen_outputs::admission::PreauthOutputsVerdict::AdvertiseReadAfterSignIn,
                Some(error),
            ) => {
                log_outputs_read_after_sign_in(
                    error,
                    cfg.multi_monitor.nvidia_headless_effective(),
                );
            }
            _ => {}
        }
    }
    let multi_monitor_offer = crate::multi_monitor_gate::build_offer(&multi_monitor_gate);
    tracing::info!(
        target: DISPLAY,
        advertise_enabled = cfg.multi_monitor.advertise_enabled,
        nvidia_headless_enabled = cfg.multi_monitor.nvidia_headless_effective(),
        configured_max_monitors = ?cfg.multi_monitor.max_monitors,
        effective_max_monitors = multi_monitor_offer
            .as_ref()
            .map_or(0, AuthMultiMonitorOfferMsg::max_monitors),
        nvenc_session_limit = ?cfg.multi_monitor.nvenc_session_limit,
        nvenc_capacity_policy = if cfg.multi_monitor.nvenc_session_limit.is_some() {
            "operator_ceiling_then_runtime_probe"
        } else {
            "runtime_probe"
        },
        allow_software_fallback = cfg.multi_monitor.allow_software_fallback,
        allowed_adapters = ?cfg.multi_monitor.allowed_adapters,
        "effective Windows multi-monitor admission policy"
    );
    let request = build_auth_request(
        disclaimer.as_deref(),
        resume_supported,
        false,
        multi_monitor_offer,
    );
    send_json(&mut ws, &request, "auth_request").await?;

    let auth_response_timeout = if disclaimer.is_some() {
        INTERACTIVE_AUTH_RESPONSE_TIMEOUT
    } else {
        AUTH_RESPONSE_TIMEOUT
    };
    let mut response: AuthResponse =
        recv_typed(&mut ws, AUTH_RESPONSE, auth_response_timeout).await?;
    let (session_log_id, replaced) = resolve_session_log_id(response.session_log_id.as_deref())?;
    if replaced {
        tracing::warn!(
            target: SESSION,
            %peer,
            sid = %session_log_id,
            "client session log id was absent or invalid; generated host fallback"
        );
    }
    let span = tracing::info_span!(
        target: SESSION,
        "windows_connection",
        sid = %session_log_id
    );
    if authentication_route(&response) == AuthenticationRoute::ResumeRegistry {
        return async {
            if !resume_supported {
                clear_resume_secrets(&mut response);
                send_resume_rejection(
                    &mut ws,
                    "session resume is unavailable",
                    ResumeErrorCode::Unsupported,
                )
                .await
                .map_err(|error| error.to_string())?;
                return Ok(());
            }
            let prepared =
                resume_registry.prepare_resume(&response, &host_identity, &session_log_id);
            clear_resume_secrets(&mut response);
            match prepared {
                Ok(permit) => match resume_registry.handoff(permit, ws, session_log_id) {
                    Ok(()) => Ok(()),
                    Err((socket, rejection)) => {
                        let mut socket = *socket;
                        rejection.notify_terminal_owner();
                        send_resume_rejection(&mut socket, rejection.message, rejection.code).await
                    }
                },
                Err(rejection) => {
                    rejection.notify_terminal_owner();
                    send_resume_rejection(&mut ws, rejection.message, rejection.code).await
                }
            }
        }
        .instrument(span)
        .await;
    }
    let acknowledged_disclaimer = validate_disclaimer_acknowledgment(disclaimer, &response)?;
    run_correlated_broker(
        ws,
        cfg,
        peer,
        preauth_guard,
        agent_lease,
        cp_coordinator,
        timezone_controller,
        response,
        acknowledged_disclaimer,
        session_log_id,
        profile,
        emitter,
        resume_registry,
        host_identity,
        session_shutdown,
    )
    .instrument(span)
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_correlated_broker(
    mut ws: crate::resume::DirectSessionSocket,
    mut cfg: HostConfig,
    peer: &str,
    preauth_guard: Arc<crate::auth::PreauthGuard>,
    agent_lease: Arc<BrokerAgentLease>,
    cp_coordinator: Arc<crate::cp_pipe::CpCoordinator>,
    timezone_controller: Arc<crate::timezone::TimezoneController>,
    mut response: AuthResponse,
    acknowledged_disclaimer: Option<AcknowledgedDisclaimer>,
    session_log_id: CorrelationId,
    profile: arcen_telemetry::OperationalProfile,
    emitter: &LifecycleEmitter,
    resume_registry: Arc<crate::resume::ResumeRegistry>,
    host_identity: arcen_identity::HostIdentity,
    mut session_shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let active_transport = ws.transport_capability();
    tracing::info!(target: SESSION, %peer, "session log correlation bound");
    if let Err(error) = validate_auth_response(&response) {
        // The refusal happens before authentication or any display mutation;
        // tell the Deck why instead of dropping the socket.
        send_auth_result(&mut ws, false, &error).await?;
        tracing::warn!(target: SESSION, %peer, %error, "client display plan rejected");
        return Ok(());
    }
    let resume_disclaimer_binding = crate::resume::disclaimer_binding(
        acknowledged_disclaimer
            .as_ref()
            .map(|acknowledged| acknowledged.disclaimer.as_ref()),
    )
    .map_err(|_| "could not construct fixed disclaimer resume binding".to_string())?;
    let mut resume_opt_in = if cfg.reconnect_window_secs > 0 && response.resume_requested {
        response
            .resume_holder_nonce
            .as_deref()
            .and_then(crate::resume::decode_holder_nonce)
            .zip(crate::resume::TopologyBinding::from_response(&response).ok())
    } else {
        None
    };
    clear_resume_material(&mut response);
    let credential = zeroize::Zeroizing::new(std::mem::take(&mut response.credential));
    let attempt = match AUTH_THROTTLE.begin(
        arcen_session::auth_throttle::peer_address(peer),
        &response.username,
    ) {
        Ok(attempt) => attempt,
        Err(refusal) => {
            drop(credential);
            send_auth_result(
                &mut ws,
                false,
                arcen_session::auth_throttle::THROTTLED_MESSAGE,
            )
            .await?;
            tracing::warn!(
                target: SESSION,
                %peer,
                retry_after_secs = refusal.retry_after.as_secs(),
                "sign-in refused without checking the password: too many recent failures"
            );
            emit_session_auth_fail(
                emitter,
                session_log_id.clone(),
                Some(&response.username),
                peer,
                "throttle",
                "too_many_attempts",
            );
            return Ok(());
        }
    };
    let (account, credential) = match authenticate_with_deadline(
        CREDENTIAL_CHECK_TIMEOUT,
        crate::auth::authenticate_windows(
            response.username.clone(),
            credential,
            preauth_guard,
            attempt,
        ),
    )
    .await
    {
        Ok(pair) => pair,
        Err(error) => {
            // Only Windows refusing the credential reads as a wrong
            // password; a sign-in service that could not check it says so
            // (#562).
            send_auth_result(&mut ws, false, error.deck_reason).await?;
            tracing::warn!(
                target: SESSION,
                %peer,
                %error,
                reason_class = error.reason_class,
                "authentication rejected"
            );
            emit_session_auth_fail(
                emitter,
                session_log_id.clone(),
                Some(&response.username),
                peer,
                "credential_verification",
                error.reason_class,
            );
            return Ok(());
        }
    };
    // The video request, only now that the password is proved and before the
    // Deck is answered or a session is touched (`arcen_session::session_setup`):
    // a request this host cannot serve is refused with its reason and is not a
    // failed sign-in.
    cfg.deck_display_refresh_hz = response.display_refresh_hz();
    cfg.set_deck_monitor_refresh(&response);
    if let Some(request) = response.initial_video.as_ref() {
        tracing::debug!(
            target: SESSION,
            %peer,
            requested_transfer = request.quality.transfer.as_str(),
            requested_primaries = request.quality.color_primaries.as_str(),
            "auth-time video request received"
        );
        if let Err(error) = cfg.apply_initial_video_request(request) {
            drop(credential);
            let refusal = SetupRefusal::video_request(&error);
            send_session_setup_failure(&mut ws, &refusal.message()).await?;
            tracing::warn!(
                target: SESSION,
                %peer,
                %error,
                "auth-time video request rejected before display or encoder creation"
            );
            emit_session_auth_fail(
                emitter,
                session_log_id.clone(),
                Some(&response.username),
                peer,
                refusal.log_stage(),
                refusal.log_reason_class(),
            );
            return Ok(());
        }
        tracing::debug!(
            target: SESSION,
            %peer,
            resolved_transfer = cfg.transfer.token(),
            resolved_primaries = cfg.color_primaries.token(),
            "auth-time video request resolved"
        );
    }
    let refine_grant = refine_lane_grant(&cfg, &response);
    let handover_connection = agent_lease.handover.connection();
    let entry = match handover_gate(
        &mut ws,
        &agent_lease,
        handover_connection,
        &account,
        response.account_switch_v1,
        emitter,
        &session_log_id,
        peer,
    )
    .await?
    {
        HandoverGate::Proceed => None,
        HandoverGate::Entered(entry) => Some(entry),
        HandoverGate::Done => return Ok(()),
    };
    // Existing active-session attach is unchanged. Only when no SID-matching
    // session exists (or a matching one is locked) do we hand the credential to
    // the Credential Provider for a remote first-login / unlock.
    // This sign-in binds the account's session now (joins it, unlocks it or
    // signs it in): a watch of an earlier failed sign-in must not lock it.
    // Unless this sign-in binds the session or dispatches its own
    // credential, the watches are re-armed when this guard drops.
    let paused_watches = cancel_failed_sign_in_watches(&account);
    let mut takeover_credential = None;
    let (mut identity, mut selected, mut identity_binding) =
        match classify_bind_with_console_takeover(&account, peer) {
            Ok(crate::windows_session::BindStatus::Bound(identity, selected)) => {
                // An unlocked session needs no credential, unless a departing
                // Deck's hand-back locks it while this sign-in waits to take
                // it over (below); it is scrubbed once that is settled.
                takeover_credential = Some(credential);
                (identity, selected, "existing_session")
            }
            Ok(crate::windows_session::BindStatus::NoSession(session_id)) => {
                let correlation_id = crate::first_login::new_correlation_id();
                match cp_coordinator
                    .first_login(
                        &account,
                        credential,
                        crate::cp_pipe::UsageScenario::Logon,
                        session_id,
                        &correlation_id,
                    )
                    .await
                {
                    Ok((identity, selected)) => {
                        emit_cp_logon_ok(
                            emitter,
                            session_log_id.clone(),
                            &identity.user,
                            peer,
                            identity.session_id,
                        );
                        (identity, selected, "cp_first_login")
                    }
                    Err(error) => {
                        tracing::warn!(
                            target: SESSION,
                            %peer,
                            correlation_id,
                            %error,
                            "remote first-login failed"
                        );
                        guard_failed_first_login(
                            &error,
                            session_id,
                            account.string_sid(),
                            &paused_watches,
                        );
                        emit_cp_logon_fail(
                            emitter,
                            session_log_id.clone(),
                            Some(&response.username),
                            peer,
                            &error,
                        );
                        send_session_setup_failure(&mut ws, error.client_message()).await?;
                        return Ok(());
                    }
                }
            }
            Ok(crate::windows_session::BindStatus::Locked(session_id)) => {
                let correlation_id = crate::first_login::new_correlation_id();
                match cp_coordinator
                    .first_login(
                        &account,
                        credential,
                        crate::cp_pipe::UsageScenario::UnlockWorkstation,
                        session_id,
                        &correlation_id,
                    )
                    .await
                {
                    Ok((identity, selected)) => {
                        emit_cp_logon_ok(
                            emitter,
                            session_log_id.clone(),
                            &identity.user,
                            peer,
                            identity.session_id,
                        );
                        (identity, selected, "cp_exact_console_unlock")
                    }
                    Err(error) => {
                        tracing::warn!(
                            target: SESSION,
                            %peer,
                            correlation_id,
                            windows_session_id = session_id,
                            %error,
                            "remote exact-console unlock failed"
                        );
                        guard_failed_first_login(
                            &error,
                            session_id,
                            account.string_sid(),
                            &paused_watches,
                        );
                        emit_cp_logon_fail(
                            emitter,
                            session_log_id.clone(),
                            Some(&response.username),
                            peer,
                            &error,
                        );
                        send_session_setup_failure(&mut ws, error.client_message()).await?;
                        return Ok(());
                    }
                }
            }
            Ok(crate::windows_session::BindStatus::Reconnect { source, target }) => {
                // classify_bind_with_console_takeover resolves or downgrades
                // this arm, so reaching it means the takeover contract changed.
                // Fail closed rather than fall through to a session launch.
                drop(credential);
                tracing::error!(
                    target: SESSION,
                    %peer,
                    source_session = source,
                    console_session = target,
                    "unresolved console move reached the broker"
                );
                emit_session_auth_fail(
                    emitter,
                    session_log_id.clone(),
                    Some(&response.username),
                    peer,
                    "session_bind",
                    "ineligible_console_state",
                );
                send_auth_result(
                    &mut ws,
                    false,
                    "Remote sign-in is unavailable: console takeover could not be completed.",
                )
                .await?;
                return Ok(());
            }
            Ok(crate::windows_session::BindStatus::Rejected(reason, notice)) => {
                drop(credential);
                let message = rejected_bind_message(reason, notice.as_ref());
                emit_session_auth_fail(
                    emitter,
                    session_log_id.clone(),
                    Some(&response.username),
                    peer,
                    "session_bind",
                    message.reason_class,
                );
                send_session_setup_failure(&mut ws, &message.text).await?;
                return Ok(());
            }
            Ok(crate::windows_session::BindStatus::Error(error)) => {
                drop(credential);
                emit_session_auth_fail(
                    emitter,
                    session_log_id.clone(),
                    Some(&response.username),
                    peer,
                    "session_bind",
                    "bind_error",
                );
                send_session_setup_failure(&mut ws, "First sign-in is unavailable on this host.")
                    .await?;
                return Err(error);
            }
            Err(error) => {
                drop(credential);
                emit_session_auth_fail(
                    emitter,
                    session_log_id.clone(),
                    Some(&response.username),
                    peer,
                    "session_bind",
                    "bind_error",
                );
                send_session_setup_failure(&mut ws, &error).await?;
                return Err(error);
            }
        };
    if let Some(entry) = entry {
        entry.finish(true);
    }
    if !identity.state.eq_ignore_ascii_case("active") {
        resume_opt_in = None;
    }
    let native_user_sid = crate::windows_session::selected_user_sid(&selected).to_string();
    let active_session_id =
        arcen_identity::ActiveHostSessionId::new(format!("windows-wts:{}", identity.session_id))
            .map_err(|_| "active Windows session identity is invalid".to_string())?;
    let cleanup_active_session_id = active_session_id.clone();
    let native_principal = arcen_identity::NativePrincipal::Windows {
        sid: arcen_identity::WindowsSid::new(native_user_sid.clone())
            .map_err(|_| "bound Windows SID is invalid".to_string())?,
        wts_session_id: identity.session_id,
    };
    let mut took_over = false;
    let agent_permit = match resume_registry
        .fresh_authentication_decision(&native_principal)
        .map_err(|error| format!("resume registry unavailable: {error:?}"))?
    {
        FreshAuthenticatedReconnectDecision::StartNewSession => match agent_lease.try_acquire() {
            Ok(permit) => permit,
            Err(error) if agent_lease.active_log_matches_user(&native_user_sid)? => {
                let incumbent = agent_lease
                    .incumbent
                    .displace_if_silent(
                        &native_user_sid,
                        arcen_transport::liveness::PEER_SILENCE_PROOF,
                    )
                    .await;
                if let Err(refusal) = same_user_takeover_admission(incumbent) {
                    tracing::warn!(
                        target: SESSION,
                        %peer,
                        windows_session_id = identity.session_id,
                        incumbent = incumbent.token(),
                        "same-user sign-in refused: the attached Deck is alive"
                    );
                    send_session_setup_failure(&mut ws, refusal).await?;
                    return Ok(());
                }
                tracing::info!(
                    target: SESSION,
                    %peer,
                    windows_session_id = identity.session_id,
                    incumbent = incumbent.token(),
                    "same authenticated Windows user is taking over its attached session from a silent Deck"
                );
                took_over = true;
                let successor = agent_lease.announce_successor(&native_user_sid);
                let permit = match agent_lease
                    .acquire_after_authenticated_takeover(AUTHENTICATED_TAKEOVER_TIMEOUT)
                    .await
                {
                    Ok(permit) => permit,
                    Err(wait_error) => {
                        send_session_setup_failure(&mut ws, &wait_error).await?;
                        return Err(format!("{error}; {wait_error}"));
                    }
                };
                drop(successor);
                match settle_taken_over_session(
                    &identity,
                    &native_user_sid,
                    &account,
                    &mut takeover_credential,
                    &cp_coordinator,
                    emitter,
                    &session_log_id,
                    &response.username,
                    peer,
                    &mut ws,
                    &paused_watches,
                )
                .await?
                {
                    TakenOver::Usable => {}
                    TakenOver::Unlocked(unlocked) => {
                        (identity, selected) = *unlocked;
                        identity_binding = "cp_exact_console_unlock";
                    }
                    TakenOver::Refused => return Ok(()),
                }
                permit
            }
            Err(error) => {
                send_session_setup_failure(&mut ws, &error).await?;
                tracing::warn!(
                    target: SESSION,
                    %peer,
                    "rejecting new authentication before display mutation"
                );
                return Ok(());
            }
        },
        FreshAuthenticatedReconnectDecision::RefuseDifferentPrincipal => {
            // Only the session's own account may take a detached session
            // over (`arcen_session::direct_reconnect::fresh_sign_in`); another
            // account is told why without naming the desktop's owner.
            let refusal = DetachedTakeoverRefusal::AnotherUsersDesktop;
            send_session_setup_failure(&mut ws, refusal.deck_reason()).await?;
            tracing::warn!(
                target: SESSION,
                %peer,
                windows_session_id = identity.session_id,
                refusal = refusal.token(),
                "fresh authentication refused while another principal owns the detached session"
            );
            return Ok(());
        }
        FreshAuthenticatedReconnectDecision::TakeOverDetached => {
            resume_registry
                .begin_fresh_authenticated_takeover(&native_principal)
                .map_err(|error| format!("could not begin detached-session takeover: {error:?}"))?;
            tracing::info!(
                target: SESSION,
                %peer,
                windows_session_id = identity.session_id,
                "same authenticated Windows user is pre-empting its detached direct session"
            );
            took_over = true;
            let successor = agent_lease.announce_successor(&native_user_sid);
            let permit = match agent_lease
                .acquire_after_authenticated_takeover(AUTHENTICATED_TAKEOVER_TIMEOUT)
                .await
            {
                Ok(permit) => permit,
                Err(error) => {
                    send_session_setup_failure(&mut ws, &error).await?;
                    return Err(error);
                }
            };
            drop(successor);
            match settle_taken_over_session(
                &identity,
                &native_user_sid,
                &account,
                &mut takeover_credential,
                &cp_coordinator,
                emitter,
                &session_log_id,
                &response.username,
                peer,
                &mut ws,
                &paused_watches,
            )
            .await?
            {
                TakenOver::Usable => {}
                TakenOver::Unlocked(unlocked) => {
                    (identity, selected) = *unlocked;
                    identity_binding = "cp_exact_console_unlock";
                }
                TakenOver::Refused => return Ok(()),
            }
            permit
        }
    };
    // A session joined as it is must be on its own desktop: a secure
    // desktop over it (Ctrl+Alt+Del, a consent prompt) is locked now and the
    // session entered at the lock screen (#543). This attachment holds the
    // display permit, so any earlier attachment's hand-back has finished.
    if identity_binding == "existing_session" {
        match enter_off_secure_desktop(
            &identity,
            &native_user_sid,
            &account,
            &mut takeover_credential,
            &cp_coordinator,
            emitter,
            &session_log_id,
            &response.username,
            peer,
            &mut ws,
            &paused_watches,
        )
        .await?
        {
            TakenOver::Usable => {}
            TakenOver::Unlocked(unlocked) => {
                (identity, selected) = *unlocked;
                identity_binding = "cp_exact_console_unlock";
            }
            TakenOver::Refused => return Ok(()),
        }
    }
    drop(takeover_credential);
    // From here a refusal leaves the desk locked when this sign-in unlocked
    // or signed the session in, or took it over from a Deck whose broker left
    // it unlocked for this one (ADR 0025); `hand_back_session` takes over once
    // the agent runs.
    let mut early_lock = EarlyLock {
        windows_session_id: identity.session_id,
        user_sid: native_user_sid.clone(),
        armed: took_over || identity_binding != "existing_session",
    };
    // Covers this attachment if the broker itself dies before the session is
    // handed back: a guard outside the broker locks it, and the record has a
    // restarted broker lock it first (`owner_guard`, GAP-047). Released after
    // `hand_back_session`.
    let mut owner_guard = {
        let windows_session_id = identity.session_id;
        let user_sid = native_user_sid.clone();
        let lock_on_drop = early_lock.armed;
        tokio::task::spawn_blocking(move || {
            crate::owner_guard::OwnerGuard::arm(windows_session_id, &user_sid, lock_on_drop)
        })
        .await
        .map_err(|_| "session guard task failed".to_string())?
    };
    // The desk's speakers go silent before the session's agent starts and
    // stay so until the session is locked again (`hand_back_session`).
    let local_playback_policy = cfg.local_playback;
    let (local_playback_lease, local_playback_report) = tokio::task::spawn_blocking(move || {
        crate::local_playback::LocalPlaybackLease::begin(local_playback_policy)
    })
    .await
    .map_err(|_| "local playback lease task failed".to_string())?;
    if let Err(refusal) = arcen_session::local_playback::admit(
        local_playback_policy,
        Some(local_playback_report.evidence),
    ) {
        tracing::error!(
            target: SESSION,
            %peer,
            %refusal,
            basis = local_playback_report.basis.token(),
            reason_class = "local_playback_refused",
            "session refused: the host's own speakers could not be proven silent"
        );
        if let Some(lease) = local_playback_lease {
            let _ = tokio::task::spawn_blocking(move || lease.end()).await;
        }
        emit_session_auth_fail(
            emitter,
            session_log_id.clone(),
            Some(&response.username),
            peer,
            "desktop",
            "local_playback_refused",
        );
        send_session_setup_failure(
            &mut ws,
            arcen_session::local_playback::DECK_REASON_NOT_MUTED,
        )
        .await?;
        return Ok(());
    }
    let timezone_lease = match timezone_controller.begin(
        cfg.timezone_redirection,
        response.timezone.as_deref(),
        session_log_id.as_str(),
    ) {
        crate::timezone::RedirectOutcome::Applied(lease) => {
            tracing::info!(
                target: SESSION,
                sid = %session_log_id,
                windows_timezone = lease.target_windows_id(),
                "system-wide client timezone applied by LocalSystem broker"
            );
            Some(lease)
        }
        crate::timezone::RedirectOutcome::Warning(error) => {
            tracing::warn!(
                target: SESSION,
                sid = %session_log_id,
                %error,
                "timezone redirection failed; authenticated streaming continues"
            );
            None
        }
        crate::timezone::RedirectOutcome::Invalid(timezone) => {
            tracing::warn!(
                target: SESSION,
                sid = %session_log_id,
                %timezone,
                "authenticated client timezone is invalid; redirection skipped"
            );
            None
        }
        crate::timezone::RedirectOutcome::Unmapped(timezone) => {
            tracing::warn!(
                target: SESSION,
                sid = %session_log_id,
                %timezone,
                "authenticated client timezone has no Windows mapping; redirection skipped"
            );
            None
        }
        crate::timezone::RedirectOutcome::RecoveryHeld => {
            tracing::warn!(
                target: SESSION,
                sid = %session_log_id,
                "timezone redirection held because recovery requires operator action"
            );
            None
        }
        crate::timezone::RedirectOutcome::AlreadyCurrent(windows_timezone) => {
            tracing::debug!(
                target: SESSION,
                sid = %session_log_id,
                %windows_timezone,
                "system timezone already matches authenticated client"
            );
            None
        }
        crate::timezone::RedirectOutcome::Disabled | crate::timezone::RedirectOutcome::Absent => {
            None
        }
    };
    let (agent_log_path, agent_log_user_sid) =
        crate::windows_session::agent_log_registration(&selected, &session_log_id)?;
    // An Arcen Deck attaches (ADR 0025 §13): never to a session a confirmed
    // change of account is signing out; the epoch moves and an open offer to
    // sign another account out is withdrawn.
    let attaching = crate::windows_session::session_owner(identity.session_id)
        .ok()
        .flatten()
        .zip(crate::owner_guard::boot_id().ok())
        .and_then(|(owner, boot)| {
            crate::session_handover::session_identity(
                &owner.sid,
                identity.session_id,
                owner.logon_id,
                &boot,
            )
        });
    match agent_lease.handover.attach(attaching.as_ref()) {
        Ok(arcen_session::session_handover::consent::ClientReturn::NoOffer) => {}
        Ok(returned) => tracing::info!(
            target: SESSION,
            ledger = ?returned,
            "an Arcen Deck attached while a change of account was pending"
        ),
        Err(_) => {
            refuse_handover(
                &mut ws,
                arcen_session::session_handover::HandoverRefusal::SigningOut,
                response.account_switch_v1,
                emitter,
                &session_log_id,
                &response.username,
                peer,
            )
            .await?;
            return Ok(());
        }
    }
    let mut active_log = agent_lease.register_active_log(agent_log_path, agent_log_user_sid)?;
    crate::console_recovery::wait_until_idle().await;
    let mut launched = match crate::windows_session::spawn(
        selected,
        &session_log_id,
        profile,
        cfg.iddcx.enabled && response.multi_monitor_v1.is_some(),
    ) {
        Ok(launched) => launched,
        Err(error) => {
            let message = format!("Could not launch the target Windows session agent: {error}");
            send_session_setup_failure(&mut ws, &message).await?;
            return Err(message);
        }
    };
    // A consent prompt on the secure desktop reaches the Deck through a
    // `LocalSystem` bridge in the session that lives as long as the agent
    // (issue #449).
    crate::secure_desktop::start_bridge(identity.session_id, launched.process_id, identity_binding);
    let hand_back_session_id = identity.session_id;
    let hand_back_sid = native_user_sid.clone();
    // The plan the agent applies to the desk (`privacy.desk`, ADR 0025 §5):
    // a required one is never handed back before the lock.
    let hand_back_desk_plan = (!cfg.deskside.enabled).then(|| {
        cfg.desk_privacy.plan(
            crate::deskside::desk_exposure(&identity),
            arcen_session::console_session::desk_privacy::DeckDeskPrivacy::from_request(
                response.desk_privacy_request.as_deref(),
            ),
        )
    });
    let mut locked_first = false;
    early_lock.armed = false;
    // The binding has settled: the agent runs in this session, whether this
    // sign-in joined it, unlocked it, signed it in or took it over. No
    // earlier failed sign-in's watch may lock it, and this sign-in stops
    // counting as one that may still bind (#487). Until its hand-back, the
    // session is served: no watch of the account may start on it (#489).
    let served_session = paused_watches.serve(identity.session_id);
    owner_guard.set_lock_on_drop(true);
    // A Deck that fails before streaming leaves the desk as a Deck that
    // left: locked (ADR 0025).
    let mut departure = Departure::AgentFailed;
    // Every result after spawn funnels through the cleanup below. In particular,
    // IPC send/receive/decode and auth-result failures may not rely on job Drop
    // while the system-wide timezone lease is still active.
    let result: Result<(), String> = async {
        active_log.attach_grant(launched.take_log_grant())?;
        let mut agent_controls = agent_lease.subscribe();
        let process_id = launched.process_id;
        let mut internal_config =
            tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
        internal_config.max_message_size = Some(INTERNAL_MAX_MESSAGE);
        internal_config.max_frame_size = Some(INTERNAL_MAX_MESSAGE);
        let mut agent_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            launched.take_stream(),
            Role::Client,
            Some(internal_config),
        )
        .await;
        let start = AgentStart::new(
            peer.to_string(),
            &cfg,
            response,
            identity.clone(),
            launched.log_path.clone(),
            &session_log_id,
            agent_controls.borrow().clone(),
            active_transport,
        );
        send_json(&mut agent_ws, &start, "windows_session_agent_start").await?;
        let ready_text = match recv_agent_readiness(&mut agent_ws, &session_log_id).await {
            Ok(text) => text,
            Err(AgentReadiness::TimedOut(reason)) => {
                send_session_setup_failure(&mut ws, &reason).await?;
                return Err(reason);
            }
            Err(AgentReadiness::Failed(error)) => return Err(error),
        };
        let ready_value: serde_json::Value = serde_json::from_str(&ready_text)
            .map_err(|error| format!("decode session agent readiness: {error}"))?;
        if ready_value.get("type").and_then(serde_json::Value::as_str) == Some(AGENT_ERROR_TYPE) {
            let error = ready_value
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("session agent failed before readiness")
                .to_string();
            send_session_setup_failure(&mut ws, &error).await?;
            return Err(error);
        }
        let ready: AgentReady = serde_json::from_value(ready_value)
            .map_err(|error| format!("decode session agent readiness: {error}"))?;
        if ready.msg_type != AgentReady::TYPE
            || ready.process_id != process_id
            || ready.windows_session != identity
        {
            return Err("session agent readiness identity mismatch".to_string());
        }
        if let Some(acknowledged) = &acknowledged_disclaimer {
            let acceptance =
                DisclaimerAcceptance::new(&acknowledged.disclaimer, acknowledged.accepted_at);
            tracing::info!(
                target: SESSION,
                sid = %session_log_id,
                disclaimer_locale = acceptance.locale().as_str(),
                disclaimer_sha256 = %acceptance.digest().to_lower_hex(),
                disclaimer_accepted_at = acceptance.accepted_at_epoch_seconds(),
                success = true,
                "disclaimer acceptance recorded"
            );
        }
        emit_session_auth_ok(
            emitter,
            session_log_id.clone(),
            &identity.user,
            peer,
            identity_binding,
            identity.session_id,
        );
        let (resume_grant, mut resume_commands) =
            if let Some((holder_nonce, topology)) = resume_opt_in {
                let (disclaimer_digest, disclaimer_version) = resume_disclaimer_binding.clone();
                let policy = ReconnectPolicy::new(cfg.reconnect_window_secs)
                    .map_err(|error| format!("invalid reconnect policy: {error}"))?;
                let (owner, commands) = mpsc::unbounded_channel();
                let grant = resume_registry
                    .issue_initial(
                        crate::resume::ResumeBindings {
                            host_identity: host_identity.clone(),
                            active_session_id: active_session_id.clone(),
                            native_principal: native_principal.clone(),
                            holder_nonce,
                            disclaimer_digest,
                            disclaimer_version,
                            topology,
                        },
                        policy,
                        owner,
                        &session_log_id,
                    )
                    .map_err(|_| "could not issue direct resume grant".to_string())?;
                (Some(grant), Some(commands))
            } else {
                (None, None)
            };
        send_auth_result_with_resume(
            &mut ws,
            true,
            "OK",
            resume_grant.as_ref(),
            resume_grant.as_ref().map(|_| cfg.reconnect_window_secs),
            false,
            None,
        )
        .await?;
        tracing::info!(
            target: SESSION,
            %peer,
            process_id,
            windows_session_id = identity.session_id,
            windows_user = %identity.user,
            windows_domain = %identity.domain,
            "authenticated broker session is relaying to per-session agent"
        );
        let incumbent = ws
            .path_signal_connection()
            .map(|connection| agent_lease.incumbent.register(&native_user_sid, connection));
        let result = if let Some(commands) = resume_commands.as_mut() {
            let windows_user = identity.user.clone();
            let mut hold = None;
            let result = relay_resumable_client_and_agent(
                ws,
                &mut agent_ws,
                identity,
                native_user_sid,
                active_session_id,
                &mut agent_controls,
                commands,
                &resume_registry,
                cfg.reconnect_window_secs,
                &mut session_shutdown,
                incumbent.as_ref(),
                refine_grant,
                agent_lease.service_health(),
                &mut departure,
                &mut hold,
                process_id,
            )
            .await;
            if let Some(hold) = hold {
                emit_resume_hold_ended(emitter, &session_log_id, hold, &windows_user, peer);
            }
            result
        } else {
            let lanes = ws.lanes();
            let path_signal_connection = ws.path_signal_connection();
            let result = relay_client_and_agent(
                &mut ws,
                &mut agent_ws,
                identity,
                native_user_sid,
                &mut agent_controls,
                &mut session_shutdown,
                lanes,
                path_signal_connection,
                refine_grant,
                agent_lease.service_health(),
                &mut departure,
                process_id,
            )
            .await;
            if incumbent
                .as_ref()
                .is_some_and(arcen_transport::quic::IncumbentRegistration::displaced)
            {
                departure = Departure::HandedOver;
            }
            result
        };
        departure = resolve_departure(
            departure,
            hand_back_session_id,
            &hand_back_sid,
            &agent_lease,
        )
        .await;
        if departure.locks_session() {
            // The lock comes first when the desk must not get anything
            // back before the lock screen (shared `hand_back_order`): the
            // agent, still alive, keeps the desk private meanwhile. That
            // includes a Deck that leaves while a secure desktop (the
            // security options, a consent prompt) has the input (#529).
            let windows_session_id = hand_back_session_id;
            let screen = read_departure_screen(windows_session_id, &hand_back_sid).await;
            let order = arcen_session::console_session::hand_back_order(
                arcen_session::console_session::DETACH_STEPS_OUTPUTS_FIRST,
                hand_back_desk_plan,
                screen,
            );
            if order[0] == DetachStep::LockSession {
                if screen == DepartureScreen::SecureDesktop {
                    tracing::info!(
                        target: SESSION,
                        windows_session_id,
                        departure = departure.token(),
                        "the Deck left while a secure desktop has the session's input; the session is locked before the desk gets its displays and input back"
                    );
                }
                locked_first = lock_first_hand_back(
                    &mut agent_ws,
                    hand_back_session_id,
                    WaitingDesk::new(true, hand_back_desk_plan),
                    departure,
                    &mut session_shutdown,
                    || lock_session_task(hand_back_session_id, &hand_back_sid),
                    |held| agent_permit.set_lock_refused(held),
                    1,
                )
                .await;
            }
        }
        let _ = send_ws_with_timeout(&mut agent_ws, Message::Close(None), WS_WRITE_TIMEOUT).await;
        let _ = tokio::time::timeout(WS_WRITE_TIMEOUT, agent_ws.close(None)).await;
        result
    }
    .await;
    let cleanup_result =
        finish_resume_cleanup(&resume_registry, &cleanup_active_session_id, || {
            finish_agent_resources(launched, timezone_lease)
        })
        .await;
    hand_back_session(
        departure,
        locked_first,
        WaitingDesk::new(true, hand_back_desk_plan),
        hand_back_session_id,
        hand_back_sid,
        &agent_lease,
        local_playback_lease,
        &mut session_shutdown,
    )
    .await;
    drop(served_session);
    owner_guard.release();
    match (result, cleanup_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(format!("resume registry cleanup failed: {error:?}")),
        (Err(error), Err(revoke_error)) => {
            tracing::error!(
                target: SESSION,
                ?revoke_error,
                "resume registry cleanup failed while handling session failure"
            );
            Err(error)
        }
    }
}

async fn finish_resume_cleanup<Cleanup, CleanupFuture>(
    registry: &crate::resume::ResumeRegistry,
    active_session_id: &arcen_identity::ActiveHostSessionId,
    cleanup: Cleanup,
) -> Result<(), crate::resume::ResumeRegistryError>
where
    Cleanup: FnOnce() -> CleanupFuture,
    CleanupFuture: std::future::Future<Output = ()>,
{
    let begin_result = registry.begin_drain(active_session_id);
    cleanup().await;
    begin_result?;
    registry.complete_drain(active_session_id)
}

async fn finish_agent_resources(
    launched: crate::windows_session::LaunchedAgent,
    timezone_lease: Option<crate::timezone::TimezoneLease>,
) {
    finish_agent_then_timezone(
        || launched.finish(),
        || {
            if let Some(lease) = timezone_lease {
                if let Err(error) = lease.finish() {
                    tracing::error!(
                        target: SESSION,
                        %error,
                        "explicit timezone restore failed after agent exit; journal retained"
                    );
                }
            }
        },
    )
    .await;
}

/// The reason class logged when a returning Deck finds its held session
/// locked (shared `held_lock::HeldResume::SignInAgain`).
const HELD_SESSION_LOCKED: &str = "held_session_locked";

/// What a returning Deck is told when its held session is locked: only the
/// password unlocks it, and a resume carries none. A Deck reads the code
/// (any code but a changed identity or a gone session) as "sign in again",
/// with the password field, and that sign-in takes the held desktop over.
const HELD_SESSION_LOCKED_REASON: &str =
    "The session was locked when the connection dropped. Sign in again to unlock it.";

/// The resume code for [`HELD_SESSION_LOCKED_REASON`]: this host cannot
/// resume a locked session without the password.
const HELD_SESSION_LOCKED_CODE: ResumeErrorCode = ResumeErrorCode::Unsupported;

/// The lock-first hand-back as the broker runs it (ADR 0025 §4, shared
/// `hand_back_order`): [`lock_before_agent_exit`], and then, under
/// `privacy.desk = "required"`, the shared `lock_wait::agent_end`. An agent
/// that did not confirm it holds the desk (`AgentEnd::AfterLock`) may be
/// keeping it dark for a lock it was refused. It is kept while the Pier
/// asks for the lock itself ([`lock_before_ending_agent`]); ending it now
/// would let the display watchdog give the desk back unlocked. Returns
/// whether the session was locked while the agent still held the desk
/// (`locked_first`). `lock`, `held` and `pace` as in
/// [`lock_before_agent_exit`].
#[allow(clippy::too_many_arguments)]
async fn lock_first_hand_back<A, L, F>(
    agent: &mut WebSocketStream<A>,
    windows_session_id: u32,
    desk: WaitingDesk,
    departure: Departure,
    session_shutdown: &mut watch::Receiver<bool>,
    mut lock: L,
    mut held: impl FnMut(bool),
    pace: u32,
) -> bool
where
    A: AsyncRead + AsyncWrite + Unpin,
    L: FnMut() -> F,
    F: std::future::Future<Output = Result<crate::windows_session::LockOutcome, String>>,
{
    let end = lock_before_agent_exit(
        agent,
        windows_session_id,
        desk,
        departure,
        session_shutdown,
        &mut lock,
        &mut held,
        pace,
    )
    .await;
    if end == LockFirstEnd::Locked {
        return true;
    }
    let stopping = departure == Departure::HostStopping
        || *session_shutdown.borrow()
        || crate::service::stop_cause().is_some();
    if agent_end(desk, end, stopping) != AgentEnd::AfterLock {
        return false;
    }
    held(true);
    let locked =
        lock_before_ending_agent(windows_session_id, departure, session_shutdown, lock, pace).await;
    held(false);
    locked
}

/// `privacy.desk = "required"`, and the session agent did not confirm that
/// it holds the desk (shared `lock_wait::agent_end` →
/// `AgentEnd::AfterLock`): the agent is kept, since it may be keeping the
/// desk dark for a lock it was refused. The Pier asks for the lock itself
/// at once, and then on the shared wait's schedule, before the agent is
/// ended. It returns whether the session locked; `false` only when the
/// console left the account, the Pier is stopping or Windows is shutting
/// down, and then the agent is ended as before.
async fn lock_before_ending_agent<L, F>(
    windows_session_id: u32,
    departure: Departure,
    session_shutdown: &mut watch::Receiver<bool>,
    mut lock: L,
    pace: u32,
) -> bool
where
    L: FnMut() -> F,
    F: std::future::Future<Output = Result<crate::windows_session::LockOutcome, String>>,
{
    tracing::error!(
        target: SESSION,
        windows_session_id,
        departure = departure.token(),
        reason_class = "lock_refused_desk_held",
        "privacy.desk is required and the session agent did not confirm that it holds the desk; the Pier keeps the agent, which keeps the desk dark, and asks for the lock before it ends the agent"
    );
    match lock().await {
        Ok(outcome) if outcome.attempt() == LockAttempt::Locked => true,
        _ => {
            keep_locking_required(windows_session_id, departure, session_shutdown, lock, pace).await
        }
    }
}

/// Under `privacy.desk = "required"`, a lock that was refused is asked for
/// again on the shared wait's schedule (`WaitingDesk::Required`) until the
/// session locks, the console leaves the account, or the Pier stops: a
/// requested stop (`session_shutdown`) or Windows shutting down ends the
/// wait at once, so the service's drain is never spent asleep here. It
/// never settles for one attempt. Returns whether the session locked.
/// `lock` asks once; `pace` divides the pauses and multiplies the time it
/// has refused (1 in production).
async fn keep_locking_required<L, F>(
    windows_session_id: u32,
    departure: Departure,
    session_shutdown: &mut watch::Receiver<bool>,
    mut lock: L,
    pace: u32,
) -> bool
where
    L: FnMut() -> F,
    F: std::future::Future<Output = Result<crate::windows_session::LockOutcome, String>>,
{
    let mut wait = LockWait::for_desk(WaitingDesk::Required);
    let refused = Instant::now();
    let mut attempt = LockAttempt::NotLocked;
    loop {
        let pause = match wait.next(attempt, refused.elapsed().saturating_mul(pace)) {
            LockWaitVerdict::RetryAfter(pause) => pause,
            LockWaitVerdict::HoldPrivate { retry_after, first } => {
                if first {
                    tracing::error!(
                        target: SESSION,
                        windows_session_id,
                        departure = departure.token(),
                        reason_class = "lock_refused_desk_held",
                        "privacy.desk is required and the session will not lock; the lock is asked for again every 30 seconds"
                    );
                }
                retry_after
            }
            LockWaitVerdict::Done(end) => return end == LockWaitEnd::Locked,
        };
        if crate::service::stop_cause().is_some() || *session_shutdown.borrow() {
            return false;
        }
        let deadline = tokio::time::Instant::now() + pause / pace;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => break,
                () = crate::service::host_shutdown() => return false,
                changed = session_shutdown.changed() => {
                    if changed.is_err() || *session_shutdown.borrow() {
                        tracing::error!(
                            target: SESSION,
                            windows_session_id,
                            departure = departure.token(),
                            "the Pier is stopping while privacy.desk is required and the session will not lock; its session guard locks it after the displays come back"
                        );
                        return false;
                    }
                }
            }
        }
        match lock().await {
            Ok(outcome) if outcome.attempt() == LockAttempt::Locked => {
                tracing::info!(
                    target: SESSION,
                    windows_session_id,
                    departure = departure.token(),
                    outcome = outcome.token(),
                    "the session is locked at last"
                );
                return true;
            }
            Ok(outcome) => attempt = outcome.attempt(),
            Err(_) => attempt = LockAttempt::NotLocked,
        }
    }
}

/// The agent's side of the lock-first hand-back (`privacy.desk =
/// "required"`, shared `hand_back_order`): however its attachments ended (the
/// Deck left, a desk check refused the desk, the broker went away), the
/// agent gives the desk back only once its own session is locked. It locks
/// the session itself and confirms it (`lock` is `lock_own_session`), asked
/// again on the shared wait's schedule (`WaitingDesk::Required`: every
/// `LOCK_RETRY` for `UNLOCKED_GRACE`, then every `HELD_LOCK_RETRY`) with no
/// end; the desk stays dark with its input blocked meanwhile. Ctrl+Alt+Delete
/// still reaches Windows, so a person at the desk can lock the session there
/// and sign in again as usual. `pace` as in [`lock_before_agent_exit`].
async fn hold_desk_until_locked<L, F>(mut lock: L, pace: u32)
where
    L: FnMut() -> F,
    F: std::future::Future<Output = Result<bool, String>>,
{
    let mut wait = LockWait::for_desk(WaitingDesk::Required);
    let mut first_refusal: Option<Instant> = None;
    loop {
        let outcome = lock().await;
        if matches!(outcome, Ok(true)) {
            if first_refusal.is_some() {
                tracing::info!(
                    target: SESSION,
                    "the session is locked; the desk gets its displays and input back"
                );
            }
            return;
        }
        if first_refusal.is_none() {
            tracing::warn!(
                target: SESSION,
                error = %outcome.as_ref().err().map_or("", String::as_str),
                "the session is not locked yet; privacy.desk is required, so the desk stays dark with its input blocked until it is"
            );
        }
        let refused_for = first_refusal
            .get_or_insert_with(Instant::now)
            .elapsed()
            .saturating_mul(pace);
        let pause = match wait.next(LockAttempt::NotLocked, refused_for) {
            LockWaitVerdict::RetryAfter(pause) => pause,
            LockWaitVerdict::HoldPrivate { retry_after, first } => {
                if first {
                    tracing::error!(
                        target: SESSION,
                        reason_class = "lock_refused_desk_held",
                        "privacy.desk is required and the session will not lock: the desk stays dark with its input blocked, and the lock is asked for again every 30 seconds"
                    );
                }
                retry_after
            }
            // A required desk is never given back unlocked.
            LockWaitVerdict::Done(_) => HELD_LOCK_RETRY,
        };
        tokio::time::sleep(pause / pace).await;
    }
}

/// [`hold_desk_until_locked`] for an agent whose attachment ended on an
/// error while the broker's channel (`broker`) is still open. The agent
/// tells the broker that it holds the desk (`AgentAttachmentStatus::
/// holds_desk`) and answers its detach with `Detached`, so the broker
/// treats it as a held detach: it keeps the agent and locks the session
/// before it ends the agent (shared `lock_wait::agent_end`). Without the
/// report the broker waited for a `Detached` that never came, then ended
/// the agent, and the display watchdog gave the desk back unlocked.
async fn hold_desk_reporting<L, F, S>(lock: L, pace: u32, broker: Option<&mut WebSocketStream<S>>)
where
    L: FnMut() -> F,
    F: std::future::Future<Output = Result<bool, String>>,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let hold = hold_desk_until_locked(lock, pace);
    tokio::pin!(hold);
    let Some(broker) = broker else {
        return hold.await;
    };
    if send_json(
        broker,
        &AgentAttachmentStatus::holds_desk(),
        AgentAttachmentStatus::TYPE,
    )
    .await
    .is_ok()
    {
        tracing::warn!(
            target: SESSION,
            "the attachment ended on an error; the agent tells the Pier service it keeps the desk dark until the session locks"
        );
        loop {
            tokio::select! {
                () = &mut hold => return,
                message = broker.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let detach = AgentAttachmentCommand::decode(text.as_ref())
                            .ok()
                            .flatten()
                            .is_some_and(|command| command.action == AgentAttachmentAction::Detach);
                        if detach
                            && send_json(
                                broker,
                                &AgentAttachmentStatus::detached(),
                                AgentAttachmentStatus::TYPE,
                            )
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if send_ws_with_timeout(broker, Message::Pong(payload), WS_WRITE_TIMEOUT)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
            }
        }
    }
    hold.await;
}

/// How the agent gives the desk back as it exits (#529, #545): it reads the
/// session's screen (`read_screen`); on a secure input desktop over the
/// unlocked session (shared `DeskExit::LockThenLeave`) it locks the session
/// itself (`lock`, bounded by `lock_budget`) while the desk is still dark
/// and its input held, logging a lock that failed or did not finish, and
/// reads the screen again. Only then are the displays handled for the
/// screen it ends on (`displays`) and the desk released (`release`: the
/// dark desk, desk privacy and the input hooks), in that order.
async fn leave_desk<Screen, Lock, LockFuture, Displays, DisplaysFuture, D, Release, R>(
    mut read_screen: Screen,
    lock: Lock,
    lock_budget: Duration,
    displays: Displays,
    release: Release,
) -> (D, R)
where
    Screen: FnMut() -> DepartureScreen,
    Lock: FnOnce() -> LockFuture,
    LockFuture: std::future::Future<Output = Result<bool, String>>,
    Displays: FnOnce(DepartureScreen) -> DisplaysFuture,
    DisplaysFuture: std::future::Future<Output = D>,
    Release: FnOnce() -> R,
{
    let mut screen = read_screen();
    if screen.desk_exit() == arcen_session::console_session::DeskExit::LockThenLeave {
        // The service may not have seen the secure desktop (#529): the desk
        // stays dark with its input held until the session is locked, and
        // the service then finds it locked and restores the displays behind
        // the lock screen.
        tracing::info!(
            target: SESSION,
            screen = screen.token(),
            "the session ends on a secure input desktop; the desk stays dark with its input held until the session is locked"
        );
        let locked = tokio::time::timeout(lock_budget, lock()).await;
        if !matches!(locked, Ok(Ok(true))) {
            tracing::error!(
                target: SESSION,
                ?locked,
                "the session did not lock before the desk was released"
            );
        }
        screen = read_screen();
    }
    let displays = displays(screen).await;
    (displays, release())
}

/// Locks a session held for its Deck's resume as soon as the transport is
/// lost (ADR 0025 §4, GAP-044 amended 2026-11-25): the session agent stays,
/// idle, keeping the desk private behind the lock. Windows signs the session
/// out itself when it shuts down, so a shutdown does not wait for the lock.
async fn lock_held_session<L, F>(windows_session_id: u32, lock: L) -> bool
where
    L: FnOnce() -> F,
    F: std::future::Future<Output = Result<crate::windows_session::LockOutcome, String>>,
{
    let outcome = tokio::select! {
        biased;
        outcome = lock() => outcome,
        () = crate::service::host_shutdown() => return false,
    };
    match outcome {
        Ok(outcome) if outcome.attempt() == LockAttempt::Locked => {
            tracing::info!(
                target: SESSION,
                windows_session_id,
                outcome = outcome.token(),
                "the Deck's connection dropped; its session is locked while it is held for the Deck's resume"
            );
            true
        }
        Ok(outcome) => {
            tracing::info!(
                target: SESSION,
                windows_session_id,
                outcome = outcome.token(),
                "the Deck's connection dropped; its session is no longer on the console to lock"
            );
            false
        }
        Err(error) => {
            tracing::error!(
                target: SESSION,
                windows_session_id,
                %error,
                "the Deck's connection dropped and its session could not be locked; it is held for the Deck's resume with the desk kept private"
            );
            false
        }
    }
}

/// `lock_session` for `windows_session_id` and `user_sid`, off the runtime.
fn lock_session_task(
    windows_session_id: u32,
    user_sid: &str,
) -> impl std::future::Future<Output = Result<crate::windows_session::LockOutcome, String>> {
    let sid = user_sid.to_string();
    async move {
        tokio::task::spawn_blocking(move || {
            crate::windows_session::lock_session(windows_session_id, &sid)
        })
        .await
        .map_err(|_| "session lock task failed".to_string())
        .and_then(|outcome| outcome)
    }
}

/// The lock-first hand-back (ADR 0025 §4, amended 2026-11-25; shared
/// `console_session::hand_back_order`): the session agent stops streaming
/// and stays, keeping the desk dark with its input blocked, while the
/// session is locked; only then does it exit. Under `privacy.desk =
/// "required"` (`desk` [`WaitingDesk::Required`]) a refused lock is asked
/// for again, every five seconds for a minute and then every 30 seconds
/// (shared `lock_wait`), and the desk is never given back unlocked; the
/// refusal is an error at every log level. Any other desk is asked once.
///
/// Returns [`LockFirstEnd::Locked`] when the session was secured with the
/// agent still holding the desk: the caller then lets the agent exit and
/// restores the desk's displays behind the lock screen.
/// [`LockFirstEnd::Released`]: the console left the account, a desk that is
/// not required was given back, the Pier is stopping, or Windows is
/// shutting down. In that case the hand-back goes on in the host's own
/// order. [`LockFirstEnd::AgentUnconfirmed`]: the agent did not answer, or
/// its channel ended. An agent whose attachment ended on an error holds the
/// desk until the session locks, so under `required` the caller keeps it
/// and keeps asking for the lock (shared `lock_wait::agent_end`).
///
/// `lock` asks for the lock once; `held` is told when the desk is held
/// private past the grace, and when that ends; `pace` divides the shared wait's pauses
/// and multiplies the time it has refused (1 in production; tests run the
/// same schedule faster).
#[allow(clippy::too_many_arguments)]
async fn lock_before_agent_exit<A, L, F>(
    agent: &mut WebSocketStream<A>,
    windows_session_id: u32,
    desk: WaitingDesk,
    departure: Departure,
    session_shutdown: &mut watch::Receiver<bool>,
    mut lock: L,
    mut held: impl FnMut(bool),
    pace: u32,
) -> LockFirstEnd
where
    A: AsyncRead + AsyncWrite + Unpin,
    L: FnMut() -> F,
    F: std::future::Future<Output = Result<crate::windows_session::LockOutcome, String>>,
{
    // A held agent is detached already, and says so again.
    if send_json(
        agent,
        &AgentAttachmentCommand::detach(),
        AgentAttachmentCommand::TYPE,
    )
    .await
    .is_err()
        || await_agent_attachment_status(
            agent,
            AgentAttachmentState::Detached,
            AGENT_ATTACHMENT_TIMEOUT,
        )
        .await
        .is_err()
    {
        tracing::warn!(
            target: SESSION,
            windows_session_id,
            departure = departure.token(),
            "the session agent did not confirm that it holds the desk while the session locks"
        );
        return LockFirstEnd::AgentUnconfirmed;
    }
    let mut wait = LockWait::for_desk(desk);
    let mut first_refusal: Option<Instant> = None;
    loop {
        let outcome = tokio::select! {
            biased;
            outcome = lock() => outcome,
            () = crate::service::host_shutdown() => {
                tracing::info!(
                    target: SESSION,
                    windows_session_id,
                    departure = departure.token(),
                    "the Deck left as Windows shuts down; Windows ends the session"
                );
                return LockFirstEnd::Released;
            }
        };
        let attempt = outcome
            .as_ref()
            .map_or(LockAttempt::NotLocked, |outcome| outcome.attempt());
        if attempt == LockAttempt::Locked {
            if wait.held() {
                held(false);
            }
            tracing::info!(
                target: SESSION,
                windows_session_id,
                departure = departure.token(),
                outcome = outcome.as_ref().map_or("", |outcome| outcome.token()),
                "the Deck left; the session is locked before the desk gets its displays and input back"
            );
            return LockFirstEnd::Locked;
        }
        if first_refusal.is_none() && desk == WaitingDesk::Required {
            tracing::warn!(
                target: SESSION,
                windows_session_id,
                departure = departure.token(),
                error = %outcome.as_ref().err().map_or("", String::as_str),
                "the Deck left and the session did not lock; privacy.desk is required, so the desk stays dark with its input blocked while the lock is asked for again"
            );
        }
        if desk != WaitingDesk::Required && attempt == LockAttempt::NotOurs {
            tracing::info!(
                target: SESSION,
                windows_session_id,
                departure = departure.token(),
                "the Deck left; the console is no longer this account's, nothing to lock"
            );
            return LockFirstEnd::Released;
        }
        let refused_for = first_refusal
            .get_or_insert_with(Instant::now)
            .elapsed()
            .saturating_mul(pace);
        let pause = match (desk, wait.next(attempt, refused_for)) {
            (_, LockWaitVerdict::Done(end)) => {
                if end == LockWaitEnd::ConsoleLeft {
                    tracing::info!(
                        target: SESSION,
                        windows_session_id,
                        departure = departure.token(),
                        "the Deck left; the console is no longer this account's, nothing to lock"
                    );
                } else {
                    tracing::error!(
                        target: SESSION,
                        windows_session_id,
                        departure = departure.token(),
                        end = ?end,
                        "the Deck left but the session could not be locked"
                    );
                }
                return LockFirstEnd::Released;
            }
            (WaitingDesk::Required, LockWaitVerdict::RetryAfter(pause)) => pause,
            (WaitingDesk::Required, LockWaitVerdict::HoldPrivate { retry_after, first }) => {
                if first {
                    held(true);
                    tracing::error!(
                        target: SESSION,
                        windows_session_id,
                        departure = departure.token(),
                        error = %outcome.as_ref().err().map_or("", String::as_str),
                        reason_class = "lock_refused_desk_held",
                        "privacy.desk is required and the session will not lock: the desk stays dark with its input blocked, and the lock is asked for again every 30 seconds"
                    );
                }
                retry_after
            }
            (_, _) => {
                tracing::error!(
                    target: SESSION,
                    windows_session_id,
                    departure = departure.token(),
                    error = %outcome.as_ref().err().map_or("", String::as_str),
                    "the Deck left but the session could not be locked"
                );
                return LockFirstEnd::Released;
            }
        };
        if departure == Departure::HostStopping || *session_shutdown.borrow() {
            tracing::error!(
                target: SESSION,
                windows_session_id,
                departure = departure.token(),
                "the Pier is stopping while privacy.desk is required and the session will not lock; its session guard locks it after the displays come back"
            );
            return LockFirstEnd::Released;
        }
        let deadline = tokio::time::Instant::now() + pause / pace;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => break,
                () = crate::service::host_shutdown() => return LockFirstEnd::Released,
                changed = session_shutdown.changed() => {
                    if changed.is_err() || *session_shutdown.borrow() {
                        tracing::error!(
                            target: SESSION,
                            windows_session_id,
                            "the Pier is stopping while privacy.desk is required and the session will not lock; its session guard locks it after the displays come back"
                        );
                        return LockFirstEnd::Released;
                    }
                }
                message = agent.next() => match message {
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = send_ws_with_timeout(agent, Message::Pong(payload), WS_WRITE_TIMEOUT).await;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        tracing::error!(
                            target: SESSION,
                            windows_session_id,
                            "the session agent's channel ended while it kept the desk private for a lock that was refused"
                        );
                        return LockFirstEnd::AgentUnconfirmed;
                    }
                    Some(Ok(_)) => {}
                },
            }
        }
    }
}

/// What a departure is once seen from the session itself: a "changed"
/// session that is still the Deck's, active and unlocked, did not change
/// (the observation that ended the attachment failed) and is locked like
/// any other; one whose own account's sign-in waits for it is handed over.
async fn resolve_departure(
    departure: Departure,
    windows_session_id: u32,
    user_sid: &str,
    agent_lease: &BrokerAgentLease,
) -> Departure {
    let mut departure = departure;
    if departure == Departure::SessionChanged {
        let sid = user_sid.to_string();
        let unchanged = tokio::task::spawn_blocking(move || {
            crate::windows_session::still_unlocked_session_of(windows_session_id, &sid)
        })
        .await
        .unwrap_or(false);
        if unchanged {
            departure = Departure::AgentFailed;
        }
    }
    if departure.locks_session() && agent_lease.successor_waiting(user_sid) {
        departure = Departure::HandedOver;
    }
    departure
}

/// What the console shows of the Deck's session `session_id` (of
/// `user_sid`) now, as the service reads it: locked (or no longer the
/// account's active session), a secure desktop with the input of the
/// unlocked session, or its own desktop. A read that fails counts as
/// locked: the lock then comes first.
async fn read_departure_screen(session_id: u32, user_sid: &str) -> DepartureScreen {
    let sid = user_sid.to_string();
    tokio::task::spawn_blocking(move || {
        let locked = !crate::windows_session::still_unlocked_session_of(session_id, &sid);
        DepartureScreen::read(
            locked,
            !locked && crate::secure_desktop::secure_desktop_up_in(session_id),
        )
    })
    .await
    .unwrap_or(DepartureScreen::Locked)
}

/// Whether a display journal the agent left is replayed behind the lock
/// screen, locked first: the session reads off its own desktop (locked, by
/// its agent or watchdog on a secure desktop, or a secure desktop still up).
fn journal_left_off_desktop(screen: DepartureScreen) -> bool {
    arcen_session::console_session::hand_back_order(
        arcen_session::console_session::DETACH_STEPS_OUTPUTS_FIRST,
        None,
        screen,
    )[0] == DetachStep::LockSession
}

/// `lock_own_session` off the runtime.
async fn lock_own_session_task() -> Result<bool, String> {
    tokio::task::spawn_blocking(crate::windows_session::lock_own_session)
        .await
        .map_err(|_| "session lock task failed".to_string())
        .and_then(|locked| locked)
}

/// Gives the desk its session back after the Deck's agent has ended.
///
/// In the order Windows allows (`DETACH_STEPS_OUTPUTS_FIRST`): the agent's
/// exit already restored the outputs and released the desk's input, because
/// a locked session's processes may not change its displays; then the
/// session is locked (ADR 0025, "disconnect locks") unless `departure` hands
/// it to a successor or it is no longer the Deck's; the desk's speakers come
/// back last. Nothing ends the session.
///
/// `locked_first`: the session was locked while the agent still held the
/// desk ([`lock_before_agent_exit`], shared `hand_back_order`): the order is
/// `DETACH_STEPS`, and the displays the agent left behind the lock screen
/// are restored there by the console recovery. An agent that exited off its
/// own desktop with its display journal still armed (#529) is handed back in
/// that order too: locked first, the displays behind the lock screen.
async fn hand_back_session(
    departure: Departure,
    locked_first: bool,
    desk: WaitingDesk,
    windows_session_id: u32,
    user_sid: String,
    agent_lease: &BrokerAgentLease,
    local_playback_lease: Option<crate::local_playback::LocalPlaybackLease>,
    session_shutdown: &mut watch::Receiver<bool>,
) {
    let mut local_playback_lease = local_playback_lease;
    let departure = resolve_departure(departure, windows_session_id, &user_sid, agent_lease).await;
    // An agent that exited off its own desktop (a secure desktop came up
    // after the departure's order was chosen) locked its session first, or
    // left a journal on a secure desktop (#529): the lock comes now, and the
    // displays behind it, without waiting for a journal nothing in the
    // session can replay. Only the console's own state, read by the service
    // (WTS and the session's processes), decides; nothing in the
    // user-writable runtime folder is trusted or touched.
    let journal_left = departure.locks_session() && crate::recovery::default_path().exists();
    let behind_lock = locked_first
        || (journal_left
            && journal_left_off_desktop(
                read_departure_screen(windows_session_id, &user_sid).await,
            ));
    if behind_lock && !locked_first {
        tracing::info!(
            target: SESSION,
            windows_session_id,
            departure = departure.token(),
            "the session agent left the desk's displays off its own desktop; the session is locked first and the displays are restored behind the lock screen"
        );
    }
    let order = if behind_lock {
        arcen_session::console_session::DETACH_STEPS
    } else {
        arcen_session::console_session::DETACH_STEPS_OUTPUTS_FIRST
    };
    for step in order {
        match step {
            DetachStep::RestoreOutputs if behind_lock => {
                let awaits_restore = crate::service::stop_cause()
                    .is_none_or(arcen_session::host_shutdown::StopCause::awaits_display_restore);
                if awaits_restore {
                    restore_displays_behind_lock(windows_session_id).await;
                }
            }
            DetachStep::LockSession if locked_first => {}
            // The agent's exit restored them; a killed agent's watchdog
            // restores the displays, and Windows refuses that once locked.
            DetachStep::RestoreOutputs => {
                let awaits_restore = crate::service::stop_cause()
                    .is_none_or(arcen_session::host_shutdown::StopCause::awaits_display_restore);
                if departure.locks_session()
                    && awaits_restore
                    && await_display_restore().await == JournalAfterWait::Left
                {
                    restore_displays_as_system(windows_session_id).await;
                }
            }
            DetachStep::ReleaseInput => {}
            DetachStep::LockSession if departure.locks_session() => {
                let sid = user_sid.clone();
                let lock = tokio::task::spawn_blocking(move || {
                    crate::windows_session::lock_session(windows_session_id, &sid)
                });
                // Windows signs the session out itself once it shuts down;
                // the stop record must not wait for a lock it overtakes.
                let outcome = tokio::select! {
                    biased;
                    outcome = lock => outcome
                        .map_err(|_| "session lock task failed".to_string())
                        .and_then(|outcome| outcome),
                    () = crate::service::host_shutdown() => {
                        tracing::info!(
                            target: SESSION,
                            windows_session_id,
                            departure = departure.token(),
                            "the Deck left as Windows shuts down; Windows ends the session"
                        );
                        continue;
                    }
                };
                match outcome {
                    Ok(outcome) => tracing::info!(
                        target: SESSION,
                        windows_session_id,
                        departure = departure.token(),
                        outcome = outcome.token(),
                        "the Deck left; the session is locked, not ended"
                    ),
                    Err(error) => {
                        tracing::error!(
                            target: SESSION,
                            windows_session_id,
                            departure = departure.token(),
                            %error,
                            "the Deck left but the session could not be locked"
                        );
                        // `required` never stops asking (shared `lock_wait`).
                        if desk == WaitingDesk::Required {
                            let _ = keep_locking_required(
                                windows_session_id,
                                departure,
                                session_shutdown,
                                || lock_session_task(windows_session_id, &user_sid),
                                1,
                            )
                            .await;
                        }
                    }
                }
            }
            DetachStep::LockSession => tracing::info!(
                target: SESSION,
                windows_session_id,
                departure = departure.token(),
                "the Deck left; the session is not locked"
            ),
            // `lock_session` returns once Windows reports the session locked.
            DetachStep::AwaitLockScreen => {}
            DetachStep::RestoreAudio => {
                if let Some(lease) = local_playback_lease.take() {
                    let _ = tokio::task::spawn_blocking(move || lease.end()).await;
                }
            }
        }
    }
}

/// The lock-first hand-back's display step: the agent has exited behind
/// the lock screen, where Windows refused its own restore, so a journal it
/// left is replayed now as LocalSystem on the secure desktop.
async fn restore_displays_behind_lock(windows_session_id: u32) {
    use crate::console_recovery::BehindLock;
    match crate::console_recovery::restore_behind_lock(crate::recovery::default_path()).await {
        BehindLock::NothingLeft => tracing::info!(
            target: SESSION,
            windows_session_id,
            "the session is locked; the desk has its displays back"
        ),
        BehindLock::Restored => tracing::info!(
            target: SESSION,
            windows_session_id,
            "the session is locked; the desk's displays were restored behind the lock screen"
        ),
        BehindLock::NotRestored(code) => tracing::warn!(
            target: SESSION,
            windows_session_id,
            exit_code = code,
            "the session is locked; its displays could not be restored behind the lock screen and are restored at the next unlock"
        ),
        BehindLock::Failed(error) => tracing::warn!(
            target: SESSION,
            windows_session_id,
            %error,
            "the session is locked; its displays could not be restored behind the lock screen and are restored at the next unlock"
        ),
    }
}

/// How long a sign-in that failed after its credential reached the
/// Credential Provider keeps watching its session: Windows may still complete
/// a sign-in or unlock it was handed. Any new sign-in of the account ends the
/// watch at once.
const FAILED_FIRST_LOGIN_GUARD: Duration = Duration::from_secs(30);
const FAILED_FIRST_LOGIN_POLL: Duration = Duration::from_millis(250);

/// Whether Windows may still complete a first-login that failed: the
/// credential was dispatched to the provider and its acknowledgement was
/// lost (`Unconfirmed`), or the provider armed it and the session did not
/// appear in time or could not be read. Every failure before the dispatch,
/// and a provider that said it did not arm the credential, cannot sign
/// anything in.
fn first_login_may_still_complete(error: &crate::first_login::FirstLoginError) -> bool {
    use crate::first_login::FirstLoginError;
    match error {
        FirstLoginError::Unconfirmed(_)
        | FirstLoginError::SessionTimeout
        | FirstLoginError::SessionProbe(_) => true,
        FirstLoginError::Busy
        | FirstLoginError::NoCredentialProvider
        | FirstLoginError::Payload(_)
        | FirstLoginError::PushFailed(_)
        | FirstLoginError::Unsupported => false,
    }
}

/// The watches of failed sign-ins, by (WTS session, account SID).
///
/// A live watch acts only while its generation is still registered. A new
/// sign-in of the account pauses the account's watches: they move to
/// `paused`, owned by that sign-in, and a later sign-in takes over the
/// ownership of any still paused. `active` holds the account's sign-ins
/// still running. One that ends without taking the session hands what it
/// owns to the newest still running; only the last one re-arms it. A
/// sign-in that binds a session drops that session's watches, and a new
/// watch on a session replaces the paused one. Every entry leaves when its
/// sign-in or watch ends, so the registry stays bounded.
#[derive(Debug, Default)]
struct FailedSignInWatches {
    next: u64,
    live: std::collections::HashMap<(u32, String), (u64, std::time::Instant)>,
    paused: std::collections::HashMap<(u32, String), (std::time::Instant, u64)>,
    active: std::collections::HashMap<String, std::collections::BTreeSet<u64>>,
    /// Sessions a Deck of the account is being served in, counted per
    /// attachment, from the commit until `hand_back_session` (#489): no
    /// watch may go live on them.
    served: std::collections::HashMap<(u32, String), usize>,
    /// Watches held for a served session, by their deadline: never live
    /// while it is served, re-armed for the rest of their time when the
    /// last attachment serving it is handed back, dropped if a new
    /// attachment binds it.
    held_for_served: std::collections::HashMap<(u32, String), std::time::Instant>,
}

/// A paused watch handed back for re-arming: its session, account and the
/// deadline it was first given.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CancelledWatch {
    windows_session_id: u32,
    user_sid: String,
    deadline: std::time::Instant,
}

fn watch_key(windows_session_id: u32, user_sid: &str) -> (u32, String) {
    (windows_session_id, user_sid.to_ascii_uppercase())
}

impl FailedSignInWatches {
    fn start(
        &mut self,
        windows_session_id: u32,
        user_sid: &str,
        deadline: std::time::Instant,
    ) -> u64 {
        self.next += 1;
        let key = watch_key(windows_session_id, user_sid);
        self.paused.remove(&key);
        self.live.insert(key, (self.next, deadline));
        self.next
    }

    /// A failed sign-in's new watch. While another sign-in of the account
    /// still runs, and may yet bind the session, it is registered paused,
    /// owned by `owner` (the failing sign-in) or else by the newest sign-in
    /// running, and the release hand-over decides when it goes live; returns
    /// `None` then. Otherwise it goes live at once and returns its
    /// generation.
    fn start_watch(
        &mut self,
        owner: Option<u64>,
        windows_session_id: u32,
        user_sid: &str,
        deadline: std::time::Instant,
    ) -> Option<u64> {
        if self.is_served(windows_session_id, user_sid) {
            // A Deck of the account serves the session: never live now.
            // Held until its last attachment is handed back, since the
            // hand-back's lock does nothing to a session already locked
            // that Windows unlocks afterwards.
            self.hold_for_served(windows_session_id, user_sid, deadline);
            return None;
        }
        let others = self
            .active
            .get(&user_sid.to_ascii_uppercase())
            .and_then(|owners| owners.iter().rev().copied().find(|&o| Some(o) != owner));
        let Some(newest_other) = others else {
            return Some(self.start(windows_session_id, user_sid, deadline));
        };
        let holder = owner
            .filter(|owner| {
                self.active
                    .get(&user_sid.to_ascii_uppercase())
                    .is_some_and(|owners| owners.contains(owner))
            })
            .unwrap_or(newest_other);
        let key = watch_key(windows_session_id, user_sid);
        self.live.remove(&key);
        let deadline = match self.paused.get(&key) {
            Some((earlier, _)) => deadline.max(*earlier),
            None => deadline,
        };
        self.paused.insert(key, (deadline, holder));
        None
    }

    fn is_current(&self, windows_session_id: u32, user_sid: &str, generation: u64) -> bool {
        self.live
            .get(&watch_key(windows_session_id, user_sid))
            .is_some_and(|(live, _)| *live == generation)
    }

    fn finish(&mut self, windows_session_id: u32, user_sid: &str, generation: u64) {
        if self.is_current(windows_session_id, user_sid, generation) {
            self.live.remove(&watch_key(windows_session_id, user_sid));
        }
    }

    /// A new sign-in of the account: pauses the account's live watches and
    /// takes over every paused one; returns its owner token.
    fn pause_account(&mut self, user_sid: &str) -> u64 {
        self.next += 1;
        let owner = self.next;
        self.active
            .entry(user_sid.to_ascii_uppercase())
            .or_default()
            .insert(owner);
        let mut moved = Vec::new();
        self.live.retain(|key, (_, deadline)| {
            let keep = !key.1.eq_ignore_ascii_case(user_sid);
            if !keep {
                moved.push((key.clone(), *deadline));
            }
            keep
        });
        for (key, (_, paused_owner)) in &mut self.paused {
            if key.1.eq_ignore_ascii_case(user_sid) {
                *paused_owner = owner;
            }
        }
        for (key, deadline) in moved {
            self.paused.insert(key, (deadline, owner));
        }
        owner
    }

    fn is_served(&self, windows_session_id: u32, user_sid: &str) -> bool {
        self.served
            .contains_key(&watch_key(windows_session_id, user_sid))
    }

    fn hold_for_served(
        &mut self,
        windows_session_id: u32,
        user_sid: &str,
        deadline: std::time::Instant,
    ) {
        let held = self
            .held_for_served
            .entry(watch_key(windows_session_id, user_sid))
            .or_insert(deadline);
        *held = (*held).max(deadline);
    }

    /// A Deck of the account is served in this session from now on: no
    /// earlier watch of it may act, and no new one may start live, until
    /// [`Self::unserve`].
    fn serve(&mut self, windows_session_id: u32, user_sid: &str) {
        self.bound(windows_session_id, user_sid);
        *self
            .served
            .entry(watch_key(windows_session_id, user_sid))
            .or_default() += 1;
    }

    /// One attachment serving this session was handed back. When it was the
    /// last, a watch held for the session is started again for the rest of
    /// its time, as any new watch (paused while another sign-in of the
    /// account runs); returns it when it went live.
    fn unserve(
        &mut self,
        windows_session_id: u32,
        user_sid: &str,
        now: std::time::Instant,
    ) -> Option<(CancelledWatch, u64)> {
        let key = watch_key(windows_session_id, user_sid);
        let count = self.served.get_mut(&key)?;
        *count = count.saturating_sub(1);
        if *count != 0 {
            return None;
        }
        self.served.remove(&key);
        let deadline = self.held_for_served.remove(&key)?;
        if deadline <= now {
            return None;
        }
        let generation = self.start_watch(None, windows_session_id, user_sid, deadline)?;
        Some((
            CancelledWatch {
                windows_session_id,
                user_sid: key.1,
                deadline,
            },
            generation,
        ))
    }

    /// The sign-in bound this session: no earlier watch of it may act.
    fn bound(&mut self, windows_session_id: u32, user_sid: &str) {
        let key = watch_key(windows_session_id, user_sid);
        self.paused.remove(&key);
        self.live.remove(&key);
        self.held_for_served.remove(&key);
    }

    /// The sign-in ended without taking the session. While another sign-in
    /// of the account still runs, the paused watches it owns pass to the
    /// newest of those: that one may yet bind their session. The last one
    /// re-registers them where their time has not run out, and returns them
    /// with their new generations.
    fn release(
        &mut self,
        owner: u64,
        user_sid: &str,
        now: std::time::Instant,
    ) -> Vec<(CancelledWatch, u64)> {
        let account = user_sid.to_ascii_uppercase();
        let successor = match self.active.get_mut(&account) {
            Some(owners) => {
                owners.remove(&owner);
                let newest = owners.last().copied();
                if owners.is_empty() {
                    self.active.remove(&account);
                }
                newest
            }
            None => None,
        };
        if let Some(successor) = successor {
            for (_, paused_owner) in self.paused.values_mut() {
                if *paused_owner == owner {
                    *paused_owner = successor;
                }
            }
            return Vec::new();
        }
        let mut owned = Vec::new();
        self.paused.retain(|key, (deadline, paused_owner)| {
            let keep = *paused_owner != owner;
            if !keep {
                owned.push((key.clone(), *deadline));
            }
            keep
        });
        let mut rearmed = Vec::new();
        for ((windows_session_id, user_sid), deadline) in owned {
            if deadline > now && self.is_served(windows_session_id, &user_sid) {
                self.hold_for_served(windows_session_id, &user_sid, deadline);
                continue;
            }
            if deadline <= now
                || self
                    .live
                    .contains_key(&(windows_session_id, user_sid.clone()))
            {
                continue;
            }
            let generation = self.start(windows_session_id, &user_sid, deadline);
            rearmed.push((
                CancelledWatch {
                    windows_session_id,
                    user_sid,
                    deadline,
                },
                generation,
            ));
        }
        rearmed
    }
}

fn failed_sign_in_watches() -> &'static std::sync::Mutex<FailedSignInWatches> {
    static WATCHES: std::sync::OnceLock<std::sync::Mutex<FailedSignInWatches>> =
        std::sync::OnceLock::new();
    WATCHES.get_or_init(std::sync::Mutex::default)
}

/// A sign-in's hold on the account's paused failed-sign-in watches. It
/// drops the watches of a session it binds ([`Self::serve`]); when it
/// drops, it re-arms the paused watches it still owns for the rest of their
/// original time, unless another sign-in of the account still runs: that
/// one takes them over. So no sign-in that gives up re-arms a watch under
/// another, earlier or later, that may still take the session; and the last
/// one re-arms them, so a retry that goes nowhere never leaves an earlier
/// sign-in Windows may still complete unwatched.
struct CancelledSignInWatches {
    user_sid: Option<String>,
    owner: u64,
}

impl CancelledSignInWatches {
    /// This sign-in's owner token, when it is registered.
    fn owner(&self) -> Option<u64> {
        self.user_sid.as_ref().map(|_| self.owner)
    }

    /// This sign-in's agent runs in `windows_session_id`: no earlier watch
    /// of the account may lock it. Called once the binding has settled,
    /// never at the bind itself: a sign-in refused between its bind and its
    /// agent must leave the watches to be re-armed. Records the session as
    /// served by this attachment and ends the hold. The returned record
    /// keeps every watch of the account off that session until it is
    /// dropped, after `hand_back_session` (#489).
    fn serve(self, windows_session_id: u32) -> ServedSession {
        let user_sid = self.user_sid.clone();
        if let Some(user_sid) = user_sid.as_deref() {
            failed_sign_in_watches()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .serve(windows_session_id, user_sid);
        }
        drop(self);
        ServedSession {
            windows_session_id,
            user_sid,
        }
    }
}

/// A session a Deck of the account is served in; dropped after its
/// hand-back.
struct ServedSession {
    windows_session_id: u32,
    user_sid: Option<String>,
}

impl Drop for ServedSession {
    fn drop(&mut self) {
        let Some(user_sid) = self.user_sid.as_deref() else {
            return;
        };
        let rearmed = failed_sign_in_watches()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unserve(self.windows_session_id, user_sid, std::time::Instant::now());
        if let Some((watch, generation)) = rearmed {
            tracing::info!(
                target: SESSION,
                windows_session_id = watch.windows_session_id,
                "the Deck's session was handed back; a failed sign-in held for it is watched again"
            );
            spawn_failed_sign_in_watch(
                watch.windows_session_id,
                watch.user_sid,
                generation,
                watch.deadline,
            );
        }
    }
}

impl Drop for CancelledSignInWatches {
    fn drop(&mut self) {
        let Some(user_sid) = self.user_sid.as_deref() else {
            return;
        };
        rearm_released_watches(
            failed_sign_in_watches(),
            self.owner,
            user_sid,
            std::time::Instant::now(),
            |watch, generation| {
                tracing::info!(
                    target: SESSION,
                    windows_session_id = watch.windows_session_id,
                    "the new sign-in did not take the session; the earlier failed sign-in is watched again"
                );
                spawn_failed_sign_in_watch(
                    watch.windows_session_id,
                    watch.user_sid,
                    generation,
                    watch.deadline,
                );
            },
        );
    }
}

fn rearm_released_watches(
    watches: &std::sync::Mutex<FailedSignInWatches>,
    owner: u64,
    user_sid: &str,
    now: std::time::Instant,
    mut spawn: impl FnMut(CancelledWatch, u64),
) {
    let rearmed = watches
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .release(owner, user_sid, now);
    for (watch, generation) in rearmed {
        spawn(watch, generation);
    }
}

/// Pauses the account's failed-sign-in watches: a new sign-in (a retry, its
/// first-login push or its join of the unlocked session) is about to take
/// the session, and must not be locked under it. The returned hold re-arms
/// them unless the sign-in binds their session, or a later sign-in takes
/// them over.
fn cancel_failed_sign_in_watches(
    account: &crate::auth::AuthenticatedAccount,
) -> CancelledSignInWatches {
    let Ok(user_sid) = account.string_sid() else {
        return CancelledSignInWatches {
            user_sid: None,
            owner: 0,
        };
    };
    let owner = failed_sign_in_watches()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pause_account(&user_sid);
    CancelledSignInWatches {
        user_sid: Some(user_sid),
        owner,
    }
}

/// What one failed-sign-in watch did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailedSignInWatchEnd {
    /// Windows completed the sign-in or unlock; the session was locked once.
    Locked(crate::windows_session::LockOutcome),
    /// A new sign-in of the account took over before anything happened.
    Cancelled,
    /// Nothing completed within the guard.
    Expired,
}

/// One watch, with the lock, the clock and the sleep injected: it checks
/// that it is still current before every lock attempt, and ends after the
/// first lock it performs, so it can neither lock a newer sign-in nor loop.
/// One registered watch: its session, account and generation.
#[derive(Debug, Clone, Copy)]
struct FailedSignInWatch<'a> {
    windows_session_id: u32,
    user_sid: &'a str,
    generation: u64,
}

fn run_failed_sign_in_watch(
    watches: &std::sync::Mutex<FailedSignInWatches>,
    watch: FailedSignInWatch<'_>,
    deadline: std::time::Instant,
    mut lock: impl FnMut() -> Result<crate::windows_session::LockOutcome, String>,
    mut now: impl FnMut() -> std::time::Instant,
    mut sleep: impl FnMut(Duration),
) -> FailedSignInWatchEnd {
    use crate::windows_session::LockOutcome;
    let FailedSignInWatch {
        windows_session_id,
        user_sid,
        generation,
    } = watch;
    let current = |watches: &std::sync::Mutex<FailedSignInWatches>| {
        watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_current(windows_session_id, user_sid, generation)
    };
    let end = loop {
        if !current(watches) {
            break FailedSignInWatchEnd::Cancelled;
        }
        match lock() {
            // Still locked, not signed in yet, or another account's.
            Ok(LockOutcome::AlreadySecured | LockOutcome::Elsewhere) => {}
            Ok(outcome @ (LockOutcome::Locked | LockOutcome::Disconnected)) => {
                break FailedSignInWatchEnd::Locked(outcome);
            }
            Err(error) => tracing::warn!(
                target: SESSION,
                windows_session_id,
                %error,
                "a failed sign-in's session could not be checked; trying again"
            ),
        }
        if now() >= deadline {
            break FailedSignInWatchEnd::Expired;
        }
        sleep(FAILED_FIRST_LOGIN_POLL);
    };
    watches
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .finish(windows_session_id, user_sid, generation);
    end
}

/// A first-login or unlock that failed after its credential reached the
/// Credential Provider leaves no Deck to serve, but Windows may still
/// complete it (#459 follow-up). For [`FAILED_FIRST_LOGIN_GUARD`], or until
/// the account signs in again, the account's session is locked once if it is
/// signed in or unlocked; another account's session is never touched
/// (`lock_session` matches the SID).
fn guard_failed_first_login(
    error: &crate::first_login::FirstLoginError,
    windows_session_id: u32,
    user_sid: Result<String, String>,
    hold: &CancelledSignInWatches,
) {
    if !first_login_may_still_complete(error) {
        return;
    }
    let user_sid = match user_sid {
        Ok(user_sid) => user_sid,
        Err(error) => {
            tracing::error!(
                target: SESSION,
                windows_session_id,
                %error,
                "a failed sign-in cannot be guarded: the account's SID is unreadable"
            );
            return;
        }
    };
    let deadline = std::time::Instant::now() + FAILED_FIRST_LOGIN_GUARD;
    let generation = failed_sign_in_watches()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .start_watch(hold.owner(), windows_session_id, &user_sid, deadline);
    match generation {
        Some(generation) => {
            spawn_failed_sign_in_watch(windows_session_id, user_sid, generation, deadline);
        }
        None => tracing::info!(
            target: SESSION,
            windows_session_id,
            "another sign-in of the account is still running; the failed sign-in's watch waits for it"
        ),
    }
}

fn spawn_failed_sign_in_watch(
    windows_session_id: u32,
    user_sid: String,
    generation: u64,
    deadline: std::time::Instant,
) {
    let _ = std::thread::Builder::new()
        .name("failed-sign-in-lock".to_string())
        .spawn(move || {
            let end = run_failed_sign_in_watch(
                failed_sign_in_watches(),
                FailedSignInWatch {
                    windows_session_id,
                    user_sid: &user_sid,
                    generation,
                },
                deadline,
                || crate::windows_session::lock_session(windows_session_id, &user_sid),
                std::time::Instant::now,
                std::thread::sleep,
            );
            if let FailedSignInWatchEnd::Locked(outcome) = end {
                tracing::warn!(
                    target: SESSION,
                    windows_session_id,
                    outcome = outcome.token(),
                    "Windows completed a sign-in Arcen had given up on; the session is locked"
                );
            }
        });
}

/// Locks the session when a sign-in that unlocked it, signed it in or took
/// it over is refused before its agent runs (dropped while armed).
struct EarlyLock {
    windows_session_id: u32,
    user_sid: String,
    armed: bool,
}

impl Drop for EarlyLock {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let windows_session_id = self.windows_session_id;
        let user_sid = std::mem::take(&mut self.user_sid);
        let _ = std::thread::Builder::new()
            .name("refused-sign-in-lock".to_string())
            .spawn(move || {
                match crate::windows_session::lock_session(windows_session_id, &user_sid) {
                    Ok(outcome) => tracing::info!(
                        target: SESSION,
                        windows_session_id,
                        outcome = outcome.token(),
                        "the sign-in was refused after it opened the session; the session is locked"
                    ),
                    Err(error) => tracing::error!(
                        target: SESSION,
                        windows_session_id,
                        %error,
                        "the sign-in was refused after it opened the session, and the session could not be locked"
                    ),
                }
            });
    }
}

/// How long the session's lock waits for a display journal to be replayed.
pub(crate) const DISPLAY_RESTORE_WAIT: Duration = Duration::from_secs(15);

/// What [`await_display_restore`] saw of the display journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JournalAfterWait {
    /// Replayed by the agent or its watchdog.
    Replayed,
    /// Still there after the wait: neither could restore.
    Left,
    /// Windows is shutting down; the next start replays it.
    HostShutdown,
}

/// Waits, bounded, until no display recovery journal is left: a session
/// agent that exits restores its displays itself, while a failed or
/// terminated one leaves the replay to its watchdog, which Windows refuses
/// once the session is locked.
async fn await_display_restore() -> JournalAfterWait {
    let journal = crate::recovery::default_path();
    let deadline = tokio::time::Instant::now() + DISPLAY_RESTORE_WAIT;
    let wait = async {
        while journal.exists() {
            if tokio::time::Instant::now() >= deadline {
                return JournalAfterWait::Left;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        JournalAfterWait::Replayed
    };
    tokio::select! {
        outcome = wait => outcome,
        () = crate::service::host_shutdown() => {
            tracing::info!(
                target: SESSION,
                journal = %journal.display(),
                "Windows is shutting down; the display journal is replayed when the Pier next starts"
            );
            JournalAfterWait::HostShutdown
        }
    }
}

/// The outputs-first hand-back's fallback (#459): the agent and its
/// watchdog both failed to restore the desk's displays. That happens when
/// the Deck leaves while the secure desktop holds the input (a UAC prompt):
/// Windows refuses `SetDisplayConfig` (ACCESS_DENIED) to the session's own
/// processes until the prompt closes, and the agent has gone by then. The
/// console recovery replays the journal now as LocalSystem on the console's
/// input desktop, the secure desktop included, as the lock-first hand-back
/// does; one that still fails leaves it for the next console change.
async fn restore_displays_as_system(windows_session_id: u32) {
    use crate::console_recovery::BehindLock;
    let journal = crate::recovery::default_path();
    tracing::warn!(
        target: SESSION,
        windows_session_id,
        journal = %journal.display(),
        "the session agent left the display journal; restoring the desk's displays as LocalSystem"
    );
    match crate::console_recovery::restore_behind_lock(journal).await {
        BehindLock::NothingLeft => tracing::info!(
            target: SESSION,
            windows_session_id,
            "the desk has its displays back"
        ),
        BehindLock::Restored => tracing::info!(
            target: SESSION,
            windows_session_id,
            "the desk's displays were restored by the console recovery"
        ),
        BehindLock::NotRestored(code) => tracing::warn!(
            target: SESSION,
            windows_session_id,
            exit_code = code,
            "the desk's displays could not be restored; they are restored at the next unlock"
        ),
        BehindLock::Failed(error) => tracing::warn!(
            target: SESSION,
            windows_session_id,
            %error,
            "the desk's displays could not be restored; they are restored at the next unlock"
        ),
    }
}

/// What a sign-in that waited for its own session to be handed over found.
enum TakenOver {
    /// Still the account's and unlocked: it is joined as it is.
    Usable,
    /// The departing Deck's hand-back locked it (ADR 0025, disconnect
    /// locks), and this sign-in unlocked it at the lock screen, as any
    /// sign-in to a locked session does.
    Unlocked(
        Box<(
            WindowsSessionIdentity,
            crate::windows_session::SelectedSession,
        )>,
    ),
    /// The Deck has been told why.
    Refused,
}

/// Whether a session the departing Deck's hand-back locked is entered at the
/// lock screen: only the exact session this sign-in was bound to, still the
/// account's (`classify_bind` matched its SID) and now locked.
fn unlocks_taken_over_session(
    status: Option<&crate::windows_session::BindStatus>,
    bound_session_id: u32,
) -> bool {
    matches!(
        status,
        Some(crate::windows_session::BindStatus::Locked(session_id))
            if *session_id == bound_session_id
    )
}

/// A sign-in that waited for its own session to be handed over checks that
/// the departing broker did not lock it meanwhile. The hand-back locks it
/// on every departure (ADR 0025), and does so later than usual when the
/// Deck left while the secure desktop held the input (a UAC prompt, #459):
/// the agent could not restore the displays and the broker waited for the
/// journal first. A session that is now locked is unlocked through the
/// Credential Provider with the credential this sign-in authenticated with,
/// exactly as a sign-in that finds it locked does; anything else (signed
/// out, another account, no credential) is refused as before. The
/// credential is taken from `credential` only to unlock.
#[allow(clippy::too_many_arguments)]
async fn settle_taken_over_session(
    identity: &WindowsSessionIdentity,
    user_sid: &str,
    account: &crate::auth::AuthenticatedAccount,
    credential: &mut Option<zeroize::Zeroizing<String>>,
    cp_coordinator: &crate::cp_pipe::CpCoordinator,
    emitter: &LifecycleEmitter,
    session_log_id: &CorrelationId,
    username: &str,
    peer: &str,
    ws: &mut crate::resume::DirectSessionSocket,
    paused_watches: &CancelledSignInWatches,
) -> Result<TakenOver, String> {
    let observed_identity = identity.clone();
    let sid = user_sid.to_string();
    let observed = tokio::task::spawn_blocking(move || {
        crate::windows_session::observe_bound(&observed_identity, &sid)
    })
    .await
    .map_err(|_| "Windows session observation task failed".to_string())?;
    let Err(error) = observed else {
        return Ok(TakenOver::Usable);
    };
    enter_at_lock_screen(
        LockScreenEntry::TakenOver,
        &error,
        identity,
        user_sid,
        account,
        credential,
        cp_coordinator,
        emitter,
        session_log_id,
        username,
        peer,
        ws,
        paused_watches,
    )
    .await
}

/// Why a sign-in enters its bound session at the lock screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockScreenEntry {
    /// The departing Deck's hand-back locked the session it took over.
    TakenOver,
    /// This sign-in locked it: a secure desktop had the input of the
    /// unlocked session (#543).
    SecureDesktop,
}

/// Enters the bound session, found locked (`observed` says how), at the
/// lock screen through the Credential Provider with this sign-in's own
/// credential (taken from `credential`): only the exact session this
/// sign-in was bound to, still the account's and now locked.
#[allow(clippy::too_many_arguments)]
async fn enter_at_lock_screen(
    why: LockScreenEntry,
    observed: &str,
    identity: &WindowsSessionIdentity,
    user_sid: &str,
    account: &crate::auth::AuthenticatedAccount,
    credential: &mut Option<zeroize::Zeroizing<String>>,
    cp_coordinator: &crate::cp_pipe::CpCoordinator,
    emitter: &LifecycleEmitter,
    session_log_id: &CorrelationId,
    username: &str,
    peer: &str,
    ws: &mut crate::resume::DirectSessionSocket,
    paused_watches: &CancelledSignInWatches,
) -> Result<TakenOver, String> {
    let refusal = ConsoleRefusal::SessionChanged;
    let status = crate::windows_session::classify_bind(account).ok();
    let unlocks = unlocks_taken_over_session(status.as_ref(), identity.session_id);
    let Some(credential) = credential.take_if(|_| unlocks) else {
        tracing::warn!(
            target: SESSION,
            reason_class = refusal.token(),
            error = %observed,
            entry = ?why,
            "the session taken over was locked or changed while it was handed over"
        );
        send_session_setup_failure(ws, refusal.deck_reason()).await?;
        return Ok(TakenOver::Refused);
    };
    match why {
        LockScreenEntry::TakenOver => tracing::info!(
            target: SESSION,
            %peer,
            windows_session_id = identity.session_id,
            error = %observed,
            "the session taken over was locked as the last Deck left; unlocking it at the lock screen"
        ),
        LockScreenEntry::SecureDesktop => tracing::info!(
            target: SESSION,
            %peer,
            windows_session_id = identity.session_id,
            "the session is locked; this sign-in enters it at the lock screen"
        ),
    }
    let correlation_id = crate::first_login::new_correlation_id();
    let (unlocked, selected) = match cp_coordinator
        .first_login(
            account,
            credential,
            crate::cp_pipe::UsageScenario::UnlockWorkstation,
            identity.session_id,
            &correlation_id,
        )
        .await
    {
        Ok(unlocked) => unlocked,
        Err(error) => {
            tracing::warn!(
                target: SESSION,
                %peer,
                correlation_id,
                windows_session_id = identity.session_id,
                %error,
                entry = ?why,
                "remote exact-console unlock of the session taken over failed"
            );
            guard_failed_first_login(
                &error,
                identity.session_id,
                Ok(user_sid.to_string()),
                paused_watches,
            );
            emit_cp_logon_fail(
                emitter,
                session_log_id.clone(),
                Some(username),
                peer,
                &error,
            );
            send_session_setup_failure(ws, error.client_message()).await?;
            return Ok(TakenOver::Refused);
        }
    };
    if unlocked.session_id != identity.session_id
        || crate::windows_session::selected_user_sid(&selected) != user_sid
    {
        // The Credential Provider unlocks the exact session it was armed
        // for; another one means the console changed underneath. Leave
        // nothing this sign-in opened unlocked.
        drop(EarlyLock {
            windows_session_id: unlocked.session_id,
            user_sid: user_sid.to_string(),
            armed: true,
        });
        tracing::warn!(
            target: SESSION,
            reason_class = refusal.token(),
            bound_session = identity.session_id,
            unlocked_session = unlocked.session_id,
            "the lock screen opened a different session than the one taken over"
        );
        send_session_setup_failure(ws, refusal.deck_reason()).await?;
        return Ok(TakenOver::Refused);
    }
    emit_cp_logon_ok(
        emitter,
        session_log_id.clone(),
        &unlocked.user,
        peer,
        unlocked.session_id,
    );
    Ok(TakenOver::Unlocked(Box::new((unlocked, selected))))
}

/// A sign-in that binds the account's session unlocked while a secure
/// desktop has its input (Ctrl+Alt+Del's security options, a consent
/// prompt, the sign-in UI; shared `DepartureScreen::locks_before_join`,
/// #543) locks it before its attachment begins, and enters it at the lock
/// screen with its own credential: the lock dismisses the secure desktop,
/// where Windows would refuse the agent its displays, and the unlock reaches
/// the session's own desktop. The session is never left unlocked with the
/// secure desktop up for an attachment that cannot start: a lock that
/// fails, or an unlock that is refused, refuses this sign-in, and the
/// session stays as the lock left it. On its own desktop the session is
/// joined as it is.
#[allow(clippy::too_many_arguments)]
async fn enter_off_secure_desktop(
    identity: &WindowsSessionIdentity,
    user_sid: &str,
    account: &crate::auth::AuthenticatedAccount,
    credential: &mut Option<zeroize::Zeroizing<String>>,
    cp_coordinator: &crate::cp_pipe::CpCoordinator,
    emitter: &LifecycleEmitter,
    session_log_id: &CorrelationId,
    username: &str,
    peer: &str,
    ws: &mut crate::resume::DirectSessionSocket,
    paused_watches: &CancelledSignInWatches,
) -> Result<TakenOver, String> {
    let windows_session_id = identity.session_id;
    let screen = read_departure_screen(windows_session_id, user_sid).await;
    if !screen.locks_before_join() {
        return Ok(TakenOver::Usable);
    }
    tracing::info!(
        target: SESSION,
        %peer,
        windows_session_id,
        screen = screen.token(),
        "a secure desktop has the input of the account's unlocked session; it is locked before this sign-in joins it"
    );
    let locked = lock_session_task(windows_session_id, user_sid).await;
    if !matches!(&locked, Ok(outcome) if outcome.attempt() == LockAttempt::Locked) {
        tracing::warn!(
            target: SESSION,
            %peer,
            windows_session_id,
            outcome = ?locked,
            reason_class = "secure_desktop_not_locked",
            "the session on a secure desktop could not be locked; this sign-in is refused"
        );
        send_session_setup_failure(ws, SECURE_DESKTOP_NOT_LOCKED).await?;
        return Ok(TakenOver::Refused);
    }
    enter_at_lock_screen(
        LockScreenEntry::SecureDesktop,
        "locked by this sign-in on a secure desktop",
        identity,
        user_sid,
        account,
        credential,
        cp_coordinator,
        emitter,
        session_log_id,
        username,
        peer,
        ws,
        paused_watches,
    )
    .await
}

/// What a Deck is told when the session it signed in to showed a secure
/// desktop and could not be locked to enter it at the lock screen (#543).
const SECURE_DESKTOP_NOT_LOCKED: &str = "The remote PC is showing a Windows security screen (Ctrl+Alt+Del or an administrator prompt) and could not be locked for this sign-in. Try again.";

async fn finish_agent_then_timezone<FinishAgent, AgentFuture, FinishTimezone>(
    finish_agent: FinishAgent,
    finish_timezone: FinishTimezone,
) where
    FinishAgent: FnOnce() -> AgentFuture,
    AgentFuture: std::future::Future<Output = ()>,
    FinishTimezone: FnOnce(),
{
    finish_agent().await;
    finish_timezone();
}

struct AcknowledgedDisclaimer {
    disclaimer: Arc<PreparedDisclaimer>,
    accepted_at: u64,
}

fn validate_disclaimer_acknowledgment(
    disclaimer: Option<Arc<PreparedDisclaimer>>,
    response: &AuthResponse,
) -> Result<Option<AcknowledgedDisclaimer>, String> {
    let Some(disclaimer) = disclaimer else {
        return Ok(None);
    };
    let acknowledgment = response
        .disclaimer_acceptance_sha256
        .as_deref()
        .ok_or_else(|| "disclaimer acknowledgment is required".to_string())?;
    match disclaimer.matches_acknowledgment(acknowledgment) {
        Ok(true) => {}
        Ok(false) => return Err("disclaimer acknowledgment does not match".to_string()),
        Err(_) => return Err("disclaimer acknowledgment is invalid".to_string()),
    }
    let accepted_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "system clock precedes the Unix epoch".to_string())?
        .as_secs();
    Ok(Some(AcknowledgedDisclaimer {
        disclaimer,
        accepted_at,
    }))
}

/// Emits `SESSION_AUTH_OK` (1100) once identity has been bound and the
/// per-session agent has confirmed readiness.
/// Every live session's shared Pier lifecycle in this session agent.
/// Steps are reported where the agent already emits its session lifecycle
/// telemetry; ordering and the readiness-evidence rule are the shared crate's.
static LIFECYCLES: arcen_session::host_lifecycle::SessionLifecycles =
    arcen_session::host_lifecycle::SessionLifecycles::new();

/// Reports `ended` for a session exactly once: explicitly on the normal path,
/// or when dropped on any early return.
struct LifecycleEnd<'a>(Option<&'a str>);

impl LifecycleEnd<'_> {
    fn finish(mut self) {
        self.end();
    }

    fn end(&mut self) {
        if let Some(key) = self.0.take() {
            log_lifecycle(key, "ended", LIFECYCLES.ended(key));
        }
    }
}

impl Drop for LifecycleEnd<'_> {
    fn drop(&mut self) {
        self.end();
    }
}

fn log_lifecycle(
    key: &str,
    step: &'static str,
    report: arcen_session::host_lifecycle::LifecycleReport,
) {
    match report.to {
        Ok(state) => tracing::info!(
            target: SESSION,
            session = key,
            step,
            from = report.from.map(|state| state.token()),
            state = state.token(),
            "Pier lifecycle"
        ),
        Err(error) => tracing::warn!(
            target: SESSION,
            session = key,
            step,
            from = report.from.map(|state| state.token()),
            %error,
            "Pier lifecycle step refused"
        ),
    }
}

fn emit_session_auth_ok(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    user: &str,
    peer: &str,
    identity_binding: &'static str,
    os_session_id: u32,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "auth_method",
        FieldValue::String("windows_logon".to_string()),
    );
    let _ = fields.insert(
        "identity_binding",
        FieldValue::String(identity_binding.to_string()),
    );
    let _ = fields.insert(
        "os_session_id",
        FieldValue::Integer(i64::from(os_session_id)),
    );
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::SessionAuthOk,
        session_log_id,
        fields,
        Some(user.to_owned()),
        local_hostname(),
        Some(peer.to_owned()),
        None,
    );
}

/// Emits `SESSION_AUTH_FAIL` (1101) at the broker's final auth refusal, with
/// only a safe stage/reason class — never raw credentials or OS errors.
fn emit_session_auth_fail(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    user: Option<&str>,
    peer: &str,
    stage: &'static str,
    reason_class: &'static str,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "auth_method",
        FieldValue::String("windows_logon".to_string()),
    );
    let _ = fields.insert("stage", FieldValue::String(stage.to_string()));
    let _ = fields.insert("reason_class", FieldValue::String(reason_class.to_string()));
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::SessionAuthFail,
        session_log_id,
        fields,
        user.map(str::to_owned),
        local_hostname(),
        Some(peer.to_owned()),
        None,
    );
}

/// Emits `CP_LOGON_OK` (1300) when the Credential Provider cold logon
/// returns a SID-matched unlocked session.
fn emit_cp_logon_ok(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    user: &str,
    peer: &str,
    os_session_id: u32,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "stage",
        FieldValue::String("cold_logon_sid_matched".to_string()),
    );
    let _ = fields.insert(
        "os_session_id",
        FieldValue::Integer(i64::from(os_session_id)),
    );
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::CpLogonOk,
        session_log_id,
        fields,
        Some(user.to_owned()),
        local_hostname(),
        Some(peer.to_owned()),
        None,
    );
}

/// Emits `CP_LOGON_FAIL` (1301) once at the final Credential Provider
/// failure boundary. `FirstLoginError` is mapped to a small closed set of
/// safe reason classes; its detail strings (which may carry NTSTATUS-style
/// diagnostics but never account/credential material) never reach the
/// native event.
fn emit_cp_logon_fail(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    user: Option<&str>,
    peer: &str,
    error: &crate::first_login::FirstLoginError,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert("stage", FieldValue::String("cold_logon".to_string()));
    let _ = fields.insert(
        "reason_class",
        FieldValue::String(cp_failure_reason_class(error).to_string()),
    );
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::CpLogonFail,
        session_log_id,
        fields,
        user.map(str::to_owned),
        local_hostname(),
        Some(peer.to_owned()),
        None,
    );
}

/// Safe, closed reason-class mapping for [`crate::first_login::FirstLoginError`].
/// Does not alter CP DLL diagnostics or `FirstLoginError` itself.
fn cp_failure_reason_class(error: &crate::first_login::FirstLoginError) -> &'static str {
    use crate::first_login::FirstLoginError;
    match error {
        FirstLoginError::Busy => "cp_busy",
        FirstLoginError::NoCredentialProvider => "cp_not_ready",
        FirstLoginError::Payload(_) => "cp_payload_invalid",
        FirstLoginError::PushFailed(_) | FirstLoginError::Unconfirmed(_) => "cp_push_failed",
        FirstLoginError::SessionTimeout => "cp_session_timeout",
        FirstLoginError::SessionProbe(_) => "cp_session_probe_failed",
        FirstLoginError::Unsupported => "cp_unsupported_platform",
    }
}

/// Unwraps a result on the way to READY, telling the broker why first.
///
/// Before READY the broker is waiting for this agent. An agent that leaves
/// with a bare `?` closes the socket without a word, and the Deck reports only
/// "Connection reset without closing handshake".
macro_rules! or_report {
    ($ws:expr, $result:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => {
                let error: String = error;
                send_agent_failure(&mut $ws, &error).await;
                return Err(error);
            }
        }
    };
}

pub async fn run_agent<S>(
    mut ws: WebSocketStream<S>,
    expected_session_log_id: CorrelationId,
    log_controller: crate::logging::LogController,
    emitter: LifecycleEmitter,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let start_text = recv_text(&mut ws, AGENT_START_TIMEOUT).await?;
    AGENT_SETUP.begin(std::time::Instant::now());
    let start: AgentStart = serde_json::from_str(&start_text)
        .map_err(|error| format!("decode session agent start: {error}"))?;
    if start.msg_type != AgentStart::TYPE {
        return Err("first agent IPC message was not a valid start packet".to_string());
    }
    let active_transport = validate_direct_transport(&start.transport_capability)?;
    let ipc_session_log_id = CorrelationId::parse_uuid(start.session_log_id.clone())
        .map_err(|error| format!("invalid session log id in agent start: {error}"))?;
    if ipc_session_log_id != expected_session_log_id {
        return Err("session agent log id does not match broker command line".to_string());
    }
    if start.log_control.msg_type != AgentControl::TYPE {
        return Err("agent start has an invalid private log control".to_string());
    }
    crate::latest::set_video_backlog_legacy(start.video_backlog_legacy);
    let initial_profile =
        arcen_telemetry::OperationalProfile::try_from(start.log_control.profile_level)
            .map_err(|error| format!("agent start log control: {error}"))?;
    let initial_filter = if start.log_control.use_configured_filter {
        log_controller.reload_configured(initial_profile)
    } else {
        log_controller.reload_profile(initial_profile)
    };
    if let Err(error) = initial_filter {
        report_log_control_error(error, &mut None);
    }
    let initial_reopen_generation = start.log_control.reopen_generation;
    let initial_qos_targets = start.log_control.qos_targets;
    let initial_applied_reopen_generation = if initial_reopen_generation == 0 {
        0
    } else {
        match log_controller.reopen_log() {
            Ok(()) => initial_reopen_generation,
            Err(error) => {
                report_log_control_error(error, &mut None);
                0
            }
        }
    };
    let mut config = match start.config.into_host() {
        Ok(config) => config,
        Err(error) => {
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
    };
    // A fresh sign-in starts this agent while LogonUI still owns the session's
    // input desktop, and Windows refuses display changes from a process whose
    // desktop is not the input desktop (`SetDisplayConfig` returns
    // ERROR_ACCESS_DENIED, NVAPI reports a generic error). Wait for the same
    // evidence capture waits for before the first display change; capture's
    // own wait then returns at once for this session.
    crate::capenc::wait_for_input_desktop_ready(&expected_session_log_id).await;
    // Held for the agent's whole session; dropping it at agent exit restores
    // the user's text smoothing.
    #[cfg(windows)]
    let _font_smoothing = crate::font_smoothing::FontSmoothingLease::acquire(
        config.font_smoothing,
        crate::font_smoothing::WindowsSmoothing,
    );
    let resolved_output = match crate::display::resolve_output_selector(&config.output_selector) {
        Ok(output) => output,
        Err(initial_error) => {
            tracing::warn!(
                target: SESSION,
                error = %initial_error,
                "configured Windows desktop output was not available; attempting display recovery before refusing auth"
            );
            match crate::display::recover_pending_display_journal()
                .and_then(|()| crate::display::resolve_output_selector(&config.output_selector))
            {
                Ok(output) => {
                    tracing::info!(
                        target: SESSION,
                        "configured Windows desktop output resolved after display recovery"
                    );
                    output
                }
                Err(recovery_error) => {
                    if let Some(refusal) = crate::nvapi_inventory::inventory()
                        .ok()
                        .as_ref()
                        .and_then(crate::nvapi_headless::displayless_gpu_refusal)
                    {
                        let error = format!("{refusal} ({initial_error})");
                        send_agent_failure(&mut ws, &error).await;
                        return Err(error);
                    }
                    let error = format!(
                        "{initial_error}; automatic display recovery before output selection \
                         did not restore the configured output: {recovery_error}. If the host \
                         still has stranded Arcen NVIDIA headless EDIDs, run \
                         `arcen-pier nvapi-clear-arcen-edid --dry-run --json \
                         --acknowledge-temporary-display-mutation` to inspect them, then clear \
                         only Arcen-authored EDIDs and reboot/restart the Pier"
                    );
                    send_agent_failure(&mut ws, &error).await;
                    return Err(error);
                }
            }
        }
    };
    // Log every attached output, not just the chosen one. A positional
    // `output_index` moves when the set of attached displays changes, and
    // without the full list a wrong pick is indistinguishable from a host that
    // has no GPU output at all.
    let available_outputs = crate::display::enumerate_outputs().unwrap_or_default();
    for output in &available_outputs {
        tracing::info!(
            target: SESSION,
            global_output = output.global_index,
            adapter = %output.adapter_name,
            adapter_output = output.adapter_output_index,
            vendor_id = format_args!("0x{:04x}", output.vendor_id),
            device = %output.device_name,
            "attached desktop output"
        );
    }
    let resolved_output = match crate::display::prefer_encode_capable_output(
        &config.output_selector,
        &resolved_output,
        &available_outputs,
        DisplaySize {
            width: start.auth_response.screen_width,
            height: start.auth_response.screen_height,
        },
    ) {
        Some(preferred) => {
            tracing::warn!(
                target: SESSION,
                from_adapter = %resolved_output.adapter_name,
                from_vendor_id = format_args!("0x{:04x}", resolved_output.vendor_id),
                from_global_output = resolved_output.global_index,
                to_adapter = %preferred.adapter_name,
                to_global_output = preferred.global_index,
                requested_width = start.auth_response.screen_width,
                requested_height = start.auth_response.screen_height,
                "automatic output index did not identify the best attached NVIDIA display for \
                 this client size; selecting the matching encode-capable output — pin \
                 platform.desktop.adapter to silence this"
            );
            preferred.clone()
        }
        None => resolved_output,
    };
    config.output_index = resolved_output.global_index;
    tracing::info!(
        target: SESSION,
        adapter = %resolved_output.adapter_name,
        adapter_output = resolved_output.adapter_output_index,
        global_output = resolved_output.global_index,
        device = %resolved_output.device_name,
        "resolved configured desktop/capture GPU"
    );
    // Resolve display policy against the adapter that owns the configured
    // output. On an NVIDIA output the first child keeps `Auto`, but typed
    // pre-READY NVENC unavailability is handled here so the display can be
    // retargeted before an explicit OpenH264 child becomes authoritative.
    let adapter_is_nvidia = resolved_output.vendor_id == 0x10de;
    // Lab only: `ARCEN_LAB_MF_HW=prefer` in the signed-in user's environment
    // makes Auto pass over NVENC, so an NVIDIA lab host walks the Media
    // Foundation hardware rung (and, with `ARCEN_LAB_MF_HW_ENUM=none`, its
    // OpenH264 fall-through) exactly as an Intel or AMD host would.
    let lab_skip_nvenc =
        lab_prefers_media_foundation(std::env::var("ARCEN_LAB_MF_HW").ok().as_deref());
    if lab_skip_nvenc {
        tracing::warn!(
            target: SESSION,
            "ARCEN_LAB_MF_HW=prefer: Auto passes over NVENC for this session (lab switch)"
        );
    }
    let nvenc_runtime = nvenc_runtime_present() && !lab_skip_nvenc;
    let probe_media_foundation = config.encoder.auto_needs_media_foundation_probe(
        adapter_is_nvidia,
        nvenc_runtime,
        config.media_foundation_hardware,
    ) || config.encoder
        == arcen_media::video::EncoderRequest::MediaFoundationHardware;
    if probe_media_foundation {
        // Probe at the size the session would run at on this encoder.
        let probe_size = DisplaySize {
            width: start.auth_response.screen_width,
            height: start.auth_response.screen_height,
        };
        let probe_size = backend_fitted_display_size(
            probe_size,
            EncoderBackend::MediaFoundationHardware,
            arcen_media::VideoCodec::H264,
        )
        .unwrap_or(probe_size);
        let admission = crate::capenc::media_foundation_hardware_admission(
            &expected_session_log_id,
            &resolved_output.adapter_name,
            resolved_output.adapter_output_index,
            probe_size.width,
            probe_size.height,
            config.fps,
        )
        .await;
        // Only what this session can use counts as evidence: a proven HEVC
        // alone does not serve an H.264-only Deck or an H.264 pin.
        config.media_foundation_codecs =
            config.media_foundation_servable_codecs(&admission.codecs());
        tracing::info!(
            target: SESSION,
            backend = EncoderBackend::MediaFoundationHardware.display_name(),
            maturity = EncoderBackend::MediaFoundationHardware.maturity().token(),
            adapter = %resolved_output.adapter_name,
            probe_size = %probe_size,
            proven = %admission
                .codecs()
                .iter()
                .map(|codec| codec.token())
                .collect::<Vec<_>>()
                .join(","),
            admitted = %config
                .media_foundation_codecs
                .iter()
                .map(|codec| codec.token())
                .collect::<Vec<_>>()
                .join(","),
            encoder_mft = admission
                .proven
                .first()
                .map_or("none", |proof| proof.encoder_name.as_str()),
            profile_idc = admission.proven.first().map(|proof| proof.profile_idc),
            detail = %admission.detail,
            "Media Foundation hardware encoder admission"
        );
        if config.encoder == arcen_media::video::EncoderRequest::MediaFoundationHardware
            && config.media_foundation_codecs.is_empty()
        {
            let error = format!(
                "video.encoder pins {} but its admission probe proved no encode on {}: {}",
                EncoderBackend::MediaFoundationHardware.display_name(),
                resolved_output.adapter_name,
                admission.detail
            );
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
    } else if config.encoder == arcen_media::video::EncoderRequest::Auto
        && !config.media_foundation_hardware
        && !(adapter_is_nvidia && nvenc_runtime)
    {
        tracing::info!(
            target: SESSION,
            "Media Foundation hardware (Alpha) is disabled by platform.media_foundation_hardware"
        );
    }
    let display_encoder = if config.encoder == arcen_media::video::EncoderRequest::Auto {
        let resolved =
            config
                .encoder
                .resolve_auto_ranked(arcen_media::video::AutoEncoderEvidence {
                    adapter_is_nvidia,
                    nvenc_runtime,
                    media_foundation_hardware_admitted: !config.media_foundation_codecs.is_empty(),
                });
        if resolved == arcen_media::video::EncoderRequest::SoftwareH264 {
            if config.codec != VideoCodec::H264 || config.chroma != ChromaSubsampling::Yuv420 {
                tracing::warn!(
                    target: SESSION,
                    configured_codec = config.codec_name(),
                    configured_chroma = config.chroma_name(),
                    "auto encoder resolved to OpenH264; session negotiates h264/yuv420 \
                     (the software fallback encodes nothing else)"
                );
            }
        }
        tracing::info!(
            target: SESSION,
            adapter = %resolved_output.adapter_name,
            vendor_id = format_args!("0x{:04x}", resolved_output.vendor_id),
            resolved = resolved.as_arg(),
            "auto encoder selection resolved for the configured adapter"
        );
        resolved
    } else {
        config.encoder
    };
    // Auto chooses among the codecs this adapter's NVENC lists, so a GPU
    // without an AV1 encoder starts with HEVC instead of failing an AV1
    // encoder first (#533). Pins are the encoder's to refuse.
    if display_encoder == arcen_media::video::EncoderRequest::NativeNvenc
        && !config.codec_pinned
        && !config.variant_pinned
    {
        config.nvenc_codecs = probe_nvenc_codecs(&resolved_output).await;
    }
    // Freeze the resolved adapter-local binding for every later display and
    // capture operation. Keeping the original positional selector here would
    // let display mutation fall back to global output 0 even after automatic
    // selection chose a different NVIDIA output.
    config.output_selector = crate::display::OutputSelector::Adapter {
        name: resolved_output.adapter_name.clone(),
        output_index: resolved_output.adapter_output_index,
    };
    or_report!(ws, config.apply_software_h264_backend(display_encoder));
    run_authenticated_agent(
        ws,
        config,
        display_encoder,
        start.peer,
        start.auth_response,
        start.windows_session,
        start.agent_log_path,
        active_transport,
        expected_session_log_id,
        Arc::new(DisplayManager::default()),
        log_controller,
        initial_reopen_generation,
        initial_applied_reopen_generation,
        initial_qos_targets,
        emitter,
        adapter_is_nvidia,
    )
    .await
}

/// How long a session waits for [`probe_nvenc_codecs`] (about 0.3 s on a
/// V100 vGPU) before it starts without the answer.
const NVENC_CODEC_PROBE_BUDGET: Duration = Duration::from_secs(5);

/// The codecs NVENC lists on the adapter that owns `output`
/// (`arcen_capenc::nvenc_output_codecs`, proved once per adapter in this
/// process); `None` when it did not answer within
/// [`NVENC_CODEC_PROBE_BUDGET`], and the encoder's own fallback decides as
/// before. The driver call runs on a thread of its own, so one that never
/// returns cannot hold the session.
async fn probe_nvenc_codecs(
    output: &crate::display::ResolvedOutput,
) -> Option<arcen_media::CodecSet> {
    let adapter = output.adapter_name.clone();
    let adapter_output = output.adapter_output_index;
    let device = output.device_name.clone();
    let started = std::time::Instant::now();
    let (answer, answered) = oneshot::channel();
    let probed = match std::thread::Builder::new()
        .name("arcen-nvenc-codecs".to_string())
        .spawn(move || {
            let _ = answer.send(arcen_capenc::nvenc_output_codecs(
                &adapter,
                adapter_output,
                &device,
            ));
        }) {
        Ok(_) => match tokio::time::timeout(NVENC_CODEC_PROBE_BUDGET, answered).await {
            Ok(Ok(probed)) => probed,
            Ok(Err(_)) => Err("the NVENC codec probe ended without an answer".to_string()),
            Err(_) => Err(format!(
                "the NVENC codec probe did not answer within {NVENC_CODEC_PROBE_BUDGET:?}"
            )),
        },
        Err(error) => Err(format!("NVENC codec probe thread: {error}")),
    };
    let took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match probed {
        Ok(found) => {
            tracing::info!(
                target: SESSION,
                adapter = %output.adapter_name,
                adapter_luid = format_args!("{:#x}", found.adapter_luid),
                codecs = %found
                    .codecs
                    .iter()
                    .map(|codec| codec.token())
                    .collect::<Vec<_>>()
                    .join(","),
                cached = found.cached,
                took_ms,
                "NVENC encoder codecs on this adapter"
            );
            Some(arcen_media::CodecSet::from_slice(&found.codecs))
        }
        Err(error) => {
            tracing::info!(
                target: SESSION,
                adapter = %output.adapter_name,
                %error,
                took_ms,
                "NVENC codec probe did not answer; the encoder's own fallback decides"
            );
            None
        }
    }
}

enum ActiveDisplayLease {
    Single(DisplayLease),
    Multi(MultiDisplayLease),
}

#[cfg(windows)]
type ActiveAdvancedColorGuard = crate::advanced_color::AdvancedColorSessionGuard;

#[cfg(not(windows))]
struct ActiveAdvancedColorGuard;

impl ActiveDisplayLease {
    /// Leaves the displays as they are with every recovery journal still
    /// armed, as a terminated agent does, for the service to replay behind
    /// the lock screen: the session is no longer on its own desktop, where
    /// Windows refuses its display changes (#529). Nothing is restored, and
    /// no Drop retries a restore Windows refuses; the agent exits next.
    fn leave_to_service(self, advanced_color: Option<ActiveAdvancedColorGuard>) {
        std::mem::forget(advanced_color);
        std::mem::forget(self);
    }

    fn report(&self) -> &DisplayReport {
        match self {
            Self::Single(display) => display.report(),
            Self::Multi(display) => display.report(),
        }
    }

    fn single_mut(&mut self) -> Option<&mut DisplayLease> {
        match self {
            Self::Single(display) => Some(display),
            Self::Multi(_) => None,
        }
    }

    fn is_multi(&self) -> bool {
        matches!(self, Self::Multi(_))
    }

    fn device_names(&self) -> Vec<String> {
        match self {
            Self::Single(display) => vec![display.report().device_name.clone()],
            Self::Multi(display) => display.applied_plan().map_or_else(
                || vec![display.report().device_name.clone()],
                |plan| {
                    plan.monitors
                        .iter()
                        .map(|monitor| monitor.device_name.clone())
                        .collect()
                },
            ),
        }
    }

    fn advanced_color_prepared_for(&self, desired_hdr: bool, device_names: &[String]) -> bool {
        match self {
            Self::Single(display) => display.advanced_color_prepared_for(desired_hdr, device_names),
            Self::Multi(_) => false,
        }
    }

    /// Per display in [`Self::device_names`] order: whether Windows may still
    /// publish HDR support for it (shared `DisplayIdentity::may_gain_hdr`),
    /// decided from what this session did to the display and the EDID it
    /// carries now (`DisplayIdentity::of_session_display`), never from
    /// configuration: Arcen created it (`IddCx`), NVIDIA headless
    /// provisioning wrote its EDID (`headless`), or a single display's NVAPI
    /// exact timing wrote one for the request. A multi-display exact timing
    /// writes an SDR EDID, which claims no HDR, so that display's "no HDR
    /// support" is final, as is a display whose own EDID it still is.
    fn arcen_display_identity(
        &self,
        iddcx: bool,
        headless: arcen_outputs::windows_advanced_colour::EdidWrite,
        desired_hdr: bool,
    ) -> Vec<bool> {
        use arcen_outputs::windows_advanced_colour::{DisplayIdentity, EdidWrite};
        let measured = crate::display_truth::read()
            .map_err(|error| {
                tracing::debug!(
                    target: DISPLAY,
                    %error,
                    "session display EDIDs could not be read; the identity follows what the session wrote"
                );
            })
            .ok();
        let edid_now = |device_name: &str| {
            measured.as_ref().and_then(|truth| {
                truth
                    .outputs
                    .iter()
                    .find(|output| output.active && output.label.eq_ignore_ascii_case(device_name))
                    .and_then(|output| output.edid.clone())
            })
        };
        let identity = |device_name: &str, wrote: EdidWrite| {
            let edid = edid_now(device_name);
            let identity = DisplayIdentity::of_session_display(iddcx, wrote, edid.as_deref());
            tracing::debug!(
                target: DISPLAY,
                device = device_name,
                wrote = ?wrote,
                edid = edid.as_deref().map(arcen_outputs::display_truth::edid_fingerprint),
                edid_hdr10 = edid.as_deref().map(arcen_outputs::edid::declares_hdr10),
                ?identity,
                "session display identity"
            );
            identity
        };
        let identities = match self {
            Self::Single(display) => {
                let report = display.report();
                let wrote = if headless != EdidWrite::None {
                    headless
                } else if report.retarget_capable {
                    if desired_hdr {
                        EdidWrite::Hdr
                    } else {
                        EdidWrite::Sdr
                    }
                } else {
                    EdidWrite::None
                };
                vec![identity(&report.device_name, wrote)]
            }
            Self::Multi(display) => display.applied_plan().map_or_else(
                || vec![identity(&display.report().device_name, headless)],
                |plan| {
                    plan.monitors
                        .iter()
                        .map(|monitor| {
                            let wrote = if headless != EdidWrite::None {
                                headless
                            } else if monitor.custom_timing {
                                EdidWrite::Sdr
                            } else {
                                EdidWrite::None
                            };
                            identity(&monitor.device_name, wrote)
                        })
                        .collect()
                },
            ),
        };
        identities
            .into_iter()
            .map(DisplayIdentity::may_gain_hdr)
            .collect()
    }

    fn restore(&mut self) -> Result<(), String> {
        match self {
            Self::Single(display) => display.restore(),
            Self::Multi(display) => display.restore(),
        }
    }

    fn restore_with_advanced_color(
        &mut self,
        advanced_color: &mut Option<ActiveAdvancedColorGuard>,
    ) -> Result<(), String> {
        #[cfg(windows)]
        let advanced_color_restore = advanced_color
            .as_mut()
            .map_or(Ok(()), |guard| guard.restore());
        #[cfg(not(windows))]
        let advanced_color_restore: Result<(), String> = Ok(());
        if advanced_color_restore.is_err() {
            return advanced_color_restore;
        }
        *advanced_color = None;
        let display_restore = self.restore();
        match (display_restore, advanced_color_restore) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(display_error), Err(hdr_error)) => Err(format!(
                "{display_error}; Advanced Color restore failed: {hdr_error}"
            )),
        }
    }

    fn commit_multi(&mut self) -> Result<(), String> {
        match self {
            Self::Single(_) => Ok(()),
            Self::Multi(display) => display.commit(),
        }
    }
}

/// `request` with each monitor's refresh raised to the rate it is served at
/// (`served_display_refresh_hz`: Desktop Duplication and WGC deliver once
/// per composition, so a 120 Hz Deck monitor's display runs at 120 Hz where
/// an EDID timing at its size carries it), never below the mode the Deck
/// asked for. Logged for each monitor it raises.
fn served_multi_monitor_request(
    cfg: &HostConfig,
    request: &arcen_protocol::messages::AuthMultiMonitorRequestMsg,
) -> Result<arcen_protocol::messages::AuthMultiMonitorRequestMsg, String> {
    let Some(ceiling) = created_display_refresh_ceiling(cfg) else {
        return Ok(request.clone());
    };
    request
        .with_monitor_refresh(|monitor| {
            let requested_hz = monitor.refresh_hz.max(1);
            let fps = cfg
                .monitor_frame_rate(monitor.client_display_id.as_str(), cfg.fps)
                .fps
                .min(ceiling);
            // The EDID describes the panel natively: a quarter-turned
            // monitor's timing is its as-seen size transposed.
            let size = match monitor.rotation {
                arcen_protocol::messages::RotationMsg::Degrees90
                | arcen_protocol::messages::RotationMsg::Degrees270 => DisplaySize {
                    width: monitor.height_px,
                    height: monitor.width_px,
                },
                _ => DisplaySize {
                    width: monitor.width_px,
                    height: monitor.height_px,
                },
            };
            let refresh_hz = crate::display::served_display_refresh_hz(fps, requested_hz, size);
            if refresh_hz != requested_hz {
                tracing::info!(
                    target: DISPLAY,
                    client_display_id = %monitor.client_display_id.as_str(),
                    size = %size,
                    requested_refresh_hz = requested_hz,
                    refresh_hz,
                    fps,
                    "virtual display raised to the served rate"
                );
            }
            refresh_hz
        })
        .map_err(|error| format!("multi-monitor served refresh: {error}"))
}

/// The fastest refresh this host's multi-monitor provider creates a display
/// at: an IddCx connector's limit, an NVIDIA headless EDID's own timing (the
/// EDID check decides), or `None` when the Pier creates no display (physical
/// outputs keep the modes they list). A single display never goes through
/// IddCx; it is fitted by its own path (`DisplayRequest::refresh_for`).
fn created_display_refresh_ceiling(cfg: &HostConfig) -> Option<u32> {
    if cfg.iddcx.enabled {
        Some(crate::iddcx::MAX_REFRESH_HZ)
    } else if cfg.multi_monitor.nvidia_headless_effective() {
        Some(u32::MAX)
    } else {
        None
    }
}

fn resolved_display_hdr_intent(cfg: &HostConfig) -> bool {
    let resolved_hdr10 = cfg.transfer == arcen_media::TransferCharacteristics::Pq;
    arcen_media::video::session_wants_display_hdr(cfg.active_pipeline.as_ref(), resolved_hdr10)
}

fn apply_resolved_display_hdr_to_request(cfg: &HostConfig, request: &mut DisplayRequest) -> bool {
    let desired_hdr = resolved_display_hdr_intent(cfg);
    request.desired_hdr = desired_hdr;
    request.hdr10 = desired_hdr;
    desired_hdr
}

/// The refresh an HDR10 display of this size is created at.
///
/// A 10-bit mode whose deep-colour TMDS rate exceeds the HDR10 EDID's link is
/// still offered as SDR, and Windows then never publishes HDR on it: the agent
/// waited for an HDR state that could not arrive until the broker gave up and
/// terminated it (a Retina 3600x2260@60 Deck). The shared rule steps down to a
/// whole multiple of the HDR stream rate, so the stream itself is unchanged;
/// a size no such refresh can carry is refused before any display changes.
fn hdr_stream_fps(configured_fps: u32) -> u32 {
    configured_fps.clamp(
        1,
        arcen_media::video::pipeline_contract(arcen_media::video::PipelineId::Hdr).max_fps,
    )
}

fn hdr10_display_refresh_hz(
    configured_fps: u32,
    width: u32,
    height: u32,
    requested_hz: u32,
) -> Result<u32, String> {
    let stream_fps = hdr_stream_fps(configured_fps);
    crate::edid::hdr10_refresh_hz(width, height, requested_hz.max(1), stream_fps)
        .map_err(|error| arcen_session::setup_budget::HdrSetupRefusal::LinkExceeded.message(&error))
}

fn physical_topology_settled(
    inventory: &arcen_outputs::windows_topology::PhysicalOutputInventory,
    expected_outputs: usize,
) -> Result<(), String> {
    let actual_outputs = inventory.len();
    let primary_count = inventory
        .outputs()
        .iter()
        .filter(|output| output.primary)
        .count();
    if actual_outputs == expected_outputs && primary_count == 1 {
        return Ok(());
    }
    let roster = inventory
        .outputs()
        .iter()
        .map(|output| {
            format!(
                "{}:{}@{}x{}+{}+{} primary={}",
                output.adapter_name,
                output.device_name,
                output.current_width,
                output.current_height,
                output.current_x,
                output.current_y,
                output.primary
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "expected {expected_outputs} settled output(s) with one primary, found \
         {actual_outputs} output(s) and {primary_count} primary output(s): {roster}"
    ))
}

async fn wait_for_previous_physical_topology_settle(
    allowed_adapters: Vec<String>,
    expected_outputs: usize,
) -> Result<arcen_outputs::windows_topology::PhysicalOutputInventory, String> {
    let deadline = Instant::now() + PREVIOUS_TOPOLOGY_SETTLE_TIMEOUT;
    let mut attempts = 0_u32;
    loop {
        attempts = attempts.saturating_add(1);
        let adapters = allowed_adapters.clone();
        let probed = tokio::task::spawn_blocking(move || {
            crate::gpu_probe::physical_output_inventory(&adapters)
        })
        .await
        .map_err(|error| format!("join topology settle probe: {error}"))?;
        let settle_error = match probed {
            Ok(inventory) => match physical_topology_settled(&inventory, expected_outputs) {
                Ok(()) => {
                    tracing::info!(
                        target: DISPLAY,
                        expected_outputs,
                        attempts,
                        "previous Windows display restoration settled before topology planning"
                    );
                    return Ok(inventory);
                }
                Err(error) => error,
            },
            Err(error) => error,
        };
        if Instant::now() >= deadline {
            return Err(format!(
                "previous Windows display restoration did not settle within {} seconds before \
                 topology planning: {settle_error}",
                PREVIOUS_TOPOLOGY_SETTLE_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(PREVIOUS_TOPOLOGY_SETTLE_INTERVAL).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_authenticated_agent<S>(
    mut ws: WebSocketStream<S>,
    mut cfg: HostConfig,
    mut display_encoder: arcen_media::video::EncoderRequest,
    peer: String,
    response: AuthResponse,
    windows_session: WindowsSessionIdentity,
    agent_log_path: String,
    mut active_transport: &'static str,
    session_log_id: CorrelationId,
    display_manager: Arc<DisplayManager>,
    log_controller: crate::logging::LogController,
    initial_reopen_generation: u64,
    initial_applied_reopen_generation: u64,
    initial_qos_targets: arcen_telemetry::QosTargets,
    emitter: LifecycleEmitter,
    display_adapter_is_nvidia: bool,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // The broker resolved this request during authentication, but capture runs
    // in this agent -- a different process, which built its config from
    // pier.json and never saw that resolution. Depth, chroma and matrix cross
    // the gap through the later quality-settings path; transfer and primaries
    // had nothing carrying them, so a PQ session reached capenc as BT.709 and
    // every HDR decision downstream -- the EDID, the FP16 pool, the VUI --
    // read the wrong value.
    //
    // Resolving here rather than plumbing the broker's copy across keeps one
    // function answering "what did this client ask for", on both sides of the
    // process boundary.
    cfg.deck_display_refresh_hz = response.display_refresh_hz();
    cfg.set_deck_monitor_refresh(&response);
    if let Some(request) = response.initial_video.as_ref() {
        // An Auto host that resolved to OpenH264 before any NVENC child ran
        // did so for a hardware reason a fidelity refusal names.
        let auto_software_cause = (cfg.encoder == arcen_media::video::EncoderRequest::Auto
            && display_encoder == arcen_media::video::EncoderRequest::SoftwareH264)
            .then(auto_software_cause);
        if let Err(error) = cfg.apply_initial_video_request_for_encoder_after(
            request,
            display_encoder,
            auto_software_cause,
        ) {
            let error = format!("agent video request rejected: {error}");
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
        tracing::debug!(
            target: SESSION,
            transfer = cfg.transfer.token(),
            primaries = cfg.color_primaries.token(),
            bit_depth = cfg.bit_depth.token(),
            "agent resolved the auth-time colour request"
        );
    }
    // Exact still image (ADR 0016): the Deck asks at authentication, only
    // while its setting is on; the shared plan decides per capture.
    cfg.deck_refine = response.lossless_refine_v1.clone();
    cfg.deck_canvas = response.canvas_v1.clone();
    // The Deck user's desk privacy choice (ADR 0025 §5, amended 2026-11-24);
    // the administrator's `privacy.desk` decides whether it is asked.
    let deck_desk_privacy =
        arcen_session::console_session::desk_privacy::DeckDeskPrivacy::from_request(
            response.desk_privacy_request.as_deref(),
        );
    crate::session_end::note_monitors_requested(response.requested_monitor_count());
    let authoritative_timezone = response.timezone.clone();
    let authoritative_cursor = response.cursor_preference;
    let authoritative_cursor_images = response.cursor_image_v1;
    let multi_monitor_quality = response
        .multi_monitor_v1
        .as_ref()
        .map(|request| {
            request
                .requested_topology()
                .monitors()
                .iter()
                .map(|monitor| {
                    (
                        monitor.client_display_id.as_str().to_string(),
                        monitor.quality_intent,
                    )
                })
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let multi_monitor_gate =
        crate::multi_monitor_gate::MultiMonitorGate::from_config(&cfg.multi_monitor, cfg.encoder);
    let multi_monitor_offer = crate::multi_monitor_gate::build_offer(&multi_monitor_gate);
    // Every SDR monitor's display is created at the rate it is served at,
    // as a single display is; HDR10 keeps the exact refresh the Deck asked
    // for (its 10-bit link is admitted at that refresh).
    let served_multi_monitor = match response.multi_monitor_v1.as_ref() {
        Some(request) if !resolved_display_hdr_intent(&cfg) => {
            Some(or_report!(ws, served_multi_monitor_request(&cfg, request)))
        }
        other => other.cloned(),
    };
    let mut nvidia_headless_planning = None;
    // #553: what the desktop shows before this session changes a display.
    // A desktop black after the change is judged only when it was lit here,
    // never when it is black by choice. Replaying an earlier session's
    // journal is this session's first display change, so a pending journal
    // waits for the read; otherwise it runs beside the display truth read.
    let mut composed_baseline = crate::composed_desktop::PendingBaseline::start();
    if crate::recovery::default_path().exists() {
        composed_baseline.settle().await;
    }
    // Contract part 1 (ADR 0025 §14): a journal an earlier session left is
    // applied before anything is read or changed here. One that cannot be
    // applied is set aside untouched and the Deck is told
    // (`display_restore_pending`); this session then starts from the
    // displays as they are, reads them, and proves its own restore against
    // that reading when the Deck leaves.
    or_report!(
        ws,
        tokio::task::spawn_blocking(crate::display::recover_pending_display_journal)
            .await
            .map_err(|error| format!("display journal recovery task failed: {error}"))
            .and_then(|recovered| recovered)
    );
    let display_truth_before = tokio::task::spawn_blocking(crate::display_truth::read_before)
        .await
        .ok()
        .flatten();
    let composed_baseline = composed_baseline.settle().await;
    // What NVIDIA headless provisioning actually wrote on the session's
    // displays, never what the configuration allows (shared
    // `DisplayIdentity::of_session_display`).
    let mut headless_edid_write = arcen_outputs::windows_advanced_colour::EdidWrite::None;
    let mut multi_monitor_committed = if let Some(requested_multi_monitor) =
        served_multi_monitor.as_ref()
    {
        let full_color_required = requested_multi_monitor
            .requested_topology()
            .monitors()
            .iter()
            .filter(|monitor| {
                monitor.quality_intent
                    == arcen_protocol::messages::MonitorQualityIntentMsg::FullColorRequired
            })
            .count();
        if full_color_required > 0 && cfg.chroma != ChromaSubsampling::Yuv444 {
            let error = format!(
                "multi-monitor quality admission failed: {full_color_required} display(s) require \
                 full-color 4:4:4, but this host profile is configured for {}",
                cfg.chroma_name()
            );
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
        if cfg.iddcx.enabled {
            if let Err(error) = crate::iddcx::validate_inherited_control(true) {
                let error = format!("open inherited IddCx provider control: {error}");
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
        }
        if cfg.multi_monitor.nvidia_headless_effective() {
            let adapter = or_report!(
                ws,
                cfg.multi_monitor
                    .allowed_adapters
                    .first()
                    .cloned()
                    .ok_or_else(|| {
                        "NVIDIA headless provisioning has no streaming adapter".to_string()
                    })
            );
            let requested_monitors = requested_multi_monitor.requested_topology().monitors();
            let hdr10 = resolved_display_hdr_intent(&cfg);
            let contracts = requested_monitors
                .iter()
                .map(|requested| {
                    let refresh_hz = requested.refresh_hz.max(1);
                    if hdr10 {
                        // A multi-monitor topology is admitted at the exact
                        // refresh the Deck asked for, so refuse rather than
                        // change it.
                        let fitted = hdr10_display_refresh_hz(
                            cfg.fps,
                            requested.width_px,
                            requested.height_px,
                            refresh_hz,
                        )?;
                        if fitted != refresh_hz {
                            return Err(arcen_session::setup_budget::HdrSetupRefusal::LinkExceeded
                                .message(&format!(
                                    "HDR10 cannot be shown at {}x{}@{refresh_hz} on this \
                                     host's virtual display link (it fits at {fitted} Hz); \
                                     request a single display or a lower refresh",
                                    requested.width_px, requested.height_px
                                )));
                        }
                    }
                    Ok(crate::nvapi_headless::HeadlessDisplayContract {
                        width: requested.width_px,
                        height: requested.height_px,
                        refresh_hz,
                        width_mm: requested.width_mm,
                        height_mm: requested.height_mm,
                        scale: arcen_media::scale120_from_scale(requested.scale)
                            .map_err(|error| format!("invalid headless display scale: {error}"))?,
                        product_id: if requested.model == 0 {
                            0x0001
                        } else {
                            requested.model as u16
                        },
                        serial: requested.serial,
                        hdr10,
                        color: requested
                            .color
                            .as_ref()
                            .map(arcen_media::display_color::DisplayColor::from_msg),
                        primary: requested.is_primary,
                        preferred_output_index: None,
                    })
                })
                .collect::<Result<Vec<_>, String>>();
            let contracts = or_report!(ws, contracts);
            let manager = Arc::clone(&display_manager);
            let owner = session_log_id.clone();
            let lease = tokio::task::spawn_blocking(move || {
                manager.prepare_nvidia_headless_multi(&adapter, contracts, owner)
            })
            .await
            .map_err(|error| format!("join NVIDIA headless provisioning: {error}"))
            .and_then(|result| {
                result.map_err(|error| format!("provision NVIDIA headless outputs: {error}"))
            });
            let lease = or_report!(ws, lease);
            nvidia_headless_planning = Some(lease);
            headless_edid_write = if hdr10 {
                arcen_outputs::windows_advanced_colour::EdidWrite::Hdr
            } else {
                arcen_outputs::windows_advanced_colour::EdidWrite::Sdr
            };
        }
        if cfg.iddcx.enabled || cfg.multi_monitor.nvidia_headless_effective() {
            // These providers create the outputs they plan on: a plan that
            // fails there is a fault, not a host with fewer outputs.
            let inventory = match if cfg.iddcx.enabled {
                crate::iddcx::planning_inventory(&cfg.iddcx)
            } else {
                wait_for_previous_physical_topology_settle(
                    cfg.multi_monitor.allowed_adapters.clone(),
                    requested_multi_monitor
                        .requested_topology()
                        .monitors()
                        .len(),
                )
                .await
            } {
                Ok(inventory) => inventory,
                Err(error) => {
                    let error = format!("probe multi-monitor outputs: {error}");
                    send_agent_failure(&mut ws, &error).await;
                    return Err(error);
                }
            };
            match crate::multi_monitor_gate::admit_requested_topology(
                &multi_monitor_gate,
                Some(&inventory),
                multi_monitor_offer.as_ref(),
                served_multi_monitor.as_ref(),
            ) {
                crate::multi_monitor_gate::MultiMonitorOutcome::Planned { plan, carrier } => {
                    if cfg.iddcx.enabled {
                        let adapter = or_report!(
                            ws,
                            plan.monitors
                                .first()
                                .map(|monitor| monitor.adapter_name.clone())
                                .ok_or_else(|| "IddCx plan contains no monitors".to_string())
                        );
                        cfg.multi_monitor.allowed_adapters = vec![adapter];
                    }
                    log_admitted_topology(&plan, carrier, cfg.iddcx.enabled);
                    Some((plan, carrier))
                }
                crate::multi_monitor_gate::MultiMonitorOutcome::Degraded(reason) => {
                    let error = format!("multi-monitor topology admission failed: {reason}");
                    send_agent_failure(&mut ws, &error).await;
                    return Err(error);
                }
                crate::multi_monitor_gate::MultiMonitorOutcome::NotRequested => None,
            }
        } else {
            let inventory =
                read_signed_in_outputs(cfg.multi_monitor.allowed_adapters.clone()).await;
            if let Err(error) = &inventory {
                tracing::warn!(
                    target: DISPLAY,
                    %error,
                    "the signed-in session could not read its outputs for Match My Layout"
                );
            }
            match serve_admitted_topology(crate::multi_monitor_gate::serve_on_attached_outputs(
                &multi_monitor_gate,
                inventory.as_ref().ok(),
                multi_monitor_offer.as_ref(),
                served_multi_monitor.as_ref(),
            )) {
                Ok(served) => served,
                Err(error) => {
                    send_agent_failure(&mut ws, &error).await;
                    return Err(error);
                }
            }
        }
    } else {
        None
    };
    let mut plan = match session_display_plan(&response) {
        Ok(plan) => plan,
        Err(error) => {
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
    };
    if multi_monitor_committed.is_none() {
        if let Some(degradation) = plan.degradation.as_ref() {
            tracing::warn!(
                target: DISPLAY,
                requested_mode = %degradation.requested_mode,
                requested_monitors = degradation.requested_monitors,
                served_mode = degradation.served_mode,
                reason = degradation.reason,
                explanation = degradation.explanation,
                "display preference degraded for this Windows host session"
            );
        }
    }
    let [monitor_plan] = plan.monitors.as_slice() else {
        let error =
            "multi-monitor session plans are not yet supported on Windows hosts".to_string();
        send_agent_failure(&mut ws, &error).await;
        return Err(error);
    };
    let mut request = monitor_plan.request;
    let desired_display_hdr = apply_resolved_display_hdr_to_request(&cfg, &mut request);
    let requested = request.size;
    if let Some((multi_plan, _)) = multi_monitor_committed.as_ref() {
        let primary = or_report!(
            ws,
            multi_plan
                .monitors
                .iter()
                .find(|monitor| monitor.primary)
                .ok_or_else(|| "multi-monitor plan has no primary output".to_string())
        );
        request.size = DisplaySize {
            width: primary.width,
            height: primary.height,
        };
        request.refresh_hz = primary.refresh_hz;
        cfg.output_selector = crate::display::OutputSelector::Adapter {
            name: primary.adapter_name.clone(),
            output_index: primary.adapter_output_index,
        };
        cfg.output_index = primary.global_index;
    }
    if display_encoder == arcen_media::video::EncoderRequest::MediaFoundationHardware {
        let fitted = match backend_fitted_display_size(
            request.size,
            EncoderBackend::MediaFoundationHardware,
            crate::capenc::media_codec(cfg.codec),
        ) {
            Ok(fitted) => fitted,
            Err(error) => {
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
        };
        if fitted != request.size {
            tracing::info!(
                target: DISPLAY,
                client_requested = %request.size,
                media_foundation_display = %fitted,
                "negotiated a desktop within the Media Foundation hardware (Alpha) contract"
            );
            request.size = fitted;
        }
    }
    if display_encoder == arcen_media::video::EncoderRequest::SoftwareH264 {
        let fitted = match openh264_fitted_display_size(request.size) {
            Ok(fitted) => fitted,
            Err(error) => {
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
        };
        if fitted != request.size {
            tracing::info!(
                target: DISPLAY,
                client_requested = %request.size,
                openh264_display = %fitted,
                "negotiated a desktop within the OpenH264 software contract"
            );
            request.size = fitted;
        }
    }
    if desired_display_hdr && multi_monitor_committed.is_none() {
        // Kept on the request so a live retarget to another size fits its
        // refresh from the Deck's own, not from this size's.
        request.deck_refresh_hz = request.refresh_hz;
        request.hdr_stream_fps = hdr_stream_fps(cfg.fps);
        let selector = cfg.output_selector.clone();
        let synthesizes_edid = tokio::task::spawn_blocking(move || {
            crate::display::edid_synthesis_permitted(&selector, display_adapter_is_nvidia)
        })
        .await
        .unwrap_or(true);
        if !synthesizes_edid {
            tracing::info!(
                target: DISPLAY,
                size = %request.size,
                refresh_hz = request.refresh_hz,
                "HDR is served on the attached display's own mode: no EDID is synthesized for \
                 it, so its limits do not apply; HDR is proved on that output"
            );
        }
        let refresh_hz = or_report!(ws, hdr_display_refresh(&request, synthesizes_edid));
        if refresh_hz != request.refresh_hz {
            tracing::info!(
                target: DISPLAY,
                size = %request.size,
                requested_refresh_hz = request.refresh_hz,
                hdr10_refresh_hz = refresh_hz,
                max_tmds_character_rate_mhz = crate::edid::HDR10_MAX_TMDS_CHARACTER_RATE_MHZ,
                "HDR10 display refresh lowered to fit the 10-bit link; the stream rate is unchanged"
            );
            request.refresh_hz = refresh_hz;
        }
    } else if multi_monitor_committed.is_none() {
        // Desktop Duplication and WGC deliver once per composition, so the
        // virtual display runs at least at the served rate (a 120 Hz Deck
        // panel's 120 fps) where an EDID timing at this size can carry it;
        // the Deck's requested mode (at most 60 Hz) otherwise. Decided from
        // the served rate, never the Deck display's own refresh.
        // Kept on the request so a live resize (a window going Retina) fits
        // its refresh again at the new size rather than keep one no EDID
        // timing there carries.
        request.deck_refresh_hz = request.refresh_hz;
        request.sdr_stream_fps = cfg.fps;
        let refresh_hz = or_report!(ws, request.refresh_for(request.size));
        if refresh_hz != request.refresh_hz {
            tracing::info!(
                target: DISPLAY,
                size = %request.size,
                requested_refresh_hz = request.refresh_hz,
                refresh_hz,
                fps = cfg.fps,
                "virtual display raised to the served rate"
            );
            request.refresh_hz = refresh_hz;
        }
    }
    // Desk privacy (ADR 0025 §5, amended 2026-11-24): the Deck's choice
    // unless the administrator requires it or turned it off. On the
    // console's own desk the session is served on a display no monitor at
    // the desk shows, and every other monitor is detached from the desktop
    // while the Deck is attached (Windows cannot darken one). What cannot be
    // done is a warning the Deck is told, unless privacy is required.
    // Pinned deskside, when configured, does its own isolation.
    let desk_plan = cfg.desk_privacy.plan(
        crate::deskside::desk_exposure(&windows_session),
        deck_desk_privacy,
    );
    crate::deskside::begin_desk_privacy((!cfg.deskside.enabled).then_some(desk_plan));
    let desk_dark_required = !cfg.deskside.enabled && desk_plan.protects();
    // Whether the broker locks the session before this agent gives the desk
    // back when the Deck leaves (ADR 0025 §4, shared `hand_back_order`).
    let desk_locks_first = !cfg.deskside.enabled
        && arcen_session::console_session::hand_back_order(
            arcen_session::console_session::DETACH_STEPS_OUTPUTS_FIRST,
            Some(desk_plan),
            DepartureScreen::Desktop,
        )[0] == DetachStep::LockSession;
    let desk_watch_on_refusal = if desk_plan.fails_closed() {
        arcen_session::console_session::desk_privacy::DeskWatchOnRefusal::End
    } else {
        arcen_session::console_session::desk_privacy::DeskWatchOnRefusal::Keep
    };
    if !cfg.deskside.enabled {
        tracing::info!(
            target: SESSION,
            sid = %session_log_id,
            plan = ?desk_plan,
            deck = deck_desk_privacy.token(),
            "desk privacy plan for this session"
        );
    }
    if desk_dark_required && multi_monitor_committed.is_none() {
        let configured = cfg.output_selector.clone();
        if let Some(virtual_output) = tokio::task::spawn_blocking(move || {
            crate::deskside::virtual_output_instead_of(&configured)
        })
        .await
        .ok()
        .flatten()
        {
            tracing::info!(
                target: SESSION,
                sid = %session_log_id,
                configured = ?cfg.output_selector,
                serving = ?virtual_output,
                "desk privacy: the configured display is a monitor at the desk; the session is served on a virtual display"
            );
            cfg.output_selector = virtual_output;
        }
    }
    // Per-encoder mirroring policy: direct NVENC recreates the client display
    // exactly (isolated primary or refuse); the software/paravirtualized path
    // keeps the negotiated ladder because it cannot promise exactness.
    // The exact NVAPI display path belongs to the NVIDIA adapter, not to the
    // encoder: a hardware encoder MFT on an NVIDIA output (no NVENC runtime,
    // or the lab switch) recreates the client display exactly too.
    let exact_nvidia_display = exact_nvidia_display(display_encoder, display_adapter_is_nvidia);
    let mut policy = if multi_monitor_committed.is_some() {
        crate::display::DisplayPolicy::Negotiated
    } else {
        match display_encoder {
            arcen_media::video::EncoderRequest::NativeNvenc => {
                crate::display::DisplayPolicy::ExactIsolated
            }
            arcen_media::video::EncoderRequest::MediaFoundationHardware if exact_nvidia_display => {
                crate::display::DisplayPolicy::ExactIsolated
            }
            // Software, AV1 and Media Foundation hardware on any other GPU
            // cannot promise exactness, so they negotiate.
            arcen_media::video::EncoderRequest::SoftwareH264
            | arcen_media::video::EncoderRequest::MediaFoundationHardware
            | arcen_media::video::EncoderRequest::SoftwareAv1 => {
                crate::display::DisplayPolicy::Negotiated
            }
            arcen_media::video::EncoderRequest::Auto => {
                // run_agent resolves Auto before this point; if a future entry
                // path skips that, fail open to negotiation rather than refusing
                // sessions on hosts that could stream.
                tracing::warn!(
                    target: SESSION,
                    "encoder selection reached the session unresolved; using negotiated display policy"
                );
                crate::display::DisplayPolicy::Negotiated
            }
        }
    };
    if multi_monitor_committed.is_none() && exact_nvidia_display {
        let adapter = match &cfg.output_selector {
            crate::display::OutputSelector::Adapter { name, .. } => name.clone(),
            crate::display::OutputSelector::GlobalIndex(_) => {
                let error = "NVIDIA headless reconciliation requires a resolved adapter selector"
                    .to_string();
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
        };
        let scale = or_report!(
            ws,
            arcen_media::scale120_from_scale(request.scale)
                .map_err(|error| format!("invalid headless display scale: {error}"))
        );
        let contract = crate::nvapi_headless::HeadlessDisplayContract {
            width: request.size.width,
            height: request.size.height,
            refresh_hz: request.refresh_hz.max(1),
            width_mm: request.width_mm,
            height_mm: request.height_mm,
            scale,
            product_id: request.product_id,
            serial: request.serial,
            hdr10: desired_display_hdr,
            color: request.color,
            primary: true,
            preferred_output_index: match &cfg.output_selector {
                crate::display::OutputSelector::Adapter { output_index, .. } => Some(*output_index),
                crate::display::OutputSelector::GlobalIndex(_) => None,
            },
        };
        let manager = Arc::clone(&display_manager);
        let owner = session_log_id.clone();
        let adapter_for_task = adapter.clone();
        let reconciled = tokio::task::spawn_blocking(move || {
            manager.prepare_nvidia_headless_multi(&adapter_for_task, vec![contract], owner)
        })
        .await;
        let reconciled = or_report!(
            ws,
            reconciled.map_err(|error| format!("join NVIDIA headless reconciliation: {error}"))
        );
        match single_display_reconciliation(reconciled) {
            SingleDisplayReconciliation::Reconciled(lease) => {
                nvidia_headless_planning = Some(lease);
                headless_edid_write = if desired_display_hdr {
                    arcen_outputs::windows_advanced_colour::EdidWrite::Hdr
                } else {
                    arcen_outputs::windows_advanced_colour::EdidWrite::Sdr
                };
                or_report!(
                    ws,
                    wait_for_previous_physical_topology_settle(
                        cfg.multi_monitor.allowed_adapters.clone(),
                        1
                    )
                    .await
                    .map_err(|error| format!("settle single-monitor headless topology: {error}"))
                );
                // Reconciliation leaves exactly one requested head on the
                // adapter. Freeze capture to its post-reconciliation ordinal
                // rather than the stale ordinal from the pre-session inventory.
                cfg.output_selector = crate::display::OutputSelector::Adapter {
                    name: adapter,
                    output_index: 0,
                };
            }
            SingleDisplayReconciliation::UseExistingDisplay(reason) => {
                tracing::warn!(
                    target: SESSION,
                    adapter = %adapter,
                    %reason,
                    "NVIDIA cannot rebuild this display (a virtual display adapter's output, \
                     for example); serving the existing display at the nearest mode instead"
                );
                policy = crate::display::DisplayPolicy::Negotiated;
            }
            SingleDisplayReconciliation::WithoutProvisioning(provisioning) => {
                use arcen_outputs::edid_provisioning::ProvisioningDecision;
                match without_provisioning_decision(&provisioning, cfg.deskside.enabled) {
                    ProvisioningDecision::ServeAttachedModes(limit) => {
                        tracing::warn!(
                            target: SESSION,
                            adapter = %adapter,
                            reason = limit.reason,
                            explanation = %limit.explanation,
                            "serving the existing display at the nearest mode instead"
                        );
                        policy = crate::display::DisplayPolicy::Negotiated;
                        plan.exact_display_limit = Some(limit);
                    }
                    ProvisioningDecision::Provision => {
                        policy = crate::display::DisplayPolicy::Negotiated;
                    }
                    ProvisioningDecision::Refuse(error) => {
                        send_agent_failure(&mut ws, &error).await;
                        return Err(error);
                    }
                }
            }
            SingleDisplayReconciliation::Refuse(error) => {
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
        }
    }
    let mut deskside_protection = None;
    let mut deskside_hooks = None;
    let mut deskside_recovery = None;
    let mut deskside_capture_binding = None;
    if cfg.deskside.enabled {
        if policy != crate::display::DisplayPolicy::ExactIsolated {
            let error = "deskside_refused: capture backend cannot provide exact isolated display protection"
                .to_string();
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
        let capture_output = or_report!(
            ws,
            crate::display::resolve_output_selector(&cfg.output_selector)
        );
        let evidence = match crate::deskside::collect_evidence(
            &cfg.deskside,
            &windows_session,
            &capture_output,
        ) {
            Ok(evidence) => evidence,
            Err(error) => {
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
        };
        let decision = cfg.deskside.policy().decide(Ok(evidence.physical()));
        let owner = or_report!(
            ws,
            LeaseOwnerId::new(session_log_id.as_str().to_string())
                .map_err(|error| format!("deskside lease owner: {error}"))
        );
        let mut protection = DesksideProtection::new();
        let input_original = or_report!(
            ws,
            StateFingerprint::new(b"windows-deskside-input-released-v1")
                .map_err(|error| error.to_string())
        );
        let display_target = or_report!(
            ws,
            StateFingerprint::new(b"windows-exact-isolated-display-v1")
                .map_err(|error| error.to_string())
        );
        if protection.begin_arm(
            decision,
            owner,
            DesksideLeaseSpec {
                original: input_original,
                protected: evidence.physical().input_fingerprint(),
            },
            DesksideLeaseSpec {
                original: evidence.physical().display_fingerprint(),
                protected: display_target,
            },
        ) != Ok(DesksideEffect::Arm(DesksideControl::LocalInput))
            || protection.apply(DesksideEvent::ArmSucceeded(DesksideControl::LocalInput))
                != DesksideEffect::Apply(DesksideControl::LocalInput)
        {
            let error = "deskside shared input arm sequencing failed".to_string();
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
        let hooks = match tokio::task::spawn_blocking(crate::deskside::InputHookGuard::install)
            .await
        {
            Ok(Ok(hooks)) => hooks,
            Ok(Err(error)) => {
                let _ = protection.apply(DesksideEvent::ApplyFailed(DesksideControl::LocalInput));
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
            Err(error) => {
                let error = format!("deskside hook startup task failed: {error}");
                let _ = protection.apply(DesksideEvent::ApplyFailed(DesksideControl::LocalInput));
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
        };
        if protection.apply(DesksideEvent::ApplySucceeded(DesksideControl::LocalInput))
            != DesksideEffect::Verify(DesksideControl::LocalInput)
            || hooks.verify().is_err()
            || protection.apply(DesksideEvent::VerifySucceeded(DesksideControl::LocalInput))
                != DesksideEffect::Arm(DesksideControl::LocalDisplays)
        {
            let error = "deskside input hook verification failed".to_string();
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
        if protection.apply(DesksideEvent::ArmSucceeded(DesksideControl::LocalDisplays))
            != DesksideEffect::Apply(DesksideControl::LocalDisplays)
        {
            let error = "deskside shared display arm sequencing failed".to_string();
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
        deskside_recovery = Some(evidence.recovery());
        deskside_capture_binding = Some(evidence.capture_binding());
        deskside_hooks = Some(hooks);
        deskside_protection = Some(protection);
    }
    // Desk privacy by default (ADR 0025 §5): on the console's own desk the
    // desk's keyboard and mouse are blocked (the low-level hooks pass only
    // Arcen's marked input) before anything is shown, and once the display
    // lease is held no monitor at the desk may show the desktop (Windows
    // cannot darken one). Pinned deskside, when configured, already did both.
    if desk_dark_required {
        use arcen_session::console_session::desk_privacy::DeskPrivacyRefusal;
        let hooks = match tokio::task::spawn_blocking(
            crate::deskside::InputHookGuard::install_keyboard_proved,
        )
        .await
        {
            Ok(Ok(hooks)) => Some(hooks),
            Ok(Err(error)) => {
                tracing::warn!(target: SESSION, sid = %session_log_id, %error, "desk privacy: the desk's input could not be blocked");
                None
            }
            Err(error) => {
                tracing::warn!(target: SESSION, sid = %session_log_id, %error, "desk privacy: the input hook task failed");
                None
            }
        };
        if let Some(hooks) = hooks {
            // Proved live once the display lease holds (below), by the
            // keyboard canary (`deskside::HookProof`).
            tracing::info!(
                target: SESSION,
                sid = %session_log_id,
                "desk privacy: the desk's keyboard and mouse are blocked while the Deck is attached"
            );
            deskside_hooks = Some(hooks);
        } else if let Err(refusal) =
            crate::deskside::desk_privacy_shortfall(DeskPrivacyRefusal::InputBlockUnavailable)
        {
            tracing::error!(target: SESSION, sid = %session_log_id, "desk privacy is required and the desk's input could not be blocked; refused");
            let error = refusal.deck_reason();
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        } else {
            tracing::warn!(target: SESSION, sid = %session_log_id, "desk privacy: the session continues with the desk's keyboard and mouse live, and the Deck is told (privacy.desk = \"required\" refuses instead)");
        }
    }
    // A console display Windows powered off for idle makes DWM compose a few
    // frames a second until something wakes it; capenc's keep-awake only holds
    // it on afterwards. Wake it before the display lease, after any deskside
    // hooks are armed so they see marked remote input.
    let wake_events = crate::input::wake_console_display();
    tracing::info!(
        target: SESSION,
        sid = %session_log_id,
        accepted = wake_events,
        "console display wake requested before capture"
    );
    let output_selector = cfg.output_selector.clone();
    let display_session_log_id = session_log_id.clone();
    let display_recovery = deskside_recovery.clone();
    let multi_plan_for_display = multi_monitor_committed
        .as_ref()
        .map(|(plan, _carrier)| plan.clone());
    let iddcx_config = cfg.iddcx.enabled.then(|| cfg.iddcx.clone());
    let headless_planning_for_display = nvidia_headless_planning.take();
    // Only a plan made on the displays the session found is made again: a
    // provider that creates its outputs (NVIDIA headless, Arcen's IddCx)
    // plans on outputs of its own.
    let replan_for_display =
        (headless_planning_for_display.is_none() && !cfg.iddcx.enabled).then(|| {
            AttachedOutputsReplan {
                gate: multi_monitor_gate,
                offer: multi_monitor_offer.clone(),
                request: served_multi_monitor.clone(),
                allowed_adapters: cfg.multi_monitor.allowed_adapters.clone(),
            }
        });
    // A re-plan claims its setup extension from inside the blocking display
    // transaction; the broker hears of it while the transaction runs (#609).
    let (setup_claims, mut setup_claims_rx) = tokio::sync::mpsc::unbounded_channel();
    let acquiring = tokio::task::spawn_blocking(move || match multi_plan_for_display {
        Some(plan) => match headless_planning_for_display {
            Some(lease) => lease
                .acquire(&plan, display_session_log_id)
                .map(ActiveDisplayLease::Multi),
            None => acquire_multi_replanning(
                &display_manager,
                plan,
                iddcx_config,
                replan_for_display,
                &display_session_log_id,
                &setup_claims,
            )
            .map(ActiveDisplayLease::Multi),
        },
        None => match headless_planning_for_display {
            Some(lease) => lease
                .acquire_single(
                    output_selector,
                    request,
                    policy,
                    display_session_log_id,
                    display_recovery,
                )
                .map(ActiveDisplayLease::Single),
            None => display_manager
                .acquire_with_deskside(
                    output_selector,
                    request,
                    policy,
                    display_session_log_id,
                    display_recovery,
                )
                .map(ActiveDisplayLease::Single),
        },
    });
    let mut display = match forward_setup_claims(&mut ws, acquiring, &mut setup_claims_rx).await {
        Ok(Ok(display)) => display,
        Ok(Err(error)) => {
            let error = format!("apply authenticated client display: {error}");
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
        Err(error) => {
            let error = format!("display transaction task failed: {error}");
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
    };
    if multi_monitor_committed.is_none() {
        cfg.output_index = display.report().capture_output_index;
    }
    {
        // Contract part 2: what the Pier serves against what was asked, with
        // the typed reason whenever they differ.
        let report = display.report();
        if let Some(reason) = report.degradation() {
            tracing::warn!(
                target: DISPLAY,
                reason_code = reason.code(),
                requested = %report.requested,
                served = %report.applied,
                served_refresh_hz = report.applied_refresh_hz,
                backend = report.backend,
                "the display is not served at the requested size"
            );
        }
    }
    // The displays Windows set at another size than the plan: served at that
    // size, and each says so on its applied media plan (#605).
    let served_as_windows_set = match &display {
        ActiveDisplayLease::Multi(display) => display
            .served_changes()
            .iter()
            .map(|change| change.session_monitor_id)
            .collect::<Vec<_>>(),
        ActiveDisplayLease::Single(_) => Vec::new(),
    };
    if let (Some(applied_plan), Some((committed_plan, _))) = (
        match &display {
            ActiveDisplayLease::Multi(display) => display.applied_plan().cloned(),
            ActiveDisplayLease::Single(_) => None,
        },
        multi_monitor_committed.as_mut(),
    ) {
        *committed_plan = applied_plan;
        if cfg.iddcx.enabled {
            cfg.multi_monitor.allowed_adapters = committed_plan
                .monitors
                .iter()
                .map(|monitor| monitor.adapter_name.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            if let Some(primary) = committed_plan
                .monitors
                .iter()
                .find(|monitor| monitor.primary)
            {
                cfg.output_selector = crate::display::OutputSelector::Adapter {
                    name: primary.adapter_name.clone(),
                    output_index: primary.adapter_output_index,
                };
                cfg.output_index = primary.global_index;
            }
        }
    }
    let mut advanced_color_guard: Option<ActiveAdvancedColorGuard> = None;
    #[cfg(windows)]
    {
        let device_names = display.device_names();
        let desired_hdr = resolved_display_hdr_intent(&cfg);
        if display.advanced_color_prepared_for(desired_hdr, &device_names) {
            tracing::debug!(
                target: DISPLAY,
                desired = if desired_hdr { "hdr" } else { "sdr" },
                devices = ?device_names,
                "Windows Advanced Color was applied inside the exact display transaction"
            );
        } else {
            let identity =
                display.arcen_display_identity(cfg.iddcx.enabled, headless_edid_write, desired_hdr);
            let session_log_id_for_advanced_color = session_log_id.clone();
            let names = device_names.clone();
            let marks = identity.clone();
            let advanced_color = tokio::task::spawn_blocking(move || {
                advanced_color_for_session(
                    &names,
                    desired_hdr,
                    &marks,
                    &session_log_id_for_advanced_color,
                )
            })
            .await;
            match advanced_color {
                Ok(Ok(guard)) => {
                    if !guard.is_empty() {
                        advanced_color_guard = Some(guard);
                    }
                }
                Ok(Err(crate::advanced_color::AdvancedColorSetupError::HdrUnsupported(reason)))
                    if desired_hdr =>
                {
                    // Degrade, never fail: the displays can never show HDR,
                    // so the session runs the Grading contract and says so.
                    if let Err(error) = serve_hdr_request_as_grading(&mut cfg, display_encoder) {
                        let _ = display.restore_with_advanced_color(&mut advanced_color_guard);
                        let error = format!("serve HDR request as Grading: {error}");
                        send_agent_failure(&mut ws, &error).await;
                        return Err(error);
                    }
                    tracing::warn!(
                        target: DISPLAY,
                        %reason,
                        reason_token = arcen_media::video::AdmissionReason::HdrDisplayUnsupported.token(),
                        transfer = cfg.transfer.token(),
                        bit_depth = cfg.bit_depth.token(),
                        "HDR requested on displays without HDR support; serving Grading"
                    );
                    let session_log_id_for_advanced_color = session_log_id.clone();
                    let names = device_names.clone();
                    let sdr = tokio::task::spawn_blocking(move || {
                        advanced_color_for_session(
                            &names,
                            false,
                            &identity,
                            &session_log_id_for_advanced_color,
                        )
                    })
                    .await;
                    match sdr {
                        Ok(Ok(guard)) => {
                            if !guard.is_empty() {
                                advanced_color_guard = Some(guard);
                            }
                        }
                        Ok(Err(error)) => tracing::warn!(
                            target: DISPLAY,
                            %error,
                            "continuing Grading session after failing to settle Windows SDR"
                        ),
                        Err(error) => tracing::warn!(
                            target: DISPLAY,
                            %error,
                            "continuing Grading session after the SDR settle task failed"
                        ),
                    }
                }
                Ok(Err(error)) if !desired_hdr => {
                    tracing::warn!(
                        target: DISPLAY,
                        %error,
                        "continuing SDR session after failing to disable Windows HDR"
                    );
                }
                Ok(Err(error)) => {
                    let restore = display.restore_with_advanced_color(&mut advanced_color_guard);
                    let action = if desired_hdr {
                        "enable HDR desktop before capture"
                    } else {
                        "disable HDR desktop before SDR capture"
                    };
                    let error = match restore {
                        Ok(()) => format!("{action}: {error}"),
                        Err(restore_error) => {
                            format!("{action}: {error}; display restore failed: {restore_error}")
                        }
                    };
                    send_agent_failure(&mut ws, &error).await;
                    return Err(error);
                }
                Err(error) => {
                    let error = format!("Advanced Color task failed: {error}");
                    let _ = display.restore_with_advanced_color(&mut advanced_color_guard);
                    send_agent_failure(&mut ws, &error).await;
                    return Err(error);
                }
            }
        }
    }
    // Switching a session display's HDR state can make Windows lay the
    // desktop out again and bring back a display the plan turned off (the
    // desk's own), so the desktop the session's input and capture describe is
    // proved, and put back, before either starts.
    #[cfg(windows)]
    if let Err(error) = hold_multi_display_layout(&mut display, resolved_display_hdr_intent(&cfg)) {
        let restore = display.restore_with_advanced_color(&mut advanced_color_guard);
        let error = match restore {
            Ok(()) => error,
            Err(restore_error) => format!("{error}; display restore failed: {restore_error}"),
        };
        send_agent_failure(&mut ws, &error).await;
        return Err(error);
    }
    if desk_dark_required {
        use arcen_session::console_session::desk_privacy::DeskPrivacyRefusal;
        // Desk privacy never detaches an output the session is served from
        // (shared `desk_outputs_to_hide`): with Match My Layout every Deck
        // display's output is the session's own, and a single display keeps
        // only its own. The proof below finds a monitor behind any of them.
        let served = display.device_names();
        let hide =
            tokio::task::spawn_blocking(move || crate::deskside::desk_outputs_to_hide(&served))
                .await
                .ok()
                .flatten();
        let detached = match hide.as_deref() {
            Some([]) => Ok(false),
            _ => display
                .single_mut()
                .map_or(Ok(false), DisplayLease::detach_desk_monitors),
        };
        match detached {
            Ok(true) => tracing::info!(
                target: SESSION,
                sid = %session_log_id,
                "desk privacy: the desk's monitors are detached from the desktop while the Deck is attached"
            ),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(target: SESSION, sid = %session_log_id, %error, "desk privacy: the desk's monitors could not be detached");
                if let Err(refusal) =
                    crate::deskside::desk_privacy_shortfall(DeskPrivacyRefusal::DeskDetachFailed)
                {
                    tracing::error!(target: SESSION, sid = %session_log_id, "desk privacy is required and the desk's monitors could not be detached; refused");
                    let _ = display.restore_with_advanced_color(&mut advanced_color_guard);
                    lock_then_release_desk(&mut deskside_hooks, &session_log_id);
                    let error = refusal.deck_reason();
                    send_agent_failure(&mut ws, &error).await;
                    return Err(error);
                }
            }
        }
        // The hooks installed above are proved live; without hooks the
        // shortfall is already recorded.
        if let Some(proof) = deskside_hooks
            .as_ref()
            .map(crate::deskside::InputHookGuard::proof)
        {
            let live = tokio::task::spawn_blocking(move || {
                let mut outcome = proof.probe();
                for _ in 1..3 {
                    if outcome.is_ok() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    outcome = proof.probe();
                }
                outcome
            })
            .await
            .unwrap_or_else(|error| Err(format!("hook proof task failed: {error}")));
            if let Err(error) = live {
                tracing::warn!(target: SESSION, sid = %session_log_id, %error, "desk privacy: the input hooks did not prove live");
                if let Err(refusal) = crate::deskside::desk_privacy_shortfall(
                    DeskPrivacyRefusal::InputBlockUnavailable,
                ) {
                    tracing::error!(target: SESSION, sid = %session_log_id, "desk privacy is required and the desk's input could not be proved blocked; refused");
                    let _ = display.restore_with_advanced_color(&mut advanced_color_guard);
                    lock_then_release_desk(&mut deskside_hooks, &session_log_id);
                    let error = refusal.deck_reason();
                    send_agent_failure(&mut ws, &error).await;
                    return Err(error);
                }
            }
        }
        match tokio::task::spawn_blocking(crate::deskside::prove_desk_dark).await {
            Ok(Ok(proof)) => {
                tracing::info!(
                    target: SESSION,
                    sid = %session_log_id,
                    "desk privacy: no monitor at the desk shows the desktop"
                );
                crate::deskside::hold_dark_desk(Some(proof), desk_watch_on_refusal);
            }
            outcome => {
                let refusal = match outcome {
                    Ok(Err(refusal)) => refusal,
                    _ => DeskPrivacyRefusal::DeskMonitorUnknown,
                };
                if let Err(refusal) = crate::deskside::desk_privacy_shortfall(refusal) {
                    tracing::error!(
                        target: SESSION,
                        sid = %session_log_id,
                        reason = refusal.token(),
                        "desk privacy: a monitor at the desk (or a dummy plug) would show the session and the administrator requires desk privacy; refused"
                    );
                    let _ = display.restore_with_advanced_color(&mut advanced_color_guard);
                    lock_then_release_desk(&mut deskside_hooks, &session_log_id);
                    let error = refusal.deck_reason();
                    send_agent_failure(&mut ws, &error).await;
                    return Err(error);
                }
                tracing::warn!(
                    target: SESSION,
                    sid = %session_log_id,
                    reason = refusal.token(),
                    input_blocked = deskside_hooks.is_some(),
                    "desk privacy: a screen at the desk may show the session (a dummy plug, or a monitor that cannot be darkened); the session continues and the Deck is told (privacy.desk = \"required\" refuses instead)"
                );
            }
        }
    }
    if let Some(protection) = deskside_protection.as_mut() {
        if let Some(binding) = deskside_capture_binding {
            if let Err(error) =
                crate::deskside::verify_protected(&cfg.deskside, &cfg.output_selector, binding)
            {
                let _ = display.restore_with_advanced_color(&mut advanced_color_guard);
                if let Some(hooks) = deskside_hooks.as_mut() {
                    let _ = hooks.shutdown();
                }
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
        }
        if protection.apply(DesksideEvent::ApplySucceeded(
            DesksideControl::LocalDisplays,
        )) != DesksideEffect::Verify(DesksideControl::LocalDisplays)
            || !display.report().exact
            || protection.apply(DesksideEvent::VerifySucceeded(
                DesksideControl::LocalDisplays,
            )) != DesksideEffect::ProtectionEstablished
        {
            let error = "deskside display verification failed".to_string();
            let _ = display.restore_with_advanced_color(&mut advanced_color_guard);
            if let Some(hooks) = deskside_hooks.as_mut() {
                let _ = hooks.shutdown();
            }
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
        if let Err(error) = crate::recovery::mark_deskside_stage(
            &crate::recovery::default_path(),
            crate::recovery::DesksideRecoveryStage::Protected,
        ) {
            let restore = display.restore_with_advanced_color(&mut advanced_color_guard);
            if let Some(hooks) = deskside_hooks.as_mut() {
                let _ = hooks.shutdown();
            }
            let error = match restore {
                Ok(()) => format!("commit deskside recovery stage: {error}"),
                Err(restore) => {
                    format!("commit deskside recovery stage: {error}; display restore: {restore}")
                }
            };
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
    }
    // Once (#553) the shell composed the whole desktop black after a quick
    // quit and reconnect, and capture had nothing to show. Judge the desktop
    // this display change left before capture starts: one sample when it is
    // composed or was already black before the change; a desktop that went
    // from lit to black and stays black past the settle gets the shell
    // notified and an error the field log keeps.
    {
        let session_log_id = session_log_id.to_string();
        let (done, judged) = tokio::sync::oneshot::channel();
        let watch = std::thread::Builder::new()
            .name("composed-desktop".to_string())
            .spawn(move || {
                let _ = done.send(crate::composed_desktop::watch_after_display_change(
                    &session_log_id,
                    composed_baseline,
                ));
            });
        if watch.is_ok() {
            let _ = judged.await;
        }
    }
    // The negotiation may have settled on a fallback mode; never promise a
    // stream outside the OpenH264 contract.
    if display_encoder == arcen_media::video::EncoderRequest::SoftwareH264 && !display.is_multi() {
        if let Err(error) = ensure_openh264_applied_size(display.report().applied) {
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
    }
    let initial_media = if let Some((multi_plan, carrier)) = multi_monitor_committed.as_ref() {
        let media = match prepare_multi_monitor_media(
            &cfg,
            display_encoder,
            multi_plan,
            *carrier,
            authoritative_cursor,
            &session_log_id,
            &multi_monitor_quality,
            &served_as_windows_set,
            &emitter,
        )
        .await
        {
            Ok(media) => media,
            Err(error) => {
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
        };
        if let Err(error) = display.commit_multi() {
            let error = format!("commit verified multi-monitor display: {error}");
            send_agent_failure(&mut ws, &error).await;
            return Err(error);
        }
        media
    } else {
        let (prepared, selected_encoder) = match prepare_attachment_media(
            &cfg,
            display_encoder,
            display
                .single_mut()
                .expect("single-monitor media requires a single display lease"),
            authoritative_cursor,
            &session_log_id,
            deskside_capture_binding,
            true,
        )
        .await
        {
            Ok(prepared) => prepared,
            // Without this the agent exited, the broker saw the IPC close and
            // dropped the Deck's stream with no reason at all.
            Err(error) => {
                send_agent_failure(&mut ws, &error).await;
                return Err(error);
            }
        };
        display_encoder = selected_encoder;
        prepared
    };
    emit_display_armed(
        &emitter,
        session_log_id.clone(),
        &windows_session.user,
        &peer,
        display.report(),
        policy,
    );
    send_json(
        &mut ws,
        &AgentReady {
            msg_type: AgentReady::TYPE.to_string(),
            process_id: std::process::id(),
            windows_session: windows_session.clone(),
        },
        "windows_session_agent_ready",
    )
    .await?;
    AGENT_SETUP.end();
    let mut initial_media = Some(initial_media);
    let mut attachment_session_log_id = session_log_id.clone();
    let session_started_at = std::time::Instant::now();
    crate::session_end::begin(
        emitter.clone(),
        log_controller.clone(),
        session_log_id.clone(),
        &windows_session.user,
        &peer,
        session_started_at,
    );
    // This agent exists only for an authenticated Windows session; its first
    // log id names the session for its whole life, across resumes.
    let lifecycle_key = session_log_id.to_string();
    log_lifecycle(
        &lifecycle_key,
        "authenticated",
        LIFECYCLES.authenticated(&lifecycle_key),
    );
    // Ends this session's lifecycle on every way out, including a fatal
    // attachment cleanup or a failed reattach, so the shared table never
    // keeps a session this agent has abandoned.
    let lifecycle_end = LifecycleEnd(Some(lifecycle_key.as_str()));
    // Every way out of the attachments, an early error included, comes back
    // here before the desk is touched: a desk the broker locks first stays
    // private until the session is locked (`hold_desk_until_locked`).
    // The broker's channel outlives the attachments: an attachment that
    // ends on an error under a lock-first desk tells the broker it still
    // holds the desk (`hold_desk_reporting`).
    let mut ipc = Some(ws);
    let attachments: Result<Result<(), String>, String> = async {
        Ok(loop {
            let prepared_media = if let Some(prepared) = initial_media.take() {
                prepared
            } else {
                if let Some((multi_plan, carrier)) = multi_monitor_committed.as_ref() {
                    prepare_multi_monitor_media(
                        &cfg,
                        display_encoder,
                        multi_plan,
                        *carrier,
                        authoritative_cursor,
                        &attachment_session_log_id,
                        &multi_monitor_quality,
                        &served_as_windows_set,
                        &emitter,
                    )
                    .await?
                } else {
                    let (prepared, selected_encoder) = prepare_attachment_media(
                        &cfg,
                        display_encoder,
                        display
                            .single_mut()
                            .expect("single-monitor media requires a single display lease"),
                        authoritative_cursor,
                        &attachment_session_log_id,
                        deskside_capture_binding,
                        false,
                    )
                    .await?;
                    display_encoder = selected_encoder;
                    prepared
                }
            };
            let media_plan = prepared_media.video.primary_plan();
            let aggregate_backend = prepared_media.video.aggregate_accelerator_class();
            let pen_available = prepared_media.pen.is_some();
            let region_input_available = prepared_media.region_input.is_some();
            let multi_monitor_capability = prepared_media.video.multi_capability().cloned();
            let refine_plan = prepared_media.video.refine_plan(&cfg);
            tracing::info!(
                target: SESSION,
                state = if refine_plan.is_on() { "on" } else { "off" },
                reason = match refine_plan {
                    arcen_media::refine::RefinePlan::Off(reason) => reason.token(),
                    arcen_media::refine::RefinePlan::On { .. } => "",
                },
                deck_asked = cfg.deck_refine.is_some(),
                "{}",
                arcen_telemetry::names::refine::PLAN
            );
            let refine_status = cfg
                .deck_refine
                .is_some()
                .then(|| refine_plan.hello_status());
            // Canvas (ADR 0028): what the capture was started with, told only
            // to a Deck that offered it.
            let canvas_status = cfg.deck_canvas.as_ref().and_then(|_| {
                let canvas_plan = prepared_media.video.canvas_plan();
                tracing::info!(
                    target: SESSION,
                    state = if canvas_plan.is_on() { "on" } else { "off" },
                    reason = if canvas_plan.is_on() { "" } else { canvas_plan.off_reason() },
                    "canvas plan"
                );
                canvas_plan.status
            });
            let preferences = run_attachment_handshake(
                ipc.as_mut().ok_or_else(agent_ipc_gone)?,
                &cfg,
                &peer,
                &plan,
                &windows_session,
                &agent_log_path,
                &authoritative_timezone,
                authoritative_cursor,
                requested,
                display.report(),
                &attachment_session_log_id,
                &media_plan,
                aggregate_backend,
                pen_available,
                region_input_available,
                active_transport,
                multi_monitor_capability.as_ref(),
                refine_status,
                canvas_status,
            )
            .await;
            let preferences = match preferences {
                Ok(preferences) => preferences,
                Err(error) => {
                    drop(prepared_media);
                    return Err(error);
                }
            };
            let held = if let Some(preferences) = preferences {
                tracing::info!(
                    target: INPUT,
                    sid = %attachment_session_log_id,
                    requested = ?preferences.tablet_mode_result.requested,
                    active = ?preferences.tablet_mode_result.active,
                    accepted = preferences.tablet_mode_result.accepted,
                    reason = preferences.tablet_mode_result.reason.as_str(),
                    reconnect_required = preferences.tablet_mode_result.reconnect_required,
                    "tablet mode negotiation resolved"
                );
                let path_signal_connection = None;
                let attachment = stream_session(
                    ipc.take().ok_or_else(agent_ipc_gone)?,
                    path_signal_connection,
                    &cfg,
                    &peer,
                    &windows_session.user,
                    preferences.audio,
                    preferences.microphone,
                    preferences.cursor_mode,
                    // The Deck draws host cursor images only when it declared so at
                    // sign-in and again in this attachment's hello.
                    authoritative_cursor_images && preferences.deck_cursor_images,
                    preferences.deck_text_commit,
                    preferences.clipboard,
                    NativeTabletPlan {
                        tablet: preferences.native_tablet,
                        record: preferences.native_tablet_record,
                        result: preferences.tablet_mode_result.clone(),
                        deck_cursor_positions: preferences.deck_cursor_positions,
                        usb_forward: preferences.usb_forward,
                    },
                    &mut display,
                    prepared_media,
                    &attachment_session_log_id,
                    log_controller.clone(),
                    initial_reopen_generation,
                    initial_applied_reopen_generation,
                    initial_qos_targets,
                    deskside_hooks
                        .as_ref()
                        .map(crate::deskside::InputHookGuard::proof),
                    deskside_capture_binding,
                    &emitter,
                    &lifecycle_key,
                )
                .await
                .map_err(|error| error.to_string())?;
                ipc = Some(attachment.ws);
                crate::session_end::close_attachment(attachment.sent_frames, attachment.dropped_frames);
                match attachment_disposition(attachment.detached, attachment.result) {
                    // The Deck left: a desk the broker locks first (shared
                    // `hand_back_order`, `privacy.desk = "required"`) stays
                    // private here until the broker has locked the session
                    // and closes.
                    AttachmentDisposition::Finish(Ok(())) if desk_locks_first => {
                        tracing::info!(
                            target: SESSION,
                            "the Deck left; the desk stays private until the session is locked"
                        );
                        false
                    }
                    AttachmentDisposition::Finish(result) => break result,
                    AttachmentDisposition::Terminate(error) => {
                        return Err(format!("fatal attachment cleanup: {error}"));
                    }
                    AttachmentDisposition::Reattach => {
                        log_lifecycle(
                            &lifecycle_key,
                            "transport_lost",
                            LIFECYCLES.transport_lost(&lifecycle_key),
                        );
                        true
                    }
                }
            } else {
                // The broker detached the agent before the Deck's hello
                // reached it: the Deck left during the handshake. The
                // attachment ends held, as a detach while streaming does,
                // and the session waits for the Deck's return or the
                // broker's close.
                drop(prepared_media);
                tracing::info!(
                    target: SESSION,
                    sid = %attachment_session_log_id,
                    "the Deck left before its hello reached the session; the attachment is detached and the session held"
                );
                true
            };
            if held {
                if let Some(protection) = deskside_protection.as_mut() {
                    let _ = protection.apply(DesksideEvent::TransportLost { resumable: true });
                }
                send_json(
                    ipc.as_mut().ok_or_else(agent_ipc_gone)?,
                    &AgentAttachmentStatus::detached(),
                    AgentAttachmentStatus::TYPE,
                )
                .await?;
            }
            match await_attachment_command(
                ipc.as_mut().ok_or_else(agent_ipc_gone)?,
                &cfg,
                display_encoder,
                display.report(),
                &log_controller,
                deskside_hooks
                    .as_ref()
                    .map(crate::deskside::InputHookGuard::proof),
                deskside_capture_binding,
            )
            .await?
            {
                Some(next_attachment) => {
                    if let Some(protection) = deskside_protection.as_mut() {
                        let _ = protection.apply(DesksideEvent::Reconnected);
                    }
                    attachment_session_log_id = next_attachment.session_log_id;
                    crate::session_end::set_attachment(attachment_session_log_id.clone());
                    active_transport = next_attachment.transport_capability;
                    log_lifecycle(
                        &lifecycle_key,
                        "resumed",
                        LIFECYCLES.authenticated(&lifecycle_key),
                    );
                }
                None => break Ok(()),
            }
        })
    }
    .await;
    if desk_locks_first {
        // After the broker closed the channel (the Deck left and the
        // session is locked or the Pier stops) there is nobody to tell.
        let broker = match &attachments {
            Ok(Ok(())) => None,
            Ok(Err(_)) | Err(_) => ipc.as_mut(),
        };
        hold_desk_reporting(lock_own_session_task, 1, broker).await;
    }
    drop(ipc);
    let final_result = attachments?;
    lifecycle_end.finish();

    if let Some(protection) = deskside_protection.as_mut() {
        let _ = protection.apply(DesksideEvent::BeginDraining);
        let _ = protection.apply(DesksideEvent::RemoteInjectionStopped);
        let _ = crate::recovery::mark_deskside_stage(
            &crate::recovery::default_path(),
            crate::recovery::DesksideRecoveryStage::Restoring,
        );
    }
    // The last Deck has gone: the watch that proved the desk dark for it
    // ends before the Pier itself gives the desk its displays back, which
    // the watch would otherwise read as the desk lighting up (#542).
    crate::deskside::hold_dark_desk(
        None,
        arcen_session::console_session::desk_privacy::DeskWatchOnRefusal::End,
    );
    let final_display_report = display.report().clone();
    // Windows refuses the session's own display changes on a secure desktop
    // and behind the lock screen (#529): the displays are left, journalled,
    // to the service, which restores them behind the lock screen as
    // LocalSystem (shared `DepartureScreen::session_restores_outputs`).
    // On a secure desktop over the unlocked session the agent locks it
    // first, and only then releases the desk (`leave_desk`, #545).
    let protection = &mut deskside_protection;
    let hooks = &mut deskside_hooks;
    let ((left_to_service, restore, restore_truth), input_restore) = leave_desk(
        crate::secure_desktop::own_screen,
        lock_own_session_task,
        arcen_session::console_session::DESK_EXIT_LOCK_BUDGET,
        move |screen| async move {
            let left_to_service = !screen.session_restores_outputs();
            let restore = if left_to_service {
                tracing::info!(
                    target: SESSION,
                    screen = screen.token(),
                    "the session is not on its own desktop, where Windows refuses its display changes; the Pier service restores the desk's displays behind the lock screen"
                );
                display.leave_to_service(advanced_color_guard.take());
                Ok(())
            } else {
                tokio::task::spawn_blocking(move || {
                    display.restore_with_advanced_color(&mut advanced_color_guard)
                })
                .await
                .map_err(|error| format!("display restore task failed: {error}"))
                .and_then(|result| result)
            };
            if let Some(protection) = protection.as_mut() {
                let display_event = if restore.is_ok() && !left_to_service {
                    DesksideEvent::RestoreSucceeded(DesksideControl::LocalDisplays)
                } else {
                    DesksideEvent::RestoreFailed(DesksideControl::LocalDisplays)
                };
                let _ = protection.apply(display_event);
            }
            // The restore is proved by reading every display back (shared
            // `restore_differences`), not by the active set and primary alone.
            let restore_truth = match (&restore, display_truth_before) {
                (Ok(()), Some(before)) if !left_to_service => tokio::task::spawn_blocking(
                    move || crate::display_truth::verify_restored(&before),
                )
                .await
                .map_err(|error| format!("display truth task failed: {error}"))
                .and_then(|verified| verified),
                _ => Ok(()),
            };
            (left_to_service, restore, restore_truth)
        },
        move || {
            crate::deskside::begin_desk_privacy(None);
            if let Some(hooks) = hooks.as_mut() {
                hooks.shutdown()
            } else {
                Ok(())
            }
        },
    )
    .await;
    if let Some(protection) = deskside_protection.as_mut() {
        let input_event = if input_restore.is_ok() {
            DesksideEvent::RestoreSucceeded(DesksideControl::LocalInput)
        } else {
            DesksideEvent::RestoreFailed(DesksideControl::LocalInput)
        };
        let effect = protection.apply(input_event);
        if effect == DesksideEffect::PreserveRecoveryJournal {
            let _ = crate::recovery::mark_deskside_stage(
                &crate::recovery::default_path(),
                crate::recovery::DesksideRecoveryStage::RestoreFailed,
            );
        }
    }
    let duration_ms = i64::try_from(session_started_at.elapsed().as_millis()).unwrap_or(i64::MAX);
    // `None` once Windows' own end of the session was recorded.
    if let Some(totals) = crate::session_end::end() {
        emit_session_end_or_interrupted(
            &emitter,
            attachment_session_log_id.clone(),
            &windows_session.user,
            &peer,
            &final_result,
            duration_ms,
            totals.frames_sent,
            totals.frames_dropped,
        );
    }
    if !left_to_service {
        emit_display_restore_outcome(
            &emitter,
            attachment_session_log_id,
            &windows_session.user,
            &peer,
            &final_display_report,
            &restore,
            &restore_truth,
        );
    }
    let restore = match (restore, input_restore) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(display_error), Err(input_error)) => Err(format!(
            "{display_error}; deskside input release also failed: {input_error}"
        )),
    };
    match (final_result, restore) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(session_error), Err(restore_error)) => Err(format!(
            "{session_error}; display restore also failed: {restore_error}"
        )),
    }
}

#[allow(clippy::too_many_arguments)]
struct AttachmentPreferences {
    audio: AttachmentAudio,
    microphone: Option<
        crate::microphone_input::MicrophoneIngress<crate::microphone_input::NativeMicrophoneDevice>,
    >,
    cursor_mode: CursorMode,
    /// The Deck's `ClientHello` echo of `cursor_image_v1`.
    deck_cursor_images: bool,
    /// The Deck types committed text, so it is told this session's layout
    /// (`host_keymap`).
    deck_text_commit: bool,
    tablet_mode_result: TabletModeResultMsg,
    /// The bridged tablet this attachment reads, when Native tablet is
    /// active.
    native_tablet: Option<arcen_input::bridged_pen::AuthorizedTablet>,
    /// The hello's tablet, for a Deck that reads `usb_device_result`.
    native_tablet_record: Option<arcen_protocol::messages::UsbHardDeviceMsg>,
    /// The Deck draws its cursor at host positions (`cursor_position_v1`).
    deck_cursor_positions: bool,
    clipboard: Option<ClipboardNegotiation>,
    /// USB HID device forwarding for this attachment (ADR 0030).
    usb_forward: crate::usb_forward::ForwardPlan,
}

#[derive(Clone)]
struct AttachmentAudio {
    policy: ConfiguredAudioPolicy,
    peer: Option<arcen_protocol::messages::AudioOutputCapabilitiesMsg>,
    enabled: bool,
    bitrate_kbps: u32,
}

impl AttachmentAudio {
    fn resolve(&self) -> ResolvedAudioStream {
        self.policy.resolve(self.peer.as_ref(), self.enabled)
    }

    fn update(&mut self, enabled: bool, bitrate_kbps: u32) -> ResolvedAudioStream {
        self.enabled = enabled;
        self.bitrate_kbps = bitrate_kbps;
        self.resolve()
    }
}

async fn run_attachment_handshake<S>(
    ws: &mut WebSocketStream<S>,
    cfg: &HostConfig,
    peer: &str,
    plan: &SessionDisplayPlan,
    windows_session: &WindowsSessionIdentity,
    agent_log_path: &str,
    authoritative_timezone: &Option<String>,
    authoritative_cursor: CursorMode,
    requested: DisplaySize,
    display_report: &DisplayReport,
    session_log_id: &CorrelationId,
    media_plan: &ResolvedMediaPlan,
    aggregate_backend: Option<arcen_media::video::AcceleratorClass>,
    pen_available: bool,
    region_input_available: bool,
    active_transport: &'static str,
    multi_monitor_capability: Option<&ServerMultiMonitorMsg>,
    refine_status: Option<arcen_protocol::refine::LosslessRefineStatusMsg>,
    canvas_status: Option<arcen_protocol::canvas::CanvasStatusMsg>,
) -> Result<Option<AttachmentPreferences>, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    log_state(peer, ServerState::CapabilityExchange);
    let microphone_backend_available =
        crate::microphone_input::backend_available_if_enabled(cfg.microphone_input_enabled)
            .await
            .map_err(|error| {
                if error.is_fatal_cleanup() {
                    format!("fatal microphone probe cleanup failure: {error:?}")
                } else {
                    format!("microphone backend probe failed: {error:?}")
                }
            })?;
    tracing::info!(
        target: AUDIO,
        event = "mic_windows_endpoint_probe",
        sid = %session_log_id,
        operator_enabled = cfg.microphone_input_enabled,
        endpoint_available = microphone_backend_available,
        reason = if cfg.microphone_input_enabled {
            if microphone_backend_available { "available" } else { "not_installed" }
        } else {
            "policy_off"
        },
        "Windows microphone endpoint probe completed"
    );
    let mut hello = build_server_hello_with_aggregate(
        cfg,
        display_report,
        plan,
        windows_session,
        agent_log_path,
        media_plan,
        aggregate_backend,
        microphone_backend_available,
        pen_available,
        region_input_available,
    );
    hello.negotiated_transport = Some(active_transport.to_string());
    // Exact still image: the shared plan's truth, for a Deck that asked.
    hello.lossless_refine = refine_status;
    hello.canvas = canvas_status;
    if let Some(capability) = multi_monitor_capability {
        hello = hello
            .with_multi_monitor_v1(capability)
            .map_err(|error| format!("attach multi-monitor ServerHello capability: {error}"))?;
    }
    // USB HID device forwarding (ADR 0030): offered when the policy is on
    // and usbip-win2 is installed, signed and qualified; the reason it is
    // not is written at Level 2 and given to each device the Deck offers.
    let usb_forward_unavailable = crate::usb_forward::unavailable_reason(&cfg.hid_forward).await;
    hello = hello
        .with_usb_hid_forward(usb_forward_unavailable.is_none())
        .with_usb_hard_devices(cfg.hid_forward.max_devices());
    send_json(ws, &hello, "server_hello").await?;
    let client_hello: ClientHelloMsg =
        match recv_attachment_handshake(ws, CLIENT_HELLO, HANDSHAKE_MESSAGE_TIMEOUT).await? {
            HandshakeRead::Message(hello) => hello,
            HandshakeRead::Detached => return Ok(None),
        };
    if let Some(identity) = client_hello.build_identity().ok().flatten() {
        crate::session_end::note_deck(Some(&identity.product), Some(&identity.version));
    }
    if !multi_monitor_region_input_negotiated(
        multi_monitor_capability.is_some(),
        region_input_available,
        &client_hello,
    ) {
        return Err(format!(
            "multi-monitor input requires client input protocol v{REGION_INPUT_PROTOCOL_VERSION} \
             with region_input=available"
        ));
    }
    let _negotiated_transport = {
        match negotiate_client_transport(&client_hello.transport_capabilities, active_transport) {
            Some(transport) => {
                tracing::info!(
                    target: SESSION,
                    negotiated_transport = %transport,
                    "transport negotiated"
                );
                transport
            }
            None => {
                tracing::warn!(
                    target: SESSION,
                    client_capabilities = ?client_hello.transport_capabilities,
                    "transport negotiation failed: no common transport capability"
                );
                return Err("no common transport capability".to_string());
            }
        }
    };
    if &client_hello.timezone != authoritative_timezone {
        tracing::warn!(
            target: SESSION,
            sid = %session_log_id,
            authenticated_timezone = ?authoritative_timezone,
            client_hello_timezone = ?client_hello.timezone,
            "ClientHello timezone differs from authenticated decision; retaining AuthResponse value"
        );
    }
    validate_client_cursor(&client_hello, authoritative_cursor)?;
    let client_tablet_capabilities = client_hello.effective_tablet_mode_capabilities();
    let host_tablet_capabilities = TabletModeCapabilitiesMsg {
        local_termination: if pen_available {
            InputCapabilityAvailability::Available
        } else {
            InputCapabilityAvailability::Unavailable
        },
        // Native tablet needs the same Windows Ink pen device: the Pier
        // reads the bridged pen itself and injects it there (no driver).
        usb_tablet_bridge: if pen_available {
            InputCapabilityAvailability::Available
        } else {
            InputCapabilityAvailability::Unavailable
        },
        disabled_mouse_compat: InputCapabilityAvailability::Available,
    };
    let mut tablet_mode_result = resolve_windows_tablet_mode_result(
        client_hello.tablet_mode_requested,
        client_tablet_capabilities,
        host_tablet_capabilities,
    );
    let native_tablet = negotiate_native_tablet(
        &client_hello,
        &native_tablet_availability(pen_available),
        &mut tablet_mode_result,
    );
    let client_hello_size = validate_client_hello(&client_hello, requested)?;
    let clipboard = ClipboardNegotiation::from_client(cfg.clipboard_policy, &client_hello);
    if client_hello.session_log_id.as_deref() != Some(session_log_id.as_str()) {
        tracing::warn!(
            target: SESSION,
            %peer,
            sid = %session_log_id,
            "client_hello session_log_id echo does not match attachment id"
        );
    }
    check_setup_request_echo(
        cfg,
        Some(
            &arcen_protocol::messages::ClientVideoCapabilitiesMsg::from_client_hello(&client_hello),
        ),
        None,
    )?;
    let quality: QualitySettings =
        match recv_attachment_handshake(ws, "quality_settings", HANDSHAKE_MESSAGE_TIMEOUT).await? {
            HandshakeRead::Message(quality) => quality,
            HandshakeRead::Detached => return Ok(None),
        };
    check_setup_request_echo(cfg, None, Some(&quality))?;
    // Resolve the client's requested colour contract against host policy and
    // its own `client_hello` decode capability. New Decks already supplied
    // this request at auth time, before display/encoder creation; this copy is
    // a consistency echo. Legacy Decks retain the informational late path.
    let requested_bit_depth = BitDepth::from_token(&quality.bit_depth);
    if requested_bit_depth.is_none() {
        tracing::warn!(
            target: SESSION,
            sid = %session_log_id,
            token = quality.bit_depth.as_str(),
            "quality_settings bit_depth token not recognised — treating as no client preference"
        );
    }
    let requested_color_range = ColorRange::from_token(&quality.color_range);
    if requested_color_range.is_none() {
        tracing::warn!(
            target: SESSION,
            sid = %session_log_id,
            token = quality.color_range.as_str(),
            "quality_settings color_range token not recognised — treating as no client preference"
        );
    }
    let requested_color_matrix = ColorMatrix::from_token(&quality.color_matrix);
    if requested_color_matrix.is_none() {
        tracing::warn!(
            target: SESSION,
            sid = %session_log_id,
            token = quality.color_matrix.as_str(),
            "quality_settings color_matrix token not recognised — treating as no client preference"
        );
    }
    // Intent gets the same treatment as the colour axes above, for the same
    // reason: an unrecognised token means something this host does not
    // understand, and guessing at it would spend the session's latency budget
    // on an intent nobody asked for. Unlike them it has no operator-configured
    // ceiling to resolve against, so "no preference" is what capture started
    // with — and, until the encoder-recreation work lands, so is a stated
    // preference: this is reported below, never silently claimed.
    let served_contract = cfg
        .active_pipeline
        .as_ref()
        .and_then(arcen_media::video::PipelineId::from_served_wire)
        .map(arcen_media::video::pipeline_contract);
    let requested_encode_intent = served_contract
        .is_none()
        .then(|| EncodeIntent::from_token(&quality.encode_intent))
        .flatten();
    if served_contract.is_none() && requested_encode_intent.is_none() {
        tracing::warn!(
            target: SESSION,
            sid = %session_log_id,
            token = quality.encode_intent.as_str(),
            "quality_settings encode_intent token not recognised — treating as no client preference"
        );
    }
    let resolved_encode_intent = served_contract.map_or_else(
        || requested_encode_intent.unwrap_or_default(),
        |contract| contract.intent,
    );
    let requested_motion_priority = served_contract
        .is_none()
        .then(|| arcen_media::video::MotionPriority::from_token(&quality.motion_priority))
        .flatten();
    if served_contract.is_none() && requested_motion_priority.is_none() {
        tracing::warn!(
            target: SESSION,
            sid = %session_log_id,
            token = quality.motion_priority.as_str(),
            "quality_settings motion_priority token not recognised — treating as no client preference"
        );
    }
    let resolved_motion_priority = served_contract.map_or_else(
        || requested_motion_priority.unwrap_or_default(),
        |contract| contract.priority,
    );
    // Policy precedence, then the absolute client-capability cross-check:
    // never grant more than `client_hello` claimed this client can decode,
    // regardless of what policy would otherwise serve.
    let (resolved_bit_depth, resolved_color_range, resolved_color_matrix) =
        resolve_client_color_request_with_matrix_caps(
            cfg.color_policy,
            ColorCeiling {
                bit_depth: cfg.bit_depth,
                color_range: cfg.color_range,
                color_matrix: cfg.color_matrix,
            },
            ClientColorRequest {
                bit_depth: requested_bit_depth,
                color_range: requested_color_range,
                color_matrix: requested_color_matrix,
                supports_main10: client_hello.supports_main10,
                supports_main12: client_hello.supports_main12,
                supports_full_range: client_hello.supports_full_range,
                supports_identity_matrix: client_hello.supports_identity_matrix,
            },
            ColorMatrixCapabilities {
                bt601: client_hello.supports_bt601_matrix,
                bt2020_ncl: client_hello.supports_bt2020_ncl_matrix,
            },
        );
    // Validate coherence and backend capability: an incoherent request (e.g.
    // an identity matrix below 4:4:4) or one this concrete backend cannot
    // serve (e.g. 12-bit on NVENC) is not something the resolved contract
    // below should ever claim, even informationally.
    let resolved_color_video = arcen_media::VideoConfiguration {
        codec: media_plan.video.codec,
        chroma: media_plan.video.chroma,
        bit_depth: resolved_bit_depth,
        range: resolved_color_range,
        matrix: resolved_color_matrix,
        // From the client's request, not the host's current plan. Taking
        // these from `media_plan` is what kept a PQ/BT.2020 ask being served
        // as BT.709 on this host even after the matrix axis was honoured.
        // An unrecognised token falls back to the plan rather than a guess.
        primaries: arcen_media::ColorPrimaries::from_token(&quality.color_primaries)
            .unwrap_or(media_plan.video.primaries),
        transfer: arcen_media::TransferCharacteristics::from_token(&quality.transfer)
            .unwrap_or(media_plan.video.transfer),
    };
    let (resolved_bit_depth, resolved_color_range, resolved_color_matrix) =
        if color_contract_is_servable(resolved_color_video, media_plan) {
            (
                resolved_bit_depth,
                resolved_color_range,
                resolved_color_matrix,
            )
        } else {
            tracing::warn!(
                target: SESSION,
                sid = %session_log_id,
                want_bit_depth = resolved_bit_depth.token(),
                want_color_range = resolved_color_range.token(),
                want_color_matrix = resolved_color_matrix.token(),
                "resolved colour request is incoherent or unsupported by this backend — falling back to the active plan"
            );
            (
                media_plan.video.bit_depth,
                media_plan.video.range,
                media_plan.video.matrix,
            )
        };
    if cfg.auth_video_request.is_none() && multi_monitor_capability.is_some() {
        let adaptive = quality.video_selection
            == arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;
        let codec_mismatch =
            !adaptive && !quality.codec.is_empty() && quality.codec != media_plan.codec_token();
        let chroma_mismatch =
            !quality.chroma.is_empty() && quality.chroma != media_plan.chroma_token();
        let color_mismatch = resolved_bit_depth != media_plan.video.bit_depth
            || resolved_color_range != media_plan.video.range
            || resolved_color_matrix != media_plan.video.matrix;
        let intent_mismatch =
            requested_encode_intent.is_some_and(|intent| intent != cfg.requested_encode_intent());
        let priority_mismatch = requested_motion_priority
            .is_some_and(|priority| priority != cfg.requested_motion_priority());
        if codec_mismatch
            || chroma_mismatch
            || color_mismatch
            || intent_mismatch
            || priority_mismatch
        {
            tracing::warn!(
                target: SESSION,
                sid = %session_log_id,
                "legacy multi-monitor quality change requires a whole-roster reconnect"
            );
            return Err(
                "legacy multi-monitor quality change is unsupported; reconnect with a current Arcen Deck"
                    .to_string(),
            );
        }
    }
    let mut audio = AttachmentAudio {
        policy: AudioPolicy::configured(cfg.audio_enabled, cfg.audio_compressed),
        peer: client_hello.audio_output.clone(),
        enabled: quality.enable_audio,
        bitrate_kbps: quality.audio_bitrate_kbps,
    };
    let mut audio_stream = audio.resolve();
    if audio_stream.codec == Some(AudioCodec::Opus)
        && OpusEncoder::new(audio_stream.bitrate).is_err()
    {
        tracing::warn!(
            target: AUDIO,
            event = "audio_output_codec_unavailable",
            sid = %session_log_id,
            requested_codec = "opus",
            configured_compressed = cfg.audio_compressed,
            reason = "encoder_unavailable",
            "configured audio output codec is unavailable"
        );
        audio.policy = audio.policy.without_opus();
        audio_stream = audio.resolve();
    }
    tracing::info!(
        target: AUDIO,
        event = "audio_output_negotiated",
        sid = %session_log_id,
        enabled = audio_stream.is_enabled(),
        codec = ?audio_stream.codec,
        sample_rate_hz = 48_000u32,
        channels = 2u8,
        frame_duration_ms = 20u16,
        bitrate_kbps = audio_stream.bitrate.kbps(),
        configured_compressed = cfg.audio_compressed,
        requested_bitrate_kbps = quality.audio_bitrate_kbps,
        reason = ?audio_stream.reason,
        "audio output negotiation completed"
    );
    if let Some(result) = audio_stream.result() {
        send_json(ws, &result, arcen_protocol::messages::AUDIO_STREAM_RESULT).await?;
    }
    let microphone_policy = MicrophonePolicy {
        operator_enabled: cfg.microphone_input_enabled,
        backend_available: microphone_backend_available,
        codecs: arcen_media::audio::MicrophoneCodecAvailability {
            opus: true,
            pcm: true,
        },
    };
    let microphone_generation = next_microphone_generation()?;
    let mut microphone_stream = microphone_policy.resolve(
        client_hello.microphone_output.as_ref(),
        client_hello.microphone_output.is_some(),
        microphone_generation,
        64,
    );
    let binding = crate::microphone_input::MicrophoneSessionBinding::new(
        windows_session.session_id,
        windows_session.user_sid.clone(),
        microphone_generation,
    )
    .map_err(|_| "microphone session binding is invalid".to_string())?;
    let mut microphone = if microphone_stream.is_enabled() {
        let opened =
            match crate::microphone_input::NativeMicrophoneDevice::open(binding.clone()).await {
                Ok(device) => match crate::microphone_input::MicrophoneIngress::try_new(
                    binding,
                    microphone_stream,
                    device,
                ) {
                    Ok(ingress) => Ok(ingress.with_session_log_id(session_log_id.clone())),
                    Err((_error, mut device)) => match device.shutdown_wait().await {
                        Ok(()) => {
                            Err(crate::microphone_input::MicrophoneDeviceError::DeviceUnavailable)
                        }
                        Err(error) => Err(error),
                    },
                },
                Err(error) => Err(error),
            };
        match opened {
            Ok(ingress) => {
                tracing::info!(
                    target: AUDIO,
                    event = "mic_windows_feeder_started",
                    sid = %session_log_id,
                    generation = microphone_generation,
                    codec = ?microphone_stream.codec,
                    sample_rate_hz = 48_000u32,
                    channels = 1u8,
                    frame_duration_ms = 20u16,
                    endpoint_available = true,
                    "Windows microphone feeder started"
                );
                Some(ingress)
            }
            Err(error) if error.is_fatal_cleanup() => {
                return Err(format!(
                    "fatal microphone startup cleanup failure: {error:?}"
                ));
            }
            Err(error) => {
                tracing::warn!(
                    target: AUDIO,
                    event = microphone_device_failure_event(error),
                    sid = %session_log_id,
                    generation = microphone_generation,
                    reason = ?error,
                    "Windows microphone device did not start"
                );
                microphone_stream = arcen_media::audio::ResolvedMicrophoneStream::disabled(
                    microphone_generation,
                    arcen_protocol::messages::MicrophoneStreamReason::BackendUnavailable,
                );
                None
            }
        }
    } else {
        None
    };
    tracing::info!(
        target: AUDIO,
        event = "mic_negotiation",
        sid = %session_log_id,
        platform = "windows",
        enabled = microphone_stream.is_enabled(),
        operator_enabled = cfg.microphone_input_enabled,
        client_capability = client_hello.microphone_output.is_some(),
        backend_available = microphone_backend_available,
        codec = ?microphone_stream.codec,
        sample_rate_hz = 48_000u32,
        channels = 1u8,
        frame_duration_ms = 20u16,
        generation = microphone_generation,
        reason = ?microphone_stream.reason,
        "microphone negotiation completed"
    );
    let post_acquisition = async {
        send_json(
            ws,
            &microphone_stream.result(),
            arcen_protocol::messages::MICROPHONE_STREAM_RESULT,
        )
        .await?;
        send_json(
            ws,
            &tablet_mode_result,
            arcen_protocol::messages::TABLET_MODE_RESULT,
        )
        .await?;
        tracing::info!(
        target: SESSION,
        %peer,
        client = %client_hello.client_name,
        client_version = %client_hello.version,
        auth_requested = %requested,
        client_hello_requested = %client_hello_size,
        display_applied = %display_report.applied,
        display_backend = display_report.backend,
        display_exact = display_report.exact,
        requested_codec = %quality.codec,
        requested_chroma = %quality.chroma,
        requested_bit_depth = %quality.bit_depth,
        requested_color_range = %quality.color_range,
        requested_color_matrix = %quality.color_matrix,
        requested_encode_intent = %quality.encode_intent,
        requested_motion_priority = %quality.motion_priority,
        requested_audio = quality.enable_audio,
        actual_codec = media_plan.codec_token(),
        actual_chroma = media_plan.chroma_token(),
        resolved_bit_depth = resolved_bit_depth.token(),
        resolved_color_range = resolved_color_range.token(),
        resolved_color_matrix = resolved_color_matrix.token(),
        // Same caveat, and no `actual_` counterpart to compare against:
        // intent changes how the encoder spends its budget, not the format it
        // announces, so `media_plan` has nothing to report it as.
        resolved_encode_intent = resolved_encode_intent.token(),
        resolved_motion_priority = resolved_motion_priority.token(),
        actual_bit_depth = media_plan.bit_depth_token(),
        actual_color_range = media_plan.range_token(),
        actual_color_matrix = media_plan.matrix_token(),
        actual_audio = audio_stream.is_enabled(),
        clipboard_v1 = clipboard.is_some(),
        "capability exchange complete"
        );
        send_json(
            ws,
            &AgentStreamingReady {
                msg_type: AgentStreamingReady::TYPE.to_string(),
            },
            AgentStreamingReady::TYPE,
        )
        .await
    }
    .await;
    if let Err(error) = post_acquisition {
        if let Err(cleanup_error) =
            shutdown_microphone(&mut microphone, "attachment_setup_failure").await
        {
            return Err(format!("{error}; {cleanup_error}"));
        }
        return Err(error);
    }
    Ok(Some(AttachmentPreferences {
        audio,
        microphone,
        cursor_mode: authoritative_cursor,
        deck_cursor_images: client_hello.cursor_image_v1,
        deck_text_commit: arcen_protocol::messages::supports_text_commit_v1(
            client_hello.input_capabilities,
        ),
        usb_forward: crate::usb_forward::ForwardPlan {
            policy: cfg.hid_forward.clone(),
            unavailable: usb_forward_unavailable,
            records: client_hello.usb_hard_devices_v1(),
            deck_forwards: client_hello.usb_hid_forward_v1(),
            // The hello's device is a forwarded one rather than a tablet: it
            // takes the forwarding path as device 0, beside Tablet support.
            hello_device: client_hello
                .usb_hard_device
                .clone()
                .filter(crate::usb_forward::is_forwardable),
            others: usize::from(native_tablet.is_some()),
        },
        tablet_mode_result,
        // A Deck that speaks the per-device records routes a device's URBs
        // only after it hears that device's generation (ADR 0030).
        native_tablet_record: native_tablet
            .as_ref()
            .and(client_hello.usb_hard_devices_v1().then_some(()))
            .and_then(|()| client_hello.usb_hard_device.clone()),
        native_tablet,
        deck_cursor_positions: client_hello.cursor_position_v1,
        clipboard,
    }))
}

struct NextAttachment {
    session_log_id: CorrelationId,
    transport_capability: &'static str,
}

async fn await_attachment_command<S>(
    ws: &mut WebSocketStream<S>,
    cfg: &HostConfig,
    display_encoder: arcen_media::video::EncoderRequest,
    display_report: &DisplayReport,
    log_controller: &crate::logging::LogController,
    deskside_hook_proof: Option<crate::deskside::HookProof>,
    deskside_capture_binding: Option<StateFingerprint>,
) -> Result<Option<NextAttachment>, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut supervision = tokio::time::interval(Duration::from_secs(2));
    supervision.tick().await;
    loop {
        tokio::select! {
        message = ws.next() => match message {
            Some(Ok(Message::Text(text))) => {
                if let Some(control) = AgentControl::decode(text.as_ref())? {
                    let profile =
                        arcen_telemetry::OperationalProfile::try_from(control.profile_level)
                        .map_err(|error| error.to_string())?;
                    if control.use_configured_filter {
                        log_controller.reload_configured(profile)?;
                    } else {
                        log_controller.reload_profile(profile)?;
                    }
                    if control.reopen_generation > 0 {
                        log_controller.reopen_log()?;
                    }
                    continue;
                }
                let command = AgentAttachmentCommand::decode(text.as_ref())?
                    .ok_or_else(|| "unexpected broker message while detached".to_string())?;
                match command.action {
                    AgentAttachmentAction::Detach => {
                        send_json(
                            ws,
                            &AgentAttachmentStatus::detached(),
                            AgentAttachmentStatus::TYPE,
                        )
                        .await?;
                    }
                    AgentAttachmentAction::Validate => {
                        let valid = validate_held_output(cfg, display_encoder, display_report).is_ok()
                            && verify_deskside_supervision(
                                cfg,
                                deskside_hook_proof.as_ref(),
                                deskside_capture_binding,
                            )
                            .await
                            .is_ok();
                        send_json(
                            ws,
                            &AgentAttachmentStatus::validated(valid),
                            AgentAttachmentStatus::TYPE,
                        )
                        .await?;
                        if !valid {
                            return Err("held display topology changed".to_string());
                        }
                    }
                    AgentAttachmentAction::Attach => {
                        let session_log_id = command
                            .session_log_id
                            .as_deref()
                            .ok_or_else(|| "attachment command omitted session log id".to_string())
                            .and_then(|value| {
                                CorrelationId::parse_uuid(value.to_string())
                                    .map_err(|_| "attachment session log id is invalid".to_string())
                            })?;
                        let transport_capability = command
                            .transport_capability
                            .as_deref()
                            .ok_or_else(|| {
                                "attachment command omitted transport capability".to_string()
                            })
                            .and_then(validate_direct_transport)?;
                        return Ok(Some(NextAttachment {
                            session_log_id,
                            transport_capability,
                        }));
                    }
                }
            }
            Some(Ok(Message::Close(_))) | None => return Ok(None),
            Some(Ok(Message::Ping(payload))) => {
                send_ws_with_timeout(ws, Message::Pong(payload), WS_WRITE_TIMEOUT).await?;
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => {
                return Err(format!("broker-agent IPC failed while detached: {error}"))
            }
        },
        () = crate::deskside::desk_alarm().notified() => {
            crate::deskside::desk_watch_verdict().map_err(|refusal| refusal.deck_reason())?;
        }
        _ = supervision.tick() => {
            // Behind its lock screen (the hold locks the session) the desk's
            // input is the lock screen's, and no canary reaches the session.
            let locked = tokio::task::spawn_blocking(crate::windows_session::own_session_locked)
                .await
                .ok()
                .flatten();
            let input_proof =
                arcen_session::console_session::held_lock::DeskInputProof::while_held(locked);
            verify_deskside_supervision(
                cfg,
                deskside_hook_proof.as_ref().filter(|_| {
                    input_proof
                        == arcen_session::console_session::held_lock::DeskInputProof::Probe
                }),
                deskside_capture_binding,
            )
            .await?;
        }
        }
    }
}

/// Emits `DISPLAY_ARMED` (1200) only when the recovery journal is armed and
/// mutation is protected — i.e. the display transaction actually changed
/// something. An already-satisfied ("unchanged") transaction arms no journal
/// and emits nothing.
fn emit_display_armed(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    user: &str,
    peer: &str,
    report: &DisplayReport,
    policy: crate::display::DisplayPolicy,
) {
    if !report.changed {
        return;
    }
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "display_backend",
        FieldValue::String(report.backend.to_string()),
    );
    let _ = fields.insert(
        "policy",
        FieldValue::String(display_policy_name(policy).to_string()),
    );
    let _ = fields.insert("changed", FieldValue::Boolean(report.changed));
    let _ = fields.insert(
        "width",
        FieldValue::Integer(i64::from(report.applied.width)),
    );
    let _ = fields.insert(
        "height",
        FieldValue::Integer(i64::from(report.applied.height)),
    );
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::DisplayArmed,
        session_log_id,
        fields,
        Some(user.to_owned()),
        local_hostname(),
        Some(peer.to_owned()),
        None,
    );
}

const fn display_policy_name(policy: crate::display::DisplayPolicy) -> &'static str {
    match policy {
        crate::display::DisplayPolicy::ExactIsolated => "exact_isolated",
        crate::display::DisplayPolicy::Negotiated => "negotiated",
    }
}

fn next_microphone_generation() -> Result<u32, String> {
    use std::sync::atomic::Ordering;
    static NEXT_GENERATION: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    // Never zero, wrapping past it. Not `fetch_update` (deprecated by Rust
    // 1.99) nor `try_update` (stable only from 1.95, above the MSRV).
    let mut generation = NEXT_GENERATION.load(Ordering::Acquire);
    loop {
        match NEXT_GENERATION.compare_exchange_weak(
            generation,
            generation.wrapping_add(1).max(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(previous) => return Ok(previous),
            Err(actual) => generation = actual,
        }
    }
}

fn resolve_session_log_id(value: Option<&str>) -> Result<(CorrelationId, bool), String> {
    if let Some(value) = value {
        if let Ok(id) = CorrelationId::parse_uuid(value) {
            return Ok((id, false));
        }
    }
    let mut bytes = [0_u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| format!("generate session log id fallback: {error}"))?;
    Ok((CorrelationId::from_uuid_v4_bytes(bytes), true))
}

/// What a single-display NVENC session does after asking NVIDIA to rebuild
/// its display.
#[derive(Debug)]
enum SingleDisplayReconciliation<L> {
    /// NVIDIA rebuilt the display to the Deck's size.
    Reconciled(L),
    /// NVIDIA does not drive this display, and nothing was changed: serve the
    /// display the host already has.
    UseExistingDisplay(String),
    /// The GPU may not have an EDID written (a GeForce), and nothing was
    /// changed: the shared rule decides between the display's own modes and
    /// a refusal.
    WithoutProvisioning(arcen_outputs::edid_provisioning::EdidProvisioning),
    /// The host's displays were being changed when it failed.
    Refuse(String),
}

/// Rebuilding the display is how an NVIDIA host serves the Deck's exact size,
/// but only a display NVIDIA drives can be rebuilt. A display owned by a
/// virtual display adapter, rendered on a GeForce, is refused by NVAPI while
/// the host is only being inspected; such a host still streams, at the
/// nearest mode its display offers.
fn single_display_reconciliation<L>(
    result: Result<L, crate::display::HeadlessProvisionError>,
) -> SingleDisplayReconciliation<L> {
    match result {
        Ok(lease) => SingleDisplayReconciliation::Reconciled(lease),
        Err(crate::display::HeadlessProvisionError::NotApplicable(reason)) => {
            SingleDisplayReconciliation::UseExistingDisplay(reason)
        }
        Err(crate::display::HeadlessProvisionError::EdidNotPermitted(provisioning)) => {
            SingleDisplayReconciliation::WithoutProvisioning(provisioning)
        }
        Err(crate::display::HeadlessProvisionError::Failed(error)) => {
            SingleDisplayReconciliation::Refuse(format!(
                "reconcile NVIDIA headless display: {error}"
            ))
        }
    }
}

/// The display refresh an HDR session's display is set to. Arcen's
/// synthesized HDR10 EDID carries CVT timings over a 550 MHz link, so a
/// display that will be given one is sized to it; an attached display served
/// at its own modes (a GPU that may not have an EDID written) is not, and
/// HDR is then proved on that output by the Advanced Color gate.
fn hdr_display_refresh(request: &DisplayRequest, synthesizes_edid: bool) -> Result<u32, String> {
    if synthesizes_edid {
        request.refresh_for(request.size)
    } else {
        Ok(request.refresh_hz)
    }
}

/// What a single-display session does on a GPU that may not have an EDID
/// written. The session already resolved an attached output on it (a
/// monitor or a dummy plug), so its own modes can be served; pinned deskside
/// protection requires the exact display.
fn without_provisioning_decision(
    provisioning: &arcen_outputs::edid_provisioning::EdidProvisioning,
    deskside_enabled: bool,
) -> arcen_outputs::edid_provisioning::ProvisioningDecision {
    use arcen_outputs::edid_provisioning::ExactDisplayRequirement;
    let requirement = if deskside_enabled {
        ExactDisplayRequirement::Required {
            by: "pinned deskside protection (platform.desktop.deskside.enabled)",
        }
    } else {
        ExactDisplayRequirement::Preferred
    };
    arcen_outputs::edid_provisioning::decide(provisioning, requirement, true)
}

async fn send_agent_failure<S>(ws: &mut WebSocketStream<S>, error: &str)
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let failure = serde_json::json!({
        "type": AGENT_ERROR_TYPE,
        "message": arcen_session::setup_budget::lead_with_refusal_code(error),
    });
    let _ = send_json(ws, &failure, "windows_session_agent_error").await;
}

fn validate_auth_response(response: &AuthResponse) -> Result<SessionDisplayPlan, String> {
    if response.method == AUTH_METHOD_RESUME {
        return Err("resume authentication must use the resume registry".to_string());
    }
    if response.resume_grant.is_some() {
        return Err("initial authentication carried a resume grant".to_string());
    }
    if !response.resume_requested && response.resume_holder_nonce.is_some() {
        return Err("resume holder nonce was supplied without opt-in".to_string());
    }
    if response.username.is_empty() || response.credential.is_empty() {
        return Err("empty Windows username or credential".to_string());
    }
    if response.username.len() > 256 || response.credential.len() > 4096 {
        return Err("Windows username or credential exceeds safety limit".to_string());
    }
    // `LogonUserW` reads C strings: an interior NUL would make it check a
    // different account or password than the one the sign-in throttle keys.
    if response.username.contains('\0') || response.credential.contains('\0') {
        return Err("Windows username or credential contains a NUL character".to_string());
    }
    session_display_plan(response)
}

/// One host display to arm for the session. Single-display milestone plans
/// exactly one; multi-monitor Match-My-Layout grows this into a per-monitor
/// loop over host outputs (one lease + capenc + `VideoHeader.monitor_id` per
/// entry).
#[derive(Debug)]
struct MonitorPlan {
    request: DisplayRequest,
    is_primary: bool,
    client_monitor_id: u32,
    name: String,
}

/// The host-side interpretation of the client's `displays_mode` + monitor list.
#[derive(Debug)]
struct SessionDisplayPlan {
    monitors: Vec<MonitorPlan>,
    degradation: Option<DisplayPlanDegradation>,
    /// Why this session is served without the Deck's exact display (a
    /// GPU that may not have an EDID written).
    exact_display_limit: Option<arcen_outputs::edid_provisioning::ExactDisplayLimit>,
}

#[derive(Debug)]
struct DisplayPlanDegradation {
    requested_mode: String,
    requested_monitors: usize,
    served_mode: &'static str,
    reason: &'static str,
    explanation: &'static str,
}

/// How long the signed-in session keeps reading outputs it cannot read yet:
/// the sign-in screen may still be handing the console over.
const SIGNED_IN_OUTPUT_READ_WINDOW: Duration = Duration::from_secs(3);

/// What a session needs to plan Match My Layout again on the displays
/// Windows has now.
struct AttachedOutputsReplan {
    gate: crate::multi_monitor_gate::MultiMonitorGate,
    offer: Option<arcen_protocol::messages::AuthMultiMonitorOfferMsg>,
    request: Option<arcen_protocol::messages::AuthMultiMonitorRequestMsg>,
    allowed_adapters: Vec<String>,
}

/// Applies a multi-display `plan`; when Windows did not match it (a display
/// path gone before the change, a desktop that did not read back as
/// servable after it) or the GPU refused a synthesized timing the plan
/// needed, plans once more (shared `windows_served_outputs::replan_after`,
/// #605, #606): from the displays Windows has now, or at the modes they
/// list. The failed attempt's rollback put the displays back before the
/// second plan reads them.
fn acquire_multi_replanning(
    display_manager: &DisplayManager,
    mut plan: arcen_outputs::windows_topology::WindowsTopologyPlan,
    iddcx: Option<crate::config::WindowsIddCxConfig>,
    replan: Option<AttachedOutputsReplan>,
    session_log_id: &CorrelationId,
    setup_claims: &tokio::sync::mpsc::UnboundedSender<SetupExtension>,
) -> Result<crate::display::MultiDisplayLease, String> {
    use crate::multi_monitor_gate::ServedTopology;
    use arcen_outputs::windows_served_outputs::Replan;
    let mut replans = 0_u32;
    loop {
        let error =
            match display_manager.acquire_multi(&plan, iddcx.clone(), session_log_id.clone()) {
                Ok(lease) => return Ok(lease),
                Err(error) => error,
            };
        let now = Instant::now();
        let reserve = arcen_outputs::windows_served_outputs::REPLAN_SETUP_RESERVE;
        // A re-plan repeats the read, apply and verify, so the time it has is
        // counted with the one extension it claims (#609).
        let setup_left = AGENT_SETUP
            .wait_deadline_extended(now, reserve, SetupExtension::Replan)
            .saturating_duration_since(now);
        let (Some(inputs), Some(on)) = (replan.as_ref(), error.replan(&plan, replans, setup_left))
        else {
            return Err(error.to_string());
        };
        if let Some(deadline) = AGENT_SETUP.extend(SetupExtension::Replan) {
            let told = setup_claims.send(SetupExtension::Replan).is_ok();
            tracing::info!(
                target: DISPLAY,
                sid = %session_log_id,
                extension = SetupExtension::Replan.token(),
                granted_ms = SetupExtension::Replan.grant().as_millis(),
                setup_left_ms = deadline.saturating_duration_since(now).as_millis(),
                broker_told = told,
                "planning the displays again extends the session's setup once"
            );
        }
        tracing::warn!(
            target: DISPLAY,
            sid = %session_log_id,
            %error,
            on = match on {
                Replan::CurrentDisplays => "current_displays",
                Replan::ListedModes => "listed_modes",
            },
            "the displays did not take the plan; planning again"
        );
        // An adapter that restarted (#613) lists no outputs for a moment:
        // the re-plan waits for them as the session's first read does.
        let inventory = read_outputs_within(
            SIGNED_IN_OUTPUT_READ_WINDOW,
            Duration::from_millis(500),
            || match on {
                Replan::CurrentDisplays => {
                    crate::gpu_probe::read_physical_output_inventory(&inputs.allowed_adapters)
                }
                Replan::ListedModes => {
                    crate::gpu_probe::read_listed_mode_inventory(&inputs.allowed_adapters)
                }
            },
        )
        .map_err(|read| format!("{error}; reading the displays again failed: {read}"))?;
        plan = match crate::multi_monitor_gate::serve_on_attached_outputs(
            &inputs.gate,
            Some(&inventory),
            inputs.offer.as_ref(),
            inputs.request.as_ref(),
        ) {
            ServedTopology::Exact { plan, carrier } => {
                log_admitted_topology(&plan, carrier, false);
                plan
            }
            ServedTopology::Shown {
                plan,
                carrier,
                exact_refusal,
            } => {
                tracing::warn!(
                    target: DISPLAY,
                    monitors = plan.monitors.len(),
                    %exact_refusal,
                    %carrier,
                    "Match My Layout planned again on this host's outputs at their own modes"
                );
                plan
            }
            ServedTopology::NotRequested => return Err(error.to_string()),
            ServedTopology::Refused(reason) => {
                return Err(format!(
                    "{error}; planned again, the displays cannot serve the layout: {}",
                    ServedTopology::deck_reason(&reason)
                ))
            }
        };
        replans += 1;
    }
}

/// Awaits the blocking display transaction while passing each setup
/// extension it claims to the broker, which lengthens its readiness wait by
/// the same shared amount (`arcen_session::setup_budget::ReadinessWait`).
async fn forward_setup_claims<S, T>(
    ws: &mut WebSocketStream<S>,
    transaction: tokio::task::JoinHandle<T>,
    claims: &mut tokio::sync::mpsc::UnboundedReceiver<SetupExtension>,
) -> Result<T, tokio::task::JoinError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    tokio::pin!(transaction);
    loop {
        tokio::select! {
            biased;
            Some(extension) = claims.recv() => send_setup_claim(ws, extension).await,
            result = &mut transaction => {
                while let Ok(extension) = claims.try_recv() {
                    send_setup_claim(ws, extension).await;
                }
                return result;
            }
        }
    }
}

async fn send_setup_claim<S>(ws: &mut WebSocketStream<S>, extension: SetupExtension)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let claim = serde_json::json!({
        "type": AGENT_SETUP_EXTENSION_TYPE,
        "extension": extension.token(),
    });
    if let Err(error) = send_json(ws, &claim, "windows_session_agent_setup_extension").await {
        tracing::warn!(
            target: SESSION,
            extension = extension.token(),
            %error,
            "the broker was not told of the setup extension; it keeps its readiness wait"
        );
    }
}

/// Reads the outputs until they are readable or `window` has passed, every
/// `poll`: an adapter that is restarting, or a console still being handed
/// over, lists none for a moment. A read that found no outputs is final.
fn read_outputs_within<T>(
    window: Duration,
    poll: Duration,
    mut read: impl FnMut() -> Result<T, crate::multi_monitor_gate::OutputInventoryError>,
) -> Result<T, crate::multi_monitor_gate::OutputInventoryError> {
    let deadline = Instant::now() + window;
    loop {
        match read() {
            Err(crate::multi_monitor_gate::OutputInventoryError::Unreadable(_))
                if Instant::now() < deadline =>
            {
                std::thread::sleep(poll);
            }
            read => return read,
        }
    }
}

async fn read_signed_in_outputs(
    allowed_adapters: Vec<String>,
) -> Result<arcen_outputs::windows_topology::PhysicalOutputInventory, String> {
    let deadline = Instant::now() + SIGNED_IN_OUTPUT_READ_WINDOW;
    loop {
        let allowed = allowed_adapters.clone();
        let read = tokio::task::spawn_blocking(move || {
            crate::gpu_probe::read_physical_output_inventory(&allowed)
        })
        .await
        .map_err(|error| format!("join multi-monitor inventory probe: {error}"))?;
        match read {
            Err(crate::multi_monitor_gate::OutputInventoryError::Unreadable(_))
                if Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            read => return read.map_err(|error| error.to_string()),
        }
    }
}

fn log_admitted_topology(
    plan: &arcen_outputs::windows_topology::WindowsTopologyPlan,
    carrier: MultiMonitorCarrierMsg,
    iddcx: bool,
) {
    tracing::info!(
        target: DISPLAY,
        monitors = plan.monitors.len(),
        desktop_x = plan.desktop_x,
        desktop_y = plan.desktop_y,
        desktop_width = plan.desktop_width,
        desktop_height = plan.desktop_height,
        %carrier,
        provider = if iddcx { "iddcx" } else { "physical" },
        "multi_monitor_v1 exact topology admitted"
    );
}

/// The plan this session commits for Match My Layout on attached outputs,
/// or `None` when no layout was requested. A layout this host cannot apply
/// exactly is shown on the outputs it has (logged with the reason); one with
/// no output to show it on is refused with the shared `multi_monitor_refused`
/// code and the reason, which the Deck words and offers Primary Display Only
/// for.
fn serve_admitted_topology(
    served: crate::multi_monitor_gate::ServedTopology,
) -> Result<
    Option<(
        arcen_outputs::windows_topology::WindowsTopologyPlan,
        MultiMonitorCarrierMsg,
    )>,
    String,
> {
    use crate::multi_monitor_gate::ServedTopology;
    match served {
        ServedTopology::NotRequested => Ok(None),
        ServedTopology::Exact { plan, carrier } => {
            log_admitted_topology(&plan, carrier, false);
            Ok(Some((plan, carrier)))
        }
        ServedTopology::Shown {
            plan,
            carrier,
            exact_refusal,
        } => {
            tracing::warn!(
                target: DISPLAY,
                monitors = plan.monitors.len(),
                %exact_refusal,
                %carrier,
                "Match My Layout shown on this host's outputs at their own modes; the layout could not be applied exactly"
            );
            Ok(Some((plan, carrier)))
        }
        ServedTopology::Refused(reason) => {
            tracing::warn!(
                target: DISPLAY,
                %reason,
                "Match My Layout refused: this host has no output to show it on"
            );
            Err(SetupRefusal::multi_monitor(ServedTopology::deck_reason(&reason)).message())
        }
    }
}

/// While a Match My Layout session streams, reads the desktop back and, when
/// a session display was changed under it (another mode, place, or a display
/// turned on), applies the session's layout again, once per change (shared
/// `windows_topology::drift_response`), and proves the displays kept the
/// session's colour state, as the setup does (`hold_multi_display_layout`):
/// re-applying a layout can make Windows turn HDR off. A layout or an HDR
/// state that does not hold ends the attachment with the reason; it never
/// streams a desktop its capture and input do not describe.
#[cfg(windows)]
fn keep_session_displays(
    display: &mut ActiveDisplayLease,
    desired_hdr: bool,
) -> Result<(), String> {
    let ActiveDisplayLease::Multi(lease) = display else {
        return Ok(());
    };
    let outputs = applied_placements(lease);
    let drift = lease.drift_now();
    tokio::task::block_in_place(|| {
        keep_displays_with(
            || drift,
            || lease.hold_applied_plan(),
            || crate::advanced_color::prove_held(&outputs, desired_hdr),
            desired_hdr,
        )
    })
}

/// One mid-session read of the session displays: `drift_now` reads only,
/// `hold` applies the layout again when it drifted, `prove_colour` proves
/// the colour state after that.
#[cfg(any(windows, test))]
fn keep_displays_with(
    drift_now: impl FnOnce() -> Result<Option<arcen_outputs::windows_topology::TopologyDrift>, String>,
    hold: impl FnOnce() -> Result<Option<arcen_outputs::windows_topology::TopologyDrift>, String>,
    prove_colour: impl FnOnce() -> Result<(), String>,
    desired_hdr: bool,
) -> Result<(), String> {
    match drift_now() {
        Ok(None) => return Ok(()),
        Ok(Some(_)) => {}
        // Read again at the next tick; an unreadable moment is not a change.
        Err(error) => {
            tracing::debug!(target: DISPLAY, %error, "session displays could not be read back");
            return Ok(());
        }
    }
    let drift = match hold() {
        Ok(None) => return Ok(()),
        Ok(Some(drift)) => drift,
        Err(error) => {
            return Err(format!(
                "a session display changed during the session and the Deck's layout could not \
                 be applied again: {error}"
            ))
        }
    };
    tracing::warn!(
        target: DISPLAY,
        %drift,
        "a session display changed during the session; the Deck's layout was applied again"
    );
    colour_held_after_reapply(&drift, prove_colour(), desired_hdr)
}

/// The setup's rule for the colour state after the layout was applied again:
/// an HDR session whose displays lost HDR ends with the proof's reason; an
/// SDR session goes on and says why in the log.
#[cfg(any(windows, test))]
fn colour_held_after_reapply(
    drift: &arcen_outputs::windows_topology::TopologyDrift,
    proof: Result<(), String>,
    desired_hdr: bool,
) -> Result<(), String> {
    match proof {
        Ok(()) => {
            tracing::info!(
                target: DISPLAY,
                %drift,
                desired = if desired_hdr { "hdr" } else { "sdr" },
                "session layout applied again after Windows moved the desktop; colour state held"
            );
            Ok(())
        }
        Err(error) if desired_hdr => Err(error),
        Err(error) => {
            tracing::warn!(
                target: DISPLAY,
                %error,
                "continuing SDR session after the session layout was applied again"
            );
            Ok(())
        }
    }
}

/// The applied plan's displays, as the colour proof finds them.
#[cfg(windows)]
fn applied_placements(
    lease: &crate::display::MultiDisplayLease,
) -> Vec<arcen_outputs::windows_topology::ActiveOutputPlacement> {
    lease.applied_plan().map_or_else(Vec::new, |plan| {
        plan.monitors
            .iter()
            .map(
                |monitor| arcen_outputs::windows_topology::ActiveOutputPlacement {
                    adapter_luid: monitor.adapter_luid,
                    target_id: monitor.target_id,
                    x: monitor.x,
                    y: monitor.y,
                    width: monitor.width,
                    height: monitor.height,
                },
            )
            .collect::<Vec<_>>()
    })
}

/// Proves a multi-display session's desktop is still its plan once its
/// displays' colour state is set, puts the plan back once if Windows moved
/// it (`MultiDisplayLease::hold_applied_plan`), and then proves the displays
/// kept that colour state. A single display is isolated by its own
/// transaction and is not checked here.
#[cfg(windows)]
fn hold_multi_display_layout(
    display: &mut ActiveDisplayLease,
    desired_hdr: bool,
) -> Result<(), String> {
    let ActiveDisplayLease::Multi(lease) = display else {
        return Ok(());
    };
    let outputs = applied_placements(lease);
    tokio::task::block_in_place(|| {
        let Some(drift) = lease.hold_applied_plan()? else {
            return Ok(());
        };
        colour_held_after_reapply(
            &drift,
            crate::advanced_color::prove_held(&outputs, desired_hdr),
            desired_hdr,
        )
    })
}

/// Brings the session's displays (`device_names`) to the HDR state it needs
/// (`arcen_display_identity`: per display, Arcen wrote its EDID or created
/// it). An SDR session goes on without targets it cannot resolve.
#[cfg(windows)]
fn advanced_color_for_session(
    device_names: &[String],
    desired_hdr: bool,
    arcen_display_identity: &[bool],
    session_log_id: &CorrelationId,
) -> Result<
    crate::advanced_color::AdvancedColorSessionGuard,
    crate::advanced_color::AdvancedColorSetupError,
> {
    let targets = match crate::advanced_color::targets_for_device_names(device_names) {
        Ok(targets) => targets,
        Err(error) if !desired_hdr => {
            tracing::warn!(
                target: DISPLAY,
                %error,
                "continuing SDR session after failing to resolve Windows HDR targets"
            );
            return Ok(crate::advanced_color::AdvancedColorSessionGuard::empty());
        }
        Err(error) => return Err(error.into()),
    };
    crate::advanced_color::apply_for_session(
        &targets,
        desired_hdr,
        arcen_display_identity,
        session_log_id,
    )
}

/// Resolves this session's HDR request again as Grading
/// ([`arcen_media::video::hdr_request_as_grading`]), for displays that offer
/// no HDR: the served plan, hello and `served_pipeline` then say Grading,
/// with the reason.
pub(crate) fn serve_hdr_request_as_grading(
    cfg: &mut HostConfig,
    display_encoder: arcen_media::video::EncoderRequest,
) -> Result<(), String> {
    let request = cfg
        .auth_video_request
        .as_ref()
        .ok_or_else(|| "the session has no auth-time video request".to_string())?;
    let grading = arcen_media::video::hdr_request_as_grading(request);
    // The HDR resolution left its BT.2020 matrix as this session's colour
    // ceiling; Grading's own matrix replaces it (depth and range stay the
    // ten-bit full range HDR was admitted at).
    cfg.color_matrix = arcen_media::VideoConfiguration::grading_reference().matrix;
    let cause = (cfg.encoder == arcen_media::video::EncoderRequest::Auto
        && display_encoder == arcen_media::video::EncoderRequest::SoftwareH264)
        .then(auto_software_cause);
    let asked = cfg.auth_video_request.clone();
    let served =
        cfg.apply_initial_video_request_for_encoder_after(&grading, display_encoder, cause);
    // `auth_video_request` stays what the Deck asked for: the attachment
    // handshake checks the Deck's echoed `quality_settings` against it, and
    // the Deck echoes its HDR request, not the Grading one served.
    cfg.auth_video_request = asked;
    served?;
    cfg.hdr_served_as_grading = true;
    Ok(())
}

/// The attachment handshake's check that the Deck's `client_hello` decode
/// capabilities and `quality_settings` echo the request it authenticated
/// with (`cfg.auth_video_request`).
pub(crate) fn check_setup_request_echo(
    cfg: &HostConfig,
    capabilities: Option<&arcen_protocol::messages::ClientVideoCapabilitiesMsg>,
    quality: Option<&QualitySettings>,
) -> Result<(), String> {
    let Some(initial) = cfg.auth_video_request.as_ref() else {
        return Ok(());
    };
    if capabilities.is_some_and(|capabilities| *capabilities != initial.capabilities) {
        return Err(
            "ClientHello video capabilities differ from the authenticated setup request"
                .to_string(),
        );
    }
    if quality.is_some_and(|quality| *quality != initial.quality) {
        return Err("quality_settings differ from the authenticated setup request".to_string());
    }
    Ok(())
}

fn session_display_plan(response: &AuthResponse) -> Result<SessionDisplayPlan, String> {
    if response.monitors.len() > 8 {
        return Err("client monitor count exceeds safety limit".to_string());
    }
    let mut degradation = None;
    match response.displays_mode.as_str() {
        // Legacy clients (including the dormant Windows Deck) send no mode;
        // treat that as streaming the primary display.
        "" | "single_primary" | "windowed" => {}
        "match_layout" => {
            if response.monitors.len() > 1 {
                degradation = Some(DisplayPlanDegradation {
                    requested_mode: response.displays_mode.clone(),
                    requested_monitors: response.monitors.len(),
                    served_mode: "single_primary",
                    reason: "multi_monitor_match_layout_degraded",
                    explanation: "Windows hosts currently mirror a single display; serving the client primary monitor instead of refusing the session",
                });
            }
        }
        other => {
            return Err(format!(
                "display mode {other:?} is not supported by this host"
            ));
        }
    }
    let mut request = DisplayRequest::new(response.screen_width, response.screen_height)?;
    // The EDID is the first link of the HDR chain and the only one this host
    // controls: Windows offers Advanced Color only where the sink claims it.
    // Keyed on the transfer the Deck asked for, not on depth -- 10-bit BT.709
    // is an ordinary SDR contract and advertising HDR10 for it would change
    // how the whole desktop is composited to no purpose.
    request.hdr10 = response
        .initial_video
        .as_ref()
        .is_some_and(|video| video.quality.transfer == "pq");
    let Some(monitor) = response
        .monitors
        .iter()
        .find(|monitor| monitor.is_primary)
        .or_else(|| response.monitors.first())
    else {
        // Legacy handshake without monitor enumeration.
        return Ok(SessionDisplayPlan {
            monitors: vec![MonitorPlan {
                request,
                is_primary: true,
                client_monitor_id: 0,
                name: "Primary Display".to_string(),
            }],
            degradation,
            exact_display_limit: None,
        });
    };
    if monitor.width_px != request.size.width || monitor.height_px != request.size.height {
        return Err(format!(
            "client primary monitor {}x{} disagrees with the authenticated session size {}",
            monitor.width_px, monitor.height_px, request.size
        ));
    }
    request.refresh_hz = monitor.refresh_hz.max(1);
    request.width_mm = finite_nonnegative(monitor.width_mm, "client monitor width_mm")?;
    request.height_mm = finite_nonnegative(monitor.height_mm, "client monitor height_mm")?;
    request.scale = if monitor.scale.is_finite() && monitor.scale > 0.0 {
        monitor.scale
    } else {
        1.0
    };
    request.product_id = if monitor.model == 0 {
        0x0001
    } else {
        monitor.model as u16
    };
    request.serial = monitor.serial;
    request.color = monitor
        .color
        .as_ref()
        .map(arcen_media::display_color::DisplayColor::from_msg);
    Ok(SessionDisplayPlan {
        monitors: vec![MonitorPlan {
            request,
            is_primary: true,
            client_monitor_id: monitor.id,
            name: monitor.name.clone(),
        }],
        degradation,
        exact_display_limit: None,
    })
}

fn finite_nonnegative(value: f32, name: &str) -> Result<f32, String> {
    if value.is_finite() && value >= 0.0 {
        Ok(value)
    } else {
        Err(format!("{name} must be finite and non-negative"))
    }
}

fn openh264_fitted_display_size(size: DisplaySize) -> Result<DisplaySize, String> {
    backend_fitted_display_size(
        size,
        EncoderBackend::OpenH264,
        arcen_media::VideoCodec::H264,
    )
}

/// The largest even desktop within `backend`'s contract for `codec`.
fn backend_fitted_display_size(
    size: DisplaySize,
    backend: EncoderBackend,
    codec: arcen_media::VideoCodec,
) -> Result<DisplaySize, String> {
    let request = arcen_media::video::MediaRequest {
        encoder: match backend {
            EncoderBackend::MediaFoundationHardware => {
                arcen_media::video::EncoderRequest::MediaFoundationHardware
            }
            _ => arcen_media::video::EncoderRequest::SoftwareH264,
        },
        video: arcen_media::VideoConfiguration {
            codec,
            ..arcen_media::VideoConfiguration::legacy_h264()
        },
        width: size.width & !1,
        height: size.height & !1,
        fps: EncoderBackend::OpenH264.contract().max_fps,
        cursor_mode: CursorMode::Local,
    };
    let candidate = arcen_media::video::BackendCandidate {
        backend,
        availability: arcen_media::video::BackendAvailability::Available(backend.contract()),
    };
    let (plan, _) = arcen_media::video::resolve_media_plan_degrading(request, &[candidate])
        .map_err(|error| {
            format!(
                "fit display to the {} contract: {error}",
                backend.display_name()
            )
        })?;
    DisplaySize::validate(plan.width, plan.height)
}

fn ensure_openh264_applied_size(applied: DisplaySize) -> Result<(), String> {
    if openh264_fitted_display_size(applied)? == applied {
        Ok(())
    } else {
        Err(format!(
            "display settled at {applied}, outside OpenH264's own 3840x2160 \
             with even 4:2:0 dimensions"
        ))
    }
}

fn openh264_fallback_retarget_size(
    applied: DisplaySize,
    requested: DisplaySize,
    allow_geometry_retarget: bool,
) -> Result<Option<DisplaySize>, String> {
    if ensure_openh264_applied_size(applied).is_ok() {
        return Ok(None);
    }
    if !allow_geometry_retarget {
        return Err(format!("held display {applied} is not valid for OpenH264"));
    }
    openh264_fitted_display_size(requested).map(Some)
}

/// Whether a single-display session takes the exact NVIDIA (NVAPI headless)
/// display path: direct NVENC, or the Media Foundation hardware encoder on an
/// NVIDIA adapter.
fn exact_nvidia_display(
    display_encoder: arcen_media::video::EncoderRequest,
    adapter_is_nvidia: bool,
) -> bool {
    display_encoder == arcen_media::video::EncoderRequest::NativeNvenc
        || (adapter_is_nvidia
            && display_encoder == arcen_media::video::EncoderRequest::MediaFoundationHardware)
}

/// Whether the lab switch `ARCEN_LAB_MF_HW` asks Auto to pass over NVENC.
fn lab_prefers_media_foundation(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.trim().eq_ignore_ascii_case("prefer"))
}

fn capenc_encoder_for_attempt(
    configured: arcen_media::video::EncoderRequest,
    active: arcen_media::video::EncoderRequest,
) -> arcen_media::video::EncoderRequest {
    // NVENC keeps `auto`, so capenc reports a typed NVENC failure the Pier
    // turns into the OpenH264 fallback; the Media Foundation hardware encoder
    // and OpenH264 are named exactly, because Auto chose them with evidence.
    if configured == arcen_media::video::EncoderRequest::Auto
        && matches!(
            active,
            arcen_media::video::EncoderRequest::SoftwareH264
                | arcen_media::video::EncoderRequest::MediaFoundationHardware
        )
    {
        active
    } else {
        configured
    }
}

#[cfg(windows)]
fn nvenc_runtime_present() -> bool {
    crate::gpu_probe::nvenc_runtime_dll()
}

#[cfg(not(windows))]
fn nvenc_runtime_present() -> bool {
    false
}

/// Why `EncoderRequest::resolve_auto` chose OpenH264: no NVENC runtime, or
/// no NVIDIA adapter owning the session output.
fn auto_software_cause() -> arcen_media::video::BackendUnavailableReason {
    if nvenc_runtime_present() {
        arcen_media::video::BackendUnavailableReason::HardwareUnavailable
    } else {
        arcen_media::video::BackendUnavailableReason::RuntimeMissing
    }
}

fn validate_client_hello(
    client_hello: &ClientHelloMsg,
    authenticated: DisplaySize,
) -> Result<DisplaySize, String> {
    let size = DisplaySize::validate(client_hello.screen_width, client_hello.screen_height)?;
    if size != authenticated {
        return Err(format!(
            "client_hello display {size} disagrees with authenticated display {authenticated}"
        ));
    }
    Ok(size)
}

#[derive(Debug, Clone, Copy)]
struct DisplayUpdateAvailability {
    supported: bool,
    reason: &'static str,
    explanation: &'static str,
}

impl DisplayUpdateAvailability {
    fn rejection_message(self) -> String {
        format!("{}: {}", self.reason, self.explanation)
    }
}

fn windows_display_update_availability(display: &DisplayReport) -> DisplayUpdateAvailability {
    if !display.exact {
        return DisplayUpdateAvailability {
            supported: false,
            reason: "display_lease_not_exact",
            explanation: "live resize requires an exact display lease; this session is using a negotiated or fallback display mode",
        };
    }
    if !display.retarget_capable {
        return DisplayUpdateAvailability {
            supported: false,
            reason: "display_backend_cannot_retarget",
            explanation: "display backend cannot retarget because it did not prove NVAPI custom timings with verified rollback capability",
        };
    }
    DisplayUpdateAvailability {
        supported: true,
        reason: "available",
        explanation: "live resize is available using NVAPI custom timings with verified rollback",
    }
}

fn windows_display_update_supported(display: &DisplayReport) -> bool {
    windows_display_update_availability(display).supported
}

fn display_resize_capability(
    display: &DisplayReport,
    exact_limit: Option<&arcen_outputs::edid_provisioning::ExactDisplayLimit>,
) -> serde_json::Value {
    let resize = windows_display_update_availability(display);
    if let Some(limit) = exact_limit.filter(|_| !resize.supported) {
        return serde_json::json!({
            "available": false,
            "reason": limit.reason,
            "explanation": limit.explanation,
            "mechanism": "none",
            "scope": "none",
        });
    }
    let (mechanism, scope) = if resize.supported {
        ("nvapi_custom_timing", "arbitrary_custom_timing")
    } else {
        ("none", "none")
    };
    serde_json::json!({
        "available": resize.supported,
        "reason": resize.reason,
        "explanation": resize.explanation,
        "mechanism": mechanism,
        "scope": scope,
    })
}

fn display_plan_degradation_capability(plan: &SessionDisplayPlan) -> serde_json::Value {
    match plan.degradation.as_ref() {
        Some(degradation) => serde_json::json!({
            "active": true,
            "requested_mode": degradation.requested_mode.as_str(),
            "requested_monitors": degradation.requested_monitors,
            "served_mode": degradation.served_mode,
            "reason": degradation.reason,
            "explanation": degradation.explanation,
        }),
        None => serde_json::json!({
            "active": false,
        }),
    }
}

fn parse_display_update(text: &str) -> Option<DisplayUpdateMsg> {
    let update: DisplayUpdateMsg = serde_json::from_str(text).ok()?;
    (update.msg_type == DISPLAY_UPDATE).then_some(update)
}

fn validate_display_update(
    update: &DisplayUpdateMsg,
    media_plan: &ResolvedMediaPlan,
) -> Result<DisplaySize, String> {
    if update.sequence == 0 {
        return Err("display_update sequence must start at 1".to_string());
    }
    if !update.scale.is_finite() || update.scale < 0.0 {
        return Err("display_update scale must be finite and non-negative".to_string());
    }
    if update.reason.len() > 64 || update.reason.chars().any(char::is_control) {
        return Err("display_update reason is invalid".to_string());
    }
    let size = DisplaySize::validate(update.width, update.height)?;
    if size.height % 2 != 0 {
        return Err("display_update height must be even".to_string());
    }
    if media_plan.video.chroma == arcen_media::ChromaSubsampling::Yuv444 && size.width % 4 != 0 {
        return Err("YUV444 display_update width must be divisible by 4".to_string());
    }
    Ok(size)
}

fn resize_encoder_for(
    media_plan: &ResolvedMediaPlan,
) -> Option<arcen_media::video::EncoderRequest> {
    match media_plan.backend {
        EncoderBackend::NativeNvenc => Some(arcen_media::video::EncoderRequest::NativeNvenc),
        EncoderBackend::OpenH264 => Some(arcen_media::video::EncoderRequest::SoftwareH264),
        EncoderBackend::MediaFoundationHardware => {
            Some(arcen_media::video::EncoderRequest::MediaFoundationHardware)
        }
        // VideoToolbox is macOS and cannot be opened here; it is in the shared
        // vocabulary because another Pier reports it.
        EncoderBackend::Rav1e | EncoderBackend::VideoToolbox => None,
    }
}

fn resize_contract_matches(current: &ResolvedMediaPlan, candidate: &ResolvedMediaPlan) -> bool {
    current.backend == candidate.backend
        && current.video == candidate.video
        && current.fps == candidate.fps
        && current.cursor_mode == candidate.cursor_mode
        && current.cursor_in_video == candidate.cursor_in_video
        // Capability sets compared directly; adding a codec needs no edit here.
        && current.codecs == candidate.codecs
        && current.chroma == candidate.chroma
}

fn display_update_result(
    sequence: u64,
    accepted: bool,
    size: DisplaySize,
    message: impl Into<String>,
) -> DisplayUpdateResultMsg {
    DisplayUpdateResultMsg {
        sequence,
        accepted,
        width: size.width,
        height: size.height,
        message: arcen_session::setup_budget::lead_with_refusal_code(&message.into()),
        ..DisplayUpdateResultMsg::default()
    }
}

fn validate_client_cursor(
    client_hello: &ClientHelloMsg,
    authenticated: CursorMode,
) -> Result<(), String> {
    if client_hello.cursor_preference == authenticated {
        Ok(())
    } else {
        Err(
            "client_hello cursor preference disagrees with authenticated cursor preference"
                .to_string(),
        )
    }
}

/// Native tablet on this Pier (ADR 0023 amendment, 2026-11-15): the
/// driverless route. Windows has no virtual USB host controller or virtual
/// HID device without a kernel driver (ADR 0017), so this Pier publishes no
/// device ([`arcen_usb_bridge::HidPublishPolicy::Nothing`]): the shared
/// attachment (`arcen_input::bridged_pen`) enumerates the Deck's tablet over
/// the URB bridge and reads its pen interface with the shared readers, and
/// every sample is injected through the session's synthetic Windows Ink pen
/// (`PenInjector`, the device Tablet support uses), in the agent's own
/// session. `InjectSyntheticPointerInput` delivers to that session's input
/// desktop only: a locked or disconnected session takes nothing from it, and
/// the broker ends the attachment (and Native tablet with it) when the
/// session stops being the bound, unlocked one. Nothing system-wide exists,
/// so no other account's desktop can receive the pen.
const NATIVE_TABLET_POLICY: arcen_usb_bridge::HidPublishPolicy =
    arcen_usb_bridge::HidPublishPolicy::Nothing;

/// Why a session without a Windows Ink pen device refuses Native tablet.
const NATIVE_TABLET_NO_PEN_DEVICE: &str = "this Windows desktop has no Windows Ink pen device \
     (CreateSyntheticPointerDevice failed; Windows 10 version 1809 or later is needed)";

/// Told to a Deck whose tablet was accepted.
const NATIVE_TABLET_NOTICES: arcen_input::bridged_pen::HostPenNotices =
    arcen_input::bridged_pen::HostPenNotices {
        dedicated: "Native tablet is active. This Windows Pier reads the pen itself and \
             injects it as a Windows Ink pen with pressure, tilt, barrel buttons and eraser; \
             the tablet maker's driver settings, ExpressKeys and touch are not used.",
        generic: "Native tablet is active. This Windows Pier reads the pen from its standard \
             HID reports and injects it as a Windows Ink pen with what the tablet reports \
             (pressure, tilt, buttons, eraser); driver settings, ExpressKeys and touch are \
             not used.",
    };

/// Whether this attachment may offer Native tablet: it needs the session's
/// Windows Ink pen device, nothing else.
fn native_tablet_availability(pen_available: bool) -> Result<(), String> {
    if pen_available {
        Ok(())
    } else {
        Err(NATIVE_TABLET_NO_PEN_DEVICE.to_owned())
    }
}

/// Settles Native tablet for this attachment: the Deck's device is
/// authorized with the shared checks before anything is read, and the
/// tablet-mode result says exactly why not, or what the Deck will get.
/// Returns the device to read when Native tablet is active.
fn negotiate_native_tablet(
    client_hello: &ClientHelloMsg,
    offer: &Result<(), String>,
    tablet: &mut TabletModeResultMsg,
) -> Option<arcen_input::bridged_pen::AuthorizedTablet> {
    let requested = tablet.requested == TabletModeMsg::UsbTabletBridge;
    let device = client_hello.usb_hard_device.as_ref();
    let synthetic = std::env::var("ARCEN_USB_HARD_SYNTHETIC").ok().as_deref() == Some("1");
    let authorization = (requested && offer.is_ok())
        .then(|| arcen_input::bridged_pen::authorize(device, NATIVE_TABLET_POLICY, synthetic));
    if let Some(authorization) = authorization.as_ref() {
        arcen_observability::usb_forward::admission(
            arcen_usb_bridge::forward_trace::ForwardSide::Pier,
            arcen_usb_bridge::forward_trace::ForwardRoute::HostRead,
            device,
            authorization.as_ref().map(|_| ()).map_err(String::as_str),
        );
    }
    tracing::info!(
        target: INPUT,
        requested = ?tablet.requested,
        client_usb_hard_v1 = client_hello.usb_hard_v1,
        client_usb_hard_vendor_id = device.map(|device| device.vendor_id),
        client_usb_hard_product_id = device.map(|device| device.product_id),
        client_usb_hard_descriptors = device.map_or(0, |device| device.hid_report_descriptors.len()),
        usb_hard_available = offer.is_ok(),
        unavailable_reason = offer.as_ref().err().map(String::as_str),
        tablet_refusal = authorization.as_ref().and_then(|result| result.as_ref().err()).map(String::as_str),
        pen_reader = authorization
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .map(|tablet| tablet.host_pen.kind()),
        tablet_pressure_levels = authorization
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .and_then(|tablet| tablet.profile.capabilities.pressure_levels()),
        "Hard USB negotiation inputs"
    );
    *tablet = arcen_input::bridged_pen::tablet_result(
        tablet.clone(),
        offer,
        authorization.as_ref(),
        NATIVE_TABLET_NOTICES,
    );
    if tablet.accepted && tablet.active == TabletModeMsg::UsbTabletBridge {
        authorization.and_then(Result::ok)
    } else {
        None
    }
}

/// Starts Native tablet for an attachment whose handshake accepted it.
fn start_native_tablet(
    tablet: Option<&arcen_input::bridged_pen::AuthorizedTablet>,
    result: &TabletModeResultMsg,
) -> (
    arcen_input::bridged_pen::NativeTabletAttachment,
    arcen_input::bridged_pen::NativeTabletOutput,
    arcen_usb_bridge::AttachmentGeneration,
) {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let generation = arcen_input::bridged_pen::fresh_generation(
        since_epoch,
        arcen_transport::quic::next_attachment_generation().get(),
    );
    if let Some(tablet) = tablet {
        tracing::info!(
            target: INPUT,
            generation = generation.get(),
            vendor_id = tablet.identity.vendor_id,
            product_id = tablet.identity.product_id,
            pen_reader = tablet.host_pen.kind(),
            pen_interface = tablet.pen_interface,
            interfaces = tablet.report_descriptors.len(),
            "Native tablet: enumerating the bridged device; this Pier reads the pen and \
             injects it as a Windows Ink pen"
        );
    }
    let forward = tablet.map(|tablet| {
        std::sync::Arc::new(arcen_observability::usb_forward::UsbForwardLog::new(
            arcen_usb_bridge::forward_trace::ForwardSide::Pier,
            arcen_usb_bridge::forward_trace::ForwardRoute::HostRead,
            tablet.identity,
        )) as std::sync::Arc<dyn arcen_usb_bridge::forward_trace::FrameObserver>
    });
    let (attachment, first) = arcen_input::bridged_pen::NativeTabletAttachment::start_observed(
        tablet,
        result,
        NATIVE_TABLET_POLICY,
        generation,
        std::time::Instant::now(),
        forward,
    );
    (attachment, first, generation)
}

/// `usb_device_result` for the hello's tablet (device 0) and its
/// generation, for a Deck that reads the per-device records: it routes a
/// device's URBs only for a generation it was told (ADR 0030).
fn native_tablet_attached_record(
    active: bool,
    device: Option<&arcen_protocol::messages::UsbHardDeviceMsg>,
    generation: arcen_usb_bridge::AttachmentGeneration,
) -> Option<String> {
    let device = device.filter(|_| active)?;
    let generation = std::num::NonZeroU64::new(generation.get())?;
    let record = arcen_protocol::messages::UsbDeviceResultMsg::attached(
        arcen_protocol::messages::HELLO_USB_DEVICE,
        device,
        generation,
    );
    serde_json::to_string(&record).ok()
}

/// Logs what a Native tablet step says about the pen and the attachment.
fn log_native_tablet(
    notes: &[arcen_usb_bridge::HostPenNote],
    ended: Option<&(String, arcen_input::bridged_pen::NativeTabletCounts)>,
) {
    for note in notes {
        match note {
            arcen_usb_bridge::HostPenNote::ModeRead { original, failure } => tracing::info!(
                target: INPUT,
                original = ?original,
                failure = ?failure,
                "Native tablet: the pen's mode before this Pier switches it"
            ),
            arcen_usb_bridge::HostPenNote::ModeSwitched { accepted, failure } => tracing::info!(
                target: INPUT,
                accepted,
                failure = ?failure,
                "Native tablet: this Pier switched the pen to tablet mode"
            ),
        }
    }
    if let Some((reason, counts)) = ended {
        tracing::warn!(
            target: INPUT,
            event = "usb_hard_device_refused",
            %reason,
            pen_packets = counts.pen_packets,
            pen_ignored = counts.pen_ignored,
            pen_dropped = counts.pen_dropped,
            reports = counts.stats.reports,
            interrupt_errors = counts.stats.interrupt_errors,
            seconds = counts.elapsed.as_secs(),
            "Native tablet ended for this attachment; the session goes on"
        );
    }
}

fn resolve_windows_tablet_mode_result(
    requested: TabletModeMsg,
    client_capabilities: TabletModeCapabilitiesMsg,
    host_capabilities: TabletModeCapabilitiesMsg,
) -> TabletModeResultMsg {
    let negotiation = negotiate_tablet_mode(
        tablet_mode_to_input(requested),
        mutual_capability(
            capability_to_input(client_capabilities.local_termination),
            capability_to_input(host_capabilities.local_termination),
        ),
        mutual_capability(
            capability_to_input(client_capabilities.usb_tablet_bridge),
            capability_to_input(host_capabilities.usb_tablet_bridge),
        ),
    );
    let reason = if negotiation.accepted {
        TabletModeReason::default()
    } else {
        let message = match requested {
            TabletModeMsg::LocalTermination
                if client_capabilities.local_termination
                    != InputCapabilityAvailability::Available =>
            {
                "local termination unavailable: client did not advertise detected tablet/input-v3 pen support"
            }
            TabletModeMsg::LocalTermination => {
                "local termination unavailable: Windows Ink synthetic pen backend did not initialize"
            }
            // Reaches the operator verbatim: the Deck shows this reason
            // rather than inventing its own, so it has to say what is
            // missing and what to do instead. A host-side reason is
            // replaced by the precise one (`bridged_tablet::negotiate`).
            TabletModeMsg::UsbTabletBridge
                if host_capabilities.usb_tablet_bridge != InputCapabilityAvailability::Available =>
            {
                "Native tablet (USB bridged) unavailable: this Windows desktop has no Windows Ink pen device. Use Tablet support instead."
            }
            TabletModeMsg::UsbTabletBridge => {
                "Native tablet (USB bridged) unavailable: the Deck did not offer a captured USB tablet. Use Tablet support instead."
            }
            TabletModeMsg::DisabledMouseCompat => {
                "mouse compatibility mode negotiation failed unexpectedly"
            }
        };
        TabletModeReason::try_from(message.to_string()).unwrap_or_default()
    };
    TabletModeResultMsg {
        requested,
        active: tablet_mode_from_input(negotiation.active),
        accepted: negotiation.accepted,
        reason,
        reconnect_required: requested == TabletModeMsg::UsbTabletBridge && !negotiation.accepted,
        ..TabletModeResultMsg::default()
    }
}

const fn tablet_mode_to_input(mode: TabletModeMsg) -> InputTabletMode {
    match mode {
        TabletModeMsg::LocalTermination => InputTabletMode::LocalTermination,
        TabletModeMsg::UsbTabletBridge => InputTabletMode::UsbTabletBridge,
        TabletModeMsg::DisabledMouseCompat => InputTabletMode::DisabledMouseCompat,
    }
}

const fn tablet_mode_from_input(mode: InputTabletMode) -> TabletModeMsg {
    match mode {
        InputTabletMode::LocalTermination => TabletModeMsg::LocalTermination,
        InputTabletMode::UsbTabletBridge => TabletModeMsg::UsbTabletBridge,
        InputTabletMode::DisabledMouseCompat => TabletModeMsg::DisabledMouseCompat,
    }
}

const fn capability_to_input(availability: InputCapabilityAvailability) -> InputCapabilityTruth {
    match availability {
        InputCapabilityAvailability::Available => InputCapabilityTruth::Available,
        InputCapabilityAvailability::Unavailable => InputCapabilityTruth::Unavailable,
        InputCapabilityAvailability::Unknown => InputCapabilityTruth::Unknown,
    }
}

const fn runtime_input_capability(available: bool) -> InputCapabilityAvailability {
    if available {
        InputCapabilityAvailability::Available
    } else {
        InputCapabilityAvailability::Unavailable
    }
}

fn aggregate_plan_acceleration<'a>(
    plans: impl IntoIterator<Item = &'a ResolvedMediaPlan>,
) -> Option<arcen_media::video::AcceleratorClass> {
    arcen_media::video::aggregate_encoder_backend(
        plans
            .into_iter()
            .map(|plan| Some(plan.backend.accelerator_class())),
    )
}

fn served_encoder_backend_label(
    primary: &ResolvedMediaPlan,
    aggregate: Option<arcen_media::video::AcceleratorClass>,
) -> String {
    if aggregate == Some(primary.backend.accelerator_class()) {
        primary.backend.ready_token().to_string()
    } else {
        aggregate
            .map_or("unknown", arcen_media::video::AcceleratorClass::token)
            .to_string()
    }
}

fn served_stream_pipeline(
    cfg: &HostConfig,
    primary: &ResolvedMediaPlan,
    aggregate: Option<arcen_media::video::AcceleratorClass>,
) -> arcen_protocol::messages::ServedStreamPipeline {
    arcen_media::video::served_pipeline(
        cfg.requested_pipeline,
        primary.video,
        primary.fps,
        cfg.requested_motion_priority(),
        arcen_media::video::ServedPipelineContext {
            backend: aggregate,
            exact_or_admin_override: cfg.codec_pinned
                || cfg.variant_pinned
                || cfg.requested_pipeline.is_none(),
        },
    )
}

fn served_pipeline_message(
    cfg: &HostConfig,
    primary: &ResolvedMediaPlan,
    aggregate: Option<arcen_media::video::AcceleratorClass>,
) -> ServedPipelineMsg {
    let message = ServedPipelineMsg::new(
        served_stream_pipeline(cfg, primary, aggregate),
        aggregate.map_or("unknown", arcen_media::video::AcceleratorClass::token),
        aggregate
            .is_none()
            .then_some("Windows encoder acceleration is unknown".to_string()),
    )
    .with_encoder(served_encoder_backend_label(primary, aggregate));
    if let Some(reason) = served_downgrade_reason(cfg) {
        ServedPipelineMsg {
            reason: Some(reason.to_owned()),
            ..message
        }
        .with_detail(arcen_protocol::messages::HDR_DISPLAY_UNSUPPORTED_DETAIL)
    } else {
        message
    }
}

/// This session's plan-time downgrade, the shared
/// [`arcen_media::video::AdmissionReason`] token that `served_pipeline` and
/// every display's applied media plan name: HDR served as Grading on displays
/// that offer none (`serve_hdr_request_as_grading`).
fn served_downgrade_reason(cfg: &HostConfig) -> Option<&'static str> {
    cfg.hdr_served_as_grading
        .then(|| arcen_media::video::AdmissionReason::HdrDisplayUnsupported.token())
}

/// The degradation every display of a multi-display hello names (#583):
/// the session's plan-time downgrade before the encoder set's frame-rate
/// step-down, by the shared precedence ([`arcen_media::session_degradation`]).
pub(crate) fn multi_monitor_degradation(
    cfg: &HostConfig,
    fps_stepdown: Option<&arcen_media::EncoderFpsStepdown>,
) -> Option<&'static str> {
    arcen_media::session_degradation(served_downgrade_reason(cfg), fps_stepdown)
}

fn qp_map_policy_for_capenc(
    cfg: &HostConfig,
    capenc: &CapencConfig,
) -> arcen_media::video::QpMapPolicy {
    let encoder = capenc.encoder.unwrap_or(cfg.encoder);
    // Only NVENC takes a QP map; the hardware MFT path has no delta-QP input.
    if matches!(
        encoder,
        arcen_media::video::EncoderRequest::SoftwareH264
            | arcen_media::video::EncoderRequest::MediaFoundationHardware
    ) {
        return arcen_media::video::QpMapPolicy::Off;
    }
    let video = arcen_media::VideoConfiguration {
        codec: crate::capenc::media_codec(capenc.codec),
        chroma: crate::capenc::media_chroma(capenc.chroma),
        bit_depth: capenc.bit_depth,
        range: capenc.color_range,
        matrix: capenc.color_matrix,
        primaries: capenc.color_primaries,
        transfer: capenc.transfer,
    };
    let served = arcen_media::video::served_pipeline(
        cfg.requested_pipeline,
        video,
        capenc.fps,
        capenc.motion_priority,
        arcen_media::video::ServedPipelineContext {
            backend: Some(arcen_media::video::AcceleratorClass::Hardware),
            exact_or_admin_override: cfg.codec_pinned
                || cfg.variant_pinned
                || cfg.requested_pipeline.is_none(),
        },
    );
    cfg.qp_map_policy_for_served(&served).unwrap_or(cfg.qp_map)
}

/// The session's frame rate as served: the resolved rate, lowered to what
/// the encoder admitted (`media_plan.fps`) and to the refresh the desktop
/// was applied at (Desktop Duplication and WGC deliver at most one frame per
/// composition), each with its reason.
fn served_frame_rate(
    cfg: &HostConfig,
    media_plan: &ResolvedMediaPlan,
    display: &DisplayReport,
) -> arcen_media::video::SessionFrameRate {
    // A multi-monitor session states its primary monitor's own rate (listed
    // first), each lowered to the refresh its display was applied at before
    // the encoder's admission is read.
    let resolved = match cfg.deck_monitor_refresh_hz.first() {
        Some((primary, _)) => Some(cfg.monitor_frame_rate(primary, cfg.fps)),
        None => cfg.frame_rate,
    }
    .map(|rate| match display.applied_refresh_hz {
        0 => rate,
        refresh => rate.narrow(refresh, arcen_media::video::FrameRateBasis::CaptureSource),
    });
    let rate = arcen_media::video::served_stream_rate(
        resolved,
        media_plan.fps,
        arcen_media::video::FrameRateBasis::Encoder,
    );
    if display.applied_refresh_hz > 0 {
        rate.narrow(
            display.applied_refresh_hz,
            arcen_media::video::FrameRateBasis::CaptureSource,
        )
    } else {
        rate
    }
}

fn build_server_hello_with_aggregate(
    cfg: &HostConfig,
    display: &DisplayReport,
    plan: &SessionDisplayPlan,
    windows_session: &WindowsSessionIdentity,
    agent_log_path: &str,
    media_plan: &ResolvedMediaPlan,
    aggregate_backend: Option<arcen_media::video::AcceleratorClass>,
    microphone_backend_available: bool,
    pen_available: bool,
    region_input_available: bool,
) -> ServerHelloMsg {
    let rect = display.desktop_rect;
    // Honest, all-or-nothing: the synthetic PT_PEN device either exists
    // (pressure/tilt/rotation/eraser/proximity all real, from the same
    // POINTER_PEN_INFO sample) or it does not (older Windows, Windows Ink
    // disabled, or CreateSyntheticPointerDevice failed) — see `PenInjector`.
    let pen_capability = if pen_available {
        InputCapabilityAvailability::Available
    } else {
        InputCapabilityAvailability::Unavailable
    };
    let display_capability = serde_json::json!({
        "requested": {
            "width": display.requested.width,
            "height": display.requested.height,
        },
        "applied": {
            "width": display.applied.width,
            "height": display.applied.height,
            "refresh_hz": display.applied_refresh_hz,
        },
        "original": {
            "width": display.original.width,
            "height": display.original.height,
            "refresh_hz": display.original_refresh_hz,
        },
        "exact": display.exact,
        "changed": display.changed,
        // `display_restore_pending` when an earlier session's displays could
        // not be put back (shared `display_note` words it for the Deck).
        "restore_notice": crate::display::restore_pending_notice(),
        "backend": display.backend,
        "restore_backend": display.restore_backend,
        "device_name": display.device_name,
        "selected_output_index": cfg.output_index,
        "capture_output_index": display.capture_output_index,
        "resize": display_resize_capability(display, plan.exact_display_limit.as_ref()),
        "degradation": display_plan_degradation_capability(plan),
        "exact_unavailable": plan.exact_display_limit.as_ref().map(|limit| serde_json::json!({
            "reason": limit.reason,
            "explanation": limit.explanation,
        })),
        "desktop_coordinates": {
            "left": rect.left,
            "top": rect.top,
            "width": rect.width,
            "height": rect.height,
        },
        "effective_display_scale": {
            "source": "GetDpiForMonitor(MDT_EFFECTIVE_DPI)",
            "baseline_dpi": 96,
            "monitors": display.effective_scale_reports,
        },
    });
    ServerHelloMsg {
        msg_type: SERVER_HELLO.to_string(),
        server_name: SERVER_NAME.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        os_user: String::new(),
        session_id: String::new(),
        session_type: String::new(),
        platform: arcen_protocol::messages::HostPlatform::Windows
            .token()
            .map(str::to_owned),
        desktop: String::new(),
        screen_width: display.applied.width,
        screen_height: display.applied.height,
        // The applied host layout, one entry per planned client monitor, keyed
        // back to the client's monitor ids (ClientMonitor field names).
        monitors: plan
            .monitors
            .iter()
            .map(|monitor| {
                serde_json::json!({
                    "id": monitor.client_monitor_id,
                    "x": rect.left,
                    "y": rect.top,
                    "width_px": display.applied.width,
                    "height_px": display.applied.height,
                    "refresh_hz": display.applied_refresh_hz,
                    "scale": monitor.request.scale,
                    "is_primary": monitor.is_primary,
                    "name": monitor.name,
                    "device_name": display.device_name,
                    "capture_output_index": display.capture_output_index,
                })
            })
            .collect(),
        supports_h264: media_plan.supports_h264(),
        supports_h265: media_plan.supports_h265(),
        supports_av1: media_plan.supports_av1(),
        supports_yuv444: media_plan.supports_yuv444(),
        supports_audio: cfg.audio_enabled,
        audio_output: cfg
            .audio_enabled
            .then(|| AudioPolicy::configured(true, cfg.audio_compressed).capabilities()),
        microphone_input: MicrophonePolicy {
            operator_enabled: cfg.microphone_input_enabled,
            backend_available: microphone_backend_available,
            codecs: arcen_media::audio::MicrophoneCodecAvailability {
                opus: true,
                pcm: true,
            },
        }
        .capabilities(),
        supports_pen: false,
        // Windows has no raw-HID backend; this is the unrelated, unimplemented
        // experimental raw-HID surface, not the typed pen backend below.
        experimental_raw_hid: false,
        // Native tablet: the Pier reads a bridged pen itself and injects it
        // through the Windows Ink pen device (`bridged_tablet`), so it is
        // offered exactly when that device exists. A Deck captures its
        // tablet only for a host that says so.
        usb_hard_v1: pen_available,
        supports_display_update: windows_display_update_supported(display),
        requires_auth: true,
        encoder_backend: served_encoder_backend_label(media_plan, aggregate_backend),
        // Declared by the backend rather than guessed by the client from the
        // token above. Additive metadata only; encoder selection is unchanged.
        encoder_class: aggregate_backend
            .map_or("unknown", arcen_media::video::AcceleratorClass::token)
            .to_string(),
        available_encoders: BTreeMap::new(),
        codec: media_plan.codec_token().to_string(),
        active_pipeline: Some(served_stream_pipeline(cfg, media_plan, aggregate_backend)),
        stream_rate: Some(served_frame_rate(cfg, media_plan, display).wire()),
        color_caps: ServerColorCaps {
            // Backend capability -- what this resolved backend *could*
            // serve -- not what is currently active; `active_*` below
            // carries the currently active truth. Previously hardcoded
            // `false`/`false` for every host, which made these decorative.
            main10: media_plan.supports_main10(),
            main12: media_plan.bit_depths.contains(BitDepth::Twelve),
            chroma_422: media_plan
                .chroma
                .contains(arcen_media::ChromaSubsampling::Yuv422),
            chroma_444: media_plan.supports_yuv444(),
            full_range: media_plan.supports_full_range(),
            // Identity-matrix encode capability is a static per-backend
            // contract fact, not something the per-GPU probe narrows (see
            // `EncoderBackend::contract`'s doc: whether the *result*
            // survives a client decoder is a separate, measured
            // probe-matrix question).
            identity_matrix: media_plan.backend.contract().identity_matrix,
            active_bit_depth: media_plan.bit_depth_token().to_string(),
            active_range: media_plan.range_token().to_string(),
            active_matrix: media_plan.matrix_token().to_string(),
            active_primaries: media_plan.primaries_token().to_string(),
            active_transfer: media_plan.transfer_token().to_string(),
            advertised_pix_fmt: media_plan.chroma_token().to_string(),
            negotiated_state: "host_authoritative".to_string(),
        },
        input_protocol_version: INPUT_PROTOCOL_VERSION,
        input_capabilities: InputCapabilitiesMsg {
            absolute_pointer: InputCapabilityAvailability::Available,
            relative_pointer: InputCapabilityAvailability::Available,
            host_cursor: InputCapabilityAvailability::Available,
            region_input: runtime_input_capability(region_input_available),
            // A pinch zooms as Control + wheel (shared `gesture_fallback`).
            gestures: InputCapabilityAvailability::Available,
            pen: pen_capability,
            pen_pressure: pen_capability,
            pen_tilt: pen_capability,
            pen_rotation: pen_capability,
            pen_eraser: pen_capability,
            pen_proximity: pen_capability,
            pen_barrel_buttons: pen_capability,
            // Bit 0 the Windows Ink barrel (right click), bit 1 a middle
            // click (input.rs `pen_ink_flags`, `PenInjector::middle_click`).
            pen_button_actions: pen_capability,
            // Committed text is typed by key where the foreground layout
            // provably has the character, else as Unicode packets, so any
            // character is typeable (input.rs `text_commit`).
            text_commit: InputCapabilityAvailability::Available,
            text_commit_unicode: InputCapabilityAvailability::Available,
            // AltGr and the ISO key are injected as their own scan codes.
            extended_keys: InputCapabilityAvailability::Available,
            // A Windows key used only with the pointer is masked on release
            // (input.rs `MetaReleaseMask`), so it never opens Start.
            meta_pointer_mask: InputCapabilityAvailability::Available,
            // Insert, Print, Scroll Lock, Pause, Menu (VK_APPS) and
            // F13-F24 (VK_F13..VK_F24), from the shared PC-key table.
            pc_keys: arcen_input::keyboard::host_keys::advertised_pc_keys(
                arcen_protocol::messages::HostPlatform::Windows,
            ),
            // Each lock is set from GetKeyState before the key, a lock key's
            // own lock only after its release (input.rs `key_event`).
            lock_states: InputCapabilityAvailability::Available,
        },
        tablet_mode_capabilities: TabletModeCapabilitiesMsg {
            local_termination: pen_capability,
            usb_tablet_bridge: pen_capability,
            disabled_mouse_compat: InputCapabilityAvailability::Available,
        },
        clipboard: Some(crate::clipboard::policy_message(cfg.clipboard_policy)),
        device_capabilities: BTreeMap::from([
            ("display_resolution".to_string(), display_capability),
            (
                "windows_session".to_string(),
                serde_json::json!({
                    "session_id": windows_session.session_id,
                    "user": windows_session.user,
                    "domain": windows_session.domain,
                    "account": windows_session.account_name(),
                    "state": windows_session.state,
                    "launch_backend": windows_session.launch_backend,
                    "creation_policy": "existing-session-only",
                    "desktop": r"winsta0\default",
                    "agent_log": agent_log_path,
                }),
            ),
            (
                "input".to_string(),
                serde_json::json!({
                    "available": true,
                    "backend": "sendinput",
                    "selected_output_index": display.capture_output_index,
                    "pen_backend": if pen_available { "synthetic_pointer" } else { "unavailable" },
                }),
            ),
        ]),
        negotiated_transport: None, // set from the active socket before transmission
        lossless_refine: None,
        canvas: None,
        // Pinned deskside refused any desk it could not make private before
        // this hello; desk privacy's state says what was kept and what fell
        // short (shared `DeskPrivacyState`).
        desk_privacy: Some(
            crate::deskside::desk_privacy_hello_status()
                .unwrap_or(arcen_session::console_session::desk_privacy::DeskPrivacyStatus::Blanked)
                .token()
                .to_owned(),
        ),
        // This host takes wheel notches only, and always serves a signed-in
        // desktop: never a login window that sign-in replaces.
        precise_scroll_v1: true,
        login_window: false,
    }
    .with_build_identity(windows_build_identity())
}

pub(crate) fn windows_build_identity() -> arcen_protocol::messages::BuildIdentityMsg {
    arcen_protocol::build_identity::this_build("arcen-pier-windows", env!("CARGO_PKG_VERSION"))
}

async fn authenticate_with_deadline<F, T>(
    timeout: Duration,
    auth: F,
) -> Result<T, crate::auth::CheckError>
where
    F: std::future::Future<Output = Result<T, crate::auth::CheckError>>,
{
    tokio::time::timeout(timeout, auth)
        .await
        .map_err(|_| crate::auth::CheckError::unavailable("Windows authentication timed out"))?
}

trait ManagedAudioCapture: Send {
    fn telemetry(&self) -> AudioTelemetrySnapshot;
    fn telemetry_handle(&self) -> Arc<AudioTelemetry>;
    async fn shutdown(&mut self);
}

impl ManagedAudioCapture for AudioCapture {
    fn telemetry(&self) -> AudioTelemetrySnapshot {
        AudioCapture::telemetry(self)
    }

    fn telemetry_handle(&self) -> Arc<AudioTelemetry> {
        AudioCapture::telemetry_handle(self)
    }

    async fn shutdown(&mut self) {
        AudioCapture::shutdown(self).await;
    }
}

trait AudioCaptureFactory {
    type Capture: ManagedAudioCapture;

    fn start(&mut self, queue: Arc<LatestQueue<AudioPacket>>) -> Result<Self::Capture, String>;
}

struct WasapiCaptureFactory;

impl AudioCaptureFactory for WasapiCaptureFactory {
    type Capture = AudioCapture;

    fn start(&mut self, queue: Arc<LatestQueue<AudioPacket>>) -> Result<Self::Capture, String> {
        AudioCapture::start(queue)
    }
}

struct AudioSendState {
    enabled: AtomicBool,
    telemetry: RwLock<Option<Arc<AudioTelemetry>>>,
    stream: RwLock<ResolvedAudioStream>,
    generation: AtomicU64,
    encode_failures: AtomicU64,
    codec_failed: AtomicBool,
    codec_failure_notify: Notify,
}

impl Default for AudioSendState {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            telemetry: RwLock::new(None),
            stream: RwLock::new(ResolvedAudioStream::disabled(
                AudioProtocolMode::Legacy,
                arcen_protocol::messages::AudioStreamReason::NotNegotiated,
            )),
            generation: AtomicU64::new(0),
            encode_failures: AtomicU64::new(0),
            codec_failed: AtomicBool::new(false),
            codec_failure_notify: Notify::new(),
        }
    }
}

impl AudioSendState {
    fn activate(&self, telemetry: Arc<AudioTelemetry>, stream: ResolvedAudioStream) {
        *self
            .telemetry
            .write()
            .expect("audio telemetry lock poisoned") = Some(telemetry);
        self.set_stream(stream);
        self.enabled.store(true, Ordering::Release);
    }

    fn deactivate(&self) {
        self.enabled.store(false, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        *self
            .telemetry
            .write()
            .expect("audio telemetry lock poisoned") = None;
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn telemetry(&self) -> Option<Arc<AudioTelemetry>> {
        self.telemetry
            .read()
            .expect("audio telemetry lock poisoned")
            .clone()
    }

    fn set_stream(&self, stream: ResolvedAudioStream) {
        *self.stream.write().expect("audio stream lock poisoned") = stream;
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn stream(&self) -> (u64, ResolvedAudioStream) {
        (
            self.generation.load(Ordering::Acquire),
            *self.stream.read().expect("audio stream lock poisoned"),
        )
    }

    fn record_encode_failure(&self) {
        self.encode_failures.fetch_add(1, Ordering::Relaxed);
    }

    fn report_codec_failure(&self) {
        self.codec_failed.store(true, Ordering::Release);
        self.codec_failure_notify.notify_one();
    }

    async fn wait_for_codec_failure(&self) {
        loop {
            if self.codec_failed.swap(false, Ordering::AcqRel) {
                return;
            }
            self.codec_failure_notify.notified().await;
        }
    }
}

struct AudioRuntime<F: AudioCaptureFactory> {
    audio: AttachmentAudio,
    client_enabled: bool,
    bitrate_kbps: u32,
    queue: Arc<LatestQueue<AudioPacket>>,
    send_state: Arc<AudioSendState>,
    factory: F,
    capture: Option<F::Capture>,
}

impl AudioRuntime<WasapiCaptureFactory> {
    async fn start(audio: AttachmentAudio, queue: Arc<LatestQueue<AudioPacket>>) -> Self {
        let client_enabled = audio.enabled;
        let bitrate_kbps = audio.bitrate_kbps;
        let mut runtime = Self::with_audio(audio, queue, WasapiCaptureFactory);
        runtime
            .set_quality(client_enabled, bitrate_kbps, None)
            .await
            .expect("initial audio negotiation has no writer barrier");
        runtime
    }
}

impl<F: AudioCaptureFactory> AudioRuntime<F> {
    fn with_factory(host_enabled: bool, queue: Arc<LatestQueue<AudioPacket>>, factory: F) -> Self {
        Self::with_audio(
            AttachmentAudio {
                policy: AudioPolicy::configured(host_enabled, false),
                peer: None,
                enabled: false,
                bitrate_kbps: 128,
            },
            queue,
            factory,
        )
    }

    fn with_audio(
        audio: AttachmentAudio,
        queue: Arc<LatestQueue<AudioPacket>>,
        factory: F,
    ) -> Self {
        Self {
            audio,
            client_enabled: false,
            bitrate_kbps: 128,
            queue,
            send_state: Arc::new(AudioSendState::default()),
            factory,
            capture: None,
        }
    }

    fn send_state(&self) -> Arc<AudioSendState> {
        Arc::clone(&self.send_state)
    }

    fn telemetry(&self) -> Option<AudioTelemetrySnapshot> {
        self.capture.as_ref().map(ManagedAudioCapture::telemetry)
    }

    async fn set_client_enabled(
        &mut self,
        client_enabled: bool,
        writer_control: Option<&mpsc::Sender<WriterControl>>,
    ) -> Result<(), String> {
        self.set_quality(client_enabled, self.bitrate_kbps, writer_control)
            .await
    }

    async fn set_quality(
        &mut self,
        client_enabled: bool,
        bitrate_kbps: u32,
        writer_control: Option<&mpsc::Sender<WriterControl>>,
    ) -> Result<(), String> {
        let was_client_enabled = self.client_enabled;
        self.client_enabled = client_enabled;
        self.bitrate_kbps = bitrate_kbps;
        let stream = self.audio.update(client_enabled, bitrate_kbps);
        let should_capture = stream.is_enabled();

        if should_capture {
            if self.capture.is_some() {
                self.send_state.set_stream(stream);
                return Ok(());
            }
            self.queue.clear();
            match self.factory.start(Arc::clone(&self.queue)) {
                Ok(capture) => {
                    self.send_state.activate(capture.telemetry_handle(), stream);
                    self.capture = Some(capture);
                    tracing::info!(
                        target: AUDIO,
                        host_enabled = self.audio.policy.is_enabled(),
                        client_enabled,
                        "WASAPI capture started after audio negotiation"
                    );
                }
                Err(error) => {
                    self.send_state.deactivate();
                    tracing::warn!(target: AUDIO, %error, "WASAPI capture did not start");
                }
            }
            return Ok(());
        }

        let was_sending = self.send_state.is_enabled();
        self.send_state.deactivate();
        let barrier_result = if was_sending {
            if let Some(control) = writer_control {
                writer_audio_barrier(control).await
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };
        if let Some(mut capture) = self.capture.take() {
            capture.shutdown().await;
            tracing::info!(
                target: AUDIO,
                host_enabled = self.audio.policy.is_enabled(),
                client_enabled,
                "WASAPI capture stopped after audio negotiation"
            );
        } else if was_client_enabled != client_enabled {
            tracing::info!(
                target: AUDIO,
                host_enabled = self.audio.policy.is_enabled(),
                client_enabled,
                "WASAPI capture remains disabled by audio negotiation"
            );
        }
        self.queue.clear();
        barrier_result
    }

    async fn shutdown(&mut self, writer_control: &mpsc::Sender<WriterControl>) {
        if let Err(error) = self.set_client_enabled(false, Some(writer_control)).await {
            if is_expected_shutdown_barrier_error(&error) {
                tracing::info!(
                    target: AUDIO,
                    %error,
                    "audio writer barrier skipped during normal shutdown"
                );
            } else {
                tracing::warn!(target: AUDIO, %error, "audio writer barrier failed during shutdown");
            }
        }
    }

    async fn recover_after_codec_failure(
        &mut self,
        writer_control: &mpsc::Sender<WriterControl>,
    ) -> Result<(), String> {
        let current = self.audio.resolve();
        let fallback_policy = self.audio.policy.without_opus();
        let fallback = fallback_policy.resolve(self.audio.peer.as_ref(), self.client_enabled);
        if current.codec == Some(AudioCodec::Opus) && fallback.codec == Some(AudioCodec::Pcm) {
            tracing::warn!(
                target: AUDIO,
                from_codec = ?current.codec,
                to_codec = ?fallback.codec,
                "Opus runtime failure detected; falling back to PCM"
            );
            self.audio.policy = fallback_policy;
            self.send_state.set_stream(fallback);
            self.queue.clear();
            if let Some(result) = fallback.result() {
                writer_audio_result_barrier(writer_control, result).await?;
            }
            return Ok(());
        }
        self.stop_after_codec_failure().await;
        if let Some(result) = ResolvedAudioStream::disabled(
            current.mode,
            arcen_protocol::messages::AudioStreamReason::CodecFailure,
        )
        .result()
        {
            writer_audio_result_barrier(writer_control, result).await?;
        }
        Ok(())
    }

    async fn stop_after_codec_failure(&mut self) {
        tracing::warn!(
            target: AUDIO,
            "audio codec disabled after repeated failures; no PCM fallback available"
        );
        self.client_enabled = false;
        self.audio.enabled = false;
        self.send_state.deactivate();
        if let Some(mut capture) = self.capture.take() {
            capture.shutdown().await;
        }
        self.queue.clear();
    }
}

impl<F: AudioCaptureFactory> Drop for AudioRuntime<F> {
    fn drop(&mut self) {
        self.send_state.deactivate();
        self.queue.clear();
    }
}

async fn writer_audio_barrier(control: &mpsc::Sender<WriterControl>) -> Result<(), String> {
    let (ack_tx, ack_rx) = oneshot::channel();
    tokio::time::timeout(
        WS_WRITE_TIMEOUT,
        control.send(WriterControl::AudioBarrier(ack_tx)),
    )
    .await
    .map_err(|_| "audio writer barrier enqueue timed out".to_string())?
    .map_err(|_| "outbound writer closed before audio barrier".to_string())?;
    tokio::time::timeout(WS_WRITE_TIMEOUT, ack_rx)
        .await
        .map_err(|_| "audio writer barrier timed out".to_string())?
        .map_err(|_| "outbound writer dropped audio barrier".to_string())
}

fn is_expected_shutdown_barrier_error(error: &str) -> bool {
    matches!(
        error,
        "outbound writer closed before audio barrier" | "outbound writer dropped audio barrier"
    )
}

async fn send_display_update_result(
    control: &mpsc::Sender<WriterControl>,
    result: DisplayUpdateResultMsg,
) -> Result<(), String> {
    let text = serde_json::to_string(&result)
        .map_err(|error| format!("serialize display_update_result: {error}"))?;
    tokio::time::timeout(
        WS_WRITE_TIMEOUT,
        control.send(WriterControl::Message(Message::Text(text.into()))),
    )
    .await
    .map_err(|_| "timed out queueing display_update_result".to_string())?
    .map_err(|_| "outbound writer closed before display_update_result".to_string())?;
    writer_audio_barrier(control).await
}

async fn send_served_pipeline_update(
    control: &mpsc::Sender<WriterControl>,
    cfg: &HostConfig,
    primary: &ResolvedMediaPlan,
    aggregate: Option<arcen_media::video::AcceleratorClass>,
) -> Result<(), String> {
    let text = serde_json::to_string(&served_pipeline_message(cfg, primary, aggregate))
        .map_err(|error| format!("serialize served_pipeline: {error}"))?;
    tokio::time::timeout(
        WS_WRITE_TIMEOUT,
        control.send(WriterControl::Message(Message::Text(text.into()))),
    )
    .await
    .map_err(|_| "timed out queueing served_pipeline".to_string())?
    .map_err(|_| "outbound writer closed before served_pipeline".to_string())?;
    writer_audio_barrier(control).await
}

/// Tells the Deck the desk's privacy when it changed since it was last
/// told (`desk_privacy_update`), logging the change once: a best-effort
/// desk that fell short, or was proved private again. A status the full
/// writer queue did not take stays pending and is sent at the next try
/// (the next alarm or health tick).
fn tell_desk_privacy(control: &mpsc::Sender<WriterControl>) {
    let Some(status) = crate::deskside::desk_privacy_pending() else {
        return;
    };
    let Ok(text) = serde_json::to_string(&arcen_protocol::messages::DeskPrivacyUpdateMsg::new(
        status.token(),
    )) else {
        return;
    };
    if control
        .try_send(WriterControl::Message(Message::Text(text.into())))
        .is_err()
    {
        tracing::debug!(target: SESSION, status = status.token(), "desk_privacy_update not queued; retried at the next tick");
        return;
    }
    crate::deskside::desk_privacy_told(status);
    if status.is_warning() {
        tracing::warn!(target: SESSION, status = status.token(), "desk privacy: the desk is no longer fully private; the Deck is told");
    } else {
        tracing::info!(target: SESSION, status = status.token(), "desk privacy: the Deck is told the desk's state");
    }
}

async fn writer_audio_result_barrier(
    control: &mpsc::Sender<WriterControl>,
    result: AudioStreamResultMsg,
) -> Result<(), String> {
    let text = serde_json::to_string(&result)
        .map_err(|error| format!("serialize audio result: {error}"))?;
    tokio::time::timeout(
        WS_WRITE_TIMEOUT,
        control.send(WriterControl::Message(Message::Text(text.into()))),
    )
    .await
    .map_err(|_| "timed out queueing audio result".to_string())?
    .map_err(|_| "outbound writer closed before audio result".to_string())?;
    writer_audio_barrier(control).await
}

#[allow(clippy::too_many_arguments)]
struct AttachmentRun<S> {
    ws: WebSocketStream<S>,
    detached: bool,
    result: Result<(), AttachmentError>,
    sent_frames: u64,
    dropped_frames: u64,
}

struct PreparedAttachmentMedia {
    injector: Injector,
    /// `None` when the digitizer device could not be created (older Windows,
    /// Windows Ink unavailable, or transient API failure) — the attachment
    /// still proceeds mouse-only; see `create_pen_injector`.
    pen: Option<PenInjector>,
    /// Present only for a committed multi-monitor topology. Legacy
    /// single-monitor pointer messages remain isolated in `input.rs`.
    region_input: Option<RegionInputAdapter>,
    video: PreparedVideo,
}

impl PreparedAttachmentMedia {
    fn into_single(self) -> Option<(Injector, Option<PenInjector>, PreparedVideoPipeline)> {
        if self.region_input.is_some() {
            return None;
        }
        match self.video {
            PreparedVideo::Single(pipeline) => Some((self.injector, self.pen, pipeline)),
            PreparedVideo::Multi { .. } => None,
        }
    }
}

struct PreparedVideoPipeline {
    monitor_id: u16,
    capenc: Capenc,
    frames: Arc<VideoQueue<crate::capenc::EncodedFrame>>,
    initial_frame: Option<crate::capenc::EncodedFrame>,
    plan: ResolvedMediaPlan,
    qp_map: arcen_media::video::QpMapPolicy,
}

enum PreparedVideo {
    Single(PreparedVideoPipeline),
    Multi {
        pipelines: Vec<PreparedVideoPipeline>,
        capability: ServerMultiMonitorMsg,
    },
}

impl PreparedVideo {
    fn primary_plan(&self) -> ResolvedMediaPlan {
        match self {
            Self::Single(pipeline) => pipeline.plan,
            Self::Multi { pipelines, .. } => {
                pipelines
                    .first()
                    .expect("multi-monitor media has a primary pipeline")
                    .plan
            }
        }
    }

    fn aggregate_accelerator_class(&self) -> Option<arcen_media::video::AcceleratorClass> {
        aggregate_plan_acceleration(self.pipelines().iter().map(|pipeline| &pipeline.plan))
    }

    fn primary_pipeline_telemetry(&self) -> crate::capenc::PipelineTelemetrySnapshot {
        match self {
            Self::Single(pipeline) => pipeline.capenc.pipeline_telemetry(),
            Self::Multi { pipelines, .. } => pipelines
                .first()
                .expect("multi-monitor media has a primary pipeline")
                .capenc
                .pipeline_telemetry(),
        }
    }

    /// What every pipeline proved about its content over the health window,
    /// each output owing at most the rate it is served at (`session_fps`
    /// for a single display, which the governor may lower), and the
    /// window's whole target (`arcen_telemetry::outputs_content`): the sent
    /// count spans every output, so each one is judged on its own capenc's
    /// evidence and rate.
    ///
    /// Also returns each multi-monitor pipeline's own evidence (monitor,
    /// served rate, proven content rate) for its line in `health_stats`.
    fn take_content(
        &self,
        session_fps: u32,
    ) -> (
        arcen_telemetry::OutputsContent,
        Vec<(u16, u32, Option<u32>)>,
    ) {
        let single = matches!(self, Self::Single(_));
        let outputs: Vec<(u16, u32, Option<u32>)> = self
            .pipelines()
            .iter()
            .map(|pipeline| {
                let target = if single {
                    session_fps
                } else {
                    pipeline.plan.fps
                };
                (
                    pipeline.monitor_id,
                    target.max(1),
                    pipeline.capenc.take_content_fps(),
                )
            })
            .collect();
        (
            arcen_telemetry::outputs_content(
                outputs
                    .iter()
                    .map(|(_, target, content)| (*target, *content)),
            ),
            if single { Vec::new() } else { outputs },
        )
    }

    fn primary_pipeline_qp_map(&self) -> arcen_media::video::QpMapPolicy {
        match self {
            Self::Single(pipeline) => pipeline.qp_map,
            Self::Multi { pipelines, .. } => {
                pipelines
                    .first()
                    .expect("multi-monitor media has a primary pipeline")
                    .qp_map
            }
        }
    }

    fn multi_capability(&self) -> Option<&ServerMultiMonitorMsg> {
        match self {
            Self::Single(_) => None,
            Self::Multi { capability, .. } => Some(capability),
        }
    }

    fn is_multi_monitor(&self) -> bool {
        matches!(self, Self::Multi { .. })
    }

    fn region_stream_identity(&self, monitor_id: u16) -> Result<(u64, u64), String> {
        let Self::Multi { capability, .. } = self else {
            return if monitor_id == 0 {
                Ok((0, 0))
            } else {
                Err(format!(
                    "single-monitor pipeline produced region frame for monitor {monitor_id}"
                ))
            };
        };
        let topology = capability
            .applied_topology()
            .ok_or_else(|| "multi-monitor pipeline has no applied topology".to_string())?;
        topology
            .monitors()
            .iter()
            .find(|monitor| monitor.session_monitor_id == monitor_id)
            .map(|monitor| {
                (
                    topology.topology_generation(),
                    monitor.media_plan.stream_epoch,
                )
            })
            .ok_or_else(|| {
                format!("multi-monitor pipeline produced unadvertised monitor {monitor_id}")
            })
    }

    fn pipelines(&self) -> &[PreparedVideoPipeline] {
        match self {
            Self::Single(pipeline) => std::slice::from_ref(pipeline),
            Self::Multi { pipelines, .. } => pipelines,
        }
    }

    fn single_mut(&mut self) -> Option<&mut PreparedVideoPipeline> {
        match self {
            Self::Single(pipeline) => Some(pipeline),
            Self::Multi { .. } => None,
        }
    }

    fn request_keyframe_all(&self, reason: &'static str) {
        for pipeline in self.pipelines() {
            let _ = pipeline.capenc.request_keyframe(reason);
        }
    }

    /// The exact-still-image plan of this attachment (ADR 0016): what the
    /// capture was started with, checked against the stream it serves.
    /// Several displays are never refined (first slice).
    fn refine_plan(&self, cfg: &HostConfig) -> arcen_media::refine::RefinePlan {
        let Self::Single(pipeline) = self else {
            return arcen_media::refine::RefinePlan::Off(
                arcen_media::refine::RefineOffReason::MultiMonitor,
            );
        };
        let started = pipeline.capenc.refine_plan();
        if !started.is_on() {
            return started;
        }
        let video = pipeline.plan.video;
        arcen_media::refine::plan_for_capture(
            crate::capenc::REFINE_COMPILED,
            cfg.lossless_refinement,
            cfg.deck_refine.as_ref(),
            arcen_media::refine::CaptureRefineFacts {
                depth: video.bit_depth,
                chroma: video.chroma,
                transfer: video.transfer,
                primaries: video.primaries,
                source: match video.bit_depth {
                    BitDepth::Eight => arcen_media::refine::RefineSourceKind::GpuOnly,
                    BitDepth::Ten | BitDepth::Twelve => {
                        arcen_media::refine::RefineSourceKind::CpuRgb
                    }
                },
                single_monitor: true,
            },
        )
    }

    /// The refine-lane records of a refining single-display capture, for
    /// the attachment's writer.
    fn take_refine_lane(&mut self) -> Option<mpsc::Receiver<Vec<u8>>> {
        match self {
            Self::Single(pipeline) => pipeline.capenc.take_refine_lane(),
            Self::Multi { .. } => None,
        }
    }

    /// A Deck refinement control for the refining capture.
    fn request_refine(&self, command: arcen_media::capenc_control::CapencControlCommand) {
        for pipeline in self.pipelines() {
            pipeline.capenc.request_refine(command);
        }
    }

    /// The canvas plan of this attachment (ADR 0028): what the capture was
    /// started with. Several displays get no canvas yet.
    fn canvas_plan(&self) -> arcen_media::canvas::serve::CanvasServePlan {
        match self {
            Self::Single(pipeline) => pipeline.capenc.canvas_plan().clone(),
            _ => arcen_media::canvas::serve::multi_monitor_off(),
        }
    }

    /// The agent applied pointer or pen input at normalised `(x, y)`: the
    /// canvas's input priority (ADR 0028 §11). A single display only, the
    /// one a canvas serves.
    fn note_canvas_input(&self, x: f64, y: f64) {
        if let Self::Single(pipeline) = self {
            pipeline.capenc.note_canvas_input(x, y);
        }
    }

    /// A Deck canvas control for the capture that serves the canvas.
    fn request_canvas(&self, command: arcen_media::capenc_control::CapencControlCommand) {
        for pipeline in self.pipelines() {
            pipeline.capenc.request_canvas(command);
        }
    }

    fn request_keyframe(&self, monitor_id: u16, reason: &'static str) -> bool {
        self.pipelines()
            .iter()
            .find(|pipeline| pipeline.monitor_id == monitor_id)
            .is_some_and(|pipeline| pipeline.capenc.request_keyframe(reason))
    }

    fn request_bitrate_all(&self, bps: u64) -> bool {
        let mut any = false;
        for pipeline in self.pipelines() {
            any |= pipeline.capenc.bitrate().request(bps);
        }
        any
    }

    fn close_frames(&self) {
        for pipeline in self.pipelines() {
            pipeline.frames.close();
        }
    }

    async fn shutdown(&mut self) {
        match self {
            Self::Single(pipeline) => pipeline.capenc.shutdown().await,
            Self::Multi { pipelines, .. } => {
                for pipeline in pipelines {
                    pipeline.capenc.shutdown().await;
                }
            }
        }
    }
}

enum RoutedFrameEvent {
    Frame {
        monitor_id: u16,
        plan: ResolvedMediaPlan,
        frame: crate::capenc::EncodedFrame,
        idr: crate::capenc::IdrRequester,
        ack: oneshot::Sender<()>,
    },
    Closed(u16),
}

struct RoutedFrameIngress {
    receiver: mpsc::Receiver<RoutedFrameEvent>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl RoutedFrameIngress {
    /// Routes every pipeline's frames to the attachment loop. A delta frame
    /// first waits for room in its monitor's outbound queue (the shared
    /// `OutboundVideoRecord::room_wait`: an access unit at most
    /// `VIDEO_ROOM_WAIT`, a canvas frame until there is room), which refuses
    /// room once its oldest frames are older than the shared backlog budget
    /// or hold its byte budget: like the Linux frame pump, the router then
    /// stops taking frames, the engine stalls on its pipe, and its next
    /// capture is the current screen (a canvas merges the damage it held).
    /// Keyframes and canvas resets never wait.
    fn start(video: &PreparedVideo, outbound: &Arc<OutboundVideoMux>) -> Self {
        let pipelines = video.pipelines();
        let (sender, receiver) = mpsc::channel(pipelines.len().max(1));
        let mut tasks = Vec::with_capacity(pipelines.len());
        for pipeline in pipelines {
            outbound.apply_backlog_budget(pipeline.monitor_id, pipeline.plan.fps);
            let sender = sender.clone();
            let outbound = Arc::clone(outbound);
            let frames = Arc::clone(&pipeline.frames);
            let monitor_id = pipeline.monitor_id;
            let plan = pipeline.plan;
            let idr = pipeline.capenc.idr();
            let initial_frame = pipeline.initial_frame.clone();
            tasks.push(tokio::spawn(async move {
                if let Some(frame) = initial_frame {
                    let (ack, acknowledged) = oneshot::channel();
                    if sender
                        .send(RoutedFrameEvent::Frame {
                            monitor_id,
                            plan,
                            frame,
                            idr: idr.clone(),
                            ack,
                        })
                        .await
                        .is_err()
                        || acknowledged.await.is_err()
                    {
                        return;
                    }
                }
                loop {
                    let Some(frame) = frames.pop().await else {
                        let _ = sender.send(RoutedFrameEvent::Closed(monitor_id)).await;
                        break;
                    };
                    if !crate::latest::video_backlog_legacy() {
                        outbound
                            .wait_for_record_room(
                                monitor_id,
                                arcen_media::video::OutboundVideoRecord::new(
                                    frame.canvas,
                                    frame.keyframe,
                                ),
                            )
                            .await;
                    }
                    let (ack, acknowledged) = oneshot::channel();
                    if sender
                        .send(RoutedFrameEvent::Frame {
                            monitor_id,
                            plan,
                            frame,
                            idr: idr.clone(),
                            ack,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if acknowledged.await.is_err() {
                        break;
                    }
                }
            }));
        }
        drop(sender);
        Self { receiver, tasks }
    }

    async fn pop(&mut self) -> Option<RoutedFrameEvent> {
        self.receiver.recv().await
    }
}

impl Drop for RoutedFrameIngress {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Probes and creates the synthetic `PT_PEN` pointer device for the selected
/// output. This call is itself the honest Windows-version/API-availability
/// probe required before `ServerHello`: on success the exact same device is
/// kept for the whole attachment (no throw-away probe-then-destroy cycle);
/// on failure, pen is logged as unavailable and mouse input is unaffected.
fn create_pen_injector(
    output_index: u32,
    expected_output: crate::display::DesktopRect,
    session_log_id: &CorrelationId,
) -> Option<PenInjector> {
    match PenInjector::new(output_index, expected_output) {
        Ok(pen) => {
            tracing::info!(
                target: INPUT,
                sid = %session_log_id,
                output_index,
                "synthetic pen pointer device available"
            );
            Some(pen)
        }
        Err(error) => {
            tracing::info!(
                target: INPUT,
                sid = %session_log_id,
                output_index,
                %error,
                "synthetic pen pointer device unavailable; mouse fallback retained"
            );
            None
        }
    }
}

fn next_adaptive_nvenc_codec(config: &HostConfig) -> Option<VideoCodec> {
    if config.video_selection != arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance
    {
        return None;
    }
    let current = crate::capenc::media_codec(config.codec);
    let ladder = arcen_media::video::adaptive_codec_ladder(current);
    let next = ladder
        .iter()
        .position(|codec| *codec == current)
        .and_then(|index| ladder.get(index + 1))
        .copied()?;
    Some(crate::capenc::protocol_codec(next))
}

async fn prepare_attachment_media(
    cfg: &HostConfig,
    mut display_encoder: arcen_media::video::EncoderRequest,
    display: &mut DisplayLease,
    cursor_mode: CursorMode,
    session_log_id: &CorrelationId,
    deskside_capture_binding: Option<StateFingerprint>,
    allow_geometry_retarget: bool,
) -> Result<(PreparedAttachmentMedia, arcen_media::video::EncoderRequest), String> {
    let mut attempt_cfg = cfg.clone();
    loop {
        let display_report = display.report();
        let resolved_output = validate_held_output(&attempt_cfg, display_encoder, display_report)?;
        if let Some(binding) = deskside_capture_binding {
            crate::deskside::verify_protected(&cfg.deskside, &cfg.output_selector, binding)?;
        }
        let (injector, mut config, ()) = start_capture_after_display(
            &attempt_cfg,
            display_report,
            &resolved_output,
            cursor_mode,
            session_log_id,
            Injector::new,
            |config| Ok((config, ())),
            |_| {},
        )?;
        let pen = create_pen_injector(
            resolved_output.global_index,
            display_report.desktop_rect,
            session_log_id,
        );
        config.encoder = Some(capenc_encoder_for_attempt(
            attempt_cfg.encoder,
            display_encoder,
        ));
        config.qp_map = qp_map_policy_for_capenc(cfg, &config);
        let qp_map = config.qp_map;
        match Capenc::spawn(config).await {
            Ok((capenc, frames, mut plan)) => {
                // Advertise only the codecs the admission probe proved.
                if plan.backend == EncoderBackend::MediaFoundationHardware
                    && !attempt_cfg.media_foundation_codecs.is_empty()
                {
                    plan.codecs = plan.codecs.intersection(arcen_media::CodecSet::from_slice(
                        &attempt_cfg.media_foundation_codecs,
                    ));
                }
                capenc.request_keyframe("display_mode_settled_capture_restart");
                return Ok((
                    PreparedAttachmentMedia {
                        injector,
                        pen,
                        region_input: None,
                        video: PreparedVideo::Single(PreparedVideoPipeline {
                            monitor_id: 0,
                            capenc,
                            frames,
                            initial_frame: None,
                            plan,
                            qp_map,
                        }),
                    },
                    display_encoder,
                ));
            }
            Err(CapencStartError::Unavailable(notice))
                if cfg.encoder == arcen_media::video::EncoderRequest::Auto
                    && display_encoder == arcen_media::video::EncoderRequest::NativeNvenc
                    && notice.backend == EncoderBackend::NativeNvenc =>
            {
                drop(injector);
                drop(pen);
                if let Some(next_codec) = next_adaptive_nvenc_codec(&attempt_cfg) {
                    tracing::info!(
                        target: CAPENC,
                        sid = %session_log_id,
                        requested_codec = attempt_cfg.codec_name(),
                        selected_codec = crate::codec_name(next_codec),
                        "retrying adaptive performance on the same NVENC adapter"
                    );
                    attempt_cfg.codec = next_codec;
                    attempt_cfg.chroma = ChromaSubsampling::Yuv420;
                    if next_codec == VideoCodec::H264 {
                        attempt_cfg.bit_depth = BitDepth::Eight;
                    }
                    continue;
                }
                tracing::warn!(
                    target: CAPENC,
                    event = "media_encoder_fallback",
                    sid = %session_log_id,
                    requested_backend = "nvenc",
                    selected_backend = "openh264",
                    reason = ?notice.reason,
                    requested_codec = attempt_cfg.codec_name(),
                    requested_chroma = attempt_cfg.chroma_name(),
                    "video encoder fallback selected"
                );
                if let Some(refusal) = arcen_media::video::coded_fidelity_refusal(
                    attempt_cfg.requested_pipeline,
                    attempt_cfg.video_selection,
                    Some(notice.reason),
                ) {
                    tracing::warn!(
                        target: CAPENC,
                        sid = %session_log_id,
                        reason = ?notice.reason,
                        refusal = %refusal,
                        "fidelity request refused: the hardware encoder is unavailable and software cannot serve it"
                    );
                    return Err(refusal);
                }
                attempt_cfg
                    .apply_software_h264_backend_after(
                        arcen_media::video::EncoderRequest::SoftwareH264,
                        Some(notice.reason),
                    )
                    .map_err(|error| {
                        format!(
                            "NVENC is unavailable and OpenH264 cannot preserve the exact \
                             administrator video pin: {error}"
                        )
                    })?;
                if let Some(fitted) = openh264_fallback_retarget_size(
                    display.report().applied,
                    display.report().requested,
                    allow_geometry_retarget,
                )
                .map_err(|error| {
                    format!("capenc NVENC unavailable ({:?}); {error}", notice.reason)
                })? {
                    display.retarget_exact(fitted)?;
                    ensure_openh264_applied_size(display.report().applied)?;
                }
                display_encoder = arcen_media::video::EncoderRequest::SoftwareH264;
            }
            Err(CapencStartError::Unavailable(notice))
                if cfg.encoder == arcen_media::video::EncoderRequest::Auto
                    && display_encoder
                        == arcen_media::video::EncoderRequest::MediaFoundationHardware
                    && notice.backend == EncoderBackend::MediaFoundationHardware =>
            {
                // The admission probe proved a synthetic encode, but the live
                // capture could not be served (a vendor MFT that refuses this
                // desktop's size, a device lost since): Auto's next rung.
                drop(injector);
                drop(pen);
                tracing::warn!(
                    target: CAPENC,
                    event = "media_encoder_fallback",
                    sid = %session_log_id,
                    requested_backend = "mf-hw",
                    selected_backend = "openh264",
                    reason = ?notice.reason,
                    "Media Foundation hardware (Alpha) unavailable for this capture; video encoder fallback selected"
                );
                attempt_cfg
                    .apply_software_h264_backend_after(
                        arcen_media::video::EncoderRequest::SoftwareH264,
                        Some(notice.reason),
                    )
                    .map_err(|error| {
                        format!(
                            "Media Foundation hardware is unavailable and OpenH264 cannot \
                             preserve the exact administrator video pin: {error}"
                        )
                    })?;
                if let Some(fitted) = openh264_fallback_retarget_size(
                    display.report().applied,
                    display.report().requested,
                    allow_geometry_retarget,
                )
                .map_err(|error| {
                    format!(
                        "capenc Media Foundation hardware unavailable ({:?}); {error}",
                        notice.reason
                    )
                })? {
                    display.retarget_exact(fitted)?;
                    ensure_openh264_applied_size(display.report().applied)?;
                }
                display_encoder = arcen_media::video::EncoderRequest::SoftwareH264;
            }
            Err(CapencStartError::Unavailable(notice)) => {
                // A pinned NVENC (or a codec ladder that ran out) reported a
                // typed cause; a fidelity request names it.
                if let Some(refusal) = arcen_media::video::coded_fidelity_refusal(
                    attempt_cfg.requested_pipeline,
                    attempt_cfg.video_selection,
                    Some(notice.reason),
                ) {
                    tracing::warn!(
                        target: CAPENC,
                        sid = %session_log_id,
                        reason = ?notice.reason,
                        refusal = %refusal,
                        "fidelity request refused: the hardware encoder is unavailable"
                    );
                    return Err(refusal);
                }
                return Err(format!(
                    "capenc READY failed: {}",
                    CapencStartError::Unavailable(notice)
                ));
            }
            Err(error) => return Err(format!("capenc READY failed: {error}")),
        }
    }
}

async fn prepare_multi_monitor_media(
    cfg: &HostConfig,
    display_encoder: arcen_media::video::EncoderRequest,
    plan: &arcen_outputs::windows_topology::WindowsTopologyPlan,
    carrier: MultiMonitorCarrierMsg,
    cursor_mode: CursorMode,
    session_log_id: &CorrelationId,
    quality_intents: &BTreeMap<String, arcen_protocol::messages::MonitorQualityIntentMsg>,
    served_as_windows_set: &[arcen_media::SessionMonitorId],
    emitter: &LifecycleEmitter,
) -> Result<PreparedAttachmentMedia, String> {
    if cfg.deskside.enabled {
        return Err(
            "multi-monitor is unavailable while deskside display isolation is enabled".to_string(),
        );
    }
    // The OpenH264 software fallback encodes nothing but h264/yuv420,
    // so a software session's template is pinned here rather than trusting a
    // configured codec/chroma that a late NVENC fallback may have outlived.
    // Any 4:4:4 client intent is still refused by `plan_encoder_sets`.
    // Media Foundation hardware (Alpha) serves single-display sessions; a
    // multi-monitor session on such a host runs every display on OpenH264
    // until per-monitor MFT sessions are qualified.
    let display_encoder =
        if display_encoder == arcen_media::video::EncoderRequest::MediaFoundationHardware {
            tracing::info!(
                target: SESSION,
                "multi-monitor: Media Foundation hardware (Alpha) serves single-display \
                 sessions only; every display uses OpenH264"
            );
            arcen_media::video::EncoderRequest::SoftwareH264
        } else {
            display_encoder
        };
    let (codec, chroma) = match display_encoder {
        arcen_media::video::EncoderRequest::NativeNvenc => (cfg.codec, cfg.chroma),
        arcen_media::video::EncoderRequest::SoftwareH264 => {
            (VideoCodec::H264, ChromaSubsampling::Yuv420)
        }
        arcen_media::video::EncoderRequest::Auto => {
            return Err(
                "multi-monitor requires a resolved encoder backend before media preparation"
                    .to_string(),
            );
        }
        unsupported @ (arcen_media::video::EncoderRequest::MediaFoundationHardware
        | arcen_media::video::EncoderRequest::SoftwareAv1) => {
            return Err(format!(
                "multi-monitor cannot use the {} encoder on this Pier",
                unsupported.as_arg()
            ));
        }
    };
    let template_fps = if display_encoder == arcen_media::video::EncoderRequest::SoftwareH264 {
        cfg.fps.min(EncoderBackend::OpenH264.contract().max_fps)
    } else {
        cfg.fps
    };
    let template_qp_map = if display_encoder == arcen_media::video::EncoderRequest::SoftwareH264 {
        arcen_media::video::QpMapPolicy::Off
    } else {
        let video = arcen_media::VideoConfiguration {
            codec: crate::capenc::media_codec(codec),
            chroma: crate::capenc::media_chroma(chroma),
            bit_depth: cfg.bit_depth,
            range: cfg.color_range,
            matrix: cfg.color_matrix,
            primaries: cfg.color_primaries,
            transfer: cfg.transfer,
        };
        let served = arcen_media::video::served_pipeline(
            cfg.requested_pipeline,
            video,
            template_fps,
            cfg.requested_motion_priority(),
            arcen_media::video::ServedPipelineContext {
                backend: Some(arcen_media::video::AcceleratorClass::Hardware),
                exact_or_admin_override: cfg.codec_pinned
                    || cfg.variant_pinned
                    || cfg.requested_pipeline.is_none(),
            },
        );
        cfg.qp_map_policy_for_served(&served).unwrap_or(cfg.qp_map)
    };
    let template = crate::multi_monitor_capenc::MonitorPipelineTemplate {
        codec,
        chroma,
        bit_depth: cfg.bit_depth,
        color_range: cfg.color_range,
        color_matrix: cfg.color_matrix,
        transfer: cfg.transfer,
        color_primaries: cfg.color_primaries,
        intent: cfg.requested_encode_intent(),
        motion_priority: cfg.requested_motion_priority(),
        qp_map: template_qp_map,
        debug_diagnostics: cfg.debug_diagnostics,
        qp_map_config: cfg.qp_map_config.clone(),
        requested_pipeline: cfg.requested_pipeline,
        codec_pinned: cfg.codec_pinned,
        variant_pinned: cfg.variant_pinned,
        encoder_max_bitrate_bps: cfg
            .active_pipeline
            .as_ref()
            .and_then(arcen_media::video::PipelineId::from_served_wire)
            .and_then(|pipeline| {
                arcen_media::video::pipeline_contract(pipeline).encoder_ceiling_bps()
            }),
        fps: template_fps,
        monitor_fps: plan
            .monitors
            .iter()
            .map(|monitor| {
                // Each monitor at its own Deck display's rate, and never
                // faster than its virtual display refreshes (Desktop
                // Duplication and WGC deliver once per composition).
                // An unknown refresh (0) is no cap.
                let rate = cfg.monitor_frame_rate(&monitor.client_display_id, template_fps);
                let rate = match monitor.refresh_hz {
                    0 => rate,
                    refresh_hz => rate.narrow(
                        refresh_hz,
                        arcen_media::video::FrameRateBasis::CaptureSource,
                    ),
                };
                tracing::info!(
                    target: SESSION,
                    client_display_id = %monitor.client_display_id,
                    fps = rate.fps,
                    display_refresh_hz = ?rate.display_refresh_hz,
                    fps_basis = rate.basis.token(),
                    "monitor frame rate"
                );
                (monitor.session_monitor_id, rate.fps)
            })
            .collect(),
        encoder: Some(display_encoder),
        video_selection: cfg.video_selection,
        client_video: cfg
            .auth_video_request
            .as_ref()
            .map(|request| request.capabilities),
        cursor_mode,
        session_log_id: session_log_id.clone(),
    };
    let encoder_plan = crate::encoder_admission::plan_encoder_sets(
        plan,
        &template,
        quality_intents,
        &cfg.multi_monitor.allowed_adapters,
        cfg.multi_monitor.nvenc_session_limit,
        cfg.multi_monitor.allow_software_fallback && cfg.exact_pins_allow_software_h264(),
    )
    .map_err(|error| format!("plan multi-monitor encoder set: {error}"))?;
    let fresh_inventory = if cfg.iddcx.enabled {
        crate::iddcx::active_inventory(&cfg.iddcx)
    } else {
        crate::gpu_probe::physical_output_inventory(&cfg.multi_monitor.allowed_adapters)
    }
    .map_err(|error| format!("re-probe multi-monitor capture outputs: {error}"))?;
    let thresholds = arcen_media::EncoderAdmissionThresholds::from_qos_targets(cfg.qos_targets);
    let (encoder_plan, fresh_inventory, decision) = tokio::task::spawn_blocking(move || {
        let decision = encoder_plan.admit_runtime(thresholds, &fresh_inventory);
        (encoder_plan, fresh_inventory, decision)
    })
    .await
    .map_err(|error| format!("join multi-monitor encoder admission: {error}"))?;
    let decision =
        decision.map_err(|error| format!("measure multi-monitor encoder set: {error}"))?;
    crate::encoder_admission::emit_admission_telemetry(&decision);
    let fps_stepdown = decision.fps_stepdown();
    // The accepted candidate's specs *and* the negotiated media roster it was
    // admitted with: the roster names each region's committed bitrate budget,
    // which the applied capability publishes verbatim rather than re-deriving
    // it from the resolved geometry.
    let (specs, mut negotiated_media, mut selected_template) = encoder_plan
        .selected_specs(&decision)
        .map(<[_]>::to_vec)
        .zip(encoder_plan.selected_media_roster(&decision).cloned())
        .zip(encoder_plan.selected_template(&decision).cloned())
        .map(|((specs, media), template)| (specs, media, template))
        .ok_or_else(|| {
            "every exact multi-monitor encoder candidate failed measured admission".to_string()
        })?;
    if let Some(stepdown) = fps_stepdown {
        selected_template.fps = selected_template.fps.min(stepdown.admitted_fps);
        negotiated_media =
            arcen_media::retarget_encoder_roster_fps(&negotiated_media, stepdown.admitted_fps)
                .map_err(|error| format!("retarget admitted multi-monitor fps: {error}"))?;
        emit_encoder_admission_fps_reduced(
            emitter,
            stepdown,
            session_log_id.clone(),
            decision.selected_candidate_index().unwrap_or_default(),
            negotiated_media.plans().len(),
        );
    }
    let supervisor = crate::multi_monitor_capenc::MultiCapencSupervisor::start(
        plan.generation,
        &specs,
        &fresh_inventory,
        &selected_template,
    )
    .await
    .map_err(|error| format!("start multi-monitor capture: {error}"))?;
    let primary_id = plan
        .monitors
        .iter()
        .find(|monitor| monitor.primary)
        .map(|monitor| monitor.session_monitor_id)
        .ok_or_else(|| "multi-monitor plan has no primary output".to_string())?;
    let mut started = supervisor.into_pipelines();
    started.sort_by_key(|pipeline| pipeline.session_monitor_id != primary_id);

    let mut media = Vec::with_capacity(started.len());
    let mut pipelines: Vec<PreparedVideoPipeline> = Vec::with_capacity(started.len());
    for pipeline in started {
        let planned = plan
            .monitors
            .iter()
            .find(|monitor| monitor.session_monitor_id == pipeline.session_monitor_id)
            .ok_or_else(|| "started pipeline is absent from topology plan".to_string())?;
        let (stream_width, stream_height) = planned.stream_size();
        if pipeline.plan.width != stream_width || pipeline.plan.height != stream_height {
            let mut capenc = pipeline.capenc;
            capenc.shutdown().await;
            for pipeline in &mut pipelines {
                pipeline.capenc.shutdown().await;
            }
            return Err(format!(
                "monitor {} capture resolved {}x{} instead of the {}x{} stream of its applied {}x{}",
                planned.session_monitor_id.get(),
                pipeline.plan.width,
                pipeline.plan.height,
                stream_width,
                stream_height,
                planned.width,
                planned.height
            ));
        }
        media.push((pipeline.session_monitor_id, pipeline.plan));
        pipelines.push(PreparedVideoPipeline {
            monitor_id: pipeline.session_monitor_id.get(),
            capenc: pipeline.capenc,
            frames: pipeline.frames,
            initial_frame: Some(pipeline.initial_frame),
            plan: pipeline.plan,
            qp_map: pipeline.qp_map,
        });
    }
    let mut region_reasons = Vec::new();
    for (monitor, reason) in decision.region_encoder_degradations() {
        tracing::warn!(
            target: SESSION,
            sid = %session_log_id,
            session_monitor_id = monitor.get(),
            reason,
            "display served on another encoder than the others"
        );
        region_reasons.push(crate::multi_monitor_gate::RegionReason {
            session_monitor_id: monitor,
            reason,
            degraded: true,
        });
    }
    for spec in &specs {
        if let Some(reason) = spec.chroma_reason {
            tracing::info!(
                target: SESSION,
                sid = %session_log_id,
                session_monitor_id = spec.session_monitor_id.get(),
                reason,
                "display's 4:2:0 request refused: the session's contract is 4:4:4"
            );
            region_reasons.push(crate::multi_monitor_gate::RegionReason {
                session_monitor_id: spec.session_monitor_id,
                reason,
                degraded: false,
            });
        }
    }
    for monitor in &plan.monitors {
        if served_as_windows_set.contains(&monitor.session_monitor_id) {
            tracing::warn!(
                target: SESSION,
                sid = %session_log_id,
                session_monitor_id = monitor.session_monitor_id.get(),
                client_display_id = %monitor.client_display_id,
                desktop_width = monitor.width,
                desktop_height = monitor.height,
                "display served at the size Windows set, not the size the Deck asked for"
            );
            region_reasons.push(crate::multi_monitor_gate::RegionReason {
                session_monitor_id: monitor.session_monitor_id,
                reason: arcen_outputs::windows_served_outputs::SERVED_AS_WINDOWS_SET_REASON,
                degraded: true,
            });
        }
        let padding = monitor.stream_padding();
        if padding.is_none() {
            continue;
        }
        let (stream_width, stream_height) = monitor.stream_size();
        tracing::info!(
            target: SESSION,
            sid = %session_log_id,
            session_monitor_id = monitor.session_monitor_id.get(),
            desktop_width = monitor.width,
            desktop_height = monitor.height,
            refresh_hz = monitor.refresh_hz,
            stream_width,
            stream_height,
            padding_columns = padding.columns,
            padding_rows = padding.rows,
            "display's desktop is the output's own odd-sized mode; it is streamed one to one with black padding to an even picture, nothing scaled"
        );
        region_reasons.push(crate::multi_monitor_gate::RegionReason {
            session_monitor_id: monitor.session_monitor_id,
            reason: arcen_media::StreamPadding::REASON,
            degraded: false,
        });
    }
    let capability = crate::multi_monitor_gate::build_applied_capability(
        plan,
        carrier,
        &media,
        &negotiated_media,
        multi_monitor_degradation(cfg, fps_stepdown.as_ref()),
        &region_reasons,
    )
    .map_err(|error| format!("build applied multi-monitor capability: {error}"))?;
    let region_input = RegionInputAdapter::from_plan(plan)
        .map_err(|error| format!("initialize shared-region input: {error}"))?;
    let injector = Injector::new_region_desktop(region_input.desktop())
        .map_err(|error| format!("initialize multi-monitor input: {error}"))?;
    let pen = match PenInjector::new_region_desktop(region_input.desktop()) {
        Ok(pen) => Some(pen),
        Err(error) => {
            tracing::info!(
                target: INPUT,
                sid = %session_log_id,
                %error,
                "multi-monitor synthetic pen unavailable; mouse fallback retained"
            );
            None
        }
    };
    let video = PreparedVideo::Multi {
        pipelines,
        capability,
    };
    video.request_keyframe_all("multi_monitor_initial_idr");
    Ok(PreparedAttachmentMedia {
        injector,
        pen,
        region_input: Some(region_input),
        video,
    })
}

async fn prepare_resized_attachment_media(
    cfg: &HostConfig,
    display: &DisplayLease,
    cursor_mode: CursorMode,
    session_log_id: &CorrelationId,
    deskside_capture_binding: Option<StateFingerprint>,
    current_plan: &ResolvedMediaPlan,
) -> Result<PreparedAttachmentMedia, String> {
    let encoder = resize_encoder_for(current_plan)
        .ok_or_else(|| "active encoder cannot be recreated for display_update".to_string())?;
    let display_report = display.report();
    let resolved_output = validate_held_output(cfg, encoder, display_report)?;
    if let Some(binding) = deskside_capture_binding {
        crate::deskside::verify_protected(&cfg.deskside, &cfg.output_selector, binding)?;
    }
    let (injector, mut config, ()) = start_capture_after_display(
        cfg,
        display_report,
        &resolved_output,
        cursor_mode,
        session_log_id,
        Injector::new,
        |config| Ok((config, ())),
        |_| {},
    )?;
    let pen = create_pen_injector(
        resolved_output.global_index,
        display_report.desktop_rect,
        session_log_id,
    );
    config.encoder = Some(encoder);
    let qp_map = config.qp_map;
    let (mut capenc, frames, plan) = Capenc::spawn(config)
        .await
        .map_err(|error| format!("replacement capenc READY failed: {error}"))?;
    if plan.width != display_report.applied.width
        || plan.height != display_report.applied.height
        || !resize_contract_matches(current_plan, &plan)
    {
        frames.close();
        capenc.shutdown().await;
        return Err("replacement capenc changed geometry or the active media contract".to_string());
    }
    capenc.request_keyframe("display_update_capture_restart");
    Ok(PreparedAttachmentMedia {
        injector,
        pen,
        region_input: None,
        video: PreparedVideo::Single(PreparedVideoPipeline {
            monitor_id: 0,
            capenc,
            frames,
            initial_frame: None,
            plan,
            qp_map,
        }),
    })
}

fn emit_encoder_admission_fps_reduced(
    emitter: &LifecycleEmitter,
    stepdown: arcen_media::EncoderFpsStepdown,
    session_log_id: CorrelationId,
    selected_candidate_index: usize,
    monitor_count: usize,
) {
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "requested_fps",
        FieldValue::Integer(i64::from(stepdown.requested_fps)),
    );
    let _ = fields.insert(
        "admitted_fps",
        FieldValue::Integer(i64::from(stepdown.admitted_fps)),
    );
    let _ = fields.insert("reason", FieldValue::String(stepdown.reason.to_owned()));
    let _ = fields.insert(
        "candidate",
        FieldValue::Integer(i64::try_from(selected_candidate_index).unwrap_or(i64::MAX)),
    );
    let _ = fields.insert(
        "monitor_count",
        FieldValue::Integer(i64::try_from(monitor_count).unwrap_or(i64::MAX)),
    );
    crate::emit_lifecycle_event(
        emitter,
        LifecycleEventKind::EncoderAdmissionFpsReduced,
        session_log_id,
        fields,
    );
}

#[allow(clippy::too_many_arguments)]
async fn recover_previous_attachment_media(
    cfg: &HostConfig,
    display: &mut DisplayLease,
    previous_size: DisplaySize,
    cursor_mode: CursorMode,
    session_log_id: &CorrelationId,
    deskside_capture_binding: Option<StateFingerprint>,
    current_plan: &ResolvedMediaPlan,
) -> Result<PreparedAttachmentMedia, String> {
    display
        .retarget_exact(previous_size)
        .map_err(|error| format!("restore previous display mode: {error}"))?;
    prepare_resized_attachment_media(
        cfg,
        display,
        cursor_mode,
        session_log_id,
        deskside_capture_binding,
        current_plan,
    )
    .await
    .map_err(|error| format!("restart previous media generation: {error}"))
}

fn validate_held_output(
    cfg: &HostConfig,
    display_encoder: arcen_media::video::EncoderRequest,
    display_report: &DisplayReport,
) -> Result<crate::display::ResolvedOutput, String> {
    let resolved_output = crate::display::resolve_output_selector(&cfg.output_selector)?;
    if !resolved_output
        .device_name
        .eq_ignore_ascii_case(&display_report.device_name)
    {
        tracing::debug!(
            target: SESSION,
            held_device = %display_report.device_name,
            current_device = %resolved_output.device_name,
            held_rect = ?display_report.desktop_rect,
            current_rect = ?resolved_output.desktop_rect,
            held_global_index = display_report.capture_output_index,
            current_global_index = resolved_output.global_index,
            current_adapter = %resolved_output.adapter_name,
            current_adapter_output_index = resolved_output.adapter_output_index,
            "held display validation failed: output identity changed"
        );
        return Err("held display output identity changed".to_string());
    }
    if display_encoder == arcen_media::video::EncoderRequest::NativeNvenc
        && (resolved_output.vendor_id == 0x1414
            || resolved_output.adapter_name.contains("Microsoft Basic"))
    {
        tracing::debug!(
            target: SESSION,
            held_device = %display_report.device_name,
            current_device = %resolved_output.device_name,
            current_vendor = format_args!("{:#06x}", resolved_output.vendor_id),
            current_adapter = %resolved_output.adapter_name,
            current_adapter_output_index = resolved_output.adapter_output_index,
            "held display validation failed: authenticated GPU changed"
        );
        return Err("held display no longer resolves to the authenticated GPU".to_string());
    }
    if resolved_output.desktop_rect != display_report.desktop_rect
        || resolved_output.global_index != display_report.capture_output_index
    {
        tracing::debug!(
            target: SESSION,
            held_device = %display_report.device_name,
            current_device = %resolved_output.device_name,
            held_rect = ?display_report.desktop_rect,
            current_rect = ?resolved_output.desktop_rect,
            rect_changed = resolved_output.desktop_rect != display_report.desktop_rect,
            held_global_index = display_report.capture_output_index,
            current_global_index = resolved_output.global_index,
            global_index_changed = resolved_output.global_index != display_report.capture_output_index,
            held_applied = %display_report.applied,
            held_refresh_hz = display_report.applied_refresh_hz,
            current_adapter = %resolved_output.adapter_name,
            current_adapter_output_index = resolved_output.adapter_output_index,
            "held display validation failed: topology changed"
        );
        return Err("held display topology changed".to_string());
    }
    tracing::debug!(
        target: SESSION,
        held_device = %display_report.device_name,
        current_device = %resolved_output.device_name,
        held_rect = ?display_report.desktop_rect,
        current_rect = ?resolved_output.desktop_rect,
        held_global_index = display_report.capture_output_index,
        current_global_index = resolved_output.global_index,
        current_adapter = %resolved_output.adapter_name,
        current_adapter_output_index = resolved_output.adapter_output_index,
        "held display validation succeeded"
    );
    Ok(resolved_output)
}

/// A desk privacy refusal after the desk's input was blocked: the session
/// is locked before the desk gets its keyboard and mouse back (the display
/// was restored first: Windows refuses display changes once it is locked),
/// so the desk is never handed an unlocked session; the broker's hand-back
/// then finds it secured.
fn lock_then_release_desk(
    hooks: &mut Option<crate::deskside::InputHookGuard>,
    session_log_id: &CorrelationId,
) {
    if let Err(error) = crate::windows_session::lock_workstation() {
        tracing::error!(
            target: SESSION,
            sid = %session_log_id,
            %error,
            "desk privacy: the refused session could not be locked before the desk's input came back"
        );
    }
    if let Some(hooks) = hooks.as_mut() {
        let _ = hooks.shutdown();
    }
}

async fn verify_deskside_supervision(
    cfg: &HostConfig,
    hook_proof: Option<&crate::deskside::HookProof>,
    capture_binding: Option<StateFingerprint>,
) -> Result<(), String> {
    // A best-effort desk whose input already fell short is not probed again
    // (each failed probe waits out the canary's deadline).
    if let Some(proof) = hook_proof.filter(|_| !crate::deskside::desk_input_fell_short()) {
        // A secure prompt (UAC) has the input: the agent's hooks and canary
        // live on the user's desktop, which receives nothing now, and the
        // bridge holds the desk's input on the secure desktop (#449).
        let (check, bridge_holds) = crate::secure_desktop::desk_input_check();
        let live = match crate::secure_desktop::desk_hook_verdict(check, bridge_holds) {
            crate::secure_desktop::DeskHookVerdict::Held => Ok(()),
            crate::secure_desktop::DeskHookVerdict::Unheld => Err(
                "a secure prompt has the input and the desk's input is not held on it".to_string(),
            ),
            crate::secure_desktop::DeskHookVerdict::Probe => {
                let proof = proof.clone();
                let probed = tokio::task::spawn_blocking(move || proof.probe())
                    .await
                    .map_err(|error| format!("deskside hook liveness task failed: {error}"))?;
                // A prompt that appeared between the bridge's reads: the
                // canary failed on the secure desktop, not on the hooks.
                // Excused once in a row only.
                if probed.is_ok() {
                    crate::secure_desktop::renew_canary_grace();
                    probed
                } else if crate::secure_desktop::excuse_failed_canary() {
                    Ok(())
                } else {
                    probed
                }
            }
        };
        if let Err(error) = live {
            // Pinned deskside and required desk privacy end the session; best
            // effort records it and the Deck is told.
            crate::deskside::desk_privacy_shortfall(
                arcen_session::console_session::desk_privacy::DeskPrivacyRefusal::InputBlockUnavailable,
            )
            .map_err(|_| format!("deskside hook liveness failed: {error}"))?;
            tracing::warn!(target: SESSION, %error, "desk privacy: the desk's input hooks stopped proving live; the session continues and the Deck is told");
        }
    }
    if let Some(binding) = capture_binding {
        let config = cfg.deskside.clone();
        let selector = cfg.output_selector.clone();
        tokio::task::spawn_blocking(move || {
            crate::deskside::verify_protected(&config, &selector, binding)
        })
        .await
        .map_err(|error| format!("deskside topology task failed: {error}"))?
        .map_err(|error| format!("deskside protected topology changed: {error}"))?;
    }
    // The dark desk is proved on its own thread (shared `DeskWatch`):
    // its probe stalls capture on some drivers, and the session loop must
    // never wait for it. Its verdict is read here without waiting.
    crate::deskside::desk_watch_verdict().map_err(|refusal| refusal.deck_reason())?;
    Ok(())
}

async fn take_and_stop_microphone<M, E, Stop, Stopped>(
    microphone: &mut Option<M>,
    stop: Stop,
) -> Result<(), E>
where
    Stop: FnOnce(M) -> Stopped,
    Stopped: std::future::Future<Output = Result<(), E>>,
{
    match microphone.take() {
        Some(microphone) => stop(microphone).await,
        None => Ok(()),
    }
}

/// The adaptive bitrate task of one attachment, stopped when dropped.
#[allow(clippy::too_many_arguments)]
struct RateTask(Option<tokio::task::JoinHandle<()>>);

impl RateTask {
    fn abort(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

impl Drop for RateTask {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Native tablet as the handshake settled it, for one attachment.
struct NativeTabletPlan {
    /// The bridged tablet to read, when Native tablet is active.
    tablet: Option<arcen_input::bridged_pen::AuthorizedTablet>,
    /// The hello's tablet, when the Deck reads `usb_device_result`: it hears
    /// the tablet's generation as device 0 before the first URB.
    record: Option<arcen_protocol::messages::UsbHardDeviceMsg>,
    /// The tablet-mode result the Deck was sent.
    result: TabletModeResultMsg,
    /// The Deck draws its cursor at host positions (`cursor_position_v1`).
    deck_cursor_positions: bool,
    /// USB HID device forwarding for this attachment (ADR 0030).
    usb_forward: crate::usb_forward::ForwardPlan,
}

/// The host pointer a bridged pen moves on a single captured display, for a
/// Deck that draws its cursor there.
fn host_pen_pointer_for(
    display: &DisplayReport,
) -> Option<arcen_input::bridged_pen::HostPenPointer> {
    arcen_input::bridged_pen::HostPenPointer::new(
        usize::try_from(display.desktop_rect.width).ok()?,
        usize::try_from(display.desktop_rect.height).ok()?,
    )
}

/// Injects what a Native tablet step read through the session's Windows Ink
/// pen, reports the pointer it moved, and sends the USB frames and any
/// ending notice to the Deck, in order.
async fn send_native_tablet_output(
    control: &mpsc::Sender<WriterControl>,
    output: arcen_input::bridged_pen::NativeTabletOutput,
    pen: &mut Option<PenInjector>,
    pointer: Option<&mut arcen_input::bridged_pen::HostPenPointer>,
    pending_pointer: &mut Option<Message>,
) -> Result<(), String> {
    log_native_tablet(&output.notes, output.ended.as_ref());
    match pen.as_mut() {
        Some(pen) => {
            for event in &output.pens {
                pen.dispatch(event);
            }
        }
        None if !output.pens.is_empty() => tracing::debug!(
            target: INPUT,
            "Native tablet pen events dropped: no synthetic pen device is active"
        ),
        None => {}
    }
    if let Some(pointer) = pointer {
        pointer.observe(&output.positions);
        if let Some(record) = pointer.take_record(std::time::Instant::now()) {
            *pending_pointer = Some(Message::Binary(record.to_vec()));
            flush_cursor_message(control, pending_pointer);
        }
    }
    for frame in output.frames {
        control
            .send(WriterControl::Message(Message::Binary(frame)))
            .await
            .map_err(|_| "outbound writer closed".to_string())?;
    }
    if let Some(notice) = output.notice {
        control
            .send(WriterControl::Message(Message::Text(notice)))
            .await
            .map_err(|_| "outbound writer closed".to_string())?;
    }
    Ok(())
}

/// Sends what device forwarding produced, in order: records and URB frames
/// for the Deck, `usbip.exe` requests for the service.
async fn send_usb_forward_output(
    control: &mpsc::Sender<WriterControl>,
    output: Vec<crate::usb_forward::forwarding::Outbound>,
) -> Result<(), String> {
    for item in output {
        let message = match item {
            crate::usb_forward::forwarding::Outbound::Text(text) => Message::Text(text.into()),
            crate::usb_forward::forwarding::Outbound::Binary(bytes) => {
                Message::Binary(bytes.into())
            }
        };
        control
            .send(WriterControl::Message(message))
            .await
            .map_err(|_| "outbound writer closed".to_string())?;
    }
    Ok(())
}

/// Resolves at `due` (never when `None`; the arm is disabled then).
async fn sleep_until_due(due: Option<std::time::Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due.into()).await,
        None => std::future::pending().await,
    }
}

async fn stream_session<S>(
    ws: WebSocketStream<S>,
    path_signal_connection: Option<quinn::Connection>,
    cfg: &HostConfig,
    peer: &str,
    user: &str,
    attachment_audio: AttachmentAudio,
    mut microphone: Option<
        crate::microphone_input::MicrophoneIngress<crate::microphone_input::NativeMicrophoneDevice>,
    >,
    cursor_mode: CursorMode,
    deck_cursor_images: bool,
    deck_text_commit: bool,
    clipboard_negotiation: Option<ClipboardNegotiation>,
    native_tablet_plan: NativeTabletPlan,
    display: &mut ActiveDisplayLease,
    prepared_media: PreparedAttachmentMedia,
    session_log_id: &CorrelationId,
    log_controller: crate::logging::LogController,
    initial_reopen_generation: u64,
    initial_applied_reopen_generation: u64,
    initial_qos_targets: arcen_telemetry::QosTargets,
    deskside_hook_proof: Option<crate::deskside::HookProof>,
    deskside_capture_binding: Option<StateFingerprint>,
    emitter: &LifecycleEmitter,
    lifecycle_key: &str,
) -> Result<AttachmentRun<S>, AttachmentError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let display_report = display.report().clone();
    let capture_output_index = display_report.capture_output_index;
    let PreparedAttachmentMedia {
        mut injector,
        mut pen,
        mut region_input,
        video: mut video_pipelines,
    } = prepared_media;
    let mut media_plan = video_pipelines.primary_plan();
    let mut aggregate_backend = video_pipelines.aggregate_accelerator_class();
    let (ws_tx, mut ws_rx) = ws.split();
    let served_pipeline = served_stream_pipeline(
        cfg,
        &media_plan,
        video_pipelines.aggregate_accelerator_class(),
    );
    tracing::info!(
        target: SESSION,
        pipeline = served_pipeline.token(),
        qp_map = video_pipelines.primary_pipeline_qp_map().token(),
        "effective QP map policy"
    );
    let video_queue_capacity = arcen_media::video::PipelineId::from_served_wire(&served_pipeline)
        .map_or(VIDEO_QUEUE_CAPACITY, |pipeline| {
            arcen_media::video::pipeline_contract(pipeline)
                .queue
                .host_video_frames
        });
    let video = match OutboundVideoMux::new_with_capacity(
        video_pipelines
            .pipelines()
            .iter()
            .map(|pipeline| pipeline.monitor_id),
        video_queue_capacity,
    ) {
        Ok(mux) => Arc::new(mux),
        Err(error) => {
            if let Err(cleanup_error) =
                shutdown_microphone(&mut microphone, "attachment_setup_failure").await
            {
                return Err(cleanup_error);
            }
            return Err(AttachmentError::FatalCleanup(format!(
                "construct outbound video mux: {error}"
            )));
        }
    };
    // Exact still image: the refining capture's tiles go out through the
    // writer, after everything else.
    video.set_refine_lane(video_pipelines.take_refine_lane());
    let mut frame_ingress = RoutedFrameIngress::start(&video_pipelines, &video);
    let audio = Arc::new(LatestQueue::new(crate::audio::QUEUE_CAPACITY));
    let clipboard = ClipboardWriterQueue::new();
    let clipboard_runtime = clipboard_negotiation
        .map(|negotiation| WindowsClipboardRuntime::start(negotiation, Arc::clone(&clipboard)))
        .transpose();
    let mut clipboard_runtime = match clipboard_runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            if let Err(cleanup_error) =
                shutdown_microphone(&mut microphone, "attachment_setup_failure").await
            {
                return Err(cleanup_error);
            }
            return Err(error.into());
        }
    };
    if clipboard_runtime.is_none() {
        clipboard.close();
    }
    let clipboard_reassembler = clipboard_negotiation
        .map(|negotiation| {
            arcen_protocol::clipboard::ClipboardReassembler::new(negotiation.policy().max_bytes)
        })
        .transpose()
        .map_err(|error| format!("initialize clipboard reassembly: {error}"));
    let mut clipboard_reassembler = match clipboard_reassembler {
        Ok(reassembler) => reassembler,
        Err(error) => {
            if let Err(cleanup_error) =
                shutdown_microphone(&mut microphone, "attachment_setup_failure").await
            {
                return Err(cleanup_error);
            }
            return Err(error.into());
        }
    };
    let mut audio_capture = AudioRuntime::start(attachment_audio, Arc::clone(&audio)).await;
    let (control_tx, control_rx) = mpsc::channel::<WriterControl>(CONTROL_QUEUE_CAPACITY);
    let audio_send_state = audio_capture.send_state();
    let video_stats = Arc::new(WriterVideoStats::default());
    let video_writes = Arc::new(arcen_media::video::VideoWriteMeter::default());
    let mut writer = tokio::spawn(writer_loop(
        ws_tx,
        video.clone(),
        audio.clone(),
        Arc::clone(&clipboard),
        control_rx,
        Arc::clone(&audio_send_state),
        Arc::clone(&video_stats),
        Arc::clone(&video_writes),
    ));
    let rate_control_enabled = std::env::var("ARCEN_RATE_CONTROL").as_deref() != Ok("0");
    let latest_path_signal = Arc::new(std::sync::Mutex::new(None));
    // The rate the frame-rate governor holds a follow-display session at
    // (Auto, Speed): the health tick judges capenc's counts, the rate task
    // applies it.
    let governed_fps = Arc::new(AtomicU32::new(media_plan.fps));
    // The rate the rate task last asked the encoder for (Detail shedding or
    // the governor's), which the governor judges against.
    let asked_fps = Arc::new(AtomicU32::new(media_plan.fps));
    if cfg.hdr_served_as_grading {
        // The hello says Grading; this says why, for the Deck to show.
        if let Err(error) = send_served_pipeline_update(
            &control_tx,
            cfg,
            &media_plan,
            video_pipelines.aggregate_accelerator_class(),
        )
        .await
        {
            tracing::warn!(target: SESSION, %error, "the Deck could not be told why HDR is served as Grading");
        }
    }
    let mut governor = arcen_media::video::PipelineId::from_served_wire(&served_stream_pipeline(
        cfg,
        &media_plan,
        video_pipelines.aggregate_accelerator_class(),
    ))
    .and_then(|pipeline| {
        arcen_media::video::HostRateGovernor::for_pipeline(pipeline, media_plan.fps)
    });
    // One controller per set of encoder pipelines: a resize that replaces
    // the pipelines replaces the controller with them, and the guard stops it
    // on every way out of this attachment.
    let spawn_rate_task = |plan: ResolvedMediaPlan, video_pipelines: &PreparedVideo| {
        let video_stats = Arc::clone(&video_stats);
        let video_waits = Arc::clone(&video);
        let video_writes = Arc::clone(&video_writes);
        let path_signal_connection = path_signal_connection.clone();
        let served_pipeline =
            served_stream_pipeline(cfg, &plan, video_pipelines.aggregate_accelerator_class());
        let fallback_motion_priority = cfg.requested_motion_priority();
        let motion_priority = arcen_media::video::operational_motion_priority(
            Some(&served_pipeline),
            fallback_motion_priority,
        );
        let bitrate_video = video_pipelines.pipelines().len();
        let bitrate_sender = video_pipelines
            .pipelines()
            .iter()
            .map(|pipeline| pipeline.capenc.bitrate())
            .collect::<Vec<_>>();
        let latest_path_signal = Arc::clone(&latest_path_signal);
        let governed_fps = Arc::clone(&governed_fps);
        let asked_fps = Arc::clone(&asked_fps);
        // The refinement budget from the link (ADR 0016 R6), only for a
        // capture that refines.
        let refine_meter = video.refine_meter();
        let mut refine_budget = video_pipelines.pipelines().iter().find_map(|pipeline| {
            match pipeline.capenc.refine_plan() {
                arcen_media::refine::RefinePlan::On { max_mbps, .. } => {
                    pipeline.capenc.refine_requester().map(|capenc| {
                        (
                            arcen_media::refine::budget::RefineBudgetSampler::new(max_mbps),
                            capenc,
                        )
                    })
                }
                arcen_media::refine::RefinePlan::Off(_) => None,
            }
        });
        RateTask(Some(tokio::spawn(async move {
            let policy = arcen_media::video::operational_rate_control_policy(
                Some(&served_pipeline),
                plan.width,
                plan.height,
                plan.fps,
                plan.video.chroma,
                plan.video.bit_depth,
                fallback_motion_priority,
            );
            let start_bps = policy.start_bps;
            let mut controller = arcen_media::rate_control::RateController::new(policy);
            let mut pipeline_sync = arcen_media::rate_control::PipelineRateSync::new(
                bitrate_sender.len(),
                start_bps,
                plan.fps.max(1),
            );
            let mut path_state = arcen_telemetry::PathSignalState::default();
            let path_started = tokio::time::Instant::now();
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let (mut last_frames, mut last_bytes) = video_stats.snapshot();
            let mut last_monitor_stats = video_stats.monitor_snapshot();
            let mut last_detail_framerate = None;
            loop {
                ticker.tick().await;
                if path_signal_connection
                    .as_ref()
                    .is_some_and(|connection| connection.close_reason().is_some())
                {
                    break;
                }
                let (frames, bytes) = video_stats.snapshot();
                let monitor_stats = video_stats.monitor_snapshot();
                let peak_pipeline_delivered_bytes = monitor_stats
                    .iter()
                    .map(|(monitor_id, (_, bytes))| {
                        let last = last_monitor_stats
                            .get(monitor_id)
                            .map_or(0, |(_, bytes)| *bytes);
                        bytes.saturating_sub(last)
                    })
                    .max()
                    .unwrap_or(0);
                let wait = video_waits.take_wait_stats();
                let write_wait = video_writes.take_wait();
                let mean_write_wait = if wait.frames == 0 {
                    Duration::ZERO
                } else {
                    write_wait / u32::try_from(wait.frames).unwrap_or(u32::MAX)
                };
                let sample = arcen_media::rate_control::RateSample {
                    delivered_bytes: bytes.saturating_sub(last_bytes),
                    peak_pipeline_delivered_bytes,
                    elapsed: Duration::from_secs(1),
                    mean_frame_wait: wait.mean.saturating_add(mean_write_wait),
                    frames: frames.saturating_sub(last_frames),
                    pipeline_count: u32::try_from(bitrate_video).unwrap_or(u32::MAX),
                    path: path_signal_connection
                        .as_ref()
                        .map(|connection| {
                            arcen_transport::observe_quinn_path_signal(
                                &mut path_state,
                                path_started.elapsed(),
                                connection,
                            )
                        })
                        .or_else(|| {
                            *latest_path_signal
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                        }),
                };
                last_frames = frames;
                last_bytes = bytes;
                last_monitor_stats = monitor_stats;
                let refine_tick = refine_budget.as_mut().map(|(sampler, capenc)| {
                    let tick = sampler.window(arcen_media::refine::budget::RefineBudgetInputs {
                        elapsed: Duration::from_secs(1),
                        path: sample.path,
                        interactive_bytes: sample.delivered_bytes,
                        refine_bytes_total: refine_meter.written_bytes(),
                        video_backlog: video_waits.has_backlog(),
                        video_frame_wait: sample.mean_frame_wait,
                        video_target_bps: controller.target_bps(),
                    });
                    refine_meter.set_held(tick.decision.hold.is_some());
                    if let Some(command) = tick.decision.capenc_command() {
                        let _ = capenc.send(command);
                    }
                    tick
                });
                if rate_control_enabled {
                    let hints = arcen_media::rate_control::RateHints {
                        refine_active: refine_tick.is_some_and(|tick| tick.decision.refine_active),
                        video_backlog: Some(video_writes.unsent(video_waits.has_unsent())),
                        ..arcen_media::rate_control::RateHints::default()
                    };
                    let change = controller.observe_with(sample, hints);
                    if controller.last_refine_deferral().is_some() {
                        if let Some((sampler, _)) = refine_budget.as_mut() {
                            sampler.note_video_deferral();
                        }
                    }
                    let want_bps = controller.target_bps();
                    let host_fps = governed_fps
                        .load(Ordering::Relaxed)
                        .clamp(1, plan.fps.max(1));
                    let detail = (motion_priority == arcen_media::video::MotionPriority::Detail)
                        .then(|| controller.detail_framerate(host_fps));
                    // A Motion stream keeps its rate unless the host cannot.
                    // A Motion stream keeps the governor's rate, sent every
                    // tick so a probe back to the session's rate reaches it.
                    let want_fps = detail.map_or(host_fps, |detail| detail.fps);
                    asked_fps.store(want_fps, Ordering::Relaxed);
                    // Every tick, not only on a change: a pipeline whose
                    // mailbox was full catches up with the latest target.
                    let outcome = pipeline_sync.sync(
                        want_bps,
                        Some(want_fps),
                        |index, bps| bitrate_sender[index].request(bps),
                        |index, fps| bitrate_sender[index].request_framerate(fps),
                    );
                    if let Some(change) = change {
                        tracing::info!(
                            target: CAPENC,
                            previous_bps = change.previous_bps,
                            target_bps = change.target_bps,
                            reason = change.reason.token(),
                            pipelines = bitrate_video,
                            pipelines_pending = outcome.pending,
                            fps = want_fps,
                            fps_reason = detail.map(|detail| detail.reason.token()),
                            bitrate_bound = controller.bitrate_bound(),
                            rtt_ms = sample.path.map(|path| path.rtt().as_millis()),
                            queue_delay_ms = controller.last_queue_delay().map(|delay| delay.as_millis()),
                            path_queue_delay_ms = sample.path.map(|path| path.queue_delay().as_millis()),
                            idle_queue = controller.last_idle_queue(),
                            loss_rate_permille = controller
                                .last_loss_evidence()
                                .map(|loss| (loss.rate * 1000.0).round() as u64),
                            loss_sample_packets =
                                controller.last_loss_evidence().map(|loss| loss.sent_packets),
                            refine_deferred =
                                controller.last_refine_deferral().map(|reason| reason.token()),
                            "encoder bitrate follows QUIC path"
                        );
                    }
                    // The frame rate can change without a bitrate change (the
                    // stream starts or stops spending its target), and a rate
                    // below the contract is never silent.
                    if detail != last_detail_framerate {
                        if let Some(detail) = detail {
                            tracing::info!(
                                target: CAPENC,
                                fps = detail.fps,
                                contract_fps = host_fps,
                                session_fps = plan.fps,
                                fps_reason = detail.reason.token(),
                                target_bps = want_bps,
                                start_bps,
                                bitrate_bound = controller.bitrate_bound(),
                                "encoder frame rate follows bitrate"
                            );
                        }
                        last_detail_framerate = detail;
                    }
                }
                if let (Some(tick), Some((sampler, _))) = (refine_tick, refine_budget.as_ref()) {
                    let summary = sampler.summary(&tick);
                    if tick.changed {
                        tracing::info!(target: CAPENC, "{} {summary}", arcen_telemetry::names::refine::BUDGET);
                    } else {
                        tracing::debug!(target: CAPENC, "{} {summary}", arcen_telemetry::names::refine::BUDGET);
                    }
                }
            }
        })))
    };
    let mut rate_task = spawn_rate_task(media_plan, &video_pipelines);

    let mut dropped_frames = 0u64;
    let mut input_events = 0u64;
    let mut last_input_type = "";
    let mut input_sequence = InputSequenceTracker::default();
    let mut monitor_rates = arcen_observability::MonitorRates::default();
    let mut session_health =
        arcen_observability::SessionHealth::new_with_fps_warmup(initial_qos_targets);
    // The health tracker needs a monotonic clock: a wall-clock step (NTP,
    // leap second) would move a window backwards and reject the tick.
    let health_started_at = std::time::Instant::now();
    // Cursor streaming: poll GetCursorInfo at ~40 Hz in a dedicated OS
    // thread; only active when cursor mode is Local. A Deck that draws
    // host cursor images gets them (through the broker's lane relay), any
    // other Deck the named shapes. Only the newest message waits for room.
    let mut cursor_messages = if cursor_mode == CursorMode::Local {
        crate::cursor_watcher::spawn(deck_cursor_images)
    } else {
        None
    };
    let cursor_images_active = cursor_messages.is_some() && deck_cursor_images;
    let mut pending_cursor_message: Option<Message> = None;
    // The session's keyboard layout, for a Deck that types committed text:
    // at attach and on every change (shared `host_layout` contract). Only
    // the newest notice waits for room.
    let mut keymap_notices = if deck_text_commit {
        crate::keymap_watcher::spawn()
    } else {
        None
    };
    let mut pending_keymap_message: Option<Message> = None;
    let mut health_sequence = 0u64;
    let mut path_quality = arcen_transport::PathQualityTracker::default();
    let path_quality_started = std::time::Instant::now();
    let mut audio_health_ticks = 0u64;
    let mut network_probe_ticks = 0u64;
    let mut network_snapshot = crate::netinfo::snapshot(peer);
    let mut network_lost_at = None;
    let mut applied_reopen_generation = initial_applied_reopen_generation;
    let mut pending_reopen_generation = initial_reopen_generation;
    let mut last_log_control_error = None;
    let mut writer_finished = false;
    let mut completed_writer = None;
    let mut detached = false;
    let mut cursor_result_sent = false;
    let mut last_display_update_sequence = 0_u64;
    let mut last_display_update_at = None;
    let microphone_started_at = std::time::Instant::now();
    let mut microphone_order_warning = RateLimitedMicrophoneWarning::default();
    let mut microphone_protocol_warning = RateLimitedMicrophoneWarning::default();
    let mut microphone_authorization_warning = RateLimitedMicrophoneWarning::default();
    let mut unauthorized_microphone_frames = 0u64;
    let mut unauthorized_microphone_frames_interval = 0u64;
    let mut health = tokio::time::interval(std::time::Duration::from_secs(2));
    let mut idr_retry_tick = tokio::time::interval(std::time::Duration::from_millis(50));
    idr_retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut microphone_tick = tokio::time::interval(std::time::Duration::from_millis(20));
    microphone_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    microphone_tick.tick().await;
    let microphone_generation = microphone.as_ref().map(|ingress| ingress.generation());
    health.tick().await;
    log_state(peer, ServerState::Streaming);
    tracing::info!(
        target: SESSION,
        event = "media_plan_resolved",
        sid = %session_log_id,
        %peer,
        encoder_backend = media_plan.backend.ready_token(),
        codec = media_plan.codec_token(),
        chroma = media_plan.chroma_token(),
        fps = media_plan.fps,
        requested_resolution = %display_report.requested,
        applied_resolution = %display_report.applied,
        display_backend = display_report.backend,
        capture_output_index,
        ready = true,
        idr_requested = true,
        "streaming started after display settle with fresh capture+encode and forced IDR"
    );
    let stream_started_at = std::time::Instant::now();
    emit_session_stream_start(
        emitter,
        session_log_id.clone(),
        user,
        peer,
        &media_plan,
        Some(served_stream_pipeline(cfg, &media_plan, aggregate_backend)),
        &display_report,
        Some(served_frame_rate(cfg, &media_plan, &display_report)),
    );
    log_lifecycle(
        lifecycle_key,
        "stream_started",
        LIFECYCLES.stream_started(
            lifecycle_key,
            arcen_session::host_lifecycle::NativeReadinessEvidence {
                // The broker bound this agent to the authenticated Windows
                // session before it was started.
                session_identity: !user.is_empty(),
                // The display lease applied a real output geometry.
                outputs_verified: display_report.applied.width > 0
                    && display_report.applied.height > 0,
                // `media_plan` exists only once capenc announced READY.
                media_verified: media_plan.fps > 0,
                // The injector was prepared with the attachment's media,
                // before streaming started.
                input_verified: true,
            },
        ),
    );
    if let Some(network) = network_snapshot.as_ref() {
        crate::emit_lifecycle_event_with_context(
            emitter,
            LifecycleEventKind::NetworkPathActive,
            session_log_id.clone(),
            crate::netinfo::lifecycle_fields(&network),
            Some(user.to_owned()),
            local_hostname(),
            Some(peer.to_owned()),
            None,
        );
    }

    // Native tablet (ADR 0023 amendment): inactive unless the handshake
    // accepted it. The pen is read here and injected through `pen`.
    let (mut native_tablet, native_tablet_first, native_tablet_generation) = start_native_tablet(
        native_tablet_plan.tablet.as_ref(),
        &native_tablet_plan.result,
    );
    let native_tablet_record = native_tablet_attached_record(
        native_tablet.is_active(),
        native_tablet_plan.record.as_ref(),
        native_tablet_generation,
    );
    let mut native_tablet_tick = tokio::time::interval(arcen_input::bridged_pen::BRIDGED_PEN_POLL);
    native_tablet_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Where the bridged pen puts the pointer, for a Deck that draws its
    // cursor at host positions; one captured display only.
    let mut host_pen_pointer = if native_tablet.is_active()
        && native_tablet_plan.deck_cursor_positions
        && cursor_mode == CursorMode::Local
        && region_input.is_none()
    {
        host_pen_pointer_for(&display_report)
    } else {
        None
    };
    let cursor_positions_active = host_pen_pointer.is_some();
    // USB HID device forwarding (ADR 0030): each device on its own loopback
    // endpoint, its input held until Windows' nodes are proved.
    let mut usb_forwarding = crate::usb_forward::forwarding::DeviceForwarding::new(
        native_tablet_plan.usb_forward.clone(),
    );
    let mut pending_pointer_message: Option<Message> = None;
    let mut fatal_cleanup = None;
    let stream_result: Result<(), String> = async {
        if let Some(record) = native_tablet_record {
            control_tx
                .send(WriterControl::Message(Message::Text(record.into())))
                .await
                .map_err(|_| "outbound writer closed".to_string())?;
        }
        send_native_tablet_output(
            &control_tx,
            native_tablet_first,
            &mut pen,
            host_pen_pointer.as_mut(),
            &mut pending_pointer_message,
        )
        .await?;
        let usb_start = usb_forwarding.start().await;
        send_usb_forward_output(&control_tx, usb_start).await?;
        if audio_capture.audio.resolve().is_enabled() && !audio_capture.send_state.is_enabled() {
            writer_audio_result_barrier(
                &control_tx,
                AudioStreamResultMsg::disabled(
                    arcen_protocol::messages::AudioStreamReason::CaptureUnavailable,
                ),
            )
            .await?;
        }
        loop {
        let host_pen_pointer_due = host_pen_pointer
            .as_ref()
            .and_then(arcen_input::bridged_pen::HostPenPointer::due_at);
        tokio::select! {
            event = usb_forwarding.next_event() => {
                let output = usb_forwarding.handle(event).await;
                send_usb_forward_output(&control_tx, output).await?;
            }
            _ = native_tablet_tick.tick(), if native_tablet.needs_poll() => {
                let output = native_tablet.poll(std::time::Instant::now());
                send_native_tablet_output(
                    &control_tx,
                    output,
                    &mut pen,
                    host_pen_pointer.as_mut(),
                    &mut pending_pointer_message,
                )
                .await?;
            }
            () = sleep_until_due(host_pen_pointer_due), if host_pen_pointer_due.is_some() => {
                if let Some(record) = host_pen_pointer
                    .as_mut()
                    .and_then(|pointer| pointer.take_record(std::time::Instant::now()))
                {
                    pending_pointer_message = Some(Message::Binary(record.to_vec()));
                    flush_cursor_message(&control_tx, &mut pending_pointer_message);
                }
            }
            changed = async { cursor_messages.as_mut()?.changed().await.ok() },
                if cursor_messages.is_some() =>
            {
                match changed {
                    Some(()) => {
                        let message = cursor_messages
                            .as_mut()
                            .and_then(|messages| messages.borrow_and_update().clone());
                        if let Some(message) = message {
                            pending_cursor_message = Some(match message {
                                crate::cursor_watcher::CursorMessage::Shape(json) => {
                                    Message::Text(json)
                                }
                                crate::cursor_watcher::CursorMessage::Record(record) => {
                                    Message::Binary(record)
                                }
                            });
                            flush_cursor_message(&control_tx, &mut pending_cursor_message);
                        }
                    }
                    None => cursor_messages = None,
                }
            }
            changed = async { keymap_notices.as_mut()?.changed().await.ok() },
                if keymap_notices.is_some() =>
            {
                match changed {
                    Some(()) => {
                        let notice = keymap_notices
                            .as_mut()
                            .and_then(|notices| notices.borrow_and_update().clone());
                        if let Some(json) = notice {
                            pending_keymap_message = Some(Message::Text(json));
                            flush_cursor_message(&control_tx, &mut pending_keymap_message);
                        }
                    }
                    None => keymap_notices = None,
                }
            }
            _ = microphone_tick.tick(), if microphone.is_some() => {
                if let Some(ingress) = microphone.as_mut() {
                    if let Err(error) = ingress.playout_tick() {
                        tracing::warn!(
                            target: AUDIO,
                            event = microphone_failure_event(error),
                            sid = %session_log_id,
                            generation = ingress.generation(),
                            reason = ?error,
                            "Windows microphone playout failed"
                        );
                        if let Err(error) =
                            shutdown_microphone(&mut microphone, "playout_failure").await
                        {
                            fatal_cleanup = Some(error.to_string());
                            break Err(error.to_string());
                        }
                        if control_tx.send(WriterControl::Message(Message::Text(
                            serde_json::to_string(
                                &arcen_protocol::messages::MicrophoneStreamResultMsg::disabled(
                                    arcen_protocol::messages::MicrophoneStreamReason::BackendUnavailable,
                                ),
                            )
                            .expect("microphone result serializes"),
                        ))).await.is_err() {
                            break Err(
                                "outbound writer closed before microphone disable".to_string()
                            );
                        }
                    }
                }
            }
            _ = idr_retry_tick.tick() => {
                flush_cursor_message(&control_tx, &mut pending_cursor_message);
                flush_cursor_message(&control_tx, &mut pending_keymap_message);
                flush_cursor_message(&control_tx, &mut pending_pointer_message);
                video.retry_pending_keyframes(|monitor_id| {
                    video_pipelines.request_keyframe(
                        monitor_id,
                        "websocket_video_queue_recovery_retry",
                    )
                });
            }
            () = audio_send_state.wait_for_codec_failure() => {
                if let Err(error) = audio_capture.recover_after_codec_failure(&control_tx).await {
                    break Err(error);
                }
            }
            routed = frame_ingress.pop() => {
                let Some(routed) = routed else {
                    break Err("capenc frame router exited".to_string());
                };
                let (monitor_id, plan, frame, idr, ack) = match routed {
                    RoutedFrameEvent::Frame {
                        monitor_id,
                        plan,
                        frame,
                        idr,
                        ack,
                    } => (monitor_id, plan, frame, idr, ack),
                    RoutedFrameEvent::Closed(monitor_id) => {
                        break Err(format!("capenc engine exited for monitor {monitor_id}"));
                    }
                };
                if !cursor_result_sent {
                    let result = CursorModeResultMsg {
                        requested: cursor_mode,
                        active: cursor_mode,
                        accepted: true,
                        reason: CursorModeReason::default(),
                        cursor_images: cursor_images_active,
                        cursor_positions: cursor_positions_active,
                        ..CursorModeResultMsg::default()
                    };
                    let text = serde_json::to_string(&result)
                        .map_err(|error| format!("serialize cursor mode result: {error}"))?;
                    if control_tx
                        .send(WriterControl::Message(Message::Text(text.into())))
                        .await
                        .is_err()
                    {
                        break Err("outbound writer closed before cursor confirmation".to_string());
                    }
                    cursor_result_sent = true;
                }
                let (topology_generation, stream_epoch) =
                    match video_pipelines.region_stream_identity(monitor_id) {
                        Ok(identity) => identity,
                        Err(error) => break Err(error),
                    };
                let message = frame_message(
                    &plan,
                    &frame,
                    monitor_id,
                    topology_generation,
                    stream_epoch,
                );
                match video.push(
                    monitor_id,
                    OutboundVideo {
                        monitor_id,
                        message: Message::Binary(message.into()),
                        refine: frame.refine.clone(),
                    },
                    frame.keyframe,
                ) {
                    VideoPushResult::Enqueued { cleared } => {
                        dropped_frames += cleared as u64;
                    }
                    VideoPushResult::Dropped {
                        count,
                        recovery_started,
                        idr_request,
                        ..
                    } => {
                        dropped_frames += count as u64;
                        let reason = if recovery_started {
                            "websocket_video_queue_drop"
                        } else {
                            "websocket_video_queue_awaiting_keyframe"
                        };
                        if idr_request {
                            let delivered = idr.request(reason);
                            video.note_keyframe_request_handoff(monitor_id, delivered);
                        }
                        tracing::debug!(
                            target: SESSION,
                            dropped_frames,
                            recovery_started,
                            idr_request,
                            "outbound video AU suppressed until replacement IDR"
                        );
                    }
                    VideoPushResult::Closed(_) => {
                        break Err("outbound writer closed".to_string());
                    }
                }
                let _ = ack.send(());
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<arcen_session::agent_relay::ServiceMessage>(&text) {
                            Ok(arcen_session::agent_relay::ServiceMessage::PathSignal { signal, .. }) => {
                                *latest_path_signal
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(signal);
                                continue;
                            }
                            Ok(arcen_session::agent_relay::ServiceMessage::VideoReleased { released, .. }) => {
                                video.release_relayed(released);
                                continue;
                            }
                            _ => {}
                        }
                        if let Some(reply) = crate::usb_forward::UsbipReply::decode(&text) {
                            usb_forwarding.deliver(reply);
                            continue;
                        }
                        if let Some(record) = arcen_protocol::messages::DeckUsbDeviceRecord::parse(&text) {
                            let output = match record {
                                arcen_protocol::messages::DeckUsbDeviceRecord::Attach(attach) => {
                                    usb_forwarding
                                        .attach(attach.device, attach.usb_device, attach.reason.as_str())
                                        .await
                                }
                                arcen_protocol::messages::DeckUsbDeviceRecord::Detach(detach) => {
                                    usb_forwarding.detach(detach.device, detach.reason.as_str()).await
                                }
                                arcen_protocol::messages::DeckUsbDeviceRecord::Malformed => {
                                    tracing::warn!(target: INPUT, "malformed USB device record from the Deck ignored");
                                    Vec::new()
                                }
                            };
                            send_usb_forward_output(&control_tx, output).await?;
                            continue;
                        }
                       let microphone_stop = serde_json::from_str::<serde_json::Value>(&text)
                           .ok()
                           .filter(|value| msg_type(value) == Some(MICROPHONE_STREAM_STOP));
                       if let Some(value) = microphone_stop {
                           let stop = serde_json::from_value::<MicrophoneStreamStopMsg>(value);
                           match stop {
                               Ok(stop)
                                   if stop.is_valid()
                                       && microphone_generation == Some(stop.generation) =>
                               {
                                   if let Err(error) =
                                       shutdown_microphone(&mut microphone, "client_stop").await
                                   {
                                       fatal_cleanup = Some(error.to_string());
                                       break Err(error.to_string());
                                   }
                                   tracing::info!(
                                       target: AUDIO,
                                       reason = ?stop.reason,
                                       "client stopped microphone publication"
                                   );
                                   continue;
                               }
                               _ => break Err(
                                   "invalid microphone_stream_stop for active generation".to_string()
                               ),
                           }
                       }
                       if is_clipboard_data_message(&text) {
                           handle_clipboard_offer(
                               text.as_ref(),
                               clipboard_negotiation,
                               clipboard_reassembler.as_mut(),
                           );
                           continue;
                       }
                       match AgentAttachmentCommand::decode(text.as_ref()) {
                            Ok(Some(command)) if command.action == AgentAttachmentAction::Detach => {
                                detached = true;
                                break Ok(());
                            }
                            Ok(Some(_)) => {
                                break Err(
                                    "attachment command is invalid while media is active".to_string()
                                );
                            }
                            Ok(None) => {}
                            Err(error) => break Err(error),
                        }
                        match AgentControl::decode(text.as_ref()) {
                            Ok(Some(control)) => {
                                let mut errors = Vec::new();
                                let profile = arcen_telemetry::OperationalProfile::try_from(
                                    control.profile_level,
                                )
                                    .map_err(|error| error.to_string())?;
                                let filter_result = if control.use_configured_filter {
                                    log_controller.reload_configured(profile)
                                } else {
                                    log_controller.reload_profile(profile)
                                };
                                session_health.set_targets(control.qos_targets);
                                if let Err(error) = filter_result {
                                    errors.push(error);
                                }
                                pending_reopen_generation =
                                    pending_reopen_generation.max(control.reopen_generation);
                                if pending_reopen_generation > applied_reopen_generation {
                                    match log_controller.reopen_log() {
                                        Ok(()) => {
                                            applied_reopen_generation = pending_reopen_generation;
                                        }
                                        Err(error) => errors.push(error),
                                    }
                                }
                                if errors.is_empty() {
                                    last_log_control_error = None;
                                } else {
                                    report_log_control_error(
                                        errors.join("; "),
                                        &mut last_log_control_error,
                                    );
                                }
                                tracing::info!(
                                    target: SESSION,
                                    sequence = control.sequence,
                                    profile_level = control.profile_level,
                                    configured = control.use_configured_filter,
                                    reopen_generation = control.reopen_generation,
                                    "private agent logging control applied"
                                );
                                continue;
                            }
                            Ok(None) => {}
                            Err(error) => break Err(error),
                        }
                        if let Some(update) = parse_display_update(text.as_ref()) {
                            let current_size = display.report().applied;
                            if video_pipelines.is_multi_monitor() {
                                send_display_update_result(
                                    &control_tx,
                                    display_update_result(
                                        update.sequence,
                                        false,
                                        current_size,
                                        "multi-monitor topology is fixed; reconnect after changing displays",
                                    ),
                                )
                                .await?;
                                continue;
                            }
                            let resize_availability =
                                windows_display_update_availability(display.report());
                            if !resize_availability.supported {
                                send_display_update_result(
                                    &control_tx,
                                    display_update_result(
                                        update.sequence,
                                        false,
                                        current_size,
                                        resize_availability.rejection_message(),
                                    ),
                                )
                                .await?;
                                continue;
                            }
                            if update.sequence <= last_display_update_sequence {
                                send_display_update_result(
                                    &control_tx,
                                    display_update_result(
                                        update.sequence,
                                        false,
                                        current_size,
                                        "stale display_update sequence",
                                    ),
                                )
                                .await?;
                                continue;
                            }
                            last_display_update_sequence = update.sequence;
                            let requested = match validate_display_update(&update, &media_plan) {
                                Ok(requested) => requested,
                                Err(error) => {
                                    tracing::warn!(
                                        target: DISPLAY,
                                        sequence = update.sequence,
                                        width = update.width,
                                        height = update.height,
                                        %error,
                                        "rejected invalid display_update"
                                    );
                                    send_display_update_result(
                                        &control_tx,
                                        display_update_result(
                                            update.sequence,
                                            false,
                                            current_size,
                                            error,
                                        ),
                                    )
                                    .await?;
                                    continue;
                                }
                            };
                            if requested == current_size {
                                send_display_update_result(
                                    &control_tx,
                                    display_update_result(
                                        update.sequence,
                                        true,
                                        current_size,
                                        "",
                                    ),
                                )
                                .await?;
                                continue;
                            }
                            if let Some(last) = last_display_update_at {
                                let elapsed = std::time::Instant::now().duration_since(last);
                                if elapsed < DISPLAY_UPDATE_MIN_INTERVAL {
                                    tokio::time::sleep(DISPLAY_UPDATE_MIN_INTERVAL - elapsed).await;
                                }
                            }
                            tracing::info!(
                                target: DISPLAY,
                                sequence = update.sequence,
                                requested = %requested,
                                reason = %update.reason,
                                "mid-session stream resize begin"
                            );

                            let single = video_pipelines
                                .single_mut()
                                .expect("multi-monitor resize rejected above");
                            // Closed first, as at teardown: a canvas reader
                            // waits for room until the queue closes, and a
                            // reader that stopped reading would leave capenc
                            // blocked on its pipe, deaf to STOP.
                            single.frames.close();
                            single.frames.clear();
                            single.capenc.shutdown().await;
                            dropped_frames =
                                dropped_frames.saturating_add(video.clear() as u64);
                            writer_audio_barrier(&control_tx).await?;

                            if let Err(error) = display
                                .single_mut()
                                .expect("multi-monitor display updates are rejected above")
                                .retarget_exact(requested)
                            {
                                tracing::warn!(
                                    target: DISPLAY,
                                    sequence = update.sequence,
                                    %error,
                                    "mid-session display retarget failed"
                                );
                                match recover_previous_attachment_media(
                                    cfg,
                                    display
                                        .single_mut()
                                        .expect("display-update recovery is single-monitor"),
                                    current_size,
                                    cursor_mode,
                                    session_log_id,
                                    deskside_capture_binding,
                                    &media_plan,
                                )
                                .await
                                {
                                    Ok(previous) => {
                                        let (new_injector, new_pen, pipeline) = previous
                                            .into_single()
                                            .expect("resize recovery is single-monitor");
                                        injector = new_injector;
                                        pen = new_pen;
                                        media_plan = pipeline.plan;
                                        video_pipelines = PreparedVideo::Single(pipeline);
                                        video.set_refine_lane(video_pipelines.take_refine_lane());
                                        let next_backend =
                                            video_pipelines.aggregate_accelerator_class();
                                        if next_backend != aggregate_backend {
                                            aggregate_backend = next_backend;
                                            send_served_pipeline_update(
                                                &control_tx,
                                                cfg,
                                                &media_plan,
                                                aggregate_backend,
                                            )
                                            .await?;
                                        }
                                        rate_task =
                                            spawn_rate_task(media_plan, &video_pipelines);
                                        frame_ingress =
                                            RoutedFrameIngress::start(&video_pipelines, &video);
                                        last_display_update_at =
                                            Some(std::time::Instant::now());
                                        send_display_update_result(
                                            &control_tx,
                                            display_update_result(
                                                update.sequence,
                                                false,
                                                display.report().applied,
                                                format!(
                                                    "display retarget failed: {error}"
                                                ),
                                            ),
                                        )
                                        .await?;
                                        tracing::warn!(
                                            target: DISPLAY,
                                            sequence = update.sequence,
                                            applied = %current_size,
                                            "mid-session display_update rejected; previous media restored and attachment retained"
                                        );
                                        continue;
                                    }
                                    Err(recovery_error) => {
                                        send_display_update_result(
                                            &control_tx,
                                            display_update_result(
                                                update.sequence,
                                                false,
                                                display.report().applied,
                                                format!(
                                                    "display retarget failed: {error}; recovery failed: {recovery_error}"
                                                ),
                                            ),
                                        )
                                        .await?;
                                        break Err(format!(
                                            "display_update failed and previous media could not be restored: {error}; {recovery_error}"
                                        ));
                                    }
                                }
                            }

                            let replacement = match prepare_resized_attachment_media(
                                cfg,
                                display
                                    .single_mut()
                                    .expect("display-update replacement is single-monitor"),
                                cursor_mode,
                                session_log_id,
                                deskside_capture_binding,
                                &media_plan,
                            )
                            .await
                            {
                                Ok(replacement) => replacement,
                                Err(error) => {
                                    tracing::warn!(
                                        target: CAPENC,
                                        sequence = update.sequence,
                                        %error,
                                        "replacement media generation failed after display_update"
                                    );
                                    match recover_previous_attachment_media(
                                        cfg,
                                        display
                                            .single_mut()
                                            .expect("display-update recovery is single-monitor"),
                                        current_size,
                                        cursor_mode,
                                        session_log_id,
                                        deskside_capture_binding,
                                        &media_plan,
                                    )
                                    .await
                                    {
                                        Ok(previous) => {
                                            let (new_injector, new_pen, pipeline) = previous
                                                .into_single()
                                                .expect("resize recovery is single-monitor");
                                            injector = new_injector;
                                            pen = new_pen;
                                            media_plan = pipeline.plan;
                                            video_pipelines = PreparedVideo::Single(pipeline);
                                            video.set_refine_lane(video_pipelines.take_refine_lane());
                                            let next_backend =
                                                video_pipelines.aggregate_accelerator_class();
                                            if next_backend != aggregate_backend {
                                                aggregate_backend = next_backend;
                                                send_served_pipeline_update(
                                                    &control_tx,
                                                    cfg,
                                                    &media_plan,
                                                    aggregate_backend,
                                                )
                                                .await?;
                                            }
                                            rate_task =
                                                spawn_rate_task(media_plan, &video_pipelines);
                                            frame_ingress =
                                                RoutedFrameIngress::start(&video_pipelines, &video);
                                            last_display_update_at =
                                                Some(std::time::Instant::now());
                                            send_display_update_result(
                                                &control_tx,
                                                display_update_result(
                                                    update.sequence,
                                                    false,
                                                    display.report().applied,
                                                    format!(
                                                        "capture restart failed: {error}"
                                                    ),
                                                ),
                                            )
                                            .await?;
                                            tracing::warn!(
                                                target: DISPLAY,
                                                sequence = update.sequence,
                                                applied = %current_size,
                                                "mid-session display_update rejected; previous media restored and attachment retained"
                                            );
                                            continue;
                                        }
                                        Err(recovery_error) => {
                                            send_display_update_result(
                                                &control_tx,
                                                display_update_result(
                                                    update.sequence,
                                                    false,
                                                    display.report().applied,
                                                    format!(
                                                        "capture restart failed: {error}; recovery failed: {recovery_error}"
                                                    ),
                                                ),
                                            )
                                            .await?;
                                            break Err(format!(
                                                "display_update replacement failed and previous media could not be restored: {error}; {recovery_error}"
                                            ));
                                        }
                                    }
                                }
                            };
                            let (new_injector, new_pen, pipeline) = replacement
                                .into_single()
                                .expect("display_update replacement is single-monitor");
                            injector = new_injector;
                            pen = new_pen;
                            if host_pen_pointer.is_some() {
                                host_pen_pointer = host_pen_pointer_for(display.report());
                            }
                            media_plan = pipeline.plan;
                            video_pipelines = PreparedVideo::Single(pipeline);
                            video.set_refine_lane(video_pipelines.take_refine_lane());
                            let next_backend = video_pipelines.aggregate_accelerator_class();
                            if next_backend != aggregate_backend {
                                aggregate_backend = next_backend;
                                send_served_pipeline_update(
                                    &control_tx,
                                    cfg,
                                    &media_plan,
                                    aggregate_backend,
                                )
                                .await?;
                            }
                            rate_task = spawn_rate_task(media_plan, &video_pipelines);
                            frame_ingress = RoutedFrameIngress::start(&video_pipelines, &video);
                            last_display_update_at = Some(std::time::Instant::now());
                            let applied = display.report().applied;
                            let capture_output_index = display.report().capture_output_index;
                            send_display_update_result(
                                &control_tx,
                                display_update_result(update.sequence, true, applied, ""),
                            )
                            .await?;
                            tracing::info!(
                                target: DISPLAY,
                                sequence = update.sequence,
                                requested = %requested,
                                applied = %applied,
                                capture_output_index,
                                "mid-session stream resize applied; replacement media ready"
                            );
                            continue;
                        }
                        let inbound = handle_inbound(
                            text.as_ref(),
                            &mut injector,
                            &mut pen,
                            &mut region_input,
                            &video_pipelines,
                            &mut input_sequence,
                        ).await;
                        if let Some(telemetry) = inbound.client_telemetry {
                            session_health.record_client_at(
                                monotonic_ms_since(health_started_at),
                                Some(telemetry),
                            );
                        }
                        if let Some(input_type) = inbound.input_type {
                            input_events = input_events.saturating_add(1);
                            last_input_type = input_type;
                        }
                        if let Some((enabled, bitrate_kbps)) = inbound.audio_quality {
                            let target = audio_capture.audio.policy.resolve(
                                audio_capture.audio.peer.as_ref(),
                                enabled,
                            );
                            let preannounced = target.is_enabled() && target.result().is_some();
                            if preannounced {
                                writer_audio_result_barrier(
                                    &control_tx,
                                    target
                                        .result()
                                        .expect("audio-v1 enabled stream has a result"),
                                )
                                .await?;
                            }
                            if let Err(error) = audio_capture
                                .set_quality(enabled, bitrate_kbps, Some(&control_tx))
                                .await {
                                break Err(error);
                            }
                            if preannounced && !audio_capture.send_state.is_enabled() {
                                writer_audio_result_barrier(
                                    &control_tx,
                                    AudioStreamResultMsg::disabled(
                                        arcen_protocol::messages::AudioStreamReason::CaptureUnavailable,
                                    ),
                                )
                                .await?;
                            } else if !preannounced {
                                if let Some(result) = audio_capture.audio.resolve().result() {
                                    writer_audio_result_barrier(&control_tx, result).await?;
                                }
                            }
                        }
                        if let Some(reply) = inbound.reply {
                            match control_tx
                                .try_send(WriterControl::Message(Message::Text(reply.into())))
                            {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    tracing::debug!(target: SESSION, "best-effort control reply dropped");
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    break Err("outbound writer closed".to_string());
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        // A forwarded device's completion goes to its own
                        // gate; the tablet's (or any for an older Deck) to
                        // Native tablet, as before.
                        if let Some(output) = usb_forwarding.deck_frame(&bytes).await {
                            send_usb_forward_output(&control_tx, output).await?;
                        } else if native_tablet.takes(&bytes) {
                            let output = native_tablet.on_deck_frame(&bytes, std::time::Instant::now());
                            send_native_tablet_output(
                                &control_tx,
                                output,
                                &mut pen,
                                host_pen_pointer.as_mut(),
                                &mut pending_pointer_message,
                            )
                            .await?;
                        } else if bytes.first().copied() == Some(FrameType::AudioUpstream as u8) {
                            if let Some(ingress) = microphone.as_mut() {
                                match ingress.ingest(&bytes) {
                                    Ok(arcen_media::audio::MicrophoneIngestOutcome::DroppedWrongGeneration) => {
                                        if let Some(suppressed) = microphone_order_warning.observe() {
                                            tracing::warn!(
                                                target: AUDIO,
                                                event = "mic_frame_rejected",
                                                sid = %session_log_id,
                                                generation = ingress.generation(),
                                                reason = "wrong_generation",
                                                suppressed_since_last = suppressed,
                                                "microphone frame rejected"
                                            );
                                        }
                                    }
                                    Ok(arcen_media::audio::MicrophoneIngestOutcome::Reset) => {
                                        if let Some(suppressed) = microphone_order_warning.observe() {
                                            tracing::warn!(
                                                target: AUDIO,
                                                event = "mic_frame_rejected",
                                                sid = %session_log_id,
                                                generation = ingress.generation(),
                                                reason = "discontinuity",
                                                suppressed_since_last = suppressed,
                                                "microphone ordering discontinuity reset"
                                            );
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(error) => {
                                        if let Some(suppressed) =
                                            microphone_protocol_warning.observe()
                                        {
                                            tracing::warn!(
                                                target: AUDIO,
                                                event = "mic_frame_rejected",
                                                sid = %session_log_id,
                                                generation = ingress.generation(),
                                                reason = ?error,
                                                suppressed_since_last = suppressed,
                                                "malformed or unauthorized microphone frame rejected"
                                            );
                                        }
                                    }
                                }
                            } else {
                                unauthorized_microphone_frames =
                                    unauthorized_microphone_frames.saturating_add(1);
                                unauthorized_microphone_frames_interval =
                                    unauthorized_microphone_frames_interval.saturating_add(1);
                                if let Some(suppressed) =
                                    microphone_authorization_warning.observe()
                                {
                                    tracing::warn!(
                                        target: AUDIO,
                                        event = "mic_frame_rejected",
                                        sid = %session_log_id,
                                        reason = "not_negotiated",
                                        suppressed_since_last = suppressed,
                                        "unauthorized microphone frame rejected"
                                    );
                                }
                            }
                        } else if bytes.first().copied() == Some(FrameType::Clipboard as u8) {
                            handle_clipboard_chunk(
                                &bytes,
                                clipboard_negotiation,
                                clipboard_reassembler.as_mut(),
                                clipboard_runtime.as_ref(),
                            );
                        } else {
                            tracing::warn!(target: SESSION, "unexpected client binary frame dropped");
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        if control_tx
                            .try_send(WriterControl::Message(Message::Close(None)))
                            .is_err()
                        {
                            tracing::debug!(target: SESSION, "close reply not queued");
                        }
                        break Ok(());
                    }
                    None => break Ok(()),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break Err(format!("WebSocket receive failed: {error}")),
                }
            }
            () = crate::deskside::desk_alarm().notified() => {
                if let Err(refusal) = crate::deskside::desk_watch_verdict() {
                    break Err(refusal.deck_reason());
                }
                tell_desk_privacy(&control_tx);
            }
            _ = health.tick() => {
                if let Err(error) = verify_deskside_supervision(
                    cfg,
                    deskside_hook_proof.as_ref(),
                    deskside_capture_binding,
                )
                .await
                {
                    break Err(error);
                }
                // A session display whose mode changed under the session
                // (#605: set in the NVIDIA Control Panel) is read back and
                // the Deck's layout applied again; capture and input never
                // run on a desktop the plan does not describe.
                #[cfg(windows)]
                if let Err(error) =
                    keep_session_displays(display, resolved_display_hdr_intent(cfg))
                {
                    break Err(error);
                }
                tell_desk_privacy(&control_tx);
                if let Some(reassembler) = clipboard_reassembler.as_mut() {
                    let _ = reassembler.expire(std::time::Instant::now());
                }
                if pending_reopen_generation > applied_reopen_generation {
                    match log_controller.reopen_log() {
                        Ok(()) => {
                            applied_reopen_generation = pending_reopen_generation;
                            last_log_control_error = None;
                        }
                        Err(error) => {
                            report_log_control_error(error, &mut last_log_control_error);
                        }
                    }
                }
                health_sequence += 1;
                audio_health_ticks += 1;
                network_probe_ticks += 1;
                if network_probe_ticks.is_multiple_of(5) {
                    let next_network = crate::netinfo::snapshot(peer);
                    let transition = match (&network_snapshot, &next_network) {
                        (Some(old), Some(new)) if old != new => Some((
                            LifecycleEventKind::NetworkPathChanged,
                            crate::netinfo::changed_fields(old, new),
                        )),
                        (Some(old), None) => {
                            network_lost_at = Some(now_ms_u64());
                            Some((
                                LifecycleEventKind::NetworkPathLost,
                                crate::netinfo::lost_fields(old),
                            ))
                        }
                        (None, Some(new)) => Some((
                            LifecycleEventKind::NetworkPathRestored,
                            crate::netinfo::restored_fields(
                                new,
                                network_lost_at
                                    .take()
                                    .map_or(0, |lost| now_ms_u64().saturating_sub(lost)),
                            ),
                        )),
                        _ => None,
                    };
                    if let Some((kind, fields)) = transition {
                        crate::emit_lifecycle_event_with_context(
                            emitter,
                            kind,
                            session_log_id.clone(),
                            fields,
                            Some(user.to_owned()),
                            local_hostname(),
                            Some(peer.to_owned()),
                            None,
                        );
                    }
                    network_snapshot = next_network;
                }
                let pong = HealthPongMsg {
                    msg_type: HEALTH_PONG.to_string(),
                    ping_timestamp_ms: 0,
                    sequence: health_sequence,
                    server_timestamp_ms: now_ms_u64(),
                    server_state: ServerState::Streaming.as_str().to_string(),
                };
                let timestamp_ms = monotonic_ms_since(health_started_at);
                let (sent_frames, bytes_sent) = video_stats.snapshot();
                crate::session_end::observe_attachment(sent_frames, dropped_frames);
                let pipeline = video_pipelines.primary_pipeline_telemetry();
                // capenc's latest second: what it encoded against what the
                // capture delivered. A multi-monitor session is not governed.
                if video_pipelines.pipelines().len() == 1 {
                    if let Some(step) = governor.as_mut().and_then(|governor| {
                        // What capenc captured plus what the source
                        // produced while it was away encoding.
                        let source = arcen_media::video::SourceEvidence {
                            delivered: (pipeline.capture_fps > 0.0)
                                .then(|| pipeline.capture_fps.round() as u32),
                            behind: pipeline
                                .capture_behind
                                .map(|behind| u32::try_from(behind).unwrap_or(u32::MAX)),
                            pacing: None,
                        };
                        // capenc's own working time is the proof that the
                        // encoder, not WGC's uneven cadence, kept the rate
                        // down.
                        let load = arcen_media::video::EncoderLoad {
                            busy_ms: pipeline
                                .busy_ms
                                .map(|busy| u32::try_from(busy).unwrap_or(u32::MAX)),
                            pacing: None,
                            budget_bound: false,
                        };
                        governor.observe(
                            pipeline.encoder_fps.round() as u32,
                            source.source_fps(),
                            asked_fps.load(Ordering::Relaxed),
                            load,
                        )
                    }) {
                        log_governor_step(step, media_plan.fps);
                        governed_fps.store(step.fps, Ordering::Relaxed);
                    }
                }
                let target_fps = governed_fps.load(Ordering::Relaxed).max(1);
                let (content, monitor_content) = video_pipelines.take_content(target_fps);
                let mut counters = arcen_observability::HostCounters {
                    frames_sent: sent_frames,
                    frames_dropped: dropped_frames,
                    bytes_sent,
                    input_events,
                    last_input_sequence: input_sequence.last_nonzero(),
                    last_input_type,
                    content: arcen_observability::ContentEvidence::Rate(content.fps_content),
                    outputs: u32::try_from(video_pipelines.pipelines().len()).unwrap_or(1),
                    // Each monitor at its own rate.
                    outputs_fps_target: content.fps_target,
                    stalled_outputs: 0,
                    stalled_stream: None,
                };
                // Each monitor's own rate, and the one that fell behind its
                // content named with why (ADR 0026: degrade visibly).
                // Observed first: a monitor that sent nothing while its
                // content changed makes the session's window critical.
                let mut monitor_lines = Vec::new();
                if !monitor_content.is_empty() {
                    let sent = video_stats.monitor_snapshot();
                    let monitor_counters: Vec<arcen_observability::MonitorCounters> =
                        monitor_content
                            .iter()
                            .map(|(monitor, target, content)| {
                                arcen_observability::MonitorCounters {
                                    session_monitor_id: *monitor,
                                    fps_target: *target,
                                    frames_sent: sent.get(monitor).map_or(0, |(frames, _)| *frames),
                                    content_fps: *content,
                                }
                            })
                            .collect();
                    let (monitors, changes) = monitor_rates.observe(
                        timestamp_ms,
                        &monitor_counters,
                        &session_health.targets(),
                    );
                    for change in &changes {
                        arcen_observability::log_monitor_rate_change(change);
                    }
                    monitor_lines = monitors;
                    counters.stalled_outputs = monitor_rates.stalled_outputs();
                    counters.stalled_stream = monitor_rates.stalled_stream();
                }
                let observation = session_health.observe(timestamp_ms, target_fps, counters);
                crate::session_end::note_monitors_served(counters.outputs.max(1));
                crate::session_end::note_worst_health(session_health.worst_committed());
                if let Some(error) = &observation.clock_error {
                    tracing::warn!(
                        target: crate::logging::HEALTH,
                        sid = %session_log_id,
                        %error,
                        "health tracker rejected a non-monotonic tick; assessment skipped"
                    );
                }
                let mut stats = arcen_observability::SessionHealth::health_stats(
                    &observation,
                    counters,
                    target_fps,
                    media_plan.codec_token(),
                    media_plan.chroma_token(),
                    display_report.applied.to_string(),
                );
                stats.capture_time_ms = pipeline.average_stage_ms;
                stats.encode_time_ms = pipeline.average_encode_ms;
                // A secure prompt has the input (#449): the Deck names it,
                // served or not.
                stats.host_notice = crate::secure_desktop::host_notice()
                    .map(|notice| notice.token().to_owned());
                stats.path = path_signal_connection.as_ref().map(|connection| {
                    path_quality.sample(path_quality_started.elapsed(), connection)
                });
                stats.monitors = monitor_lines;
                if let Some((kind, fields)) = observation.transition.as_ref() {
                    crate::emit_lifecycle_event_with_context(
                        emitter,
                        *kind,
                        session_log_id.clone(),
                        fields.clone(),
                        Some(user.to_owned()),
                        local_hostname(),
                        Some(peer.to_owned()),
                        observation.committed,
                    );
                }
                if observation.snapshot_due {
                    let snapshot_fields = arcen_observability::session_health::snapshot_fields(
                        &observation,
                        session_health
                            .client()
                            .and_then(|telemetry| telemetry.network.as_ref()),
                    );
                    crate::emit_lifecycle_event_with_context(
                        emitter,
                        LifecycleEventKind::HealthSnapshot,
                        session_log_id.clone(),
                        snapshot_fields,
                        Some(user.to_owned()),
                        local_hostname(),
                        Some(peer.to_owned()),
                        observation.committed,
                    );
                    // Pipeline metrics ride a Level 3 event rather than the
                    // canonical snapshot. `HEALTH_SNAPSHOT` carries a closed
                    // field schema, and these four keys are not in it, so
                    // attaching them made `ValidatedLifecycleEvent::new` reject
                    // the event and canonical delivery be skipped entirely —
                    // costing the snapshot to gain four fields nobody ever saw.
                    // Declaring them is the alternative, but that changes a
                    // schema mirrored in
                    // `scripts/observability_event_definitions.py` and gated by
                    // `scripts/validate_observability.py`.
                    tracing::debug!(
                        target: crate::logging::HEALTH,
                        sid = %session_log_id,
                        pipeline_capture_fps_milli = metric_milli(pipeline.capture_fps),
                        pipeline_encoder_fps_milli = metric_milli(pipeline.encoder_fps),
                        pipeline_stage_us = metric_milli(pipeline.average_stage_ms),
                        pipeline_encode_us = metric_milli(pipeline.average_encode_ms),
                        "capture and encode pipeline snapshot"
                    );
                    if let Some(client) = session_health.client() {
                        let qos = client.qos.as_ref();
                        let network = client.network.as_ref();
                        tracing::debug!(
                            target: crate::logging::HEALTH,
                            sid = %session_log_id,
                            client_frames_received = ?qos.and_then(|sample| sample.frames_received),
                            client_frames_decoded = ?qos.and_then(|sample| sample.frames_decoded),
                            client_frames_presented = ?qos.and_then(|sample| sample.frames_presented),
                            client_frames_dropped = ?qos.and_then(|sample| sample.frames_dropped),
                            client_decode_ms = ?qos.and_then(|sample| sample.decode_time_ms),
                            client_display_ms = ?qos.and_then(|sample| sample.display_time_ms),
                            client_input_send_ms = ?qos.and_then(|sample| sample.input_send_time_ms),
                            client_sample_age_ms = ?qos.and_then(|sample| sample.sample_age_ms),
                            client_interface = ?network.map(|snapshot| snapshot.interface_kind()),
                            client_scope = ?network.map(|snapshot| snapshot.scope()),
                            client_link_mbps = ?network.and_then(|snapshot| snapshot.link_mbps()),
                            client_rssi_dbm = ?network.and_then(|snapshot| snapshot.rssi_dbm()),
                            client_mtu = ?network.and_then(|snapshot| snapshot.mtu()),
                            "client telemetry snapshot"
                        );
                    }
                    emitter.emit_drop_notices(arcen_observability::LifecycleContext {
                        sid: session_log_id.clone(),
                        user: Some(user.to_owned()),
                        host: local_hostname(),
                        peer_addr: Some(peer.to_owned()),
                        health_state: observation.committed,
                    });
                }
                if let Ok(text) = serde_json::to_string(&pong) {
                    let _ = control_tx
                        .try_send(WriterControl::Message(Message::Text(text.into())));
                }
                if let Ok(text) = serde_json::to_string(&stats) {
                    let _ = control_tx
                        .try_send(WriterControl::Message(Message::Text(text.into())));
                }
                if let Ok(text) = serde_json::to_string(&AgentHealth::new(observation.committed)) {
                    let _ = control_tx.try_send(WriterControl::Message(Message::Text(text)));
                }
                if let Some(audio_stats) = audio_capture.telemetry() {
                    if audio_health_ticks.is_multiple_of(MICROPHONE_STATS_HEALTH_TICKS) {
                        tracing::info!(
                            target: AUDIO,
                            packets = audio_stats.packets,
                            bytes = audio_stats.bytes,
                            sent_packets = audio_stats.sent_packets,
                            sent_bytes = audio_stats.sent_bytes,
                            queue_drops = audio_stats.queue_drops,
                            queued_packets = audio.len(),
                            capture_errors = audio_stats.capture_errors,
                            restarts = audio_stats.restarts,
                            discontinuities = audio_stats.discontinuities,
                            underruns = audio_stats.underruns,
                            silent_frames = audio_stats.silent_frames,
                            idle_periods = audio_stats.idle_periods,
                            timestamp_gap_ms = audio_stats.timestamp_gap_ms,
                            "audio capture OK working"
                        );
                    } else {
                        tracing::debug!(
                            target: AUDIO,
                            packets = audio_stats.packets,
                            sent_packets = audio_stats.sent_packets,
                            queue_drops = audio_stats.queue_drops,
                            queued_packets = audio.len(),
                            underruns = audio_stats.underruns,
                            idle_periods = audio_stats.idle_periods,
                            "audio capture heartbeat"
                        );
                    }
                }
                if audio_health_ticks.is_multiple_of(MICROPHONE_STATS_HEALTH_TICKS) {
                    let unauthorized_frames =
                        std::mem::take(&mut unauthorized_microphone_frames_interval);
                    if let Some(ingress) = microphone.as_mut() {
                        let stats = ingress.take_interval_stats();
                        tracing::info!(
                            target: AUDIO,
                            event = "mic_windows_stats",
                            sid = %session_log_id,
                            generation = ingress.generation(),
                            received_frames = stats.received_frames,
                            received_bytes = stats.received_bytes,
                            accepted_frames = stats.accepted_frames,
                            accepted_bytes = stats.accepted_bytes,
                            duplicate_frames = stats.duplicate_frames,
                            late_frames = stats.late_frames,
                            wrong_generation_frames = stats.wrong_generation_frames,
                            discontinuities = stats.discontinuities,
                            jitter_depth = ingress.jitter_depth(),
                            jitter_target = arcen_media::audio::MICROPHONE_JITTER_TARGET_FRAMES,
                            jitter_max = arcen_media::audio::MICROPHONE_JITTER_MAX_FRAMES,
                            silence_frames = stats.silence_frames,
                            underflow_frames = stats.underflow_frames,
                            decoder_resets = stats.decoder_resets,
                            decoder_errors = stats.decoder_errors,
                            feeder_mailbox_drops = stats.transport_backpressure_drops,
                            feeder_timeouts = stats.backend_timeouts,
                            device_failures = stats.backend_failures,
                            unauthorized_frames,
                            "Windows microphone interval statistics"
                        );
                    } else if unauthorized_frames != 0 {
                        tracing::info!(
                            target: AUDIO,
                            event = "mic_windows_stats",
                            sid = %session_log_id,
                            generation = ?microphone_generation,
                            unauthorized_frames,
                            "Windows microphone unauthorized-frame statistics"
                        );
                    }
                }
            }
            writer_result = &mut writer => {
                writer_finished = true;
                break match writer_result {
                    Ok(exit) => {
                        let outcome = match &exit.result {
                            Ok(()) => Err("outbound writer stopped".to_string()),
                            Err(error) => Err(error.clone()),
                        };
                        completed_writer = Some(exit);
                        outcome
                    }
                    Err(error) => Err(format!("outbound writer task failed: {error}")),
                };
            }
        }
        }
    }
    .await;
    let mut result = stream_result.map_err(AttachmentError::Stream);

    if let Err(error) = shutdown_microphone(&mut microphone, "attachment_teardown").await {
        fatal_cleanup = Some(error.to_string());
    }
    tracing::info!(
        target: AUDIO,
        event = "mic_windows_transport_teardown_summary",
        sid = %session_log_id,
        generation = ?microphone_generation,
        duration_ms = microphone_started_at
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64,
        unauthorized_frames = unauthorized_microphone_frames,
        stop_reason = if result.is_ok() {
            "stream_complete"
        } else {
            "stream_failure"
        },
        "Windows microphone transport teardown summary"
    );
    if let Some(cleanup_error) = fatal_cleanup {
        let error = match result {
            Ok(()) => cleanup_error,
            Err(stream_error) => format!("{stream_error}; {cleanup_error}"),
        };
        result = Err(AttachmentError::FatalCleanup(error));
    }
    log_state(peer, ServerState::Draining);
    usb_forwarding.shutdown("the attachment ended").await;
    if let Some(counts) = native_tablet.shutdown() {
        tracing::info!(
            target: INPUT,
            pen_packets = counts.pen_packets,
            pen_ignored = counts.pen_ignored,
            pen_dropped = counts.pen_dropped,
            reports = counts.stats.reports,
            interrupt_errors = counts.stats.interrupt_errors,
            seconds = counts.elapsed.as_secs(),
            "Native tablet: attachment ended with the session"
        );
    }
    release_all_held_input(&mut injector, &mut pen, &mut region_input);
    video_pipelines.close_frames();
    // A detached attachment must stop its writer immediately so the broker
    // can reunite the agent IPC and accept a resume. Closing only the capture
    // pipelines leaves already-buffered mux frames available to the writer;
    // on a dead client transport each can spend a full write timeout and race
    // the reconnect window. The mux already owns the required atomic
    // close-and-discard operation -- use it in production as the tests do.
    video.close_and_clear_all();
    audio.clear();
    if let Some(runtime) = clipboard_runtime.as_mut() {
        runtime.shutdown();
    }
    clipboard.close();
    if let Some(reassembler) = clipboard_reassembler.as_mut() {
        reassembler.abort();
    }
    audio_capture.shutdown(&control_tx).await;
    // One atomic call replaces the former clear()-then-close() teardown
    // obligation: nothing between them can leave a buffered frame to
    // leak or a forgotten step to reorder.
    audio.close();
    drop(control_tx);
    video_pipelines.shutdown().await;
    let writer_exit = if writer_finished {
        completed_writer.ok_or_else(|| {
            AttachmentError::FatalCleanup("outbound writer ownership was lost".to_string())
        })?
    } else {
        match tokio::time::timeout(WRITER_SHUTDOWN_TIMEOUT, &mut writer).await {
            Ok(Ok(exit)) => {
                if let Err(error) = &exit.result {
                    if is_expected_shutdown_writer_error(error) {
                        tracing::info!(target: SESSION, %error, "writer stopped during normal shutdown");
                    } else {
                        tracing::warn!(target: SESSION, %error, "writer stopped with error");
                    }
                }
                exit
            }
            Ok(Err(error)) => {
                return Err(AttachmentError::FatalCleanup(format!(
                    "writer task failed during attachment cleanup: {error}"
                )));
            }
            Err(_) => {
                rate_task.abort();
                writer.abort();
                let _ = writer.await;
                return Err(AttachmentError::FatalCleanup(
                    "writer task did not stop before attachment cleanup timeout".to_string(),
                ));
            }
        }
    };
    let ws = writer_exit.sink.reunite(ws_rx).map_err(|_| {
        AttachmentError::FatalCleanup(
            "could not reunite broker-agent IPC after attachment cleanup".to_string(),
        )
    })?;
    let _duration_ms = i64::try_from(stream_started_at.elapsed().as_millis()).unwrap_or(i64::MAX);
    let (sent_frames, _) = video_stats.snapshot();
    tracing::info!(
        target: SESSION,
        %peer,
        sent_frames,
        detached,
        "attachment streaming stopped"
    );
    Ok(AttachmentRun {
        ws,
        detached,
        result,
        sent_frames,
        dropped_frames,
    })
}

fn handle_clipboard_offer(
    text: &str,
    negotiation: Option<ClipboardNegotiation>,
    reassembler: Option<&mut arcen_protocol::clipboard::ClipboardReassembler>,
) {
    let (Some(negotiation), Some(reassembler)) = (negotiation, reassembler) else {
        return;
    };
    let Ok(offer) = serde_json::from_str::<arcen_protocol::messages::ClipboardDataMsg>(text) else {
        tracing::warn!(
            target: SESSION,
            reason = "invalid_metadata",
            "clipboard offer rejected"
        );
        return;
    };
    if !negotiation.allows(ClipboardFlow::ClientToHost, offer.kind)
        || negotiation
            .policy()
            .check_size(
                ClipboardFlow::ClientToHost,
                clipboard_kind(offer.kind),
                usize::try_from(offer.size_bytes).unwrap_or(usize::MAX),
            )
            .is_err()
    {
        tracing::warn!(
            target: SESSION,
            sequence = offer.sequence,
            kind = ?offer.kind,
            size = offer.size_bytes,
            reason = "policy",
            "clipboard offer rejected"
        );
        return;
    }

    if let Err(error) = reassembler.begin(offer.clone()) {
        tracing::warn!(
            target: SESSION,
            sequence = offer.sequence,
            kind = ?offer.kind,
            size = offer.size_bytes,
            reason = %error,
            "clipboard offer rejected"
        );
    }
}

fn is_clipboard_data_message(text: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    arcen_protocol::messages::msg_type(&value) == Some(CLIPBOARD_DATA)
}

fn handle_clipboard_chunk(
    bytes: &[u8],
    negotiation: Option<ClipboardNegotiation>,
    reassembler: Option<&mut arcen_protocol::clipboard::ClipboardReassembler>,
    runtime: Option<&WindowsClipboardRuntime>,
) {
    let (Some(negotiation), Some(reassembler), Some(runtime)) = (negotiation, reassembler, runtime)
    else {
        return;
    };
    let Ok((header, payload)) = decode_clipboard_chunk(bytes) else {
        tracing::warn!(
            target: SESSION,
            reason = "invalid_chunk",
            "clipboard chunk rejected"
        );
        return;
    };
    if !negotiation.allows(ClipboardFlow::ClientToHost, header.kind)
        || negotiation
            .policy()
            .check_size(
                ClipboardFlow::ClientToHost,
                clipboard_kind(header.kind),
                usize::try_from(header.total_size).unwrap_or(usize::MAX),
            )
            .is_err()
    {
        reassembler.abort();
        tracing::warn!(
            target: SESSION,
            sequence = header.sequence,
            kind = ?header.kind,
            size = header.total_size,
            reason = "policy",
            "clipboard chunk rejected"
        );
        return;
    }
    let mut completed = match reassembler.push(header, payload) {
        Ok(Some(completed)) => completed,
        Ok(None) => return,
        Err(error) => {
            reassembler.abort();
            tracing::warn!(
                target: SESSION,
                sequence = header.sequence,
                kind = ?header.kind,
                size = header.total_size,
                reason = %error,
                "clipboard chunk rejected"
            );
            return;
        }
    };
    let policy = negotiation.policy();
    let valid = match completed.kind {
        arcen_protocol::messages::ClipboardContentKind::TextUtf8 => {
            std::str::from_utf8(&completed.bytes).is_ok()
        }
        arcen_protocol::messages::ClipboardContentKind::ImagePng => {
            arcen_media::clipboard::validate_png(
                &completed.bytes,
                arcen_media::clipboard::ImageLimits {
                    max_encoded_bytes: policy.max_bytes,
                    ..arcen_media::clipboard::ImageLimits::default()
                },
            )
            .is_ok()
        }
    };
    if !valid
        || policy
            .check_size(
                ClipboardFlow::ClientToHost,
                clipboard_kind(completed.kind),
                completed.bytes.len(),
            )
            .is_err()
    {
        tracing::warn!(
            target: SESSION,
            sequence = completed.sequence,
            kind = ?completed.kind,
            size = completed.bytes.len(),
            reason = "content_validation",
            "clipboard item rejected before native injection"
        );
        return;
    }
    if let Some(item) = ClipboardItem::new(
        completed.sequence,
        completed.kind,
        completed.take_bytes(),
        completed.truncated,
    ) {
        let _ = runtime.inject(item);
    }
}

fn clipboard_kind(
    kind: arcen_protocol::messages::ClipboardContentKind,
) -> arcen_media::clipboard::ClipboardKind {
    match kind {
        arcen_protocol::messages::ClipboardContentKind::TextUtf8 => {
            arcen_media::clipboard::ClipboardKind::TextUtf8
        }
        arcen_protocol::messages::ClipboardContentKind::ImagePng => {
            arcen_media::clipboard::ClipboardKind::ImagePng
        }
    }
}

/// Logs a frame-rate governor step: a rate below the session's is never
/// silent.
fn log_governor_step(step: arcen_media::video::GovernorStep, session_fps: u32) {
    arcen_observability::log_governed_frame_rate(
        step.fps,
        step.previous_fps,
        session_fps,
        step.reason.token(),
        step.reason.counts(),
        step.reason.busy_ms(),
    );
}

/// Emits `SESSION_STREAM_START` (1102) once media/input streaming becomes
/// active, after display settle and capenc readiness.
fn emit_session_stream_start(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    user: &str,
    peer: &str,
    media_plan: &ResolvedMediaPlan,
    pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
    display_report: &DisplayReport,
    frame_rate: Option<arcen_media::video::SessionFrameRate>,
) {
    let Some(fields) = media_plan.stream_start_fields(
        media_plan.backend.ready_token(),
        pipeline.as_ref().map(|pipeline| pipeline.token()),
        display_report.backend,
        frame_rate,
    ) else {
        return;
    };
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::SessionStreamStart,
        session_log_id,
        fields,
        Some(user.to_owned()),
        local_hostname(),
        Some(peer.to_owned()),
        None,
    );
}

pub(crate) fn local_hostname() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|value| !value.is_empty() && value.len() <= arcen_telemetry::MAX_IDENTITY_BYTES)
}

/// Emits `SESSION_END` (1103) for a clean client close, or
/// `SESSION_INTERRUPTED` (1104) for any other termination, preserving a safe
/// (non-raw-error) reason class.
fn emit_session_end_or_interrupted(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    user: &str,
    peer: &str,
    result: &Result<(), String>,
    duration_ms: i64,
    frames_sent: u64,
    frames_dropped: u64,
) {
    let frames_sent = i64::try_from(frames_sent).unwrap_or(i64::MAX);
    let frames_dropped = i64::try_from(frames_dropped).unwrap_or(i64::MAX);
    match result {
        Ok(()) => {
            let mut fields = StructuredFields::default();
            let _ = fields.insert(
                "reason_class",
                FieldValue::String("client_close".to_string()),
            );
            let _ = fields.insert("duration_ms", FieldValue::Integer(duration_ms));
            let _ = fields.insert("frames_sent", FieldValue::Integer(frames_sent));
            let _ = fields.insert("frames_dropped", FieldValue::Integer(frames_dropped));
            crate::session_end::summary().insert_into(&mut fields);
            crate::emit_lifecycle_event_with_context(
                emitter,
                LifecycleEventKind::SessionEnd,
                session_log_id,
                fields,
                Some(user.to_owned()),
                local_hostname(),
                Some(peer.to_owned()),
                None,
            );
        }
        Err(error) => {
            let mut fields = StructuredFields::default();
            let _ = fields.insert("stage", FieldValue::String("streaming".to_string()));
            let _ = fields.insert(
                "reason_class",
                FieldValue::String(classify_stream_interruption(error).to_string()),
            );
            let _ = fields.insert("duration_ms", FieldValue::Integer(duration_ms));
            let _ = fields.insert("frames_sent", FieldValue::Integer(frames_sent));
            let _ = fields.insert("frames_dropped", FieldValue::Integer(frames_dropped));
            crate::session_end::summary().insert_into(&mut fields);
            crate::emit_lifecycle_event_with_context(
                emitter,
                LifecycleEventKind::SessionInterrupted,
                session_log_id,
                fields,
                Some(user.to_owned()),
                local_hostname(),
                Some(peer.to_owned()),
                None,
            );
        }
    }
}

/// Maps a fixed, internally-controlled termination message to a safe,
/// closed reason class. Never places the raw message itself in a native
/// event; the message text is an internal literal, not attacker-controlled
/// or secret-bearing, but the native schema only accepts small closed
/// vocabularies.
fn classify_stream_interruption(error: &str) -> &'static str {
    if error.contains("capenc engine exited") {
        "capture_engine_exit"
    } else if error.contains("outbound writer closed") {
        "writer_closed"
    } else if error.contains("outbound writer stopped") || error.contains("writer task failed") {
        "writer_task_failed"
    } else if error.contains("WebSocket receive failed") {
        "transport_error"
    } else if error.contains("audio") {
        "audio_error"
    } else {
        "stream_failure"
    }
}

fn is_expected_shutdown_writer_error(error: &str) -> bool {
    // The broker closes the agent IPC WebSocket when the Deck quits; a final
    // writer send then meets tungstenite's closed-state errors. A reset or a
    // timeout is still unexpected.
    const CLOSED_IPC: [&str; 3] = [
        "Sending after closing is not allowed",
        "Trying to work with closed connection",
        "Connection closed normally",
    ];
    error == "outbound writer stopped"
        || error.contains("outbound writer closed")
        || (error.starts_with("WebSocket send failed:")
            && CLOSED_IPC.iter().any(|closed| error.contains(closed)))
}

/// Emits `DISPLAY_RESTORED` (1201) after a verified in-process restore, or
/// `DISPLAY_RESTORE_FAILED` (1203) when it fails. Only emitted when the
/// display transaction actually mutated something (symmetric with
/// [`emit_display_armed`]); an "unchanged" lease has nothing to restore.
fn emit_display_restore_outcome(
    emitter: &LifecycleEmitter,
    session_log_id: CorrelationId,
    user: &str,
    peer: &str,
    display_report: &DisplayReport,
    restore: &Result<(), String>,
    restore_truth: &Result<(), String>,
) {
    if let (Ok(()), Err(_difference)) = (restore, restore_truth) {
        let mut fields = StructuredFields::default();
        let _ = fields.insert(
            "restore_backend",
            FieldValue::String(display_report.restore_backend.to_string()),
        );
        let _ = fields.insert(
            "stage",
            FieldValue::String("session_cleanup_readback".to_string()),
        );
        let _ = fields.insert(
            "reason_class",
            FieldValue::String(
                arcen_outputs::display_truth::DisplayTruthReason::RestoreIncomplete
                    .code()
                    .to_string(),
            ),
        );
        let _ = fields.insert("journal_pending", FieldValue::Boolean(false));
        crate::emit_lifecycle_event_with_context(
            emitter,
            LifecycleEventKind::DisplayRestoreFailed,
            session_log_id,
            fields,
            Some(user.to_owned()),
            local_hostname(),
            Some(peer.to_owned()),
            None,
        );
        return;
    }
    if !display_report.changed {
        return;
    }
    match restore {
        Ok(()) => {
            let mut fields = StructuredFields::default();
            let _ = fields.insert(
                "restore_backend",
                FieldValue::String(display_report.restore_backend.to_string()),
            );
            let _ = fields.insert("changed", FieldValue::Boolean(display_report.changed));
            let _ = fields.insert(
                "width",
                FieldValue::Integer(i64::from(display_report.original.width)),
            );
            let _ = fields.insert(
                "height",
                FieldValue::Integer(i64::from(display_report.original.height)),
            );
            crate::emit_lifecycle_event_with_context(
                emitter,
                LifecycleEventKind::DisplayRestored,
                session_log_id,
                fields,
                Some(user.to_owned()),
                local_hostname(),
                Some(peer.to_owned()),
                None,
            );
        }
        Err(_error) => {
            let mut fields = StructuredFields::default();
            let _ = fields.insert(
                "restore_backend",
                FieldValue::String(display_report.restore_backend.to_string()),
            );
            let _ = fields.insert(
                "stage",
                FieldValue::String("session_cleanup_restore".to_string()),
            );
            let _ = fields.insert(
                "reason_class",
                FieldValue::String("restore_verification_failed".to_string()),
            );
            // The in-process restore path does not disarm the recovery
            // journal on failure, so it remains pending for the watchdog.
            let _ = fields.insert("journal_pending", FieldValue::Boolean(true));
            crate::emit_lifecycle_event_with_context(
                emitter,
                LifecycleEventKind::DisplayRestoreFailed,
                session_log_id,
                fields,
                Some(user.to_owned()),
                local_hostname(),
                Some(peer.to_owned()),
                None,
            );
        }
    }
}

fn report_log_control_error(error: String, previous: &mut Option<String>) {
    if previous.as_deref() != Some(error.as_str()) {
        tracing::warn!(
            target: SESSION,
            %error,
            "private agent logging control failed; active session continues"
        );
        *previous = Some(error);
    }
}

fn start_capture_after_display<I, C, F>(
    cfg: &HostConfig,
    display: &DisplayReport,
    resolved_output: &crate::display::ResolvedOutput,
    cursor_mode: CursorMode,
    session_log_id: &CorrelationId,
    initialize_input: impl FnOnce(u32, crate::display::DesktopRect) -> Result<I, String>,
    spawn_capture: impl FnOnce(CapencConfig) -> Result<(C, F), String>,
    request_idr: impl FnOnce(&C),
) -> Result<(I, C, F), String> {
    if display.desktop_rect.width != display.applied.width as i32
        || display.desktop_rect.height != display.applied.height as i32
    {
        return Err(format!(
            "display reported applied {} but selected-output geometry is {:?}",
            display.applied, display.desktop_rect
        ));
    }
    let input = initialize_input(resolved_output.global_index, display.desktop_rect)
        .map_err(|error| format!("initialize selected-output input: {error}"))?;
    let mut capenc_config = CapencConfig {
        binary: cfg.capenc_bin.clone(),
        output_index: resolved_output.global_index,
        adapter_name: Some(resolved_output.adapter_name.clone()),
        adapter_output_index: Some(resolved_output.adapter_output_index),
        device_name: Some(resolved_output.device_name.clone()),
        codec: cfg.codec,
        chroma: cfg.chroma,
        bit_depth: cfg.bit_depth,
        color_range: cfg.color_range,
        color_matrix: cfg.color_matrix,
        transfer: cfg.transfer,
        color_primaries: cfg.color_primaries,
        intent: cfg.requested_encode_intent(),
        motion_priority: cfg.requested_motion_priority(),
        qp_map: cfg.qp_map,
        debug_diagnostics: cfg.debug_diagnostics,
        encoder_max_bitrate_bps: cfg
            .active_pipeline
            .as_ref()
            .and_then(arcen_media::video::PipelineId::from_served_wire)
            .and_then(|pipeline| {
                arcen_media::video::pipeline_contract(pipeline).encoder_ceiling_bps()
            }),
        // Desktop Duplication and WGC deliver at most one frame per
        // composition: no faster than the refresh the display was applied
        // at, as the hello states (`served_frame_rate`).
        fps: match display.applied_refresh_hz {
            0 => cfg.fps,
            refresh => cfg.fps.min(refresh),
        },
        width: display.applied.width,
        height: display.applied.height,
        encoder: Some(cfg.encoder),
        cursor_mode,
        pad_to_even: false,
        session_log_id: session_log_id.clone(),
        // Exact still image is decided per capture by the shared plan; the
        // single-display path is the only one that may refine.
        refine: Some(crate::capenc::RefineForward {
            operator_enabled: cfg.lossless_refinement,
            deck: cfg.deck_refine.clone(),
        }),
        // Canvas (ADR 0028): the single-display software capture serves it
        // to a Deck that offered it; the shared plan decides.
        canvas: cfg
            .deck_canvas
            .clone()
            .map(|deck| crate::capenc::CanvasForward {
                deck,
                cpu_share: cfg.software_cpu_share,
            }),
    };
    capenc_config.qp_map = qp_map_policy_for_capenc(cfg, &capenc_config);
    let (capture, frames) = spawn_capture(capenc_config)
        .map_err(|error| format!("spawn capenc after display settle: {error}"))?;
    request_idr(&capture);
    Ok((input, capture, frames))
}

struct OutboundVideo {
    monitor_id: u16,
    message: Message,
    /// Exact still image: where the refinement records that precede this
    /// frame wait (ADR 0016 R2); `None` unless the capture refines.
    refine: Option<crate::capenc::RefineTag>,
}

/// Typed rejection constructing an [`OutboundVideoMux`] — the exact same
/// validated roster rejection Linux's `MonitorMux` shares; see
/// `arcen_outputs::fairness`.
type OutboundVideoMuxError = RosterError<u16>;

/// Fairly multiplexes 1-4 per-monitor [`VideoQueue`]s onto one logical
/// outbound video source for Carrier A, on top of the shared validated
/// roster/rotating-index/atomic-teardown policy in `arcen_outputs::fairness`
/// (the same policy backing Linux's `session::monitor_mux::MonitorMux`).
/// `Notify`-based wakeup — rather than Linux's `futures_util::select_all`
/// over native queue futures — stays entirely host-local: [`FairRoster`]
/// only orders and validates the routes, never awaits one itself.
struct OutboundVideoMux {
    roster: FairRoster<u16, Arc<VideoQueue<OutboundVideo>>>,
    notify: Notify,
    /// Frames handed to the broker's lane relay and not yet released by it
    /// (`ServiceMessage::VideoReleased`). While the relay holds
    /// `RELAYED_VIDEO_FRAMES_IN_FLIGHT`, [`Self::pop`] leaves frames in the
    /// per-monitor queues, where the shared backlog budget sees them age.
    relayed: std::sync::Mutex<arcen_media::video::RelayedVideoWindow>,
    /// Exact still image: the refining capture's tiles and digests, written
    /// after everything else (ADR 0016). Replaced when a resize replaces the
    /// capture.
    refine_lane: std::sync::Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    /// The refine records' budget (ADR 0016 R6): bytes handed to the
    /// broker, and the link budget's hold.
    refine_meter: Arc<arcen_transport::RefineLaneMeter>,
}

impl std::fmt::Debug for OutboundVideoMux {
    // `VideoQueue` intentionally carries no `Debug` impl (its contents are
    // encoded video bytes), so only the routed monitor ids are shown; this
    // mirrors Linux's `MonitorMux` `Debug` impl.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboundVideoMux")
            .field("monitor_ids", &self.roster.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl OutboundVideoMux {
    fn new_with_capacity(
        monitor_ids: impl IntoIterator<Item = u16>,
        capacity: usize,
    ) -> Result<Self, OutboundVideoMuxError> {
        let roster = FairRoster::new(
            monitor_ids
                .into_iter()
                .map(|monitor_id| (monitor_id, Arc::new(VideoQueue::new(capacity)))),
        )?;
        Ok(Self {
            roster,
            notify: Notify::new(),
            relayed: std::sync::Mutex::new(arcen_media::video::RelayedVideoWindow::default()),
            refine_lane: std::sync::Mutex::new(None),
            refine_meter: Arc::default(),
        })
    }

    /// The refine records' budget meter (ADR 0016 R6).
    fn refine_meter(&self) -> Arc<arcen_transport::RefineLaneMeter> {
        Arc::clone(&self.refine_meter)
    }

    /// The refining capture's refine-lane records (`None`: none refines).
    fn set_refine_lane(&self, lane: Option<mpsc::Receiver<Vec<u8>>>) {
        *self
            .refine_lane
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = lane;
    }

    /// The next refine-lane record; pending while no capture refines. A
    /// lane set later is seen at the writer's next pass.
    async fn next_refine_record(&self) -> Vec<u8> {
        std::future::poll_fn(|cx| {
            let mut lane = self
                .refine_lane
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(receiver) = lane.as_mut() else {
                return std::task::Poll::Pending;
            };
            match receiver.poll_recv(cx) {
                std::task::Poll::Ready(Some(record)) => std::task::Poll::Ready(record),
                std::task::Poll::Ready(None) => {
                    *lane = None;
                    std::task::Poll::Pending
                }
                std::task::Poll::Pending => std::task::Poll::Pending,
            }
        })
        .await
    }

    /// Applies the shared backlog budget of `contract_fps` to one monitor's
    /// queue, unless `ARCEN_VIDEO_BACKLOG=legacy`.
    fn apply_backlog_budget(&self, monitor_id: u16, contract_fps: u32) {
        if let Some(queue) = self.roster.get(monitor_id) {
            let legacy = crate::latest::video_backlog_legacy();
            queue.set_backlog_budget(
                (!legacy).then(|| arcen_media::video::video_backlog_budget(contract_fps)),
            );
            queue.set_byte_budget((!legacy).then_some(arcen_media::video::CANVAS_QUEUE_BYTES));
        }
    }

    /// Waits, for at most `max_wait`, until one monitor's queue would take an
    /// ordinary frame without exceeding its capacity or backlog budget.
    #[cfg(test)]
    async fn wait_for_room(&self, monitor_id: u16, max_wait: Duration) -> bool {
        match self.roster.get(monitor_id) {
            Some(queue) => queue.wait_for_room(Some(max_wait)).await,
            None => false,
        }
    }

    /// Waits for room in one monitor's queue as the shared backpressure
    /// rule asks for `record` (`OutboundVideoRecord::room_wait`).
    async fn wait_for_record_room(
        &self,
        monitor_id: u16,
        record: arcen_media::video::OutboundVideoRecord,
    ) -> bool {
        match self.roster.get(monitor_id) {
            Some(queue) => queue.wait_for_record_room(record).await,
            None => false,
        }
    }

    /// The broker's lane relay has released `released` video frames of this
    /// attachment in total.
    fn release_relayed(&self, released: u64) {
        self.relayed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .note_released_total(released);
        self.notify.notify_one();
    }

    fn push(
        &self,
        monitor_id: u16,
        frame: OutboundVideo,
        keyframe: bool,
    ) -> VideoPushResult<OutboundVideo> {
        let Some(queue) = self.roster.get(monitor_id) else {
            return VideoPushResult::Closed(frame);
        };
        let bytes = frame.message.len() as u64;
        let result = queue.push_sized(frame, keyframe, bytes);
        if matches!(&result, VideoPushResult::Enqueued { .. }) {
            self.notify.notify_one();
        }
        result
    }

    fn note_keyframe_request_handoff(&self, monitor_id: u16, success: bool) {
        if let Some(queue) = self.roster.get(monitor_id) {
            queue.note_keyframe_request_handoff(success);
        }
    }

    fn retry_pending_keyframes(&self, mut request: impl FnMut(u16) -> bool) {
        for (_index, monitor_id, queue) in self.roster.entries_in_service_order() {
            if queue.keyframe_request_due() {
                queue.note_keyframe_request_handoff(request(monitor_id));
            }
        }
    }

    /// A frame is queued that the writer has not taken: motion is waiting,
    /// so refinement waits too (ADR 0016 R6).
    fn has_backlog(&self) -> bool {
        (0..self.roster.len())
            .filter_map(|index| self.roster.entry(index))
            .any(|(_, queue)| queue.has_backlog())
    }

    /// Encoded video waits before the transport: queued, or handed to the
    /// broker's lane relay and not released by it yet.
    fn has_unsent(&self) -> bool {
        let relayed = {
            let window = self
                .relayed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            window.is_active() && window.outstanding() != 0
        };
        relayed || self.has_backlog()
    }

    fn take_wait_stats(&self) -> arcen_media::video::VideoQueueWaitStats {
        let mut frames = 0_u64;
        let mut total = Duration::ZERO;
        let mut max = Duration::ZERO;
        for index in 0..self.roster.len() {
            if let Some((_, queue)) = self.roster.entry(index) {
                let stats = queue.take_wait_stats();
                frames = frames.saturating_add(stats.frames);
                total = total.saturating_add(
                    stats
                        .mean
                        .saturating_mul(u32::try_from(stats.frames).unwrap_or(u32::MAX)),
                );
                max = max.max(stats.max);
            }
        }
        arcen_media::video::VideoQueueWaitStats {
            frames,
            mean: if frames == 0 {
                Duration::ZERO
            } else {
                total / u32::try_from(frames).unwrap_or(u32::MAX)
            },
            max,
        }
    }

    async fn pop(&self) -> Option<OutboundVideo> {
        loop {
            let notified = self.notify.notified();
            let resync_at = {
                let mut relayed = self
                    .relayed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let now = Instant::now();
                if relayed.admits(now) {
                    for (index, _monitor_id, queue) in self.roster.entries_in_service_order() {
                        if let Some(frame) = queue.try_pop() {
                            self.roster.record_served(index);
                            let resyncs = relayed.resyncs();
                            relayed.note_sent_at(now);
                            if relayed.resyncs() != resyncs {
                                tracing::debug!(
                                    target: SESSION,
                                    in_flight = relayed.outstanding(),
                                    paced = relayed.resyncs(),
                                    "video relay released nothing for a second; one more frame let through"
                                );
                            }
                            return Some(frame);
                        }
                    }
                    None
                } else {
                    relayed.resync_at()
                }
            };
            if (0..self.roster.len()).all(|index| {
                self.roster
                    .entry(index)
                    .is_some_and(|(_, queue)| queue.is_closed())
            }) {
                return None;
            }
            match resync_at {
                Some(deadline) => {
                    tokio::select! {
                        () = notified => {}
                        () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                    }
                }
                None => notified.await,
            }
        }
    }

    /// Clears every route's buffered frames, **without** closing any of
    /// them: used only for a mid-session single-monitor resize, where the
    /// stream must drop stale frames but keep accepting new ones from the
    /// retargeted pipeline. Never use this for teardown — use
    /// [`Self::close_and_clear_all`] there.
    fn clear(&self) -> usize {
        (0..self.roster.len())
            .filter_map(|index| self.roster.entry(index))
            .map(|(_, queue)| queue.clear())
            .sum()
    }

    /// Atomically tears down every route: closes and discards any buffered
    /// frames in **every** queue this mux routes, not only the one whose
    /// pipeline actually ended.
    ///
    /// This replaces what used to be a separate `clear()`-then-`close()`
    /// caller obligation: a caller that forgot the `clear()` step, or that
    /// reordered the two calls, could let a writer still drain
    /// already-buffered frames during session teardown instead of ending
    /// immediately — the same atomic-teardown hazard
    /// `arcen_outputs::fairness` and Linux's `MonitorMux::close_and_clear_all`
    /// document. There is no longer a plain multi-route `close()` to misuse:
    /// this is the only whole-mux teardown operation.
    fn close_and_clear_all(&self) {
        self.roster
            .close_and_clear_all(|queue| queue.close_and_clear());
        self.notify.notify_waiters();
    }

    #[cfg(test)]
    fn awaiting_keyframe(&self) -> bool {
        (0..self.roster.len())
            .filter_map(|index| self.roster.entry(index))
            .any(|(_, queue)| queue.awaiting_keyframe())
    }
}

#[derive(Default)]
struct WriterVideoStats {
    frames: AtomicU64,
    bytes: AtomicU64,
    per_monitor: std::sync::Mutex<BTreeMap<u16, (u64, u64)>>,
}

impl WriterVideoStats {
    fn snapshot(&self) -> (u64, u64) {
        (
            self.frames.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }

    fn monitor_snapshot(&self) -> BTreeMap<u16, (u64, u64)> {
        self.per_monitor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn record(&self, monitor_id: u16, bytes: u64) {
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        let mut per_monitor = self
            .per_monitor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = per_monitor.entry(monitor_id).or_default();
        entry.0 = entry.0.saturating_add(1);
        entry.1 = entry.1.saturating_add(bytes);
    }
}

enum WriterControl {
    Message(Message),
    AudioBarrier(oneshot::Sender<()>),
}

/// Hands the newest cursor message to the writer when it has room; it stays
/// pending (replaced by any newer one) otherwise.
fn flush_cursor_message(control: &mpsc::Sender<WriterControl>, pending: &mut Option<Message>) {
    let Some(message) = pending.take() else {
        return;
    };
    if let Err(mpsc::error::TrySendError::Full(WriterControl::Message(message))) =
        control.try_send(WriterControl::Message(message))
    {
        *pending = Some(message);
    }
}

async fn writer_loop<S>(
    mut sink: S,
    video: Arc<OutboundVideoMux>,
    audio: Arc<LatestQueue<AudioPacket>>,
    clipboard: Arc<ClipboardWriterQueue>,
    mut control: mpsc::Receiver<WriterControl>,
    audio_state: Arc<AudioSendState>,
    video_stats: Arc<WriterVideoStats>,
    video_writes: Arc<arcen_media::video::VideoWriteMeter>,
) -> WriterExit<S>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let result = writer_loop_inner(
        &mut sink,
        video,
        audio,
        clipboard,
        &mut control,
        audio_state,
        video_stats,
        video_writes,
    )
    .await;
    WriterExit { sink, result }
}

struct WriterExit<S> {
    sink: S,
    result: Result<(), String>,
}

#[cfg(test)]
impl<S> WriterExit<S> {
    fn is_ok(&self) -> bool {
        self.result.is_ok()
    }

    fn unwrap(self) {
        self.result.unwrap();
    }
}

async fn writer_loop_inner<S>(
    sink: &mut S,
    video: Arc<OutboundVideoMux>,
    audio: Arc<LatestQueue<AudioPacket>>,
    clipboard: Arc<ClipboardWriterQueue>,
    control: &mut mpsc::Receiver<WriterControl>,
    audio_state: Arc<AudioSendState>,
    video_stats: Arc<WriterVideoStats>,
    video_writes: Arc<arcen_media::video::VideoWriteMeter>,
) -> Result<(), String>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let mut control_open = true;
    let mut video_open = true;
    let mut audio_open = true;
    let mut clipboard_open = true;
    let mut clipboard_allowed = true;
    let mut audio_encoder = AudioWireEncoder::default();
    loop {
        if !control_open && !video_open && !audio_open && !clipboard_open {
            break;
        }
        let outbound = tokio::select! {
            biased;
            control = control.recv(), if control_open => match control {
                Some(WriterControl::Message(message)) => WriterItem::Message(message),
                Some(WriterControl::AudioBarrier(ack)) => WriterItem::AudioBarrier(ack),
                None => WriterItem::Closed(WriterStream::Control),
            },
            message = clipboard.pop(), if clipboard_open && clipboard_allowed => match message? {
                Some(message) => WriterItem::Clipboard(message),
                None => WriterItem::Closed(WriterStream::Clipboard),
            },
            packet = audio.pop(), if audio_open => match packet {
                Some(packet) => WriterItem::Audio(packet),
                None => WriterItem::Closed(WriterStream::Audio),
            },
            frame = video.pop(), if video_open => match frame {
                Some(frame) => WriterItem::Video {
                    monitor_id: frame.monitor_id,
                    message: frame.message,
                    refine: frame.refine,
                },
                None => WriterItem::Closed(WriterStream::Video),
            },
            // Exact still image: tiles and digests only when nothing else
            // is waiting and the link budget does not hold them; the broker
            // puts them on the refine lane.
            record = async {
                arcen_transport::quic::wait_for_refine_turn(&video.refine_meter, || false).await;
                video.next_refine_record().await
            }, if video_open => WriterItem::Refine(record),
            () = clipboard_cooldown(), if clipboard_open && !clipboard_allowed => {
                WriterItem::ClipboardCooldown
            },
        };
        // A video frame's write, its refinement records included, is in
        // progress until the transport takes it (`RateHints::video_backlog`).
        let mut video_write = None;
        let (message, audio_bytes, video_bytes) = match outbound {
            WriterItem::Message(message) => {
                clipboard_allowed = true;
                (message, None, None)
            }
            WriterItem::Refine(record) => {
                video
                    .refine_meter
                    .note_written(u64::try_from(record.len()).unwrap_or(u64::MAX));
                (Message::Binary(record.into()), None, None)
            }
            WriterItem::Video {
                monitor_id,
                message,
                refine,
            } => {
                clipboard_allowed = true;
                video_write = Some(video_writes.begin());
                // Fences and barriers immediately precede their frame
                // (ADR 0016 R2); a dropped frame's records go with this one.
                if let Some(tag) = refine {
                    for record in tag.take() {
                        send_ws_with_timeout(
                            sink,
                            Message::Binary(record.into()),
                            WS_WRITE_TIMEOUT,
                        )
                        .await?;
                    }
                }
                let bytes = match &message {
                    Message::Binary(bytes) => u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                    _ => 0,
                };
                (message, None, Some((monitor_id, bytes)))
            }
            WriterItem::Clipboard(message) => {
                clipboard_allowed = false;
                (message, None, None)
            }
            WriterItem::ClipboardCooldown => {
                clipboard_allowed = true;
                continue;
            }
            WriterItem::AudioBarrier(ack) => {
                clipboard_allowed = true;
                let _ = ack.send(());
                continue;
            }
            WriterItem::Audio(packet) => {
                clipboard_allowed = true;
                if !audio_state.is_enabled() {
                    continue;
                }
                match audio_encoder.encode(&packet, &audio_state) {
                    Ok(Some((message, bytes))) => {
                        (Message::Binary(message.into()), Some(bytes), None)
                    }
                    Ok(None) => continue,
                    Err(AudioEncodeFailure::Transient) => {
                        audio_state.record_encode_failure();
                        continue;
                    }
                    Err(AudioEncodeFailure::Disabled) => {
                        audio_state.record_encode_failure();
                        audio_state.report_codec_failure();
                        continue;
                    }
                }
            }
            WriterItem::Closed(WriterStream::Control) => {
                control_open = false;
                continue;
            }
            WriterItem::Closed(WriterStream::Video) => {
                video_open = false;
                continue;
            }
            WriterItem::Closed(WriterStream::Audio) => {
                audio_open = false;
                continue;
            }
            WriterItem::Closed(WriterStream::Clipboard) => {
                clipboard_open = false;
                continue;
            }
        };
        send_ws_with_timeout(sink, message, WS_WRITE_TIMEOUT).await?;
        drop(video_write);
        if let Some((monitor_id, bytes)) = video_bytes {
            video_stats.record(monitor_id, bytes);
        }
        if let Some(bytes) = audio_bytes {
            if let Some(telemetry) = audio_state.telemetry() {
                telemetry.record_sent(bytes);
            }
        }
    }
    Ok(())
}

enum WriterItem {
    Message(Message),
    Video {
        monitor_id: u16,
        message: Message,
        refine: Option<crate::capenc::RefineTag>,
    },
    Refine(Vec<u8>),
    Clipboard(Message),
    ClipboardCooldown,
    AudioBarrier(oneshot::Sender<()>),
    Audio(AudioPacket),
    Closed(WriterStream),
}

enum WriterStream {
    Control,
    Video,
    Audio,
    Clipboard,
}

async fn clipboard_cooldown() {
    tokio::task::yield_now().await;
}

async fn send_ws_with_timeout<S>(
    sink: &mut S,
    message: Message,
    timeout: Duration,
) -> Result<(), String>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    tokio::time::timeout(timeout, sink.send(message))
        .await
        .map_err(|_| "WebSocket send timed out".to_string())?
        .map_err(|error| format!("WebSocket send failed: {error}"))
}

fn frame_message(
    plan: &ResolvedMediaPlan,
    frame: &crate::capenc::EncodedFrame,
    monitor_id: u16,
    topology_generation: u64,
    stream_epoch: u64,
) -> Vec<u8> {
    // A canvas record (ADR 0028) is its own wire frame, stamped with the
    // wire clock as a video header is.
    if frame.canvas {
        let mut record = frame.data.clone();
        arcen_media::canvas::serve::stamp_canvas_frame(&mut record, frame.timestamp_ms);
        return record;
    }
    // Frame type, colour translation and header layout live in
    // `arcen_media::video`, beside the same decisions the other Piers make.
    // Three hosts wrote this out separately against one decoder that has to
    // accept all of them.
    let Some(codec) = arcen_media::video::FramedVideoCodec::from_codec(plan.video.codec) else {
        return Vec::new();
    };
    arcen_media::video::video_frame_message(
        arcen_media::video::VideoWireProfile {
            codec,
            chroma: plan.video.chroma,
            bit_depth: plan.video.bit_depth,
            range: plan.video.range,
            matrix: plan.video.matrix,
        },
        arcen_media::video::VideoWireRoute {
            monitor_id,
            topology_generation,
            stream_epoch,
        },
        frame.keyframe,
        frame.timestamp_ms,
        &frame.data,
    )
}

struct AudioWireEncoder {
    generation: u64,
    stream: Option<ResolvedAudioStream>,
    opus: Option<OpusEncoder>,
    pcm: [i16; 1_920],
    packet: [u8; MAX_OPUS_PACKET_BYTES],
    consecutive_failures: u8,
}

impl Default for AudioWireEncoder {
    fn default() -> Self {
        Self {
            generation: 0,
            stream: None,
            opus: None,
            pcm: [0; 1_920],
            packet: [0; MAX_OPUS_PACKET_BYTES],
            consecutive_failures: 0,
        }
    }
}

#[derive(Debug)]
enum AudioEncodeFailure {
    Transient,
    Disabled,
}

impl AudioWireEncoder {
    fn encode(
        &mut self,
        packet: &AudioPacket,
        state: &AudioSendState,
    ) -> Result<Option<(Vec<u8>, usize)>, AudioEncodeFailure> {
        let (generation, stream) = state.stream();
        if generation != self.generation {
            if self.reconfigure(generation, stream).is_err() {
                return Err(self.codec_failure(stream));
            }
        }
        if !stream.is_enabled() {
            return Ok(None);
        }
        match stream.codec {
            Some(AudioCodec::Pcm) => {
                let message =
                    audio_message(AudioCodec::Pcm, packet.timestamp_ms, &packet.pcm_s16le);
                Ok(Some((message, packet.pcm_s16le.len())))
            }
            Some(AudioCodec::Opus) => {
                for (sample, bytes) in self.pcm.iter_mut().zip(packet.pcm_s16le.chunks_exact(2)) {
                    *sample = i16::from_le_bytes([bytes[0], bytes[1]]);
                }
                let Some(encoder) = self.opus.as_mut() else {
                    return Err(self.codec_failure(stream));
                };
                let encoded = match encoder.encode(&self.pcm, &mut self.packet) {
                    Ok(encoded) => encoded,
                    Err(_) => return Err(self.codec_failure(stream)),
                };
                self.consecutive_failures = 0;
                let message = audio_message(
                    AudioCodec::Opus,
                    packet.timestamp_ms,
                    &self.packet[..encoded],
                );
                Ok(Some((message, encoded)))
            }
            None => Ok(None),
        }
    }

    fn reconfigure(&mut self, generation: u64, stream: ResolvedAudioStream) -> Result<(), ()> {
        match (stream.codec, self.stream.and_then(|current| current.codec)) {
            (Some(AudioCodec::Opus), Some(AudioCodec::Opus)) => {
                self.opus
                    .as_mut()
                    .ok_or(())?
                    .set_bitrate(stream.bitrate)
                    .map_err(|_| ())?;
            }
            (Some(AudioCodec::Opus), _) => {
                self.opus = Some(OpusEncoder::new(stream.bitrate).map_err(|_| ())?);
            }
            _ => self.opus = None,
        }
        self.generation = generation;
        self.stream = Some(stream);
        self.consecutive_failures = 0;
        Ok(())
    }

    fn codec_failure(&mut self, stream: ResolvedAudioStream) -> AudioEncodeFailure {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures < 3 {
            return AudioEncodeFailure::Transient;
        }
        self.consecutive_failures = 0;
        match stream.codec {
            Some(AudioCodec::Opus) => match OpusEncoder::new(stream.bitrate) {
                Ok(encoder) => {
                    self.opus = Some(encoder);
                    AudioEncodeFailure::Transient
                }
                Err(_) => {
                    self.opus = None;
                    AudioEncodeFailure::Disabled
                }
            },
            _ => AudioEncodeFailure::Disabled,
        }
    }
}

fn audio_message(codec: AudioCodec, timestamp_ms: u32, payload: &[u8]) -> Vec<u8> {
    let header = encode_audio_header(AudioHeader {
        codec,
        timestamp_ms,
    });
    let mut message = Vec::with_capacity(header.len() + payload.len());
    message.extend_from_slice(&header);
    message.extend_from_slice(payload);
    message
}

#[derive(Default)]
struct InboundAction {
    reply: Option<String>,
    audio_quality: Option<(bool, u32)>,
    client_telemetry: Option<arcen_protocol::messages::ClientTelemetrySnapshotMsg>,
    input_type: Option<&'static str>,
}

/// Whether a `key_reset_modifiers` asks for every held key, button and pen
/// state to be released (the broker's lane relay), not only keys (a Deck's
/// own stuck-modifier guard).
fn releases_all_held_input(message: &KeyResetModifiersMsg) -> bool {
    message.reason == arcen_protocol::messages::RELEASE_ALL_HELD_INPUT_REASON
}

/// Releases every held key, button, pen and region focus state.
fn release_all_held_input(
    injector: &mut Injector,
    pen: &mut Option<PenInjector>,
    region_input: &mut Option<RegionInputAdapter>,
) {
    if let Some(region_input) = region_input.as_mut() {
        let _ = region_input.release_all();
    }
    injector.close();
    if let Some(pen) = pen.as_mut() {
        pen.release();
    }
}

async fn handle_inbound(
    text: &str,
    injector: &mut Injector,
    pen: &mut Option<PenInjector>,
    region_input: &mut Option<RegionInputAdapter>,
    video: &PreparedVideo,
    sequence_tracker: &mut InputSequenceTracker,
) -> InboundAction {
    let mut action = InboundAction::default();
    let envelope: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(target: SESSION, %error, "invalid client JSON dropped");
            return action;
        }
    };
    let Some(message_type) = envelope.get("type").and_then(|value| value.as_str()) else {
        tracing::warn!(target: SESSION, "client JSON missing type");
        return action;
    };

    match message_type {
        "mouse_move" => {
            if region_input.is_some() {
                log_legacy_pointer_rejected(message_type);
            } else if let Some(message) = parse_input::<MouseMoveMsg>(text, sequence_tracker) {
                injector.move_abs(&message);
                video.note_canvas_input(message.x, message.y);
                action.input_type = Some("mouse_move");
            }
        }
        MOUSE_MOVE_RELATIVE => {
            if region_input.is_some() {
                log_legacy_pointer_rejected(message_type);
            } else if let Some(message) =
                parse_input::<MouseMoveRelativeMsg>(text, sequence_tracker)
            {
                injector.move_relative(&message);
                action.input_type = Some(MOUSE_MOVE_RELATIVE);
            }
        }
        "mouse_button" => {
            if region_input.is_some() {
                log_legacy_pointer_rejected(message_type);
            } else if let Some(message) = parse_input::<MouseButtonMsg>(text, sequence_tracker) {
                if injector.button(&message) {
                    video.note_canvas_input(message.x, message.y);
                }
                action.input_type = Some("mouse_button");
            }
        }
        MOUSE_SCROLL => {
            if region_input.is_some() {
                log_legacy_pointer_rejected(message_type);
            } else if let Some(message) = parse_input::<MouseScrollMsg>(text, sequence_tracker) {
                injector.scroll(&message);
                action.input_type = Some(MOUSE_SCROLL);
            }
        }
        REGION_POINTER_ENTER => {
            if let Some(adapter) = region_input.as_mut() {
                if let Some(message) =
                    parse_region_input::<RegionPointerEnterMsg>(text, sequence_tracker)
                {
                    match adapter.pointer_enter(&message) {
                        Ok(mapped) => {
                            commit_region_sequence(sequence_tracker, message.metadata.sequence);
                            injector.move_region(mapped, message.metadata.sequence);
                            action.input_type = Some(REGION_POINTER_ENTER);
                        }
                        Err(error) => log_region_input_rejected(message_type, &error),
                    }
                }
            } else {
                log_region_input_unavailable(message_type);
            }
        }
        REGION_POINTER_LEAVE => {
            if let Some(adapter) = region_input.as_mut() {
                if let Some(message) =
                    parse_region_input::<RegionPointerLeaveMsg>(text, sequence_tracker)
                {
                    match adapter.pointer_leave(&message) {
                        Ok(mapped) => {
                            commit_region_sequence(sequence_tracker, message.metadata.sequence);
                            injector.move_region(mapped, message.metadata.sequence);
                            action.input_type = Some(REGION_POINTER_LEAVE);
                        }
                        Err(error) => log_region_input_rejected(message_type, &error),
                    }
                }
            } else {
                log_region_input_unavailable(message_type);
            }
        }
        REGION_POINTER_MOTION => {
            if let Some(adapter) = region_input.as_mut() {
                if let Some(message) =
                    parse_region_input::<RegionPointerMotionMsg>(text, sequence_tracker)
                {
                    match adapter.pointer_motion(&message) {
                        Ok(mapped) => {
                            commit_region_sequence(sequence_tracker, message.metadata.sequence);
                            injector.move_region(mapped, message.metadata.sequence);
                            action.input_type = Some(REGION_POINTER_MOTION);
                        }
                        Err(error) => log_region_input_rejected(message_type, &error),
                    }
                }
            } else {
                log_region_input_unavailable(message_type);
            }
        }
        REGION_POINTER_BUTTON => {
            if let Some(adapter) = region_input.as_mut() {
                if let Some(message) =
                    parse_region_input::<RegionPointerButtonMsg>(text, sequence_tracker)
                {
                    match adapter.pointer_button(&message) {
                        Ok(mapped) => {
                            commit_region_sequence(sequence_tracker, message.metadata.sequence);
                            injector.button_region(mapped, message.metadata.sequence);
                            action.input_type = Some(REGION_POINTER_BUTTON);
                        }
                        Err(error) => log_region_input_rejected(message_type, &error),
                    }
                }
            } else {
                log_region_input_unavailable(message_type);
            }
        }
        REGION_POINTER_SCROLL => {
            if let Some(adapter) = region_input.as_mut() {
                if let Some(message) =
                    parse_region_input::<RegionPointerScrollMsg>(text, sequence_tracker)
                {
                    match adapter.pointer_scroll(&message) {
                        Ok(mapped) => {
                            commit_region_sequence(sequence_tracker, message.metadata.sequence);
                            injector.scroll_region(mapped, message.metadata.sequence);
                            action.input_type = Some(REGION_POINTER_SCROLL);
                        }
                        Err(error) => log_region_input_rejected(message_type, &error),
                    }
                }
            } else {
                log_region_input_unavailable(message_type);
            }
        }
        "key_event" => {
            if let Some(message) = parse_input::<KeyEventMsg>(text, sequence_tracker) {
                crate::session_end::note_caps_lock(message.caps_lock_on);
                injector.key_event(&message);
                action.input_type = Some("key_event");
            }
        }
        GESTURE_MAGNIFY => {
            if let Some(message) = parse_input::<GestureMagnifyMsg>(text, sequence_tracker) {
                match injector.gesture_magnify(&message) {
                    Ok(()) => action.input_type = Some(GESTURE_MAGNIFY),
                    Err(error) => {
                        tracing::debug!(target: INPUT, ?error, "invalid gesture_magnify dropped")
                    }
                }
            }
        }
        GESTURE_ROTATE | GESTURE_SMART_ZOOM | GESTURE_SWIPE => {
            if let Some(declined) =
                arcen_input::gesture_fallback::DeclinedGesture::from_message_type(message_type)
            {
                tracing::debug!(
                    target: INPUT,
                    gesture = declined.token(),
                    "gesture declined: no equivalent on this host"
                );
            }
        }
        PEN_EVENT => {
            if region_input.is_some() {
                log_legacy_pointer_rejected(message_type);
            } else if let Some(message) = parse_pen_input(text, sequence_tracker) {
                tracing::trace!(
                    target: INPUT,
                    x_norm = message.x,
                    y_norm = message.y,
                    pressure = message.pressure,
                    in_proximity = message.in_proximity,
                    touching = message.touching,
                    tool = ?message.tool,
                    seq = message.sequence,
                    "pen_event received"
                );
                match pen.as_mut() {
                    Some(pen) => {
                        pen.dispatch(&message);
                        video.note_canvas_input(message.x, message.y);
                        action.input_type = Some(PEN_EVENT);
                    }
                    None => tracing::debug!(
                        target: INPUT,
                        "pen_event received but no synthetic pen device is active; dropped"
                    ),
                }
            }
        }
        REGION_PEN_EVENT => {
            if let Some(adapter) = region_input.as_mut() {
                if let Some(message) =
                    parse_region_input::<RegionPenEventMsg>(text, sequence_tracker)
                {
                    match adapter.pen(&message) {
                        Ok(mapped) => {
                            commit_region_sequence(sequence_tracker, message.metadata.sequence);
                            match pen.as_mut() {
                                Some(pen) => {
                                    pen.dispatch_region(mapped, message.metadata.sequence);
                                    action.input_type = Some(REGION_PEN_EVENT);
                                }
                                None => tracing::debug!(
                                    target: INPUT,
                                    "region_pen_event received but no synthetic pen device is active; dropped"
                                ),
                            }
                        }
                        Err(error) => log_region_input_rejected(message_type, &error),
                    }
                }
            } else {
                log_region_input_unavailable(message_type);
            }
        }
        REQUEST_FULL_FRAME => {
            if serde_json::from_str::<RequestFullFrameMsg>(text).is_ok() {
                if video.canvas_plan().is_on() {
                    // A canvas Deck recovers with `canvas_reset_request`; a
                    // keyframe request would restart the canvas (ADR 0028).
                    tracing::debug!(
                        target: CAPENC,
                        "request_full_frame ignored: the canvas recovers through canvas_reset_request"
                    );
                } else {
                    tracing::info!(target: CAPENC, "client requested IDR");
                    video.request_keyframe_all("client_request_full_frame");
                }
            }
        }
        // Exact still image (ADR 0016): the Deck asks to start a new
        // generation, or turns refinement off/on for its (only) monitor.
        // The broker's lane relay sends the same messages when the refine
        // lane overflows or ends.
        // Canvas (ADR 0028): flow control and reset requests go to the
        // capture that serves the canvas, after the shared validation.
        "canvas_ack" | "canvas_reset_request" => {
            use arcen_media::capenc_control::CapencControlCommand;
            match serde_json::from_str::<arcen_protocol::canvas::CanvasControlMsg>(text)
                .ok()
                .as_ref()
                .and_then(CapencControlCommand::from_canvas_control)
            {
                Some(command) => video.request_canvas(command),
                None => tracing::debug!(target: CAPENC, "invalid canvas control message"),
            }
        }
        "refine_reset" | "refine_control" => {
            use arcen_media::capenc_control::CapencControlCommand;
            use arcen_protocol::refine::RefineControlMsg;
            match serde_json::from_str::<RefineControlMsg>(text) {
                Ok(RefineControlMsg::RefineReset { reason, .. }) => {
                    tracing::debug!(target: CAPENC, reason = %reason, "exact still image starts over");
                    video.request_refine(CapencControlCommand::RefineReset);
                }
                Ok(RefineControlMsg::RefineControl { enabled, .. }) => {
                    tracing::debug!(target: CAPENC, enabled, "exact still image switched by the Deck");
                    video.request_refine(if enabled {
                        CapencControlCommand::RefineResume
                    } else {
                        CapencControlCommand::RefinePause
                    });
                }
                Err(error) => {
                    tracing::debug!(target: CAPENC, %error, "invalid refine control message");
                }
            }
        }
        KEY_RESET_MODIFIERS => {
            if let Ok(message) = serde_json::from_str::<KeyResetModifiersMsg>(text) {
                if releases_all_held_input(&message) {
                    // The broker's input lane was replaced or lost (ADR
                    // 0014): nothing the Deck held may stay down.
                    release_all_held_input(injector, pen, region_input);
                } else {
                    injector.reset_modifiers();
                }
                action.input_type = Some(KEY_RESET_MODIFIERS);
            }
        }
        TEXT_COMMIT => {
            if let Ok(message) = serde_json::from_str::<TextCommitMsg>(text) {
                crate::session_end::note_text_commit();
                // Control characters would act as keys (a Unicode CR is
                // Enter to many applications): keys go as key events.
                if let Err(error) = message.validate() {
                    tracing::debug!(target: INPUT, %error, "text_commit refused");
                } else {
                    injector.text_commit(&message);
                    action.input_type = Some(TEXT_COMMIT);
                }
            }
        }
        "quality_settings" => match serde_json::from_str::<QualitySettings>(text) {
            Ok(quality) => {
                let media_plan = video.primary_plan();
                tracing::info!(
                    target: SESSION,
                    requested_codec = %quality.codec,
                    requested_chroma = %quality.chroma,
                    requested_bit_depth = %quality.bit_depth,
                    requested_color_range = %quality.color_range,
                    requested_color_matrix = %quality.color_matrix,
                    requested_encode_intent = %quality.encode_intent,
                    requested_audio = quality.enable_audio,
                    active_bit_depth = media_plan.bit_depth_token(),
                    active_color_range = media_plan.range_token(),
                    active_color_matrix = media_plan.matrix_token(),
                    "updated quality settings received; video/colour remain host-authoritative"
                );
                action.audio_quality = Some((quality.enable_audio, quality.audio_bitrate_kbps));
            }
            Err(error) => {
                tracing::warn!(target: SESSION, %error, "malformed quality_settings");
            }
        },
        HEALTH_PING => action = health_ping_action(text),
        HEALTH_PONG => log_typed::<HealthPongMsg>(text, HEALTH_PONG),
        "health_stats" => log_typed::<HealthStatsMsg>(text, HEALTH_STATS),
        other => {
            tracing::debug!(target: SESSION, message_type = other, "unhandled control message")
        }
    }
    action
}

fn health_ping_action(text: &str) -> InboundAction {
    let ping: HealthPingMsg = match serde_json::from_str(text) {
        Ok(ping) => ping,
        Err(error) => {
            tracing::warn!(target: SESSION, %error, "malformed health_ping");
            return InboundAction::default();
        }
    };
    let reply = serde_json::to_string(&HealthPongMsg {
        msg_type: HEALTH_PONG.to_string(),
        ping_timestamp_ms: ping.timestamp_ms,
        sequence: ping.sequence,
        server_timestamp_ms: now_ms_u64(),
        server_state: ServerState::Streaming.as_str().to_string(),
    })
    .ok();
    InboundAction {
        reply,
        client_telemetry: ping.client_telemetry,
        ..InboundAction::default()
    }
}

#[cfg(test)]
fn health_pong_reply(text: &str) -> Option<String> {
    health_ping_action(text).reply
}

fn monotonic_ms_since(anchor: std::time::Instant) -> u64 {
    u64::try_from(anchor.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn now_ms_u64() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn metric_milli(value: f64) -> i64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    (value * 1000.0).round().min(i64::MAX as f64) as i64
}

fn log_legacy_pointer_rejected(message_type: &str) {
    tracing::warn!(
        target: INPUT,
        message_type,
        "legacy pointer input rejected for a region-authoritative multi-monitor session"
    );
}

fn log_region_input_unavailable(message_type: &str) {
    tracing::warn!(
        target: INPUT,
        message_type,
        "region input rejected because this is a legacy single-monitor session"
    );
}

fn log_region_input_rejected(message_type: &str, error: &impl std::fmt::Display) {
    tracing::warn!(
        target: INPUT,
        message_type,
        %error,
        "region input rejected without advancing the global input sequence"
    );
}

trait RegionSequencedInput: DeserializeOwned {
    fn validate_region(&self) -> Result<(), RegionInputValidationError>;
    fn region_sequence(&self) -> u64;
}

macro_rules! impl_region_sequenced_input {
    ($($message:ty),+ $(,)?) => {
        $(
            impl RegionSequencedInput for $message {
                fn validate_region(&self) -> Result<(), RegionInputValidationError> {
                    self.validate()
                }

                fn region_sequence(&self) -> u64 {
                    self.metadata.sequence
                }
            }
        )+
    };
}

impl_region_sequenced_input!(
    RegionPointerEnterMsg,
    RegionPointerLeaveMsg,
    RegionPointerMotionMsg,
    RegionPointerButtonMsg,
    RegionPointerScrollMsg,
    RegionPenEventMsg,
);

fn parse_input<T>(text: &str, sequence_tracker: &mut InputSequenceTracker) -> Option<T>
where
    T: DeserializeOwned + SequencedInput,
{
    let message: T = match serde_json::from_str(text) {
        Ok(message) => message,
        Err(error) => {
            tracing::warn!(target: INPUT, %error, "malformed input message dropped");
            return None;
        }
    };
    let sequence = message.sequence();
    if !sequence_tracker.accept(sequence) {
        tracing::warn!(
            target: INPUT,
            sequence,
            previous = sequence_tracker.last_nonzero(),
            "duplicate or out-of-order input dropped"
        );
        return None;
    }
    Some(message)
}

fn parse_region_input<T>(text: &str, sequence_tracker: &InputSequenceTracker) -> Option<T>
where
    T: RegionSequencedInput,
{
    let message: T = match serde_json::from_str(text) {
        Ok(message) => message,
        Err(error) => {
            tracing::warn!(target: INPUT, %error, "malformed region input message dropped");
            return None;
        }
    };
    if let Err(error) = message.validate_region() {
        tracing::warn!(
            target: INPUT,
            %error,
            "invalid region input message dropped before sequence advancement"
        );
        return None;
    }
    let sequence = message.region_sequence();
    if sequence <= sequence_tracker.last_nonzero() {
        tracing::warn!(
            target: INPUT,
            sequence,
            previous = sequence_tracker.last_nonzero(),
            "duplicate or out-of-order region input dropped"
        );
        return None;
    }
    Some(message)
}

fn commit_region_sequence(sequence_tracker: &mut InputSequenceTracker, sequence: u64) {
    let accepted = sequence_tracker.accept(sequence);
    debug_assert!(
        accepted,
        "region sequence was prevalidated immediately before commit"
    );
    if !accepted {
        tracing::error!(
            target: INPUT,
            sequence,
            previous = sequence_tracker.last_nonzero(),
            "region sequence commit invariant failed"
        );
    }
}

/// Like `parse_input`, but `PenEventMsg` carries physical ranges that
/// `serde` does not enforce (`PenEventMsg::validate`). Those ranges must be
/// checked *before* the message is allowed to advance the shared input
/// sequence, because `InputSequenceTracker::accept` mutates `last_nonzero`
/// as a side effect — an invalid payload must never reach it.
fn parse_pen_input(text: &str, sequence_tracker: &mut InputSequenceTracker) -> Option<PenEventMsg> {
    let message: PenEventMsg = match serde_json::from_str(text) {
        Ok(message) => message,
        Err(error) => {
            tracing::warn!(target: INPUT, %error, "malformed pen_event dropped");
            return None;
        }
    };
    if let Err(error) = message.validate() {
        tracing::warn!(
            target: INPUT,
            %error,
            "out-of-range pen_event dropped before sequence advancement"
        );
        return None;
    }
    let sequence = message.sequence();
    if !sequence_tracker.accept(sequence) {
        tracing::warn!(
            target: INPUT,
            sequence,
            previous = sequence_tracker.last_nonzero(),
            "duplicate or out-of-order pen_event dropped"
        );
        return None;
    }
    Some(message)
}

fn log_typed<T>(text: &str, message_type: &str)
where
    T: DeserializeOwned,
{
    if let Err(error) = serde_json::from_str::<T>(text) {
        tracing::warn!(target: SESSION, %error, message_type, "malformed control message");
    }
}

async fn send_auth_result<S>(ws: &mut S, success: bool, message: &str) -> Result<(), String>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_auth_result_with_resume(ws, success, message, None, None, false, None).await
}

async fn send_resume_rejection<S>(
    ws: &mut S,
    message: &str,
    error_code: ResumeErrorCode,
) -> Result<(), String>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_auth_result_with_resume(ws, false, message, None, None, false, Some(error_code)).await
}

#[allow(clippy::too_many_arguments)]
async fn send_auth_result_with_resume<S>(
    ws: &mut S,
    success: bool,
    message: &str,
    resume_grant: Option<&arcen_identity::DirectResumeGrantToken>,
    resume_window_secs: Option<u32>,
    resumed: bool,
    error_code: Option<ResumeErrorCode>,
) -> Result<(), String>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_auth_result_with_resume_timeout(
        ws,
        success,
        message,
        resume_grant,
        resume_window_secs,
        resumed,
        error_code,
        WS_WRITE_TIMEOUT,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_auth_result_with_resume_timeout<S>(
    ws: &mut S,
    success: bool,
    message: &str,
    resume_grant: Option<&arcen_identity::DirectResumeGrantToken>,
    resume_window_secs: Option<u32>,
    resumed: bool,
    error_code: Option<ResumeErrorCode>,
    timeout: Duration,
) -> Result<(), String>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_json_with_timeout(
        ws,
        &AuthResult {
            msg_type: AUTH_RESULT.to_string(),
            success,
            message: message.to_string(),
            resume_grant: resume_grant.map(|grant| grant.expose_for_transport().to_string()),
            resume_window_secs,
            resumed,
            error_code,
            session_setup_failed: false,
        },
        "auth_result",
        timeout,
    )
    .await
}

/// Refuses a session whose credentials were accepted but which the host could
/// not start, so the Deck reports a host problem instead of a wrong password.
async fn send_session_setup_failure<S>(ws: &mut S, message: &str) -> Result<(), String>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_json_with_timeout(
        ws,
        &AuthResult {
            msg_type: AUTH_RESULT.to_string(),
            success: false,
            message: arcen_session::setup_budget::lead_with_refusal_code(message),
            resume_grant: None,
            resume_window_secs: None,
            resumed: false,
            error_code: None,
            session_setup_failed: true,
        },
        "auth_result",
        WS_WRITE_TIMEOUT,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_successor_auth_result_or_drain<S>(
    ws: &mut S,
    message: &str,
    successor_grant: &arcen_identity::DirectResumeGrantToken,
    window_secs: u32,
    resumed: bool,
    timeout: Duration,
    registry: &crate::resume::ResumeRegistry,
    active_session_id: &arcen_identity::ActiveHostSessionId,
) -> Result<(), crate::resume::ResumeRegistryError>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    if send_auth_result_with_resume_timeout(
        ws,
        true,
        message,
        Some(successor_grant),
        Some(window_secs),
        resumed,
        None,
        timeout,
    )
    .await
    .is_ok()
    {
        return Ok(());
    }
    registry.begin_drain(active_session_id)?;
    Err(crate::resume::ResumeRegistryError::SuccessorDelivery)
}

async fn recv_text<S>(ws: &mut WebSocketStream<S>, timeout: Duration) -> Result<String, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    tokio::time::timeout(timeout, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => return Ok(text.to_string()),
                Some(Ok(Message::Ping(payload))) => {
                    send_ws_with_timeout(ws, Message::Pong(payload), WS_WRITE_TIMEOUT).await?;
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err("connection closed while waiting for text message".to_string());
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(format!("WebSocket receive failed: {error}")),
            }
        }
    })
    .await
    .map_err(|_| "timed out waiting for text message".to_string())?
}

/// Why the broker has no readiness from its agent.
#[derive(Debug)]
enum AgentReadiness {
    /// The agent did not answer within the readiness wait: the reason the
    /// Deck is told.
    TimedOut(String),
    /// The agent's channel failed.
    Failed(String),
}

/// What an agent message before readiness claims, if it is a setup
/// extension: `Some(Err(token))` for one this broker does not know.
fn agent_setup_extension(
    text: &str,
) -> Option<Result<arcen_session::setup_budget::SetupExtension, String>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some(AGENT_SETUP_EXTENSION_TYPE) {
        return None;
    }
    let token = value
        .get("extension")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    Some(
        arcen_session::setup_budget::SetupExtension::from_token(token)
            .ok_or_else(|| token.to_string()),
    )
}

/// Waits for the agent's readiness (or refusal) after the start packet:
/// `AGENT_READY_TIMEOUT`, lengthened once for each setup extension the
/// agent claims on the way, never past `AGENT_READY_CEILING` (shared
/// `ReadinessWait`, #609).
async fn recv_agent_readiness<S>(
    agent_ws: &mut WebSocketStream<S>,
    session_log_id: &CorrelationId,
) -> Result<String, AgentReadiness>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut readiness = arcen_session::setup_budget::ReadinessWait::new(Instant::now());
    loop {
        let remaining = readiness
            .deadline()
            .saturating_duration_since(Instant::now());
        let text = match recv_text(agent_ws, remaining).await {
            Ok(text) => text,
            Err(error) => {
                let now = Instant::now();
                if now < readiness.deadline() {
                    return Err(AgentReadiness::Failed(error));
                }
                let reason = readiness.timed_out_reason(now);
                tracing::warn!(
                    target: SESSION,
                    sid = %session_log_id,
                    waited_ms = readiness.waited(now).as_millis(),
                    extended_ms = readiness.extended_by().as_millis(),
                    %reason,
                    "session agent did not answer within the readiness wait; the Deck is told why"
                );
                return Err(AgentReadiness::TimedOut(reason));
            }
        };
        match agent_setup_extension(&text) {
            None => return Ok(text),
            Some(Ok(extension)) => {
                let now = Instant::now();
                match readiness.grant(extension) {
                    Some(deadline) => tracing::info!(
                        target: SESSION,
                        sid = %session_log_id,
                        extension = extension.token(),
                        waited_ms = readiness.waited(now).as_millis(),
                        granted_ms = extension.grant().as_millis(),
                        wait_left_ms = deadline.saturating_duration_since(now).as_millis(),
                        "session agent sets up again; readiness wait extended once"
                    ),
                    None => tracing::warn!(
                        target: SESSION,
                        sid = %session_log_id,
                        extension = extension.token(),
                        "session agent claimed a setup extension again; the readiness wait is unchanged"
                    ),
                }
            }
            Some(Err(token)) => tracing::warn!(
                target: SESSION,
                sid = %session_log_id,
                extension = %token,
                "session agent claimed an unknown setup extension; the readiness wait is unchanged"
            ),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn relay_client_and_agent<C, CE, A>(
    client: &mut C,
    agent: &mut WebSocketStream<A>,
    windows_session: WindowsSessionIdentity,
    native_user_sid: String,
    controls: &mut watch::Receiver<AgentControl>,
    session_shutdown: &mut watch::Receiver<bool>,
    lanes: Option<arcen_transport::quic::LaneConnection>,
    path_signal_connection: Option<quinn::Connection>,
    refine_grant: bool,
    service_health: &arcen_observability::ServiceHealth,
    departure: &mut Departure,
    agent_process_id: u32,
) -> Result<(), String>
where
    C: Sink<Message> + Stream<Item = Result<Message, CE>> + Unpin,
    C::Error: std::fmt::Display,
    CE: std::fmt::Display,
    A: AsyncRead + AsyncWrite + Unpin,
{
    let outcome = relay_one_attachment(
        client,
        agent,
        &windows_session,
        &native_user_sid,
        controls,
        None,
        session_shutdown,
        lanes,
        path_signal_connection,
        refine_grant,
        service_health,
        agent_process_id,
    )
    .await;
    *departure = match &outcome {
        RelayOutcome::ExplicitClose | RelayOutcome::UnexpectedLoss(_) => Departure::DeckLeft,
        RelayOutcome::BrokerShutdown => Departure::HostStopping,
        RelayOutcome::HandedOver => Departure::HandedOver,
        RelayOutcome::NativeSessionEnded(_) => Departure::SessionChanged,
        RelayOutcome::AgentFailure(_) | RelayOutcome::ResumeAuthorityFailure(_) => {
            Departure::AgentFailed
        }
    };
    match outcome {
        RelayOutcome::ExplicitClose | RelayOutcome::BrokerShutdown | RelayOutcome::HandedOver => {
            Ok(())
        }
        RelayOutcome::UnexpectedLoss(reason) => Err(reason.to_string()),
        RelayOutcome::AgentFailure(error) | RelayOutcome::NativeSessionEnded(error) => Err(error),
        RelayOutcome::ResumeAuthorityFailure(error) => {
            Err(format!("resume grant refresh failed: {error:?}"))
        }
    }
}
/// Whether an attachment's lanes include the refine role (ADR 0016 R7): a
/// Deck that asked for exact still image, an operator switch that is on, a
/// build that refines, and a ten-bit session (the only contracts the shared
/// plan may refine). The agent's hello states the plan for the capture it
/// actually started; a granted lane the plan leaves unused is never opened.
fn refine_lane_grant(cfg: &HostConfig, response: &AuthResponse) -> bool {
    crate::capenc::REFINE_COMPILED
        && cfg.lossless_refinement
        && response.lossless_refine_v1.is_some()
        && cfg.bit_depth != BitDepth::Eight
}

/// Authorizes the attachment's lanes and sends `lane_attachment` on the
/// control lane, before anything the agent sends for this attachment
/// (ADR 0014). Each attachment, including a resumed one, is a new connection
/// and a new grant.
async fn grant_lanes<C>(
    client: &mut C,
    lanes: &arcen_transport::quic::LaneConnection,
    write_timeout: Duration,
    refine: bool,
) -> Result<(), String>
where
    C: Sink<Message> + Unpin,
    C::Error: std::fmt::Display,
{
    let grant = arcen_transport::quic::grant_attachment(
        lanes,
        arcen_transport::quic::next_attachment_generation(),
        arcen_protocol::lanes::LaneRoleSet::for_grant(refine),
    )
    .map_err(|error| format!("lane attachment: {error}"))?;
    let text =
        serde_json::to_string(&grant).map_err(|error| format!("lane attachment: {error}"))?;
    send_ws_with_timeout(client, Message::Text(text), write_timeout)
        .await
        .map_err(|error| format!("lane attachment: {error}"))?;
    tracing::info!(target: SESSION, "session runs on isolated lanes");
    Ok(())
}

enum RelayOutcome {
    ExplicitClose,
    BrokerShutdown,
    /// A fresh sign-in of the same account took the session over.
    HandedOver,
    UnexpectedLoss(&'static str),
    AgentFailure(String),
    NativeSessionEnded(String),
    ResumeAuthorityFailure(crate::resume::ResumeRegistryError),
}

#[derive(Clone, Copy)]
struct ResumeRefreshContext<'a> {
    registry: &'a crate::resume::ResumeRegistry,
    active_session_id: &'a arcen_identity::ActiveHostSessionId,
    window_secs: u32,
}

struct ResumableAttachment<'a> {
    commands: &'a mut mpsc::UnboundedReceiver<crate::resume::OwnerCommand>,
    refresh: ResumeRefreshContext<'a>,
}

fn resume_refresh_interval(window_secs: u32) -> Duration {
    Duration::from_millis((u64::from(window_secs) * 1_000 / 2).max(1))
}

fn resumable_write_timeout(window_secs: u32) -> Duration {
    WS_WRITE_TIMEOUT.min(resume_refresh_interval(window_secs))
}

/// A desktop the broker held for its Deck's resume and let go of without a
/// resume: why, for how long, and the attachment's latest session id.
struct ResumeHoldReport {
    end: ResumeHoldEnd,
    held: Duration,
    session_log_id: Option<CorrelationId>,
}

/// Emits `RESUME_HOLD_ENDED` (1108), so an administrator sees why Arcen let
/// go of a held desktop at every log profile, as the Linux Pier does.
fn emit_resume_hold_ended(
    emitter: &LifecycleEmitter,
    session_log_id: &CorrelationId,
    hold: ResumeHoldReport,
    user: &str,
    peer: &str,
) {
    tracing::info!(
        target: SESSION,
        reason_class = hold.end.token(),
        held_ms = u64::try_from(hold.held.as_millis()).unwrap_or(u64::MAX),
        "the resume hold ended; Arcen let go of the desktop"
    );
    let Some(fields) = hold.end.fields(hold.held) else {
        return;
    };
    crate::emit_lifecycle_event_with_context(
        emitter,
        LifecycleEventKind::ResumeHoldEnded,
        hold.session_log_id
            .unwrap_or_else(|| session_log_id.clone()),
        fields,
        Some(user.to_owned()),
        local_hostname(),
        Some(peer.to_owned()),
        None,
    );
}

#[allow(clippy::too_many_arguments)]
async fn relay_resumable_client_and_agent<A>(
    mut client: crate::resume::DirectSessionSocket,
    agent: &mut WebSocketStream<A>,
    windows_session: WindowsSessionIdentity,
    native_user_sid: String,
    active_session_id: arcen_identity::ActiveHostSessionId,
    controls: &mut watch::Receiver<AgentControl>,
    commands: &mut mpsc::UnboundedReceiver<crate::resume::OwnerCommand>,
    registry: &crate::resume::ResumeRegistry,
    reconnect_window_secs: u32,
    session_shutdown: &mut watch::Receiver<bool>,
    incumbent: Option<&arcen_transport::quic::IncumbentRegistration>,
    refine_grant: bool,
    service_health: &arcen_observability::ServiceHealth,
    departure: &mut Departure,
    hold_report: &mut Option<ResumeHoldReport>,
    agent_process_id: u32,
) -> Result<(), String>
where
    A: AsyncRead + AsyncWrite + Unpin,
{
    let policy = ReconnectPolicy::new(reconnect_window_secs)
        .map_err(|error| format!("invalid reconnect policy: {error}"))?;
    let mut reconnect = DirectReconnect::new(policy);
    *departure = Departure::AgentFailed;
    // While the desktop is held for the Deck's resume: since when, and why
    // the hold ends if it ends without a resume (`RESUME_HOLD_ENDED`).
    let mut held_since: Option<std::time::Instant> = None;
    let mut hold_end = ResumeHoldEnd::OwnerFailed;
    let mut resumed_session_log_id: Option<CorrelationId> = None;
    let result = async {
        'session: loop {
        // Per attachment: a resumed Deck arrives on a new connection.
        let lanes = client.lanes();
        let path_signal_connection = client.path_signal_connection();
        match relay_one_attachment(
            &mut client,
            agent,
            &windows_session,
            &native_user_sid,
            controls,
            Some(ResumableAttachment {
                commands,
                refresh: ResumeRefreshContext {
                    registry,
                    active_session_id: &active_session_id,
                    window_secs: reconnect_window_secs,
                },
            }),
            session_shutdown,
            lanes,
            path_signal_connection,
            refine_grant,
            service_health,
            agent_process_id,
        )
        .await
        {
            RelayOutcome::ExplicitClose => {
                let _ =
                    reconnect.apply(ReconnectEvent::ExplicitDisconnect, registry.monotonic_now());
                *departure = Departure::DeckLeft;
                break Ok(());
            }
            RelayOutcome::BrokerShutdown => {
                let _ =
                    reconnect.apply(ReconnectEvent::ExplicitDisconnect, registry.monotonic_now());
                *departure = Departure::HostStopping;
                break Ok(());
            }
            RelayOutcome::HandedOver => {
                let _ =
                    reconnect.apply(ReconnectEvent::ExplicitDisconnect, registry.monotonic_now());
                *departure = Departure::HandedOver;
                break Ok(());
            }
            RelayOutcome::AgentFailure(error) => {
                let _ = reconnect.apply(ReconnectEvent::OwnerCrashed, registry.monotonic_now());
                break Err(error);
            }
            RelayOutcome::NativeSessionEnded(error) => {
                let _ =
                    reconnect.apply(ReconnectEvent::NativeSessionEnded, registry.monotonic_now());
                *departure = Departure::SessionChanged;
                break Err(error);
            }
            RelayOutcome::ResumeAuthorityFailure(error) => {
                let _ = reconnect.apply(ReconnectEvent::OwnerCrashed, registry.monotonic_now());
                break Err(format!("resume grant refresh failed: {error:?}"));
            }
            RelayOutcome::UnexpectedLoss(_)
                if incumbent.is_some_and(arcen_transport::quic::IncumbentRegistration::displaced) =>
            {
                let _ =
                    reconnect.apply(ReconnectEvent::ExplicitDisconnect, registry.monotonic_now());
                tracing::warn!(
                    target: SESSION,
                    "a same-user sign-in displaced this silent attachment; handing the desktop over"
                );
                *departure = Departure::HandedOver;
                break Ok(());
            }
            RelayOutcome::UnexpectedLoss(reason) => {
                let actions =
                    reconnect.apply(ReconnectEvent::UnexpectedLoss, registry.monotonic_now());
                if !actions.hold_restore_leases {
                    *departure = Departure::DeckLeft;
                    break Err("unexpected transport loss is not resumable".to_string());
                }
                registry
                    .mark_detached(&active_session_id)
                    .map_err(|error| format!("could not expose detached resume slot: {error:?}"))?;
                // Every departure locks, a lost transport too (ADR 0025 §4,
                // GAP-044): the agent stays, keeping the desk private behind
                // the lock, until the Deck resumes or the hold ends.
                for step in HOLD_STEPS {
                    match step {
                        HoldStep::DetachAgent => {
                            send_json(
                                agent,
                                &AgentAttachmentCommand::detach(),
                                AgentAttachmentCommand::TYPE,
                            )
                            .await?;
                            await_agent_attachment_status(
                                agent,
                                AgentAttachmentState::Detached,
                                AGENT_ATTACHMENT_TIMEOUT,
                            )
                            .await?;
                            held_since = Some(std::time::Instant::now());
                            hold_end = ResumeHoldEnd::OwnerFailed;
                            tracing::info!(
                                target: SESSION,
                                reason_class = reason,
                                "external direct transport detached; restore leases and broker-agent process retained"
                            );
                        }
                        HoldStep::LockSession => {
                            let windows_session_id = windows_session.session_id;
                            lock_held_session(windows_session_id, || {
                                lock_session_task(windows_session_id, &native_user_sid)
                            })
                            .await;
                        }
                        HoldStep::Watch => {}
                    }
                }

                'held: loop {
                    let (deadline, timer_generation) = match reconnect.state() {
                        ReconnectState::Detached {
                            deadline,
                            timer_generation,
                        }
                        | ReconnectState::Resuming {
                            deadline,
                            timer_generation,
                        } => (deadline, timer_generation),
                        _ => break 'session Err("invalid detached reconnect state".to_string()),
                    };
                    let now = registry.monotonic_now();
                    if now >= deadline {
                        let _ = reconnect
                            .apply(ReconnectEvent::DeadlineReached { timer_generation }, now);
                        *departure = Departure::ReconnectWindowEnded;
                        hold_end = ResumeHoldEnd::WindowExpired;
                        break 'session Err("direct resume window expired".to_string());
                    }
                    let remaining_ms = deadline.get().saturating_sub(now.get());
                    let wait_ms = u64::try_from(remaining_ms).unwrap_or(u64::MAX);
                    let mut monitor = tokio::time::interval(Duration::from_secs(2));
                    monitor.tick().await;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {
                            let _ = reconnect.apply(
                                ReconnectEvent::DeadlineReached { timer_generation },
                                registry.monotonic_now(),
                            );
                            *departure = Departure::ReconnectWindowEnded;
                            hold_end = ResumeHoldEnd::WindowExpired;
                            break 'session Err("direct resume window expired".to_string());
                        }
                        () = wait_displaced(incumbent) => {
                            let _ = reconnect.apply(
                                ReconnectEvent::ExplicitDisconnect,
                                registry.monotonic_now(),
                            );
                            tracing::warn!(
                                target: SESSION,
                                "a same-user sign-in displaced this detached attachment; handing the desktop over"
                            );
                            *departure = Departure::HandedOver;
                            hold_end = ResumeHoldEnd::SameUserReattached;
                            break 'session Ok(());
                        }
                        command = commands.recv() => {
                            match command {
                                Some(crate::resume::OwnerCommand::Resume(handoff)) => {
                                    let mut handoff = *handoff;
                                    let _ = reconnect.apply(
                                        ReconnectEvent::BeginResume,
                                        registry.monotonic_now(),
                                    );
                                    // Until the resume is accepted, an end
                                    // is its refusal.
                                    hold_end = ResumeHoldEnd::ResumeRefused;
                                    tracing::info!(
                                        target: SESSION,
                                        sid = %handoff.session_log_id,
                                        previous_sid = %handoff.previous_session_log_id,
                                        "credential-free direct transport resume candidate consumed"
                                    );
                                    let identity = windows_session.clone();
                                    let sid = native_user_sid.clone();
                                    let reading = tokio::task::spawn_blocking(move || {
                                        crate::windows_session::observe_held(&identity, &sid)
                                    })
                                    .await
                                    .unwrap_or(HeldReading::Changed);
                                    match held_resume(reading, UnlockAuthority::OwnersPassword) {
                                        HeldResume::Attach => {}
                                        HeldResume::Refuse => {
                                            let refusal = ConsoleRefusal::SessionChanged;
                                            tracing::warn!(
                                                target: SESSION,
                                                reason_class = refusal.token(),
                                                "the returning Deck is refused: its session is no longer the one it joined"
                                            );
                                            let _ = send_resume_rejection(
                                                &mut handoff.socket,
                                                refusal.deck_reason(),
                                                ResumeErrorCode::NativeIdentityChanged,
                                            ).await;
                                            *departure = Departure::SessionChanged;
                                            break 'session Err("native session identity changed".to_string());
                                        }
                                        HeldResume::SignInAgain => {
                                            // Only the password unlocks it: the Deck signs
                                            // in again, which unlocks the same session and
                                            // takes this held desktop over.
                                            tracing::info!(
                                                target: SESSION,
                                                sid = %handoff.session_log_id,
                                                reason_class = HELD_SESSION_LOCKED,
                                                "the returning Deck is asked to sign in again: its session is locked, and only its password unlocks it; the hold continues"
                                            );
                                            let _ = send_resume_rejection(
                                                &mut handoff.socket,
                                                HELD_SESSION_LOCKED_REASON,
                                                HELD_SESSION_LOCKED_CODE,
                                            ).await;
                                            let _ = reconnect.apply(
                                                ReconnectEvent::ResumeFailed,
                                                registry.monotonic_now(),
                                            );
                                            registry.mark_detached(&active_session_id).map_err(|error| {
                                                format!("could not keep the held resume slot: {error:?}")
                                            })?;
                                            hold_end = ResumeHoldEnd::OwnerFailed;
                                            continue 'held;
                                        }
                                    }
                                    send_json(
                                        agent,
                                        &AgentAttachmentCommand::validate(&handoff.session_log_id),
                                        AgentAttachmentCommand::TYPE,
                                    ).await?;
                                    match await_agent_attachment_status(
                                        agent,
                                        AgentAttachmentState::Validated,
                                        AGENT_ATTACHMENT_TIMEOUT,
                                    ).await {
                                        Ok(status) if status.success => {}
                                        Ok(_) | Err(_) => {
                                            let _ = send_resume_rejection(
                                                &mut handoff.socket,
                                                "resume topology changed",
                                                ResumeErrorCode::TopologyChanged,
                                            ).await;
                                            *departure = Departure::ReconnectWindowEnded;
                                            break 'session Err("held display topology changed".to_string());
                                        }
                                    }
                                    if registry.monotonic_now() >= deadline {
                                        let _ = send_resume_rejection(
                                            &mut handoff.socket,
                                            "resume grant expired",
                                            ResumeErrorCode::Expired,
                                        ).await;
                                        *departure = Departure::ReconnectWindowEnded;
                                        break 'session Err("direct resume window expired".to_string());
                                    }
                                    if let Err(error) = send_successor_auth_result_or_drain(
                                        &mut handoff.socket,
                                        "OK",
                                        &handoff.successor_grant,
                                        handoff.window_secs,
                                        true,
                                        WS_WRITE_TIMEOUT,
                                        registry,
                                        &active_session_id,
                                    ).await {
                                        let _ = reconnect.apply(
                                            ReconnectEvent::OwnerCrashed,
                                            registry.monotonic_now(),
                                        );
                                        *departure = Departure::ReconnectWindowEnded;
                                        hold_end = ResumeHoldEnd::OwnerFailed;
                                        break 'session Err(format!(
                                            "resume successor delivery failed: {error:?}"
                                        ));
                                    }
                                    let resumed_transport =
                                        handoff.socket.transport_capability();
                                    send_json(
                                        agent,
                                        &AgentAttachmentCommand::attach(
                                            &handoff.session_log_id,
                                            resumed_transport,
                                        ),
                                        AgentAttachmentCommand::TYPE,
                                    ).await?;
                                    client = handoff.socket;
                                    resumed_session_log_id = Some(handoff.session_log_id.clone());
                                    if let (Some(incumbent), Some(connection)) =
                                        (incumbent, client.path_signal_connection())
                                    {
                                        incumbent.replace_connection(connection);
                                    }
                                    registry.mark_attached(&active_session_id).map_err(|error| {
                                        format!("could not mark resumed slot attached: {error:?}")
                                    })?;
                                    let _ = reconnect.apply(
                                        ReconnectEvent::ResumeAccepted,
                                        registry.monotonic_now(),
                                    );
                                    held_since = None;
                                    continue 'session;
                                }
                                Some(crate::resume::OwnerCommand::Terminal) => {
                                    let _ = reconnect.apply(
                                        ReconnectEvent::OwnerCrashed,
                                        registry.monotonic_now(),
                                    );
                                    *departure = Departure::ReconnectWindowEnded;
                                    hold_end = ResumeHoldEnd::OwnerFailed;
                                    break 'session Err("resume binding became terminal".to_string());
                                }
                                Some(crate::resume::OwnerCommand::TakenOver) => {
                                    let _ = reconnect.apply(
                                        ReconnectEvent::ExplicitDisconnect,
                                        registry.monotonic_now(),
                                    );
                                    tracing::info!(
                                        target: SESSION,
                                        "a fresh sign-in of the same user pre-empted this detached session; handing the desktop over"
                                    );
                                    *departure = Departure::HandedOver;
                                    hold_end = ResumeHoldEnd::FreshSignIn;
                                    break 'session Ok(());
                                }
                                Some(crate::resume::OwnerCommand::BrokerShutdown) | None => {
                                    let _ = reconnect.apply(
                                        ReconnectEvent::ExplicitDisconnect,
                                        registry.monotonic_now(),
                                    );
                                    *departure = Departure::HostStopping;
                                    hold_end = ResumeHoldEnd::PierStopping;
                                    break 'session Ok(());
                                }
                            }
                        }
                        changed = controls.changed() => {
                            changed.map_err(|_| "private agent control channel closed".to_string())?;
                            let control = controls.borrow_and_update().clone();
                            send_json(agent, &control, AgentControl::TYPE).await?;
                        }
                        outgoing = agent.next() => {
                            match outgoing {
                                Some(Ok(Message::Ping(payload))) => {
                                    send_ws_with_timeout(agent, Message::Pong(payload), WS_WRITE_TIMEOUT).await?;
                                }
                                Some(Ok(Message::Close(_))) | None => {
                                    break 'session Err("session agent IPC closed while detached".to_string());
                                }
                                Some(Err(_)) => {
                                    break 'session Err("session agent IPC failed while detached".to_string());
                                }
                                Some(Ok(message)) if held_agent_message_is_harmless(&message) => {}
                                Some(Ok(Message::Text(text)))
                                    if AgentAttachmentStatus::decode(text.as_ref())
                                        .ok()
                                        .flatten()
                                        .is_some_and(|status| status.state == AgentAttachmentState::HoldsDesk) =>
                                {
                                    break 'session Err(AGENT_HOLDS_DESK.to_string());
                                }
                                Some(Ok(_)) => {
                                    break 'session Err("session agent sent unexpected data while detached".to_string());
                                }
                            }
                        }
                        _ = monitor.tick() => {
                            // Locked or not, a session that is still the Deck's
                            // keeps its hold (shared `held_lock`).
                            let identity = windows_session.clone();
                            let sid = native_user_sid.clone();
                            let reading = tokio::task::spawn_blocking(move || {
                                crate::windows_session::observe_held(&identity, &sid)
                            })
                            .await
                            .map_err(|_| "Windows detached-session monitor task failed".to_string())?;
                            if !reading.keeps_hold() {
                                tracing::info!(
                                    target: SESSION,
                                    reason_class = ConsoleRefusal::SessionChanged.token(),
                                    "the held session changed at the workstation; its resume ends"
                                );
                                *departure = Departure::SessionChanged;
                                hold_end = ResumeHoldEnd::NativeSessionEnded;
                                break 'session Err("the held Windows session changed".to_string());
                            }
                        }
                        changed = session_shutdown.changed() => {
                            if changed.is_err() || *session_shutdown.borrow() {
                                let _ = reconnect.apply(
                                    ReconnectEvent::ExplicitDisconnect,
                                    registry.monotonic_now(),
                                );
                                *departure = Departure::HostStopping;
                                hold_end = ResumeHoldEnd::PierStopping;
                                break 'session Ok(());
                            }
                        }
                    }
                }
            }
        }
    }
    }
    .await;
    *hold_report = held_since.map(|since| ResumeHoldReport {
        end: hold_end,
        held: since.elapsed(),
        session_log_id: resumed_session_log_id,
    });
    match registry.begin_drain(&active_session_id) {
        Ok(()) => result,
        Err(error) => {
            tracing::error!(
                target: SESSION,
                ?error,
                "resume registry final drain failed closed"
            );
            result.and(Err(format!(
                "resume registry final drain failed: {error:?}"
            )))
        }
    }
}

/// Whether `status` answers a wait for `expected`: an agent that reported
/// it holds the desk (its attachment ended on an error, under a lock-first
/// desk) has stopped streaming and stays, which is what a detach asks for.
fn status_answers(status: &AgentAttachmentStatus, expected: &AgentAttachmentState) -> bool {
    status.state == *expected
        || (*expected == AgentAttachmentState::Detached
            && status.state == AgentAttachmentState::HoldsDesk)
}

async fn await_agent_attachment_status<A>(
    agent: &mut WebSocketStream<A>,
    expected: AgentAttachmentState,
    timeout: Duration,
) -> Result<AgentAttachmentStatus, String>
where
    A: AsyncRead + AsyncWrite + Unpin,
{
    tokio::time::timeout(timeout, async {
        let mut discarded = 0_usize;
        loop {
            match agent.next().await {
                Some(Ok(Message::Text(text))) => {
                    if let Some(status) = AgentAttachmentStatus::decode(text.as_ref())? {
                        if status_answers(&status, &expected) {
                            return Ok(status);
                        }
                        return Err(
                            "session agent returned an unexpected attachment state".to_string()
                        );
                    }
                    if AgentStreamingReady::is(text.as_ref()) {
                        continue;
                    }
                    if AgentControl::is_reserved(text.as_ref())
                        || AgentAttachmentCommand::is_reserved(text.as_ref())
                    {
                        return Err(
                            "session agent returned malformed reserved attachment control"
                                .to_string(),
                        );
                    }
                    discarded = discarded.saturating_add(1);
                    if discarded > MAX_QUEUED_ATTACHMENT_FRAMES {
                        return Err(
                            "too many queued agent frames during attachment control".to_string()
                        );
                    }
                    continue;
                }
                Some(Ok(Message::Ping(payload))) => {
                    send_ws_with_timeout(agent, Message::Pong(payload), WS_WRITE_TIMEOUT).await?;
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err("session agent IPC closed during attachment control".to_string());
                }
                Some(Ok(Message::Binary(_) | Message::Pong(_) | Message::Frame(_))) => {
                    discarded = discarded.saturating_add(1);
                    if discarded > MAX_QUEUED_ATTACHMENT_FRAMES {
                        return Err(
                            "too many queued agent frames during attachment control".to_string()
                        );
                    }
                }
                Some(Err(_)) => {
                    return Err("session agent IPC failed during attachment control".to_string());
                }
            }
        }
    })
    .await
    .map_err(|_| "session agent attachment control timed out".to_string())?
}

/// One attachment's relay. The service runs the agent's `usbip.exe`
/// requests during it (USB device forwarding), and every device it attached
/// is detached when the relay ends, whatever ended it.
#[allow(clippy::too_many_arguments)]
async fn relay_one_attachment<C, CE, A>(
    client: &mut C,
    agent: &mut WebSocketStream<A>,
    windows_session: &WindowsSessionIdentity,
    native_user_sid: &str,
    controls: &mut watch::Receiver<AgentControl>,
    resumable: Option<ResumableAttachment<'_>>,
    session_shutdown: &mut watch::Receiver<bool>,
    lanes: Option<arcen_transport::quic::LaneConnection>,
    path_signal_connection: Option<quinn::Connection>,
    refine_grant: bool,
    service_health: &arcen_observability::ServiceHealth,
    agent_process_id: u32,
) -> RelayOutcome
where
    C: Sink<Message> + Stream<Item = Result<Message, CE>> + Unpin,
    C::Error: std::fmt::Display,
    CE: std::fmt::Display,
    A: AsyncRead + AsyncWrite + Unpin,
{
    let mut usbip =
        crate::usb_forward::broker::UsbipService::new(windows_session.session_id, agent_process_id);
    let outcome = relay_attachment_with_usbip(
        client,
        agent,
        windows_session,
        native_user_sid,
        controls,
        resumable,
        session_shutdown,
        lanes,
        path_signal_connection,
        refine_grant,
        service_health,
        &mut usbip,
    )
    .await;
    usbip.release_all("the attachment ended").await;
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn relay_attachment_with_usbip<C, CE, A>(
    client: &mut C,
    agent: &mut WebSocketStream<A>,
    windows_session: &WindowsSessionIdentity,
    native_user_sid: &str,
    controls: &mut watch::Receiver<AgentControl>,
    mut resumable: Option<ResumableAttachment<'_>>,
    session_shutdown: &mut watch::Receiver<bool>,
    // The connection's lanes (ADR 0014): the agent's messages go through the
    // shared relay, one lane per role, and the Deck's input, microphone and
    // bulk lanes come back to the agent. `None` only on a transport without
    // lanes.
    lanes: Option<arcen_transport::quic::LaneConnection>,
    path_signal_connection: Option<quinn::Connection>,
    // Exact still image (ADR 0016 R7): the refine role is granted, and the
    // relay carries refinement, only for `refine_lane_grant`.
    refine_grant: bool,
    service_health: &arcen_observability::ServiceHealth,
    usbip: &mut crate::usb_forward::broker::UsbipService,
) -> RelayOutcome
where
    C: Sink<Message> + Stream<Item = Result<Message, CE>> + Unpin,
    C::Error: std::fmt::Display,
    CE: std::fmt::Display,
    A: AsyncRead + AsyncWrite + Unpin,
{
    let mut session_monitor = tokio::time::interval(Duration::from_secs(2));
    session_monitor.tick().await;
    let mut usbip_watch = tokio::time::interval(crate::usb_forward::broker::WATCH_INTERVAL);
    usbip_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut path_signal_tick = tokio::time::interval(Duration::from_secs(1));
    path_signal_tick.tick().await;
    let mut path_signal_state = arcen_telemetry::PathSignalState::default();
    let path_signal_started = tokio::time::Instant::now();
    // The agent owns no connection, so the broker measures the path its
    // `health_stats` carry to the Deck, as the macOS network service does.
    let mut path_quality = arcen_transport::PathQualityTracker::default();
    let mut refresh_interval: Option<tokio::time::Interval> = None;
    let mut agent_streaming = false;
    let require_active_session = resumable.is_some();
    let write_timeout = resumable
        .as_ref()
        .map(|resumable| resumable_write_timeout(resumable.refresh.window_secs))
        .unwrap_or(WS_WRITE_TIMEOUT);
    let mut lane_relay = match lanes.as_ref() {
        Some(lanes) => match grant_lanes(client, lanes, write_timeout, refine_grant).await {
            Ok(()) => Some(LoggedLaneRelay(
                arcen_transport::quic::PierLaneRelay::start_with(lanes, refine_grant),
            )),
            Err(error) => {
                tracing::warn!(target: SESSION, %error, "lane attachment not granted");
                return RelayOutcome::UnexpectedLoss("client_transport");
            }
        },
        None => None,
    };
    // The agent keeps at most `RELAYED_VIDEO_FRAMES_IN_FLIGHT` frames
    // unreleased once it hears from us, so a slow path holds video in its
    // budgeted queue instead of the relay's backlog.
    // `ARCEN_VIDEO_BACKLOG=legacy` never reports, which keeps the old relay
    // behaviour.
    let mut video_released = lane_relay
        .as_ref()
        .filter(|_| !crate::latest::video_backlog_legacy())
        .map(|relay| relay.0.video_released());
    let mut video_released_reported = 0_u64;
    loop {
        tokio::select! {
            biased;
            event = async {
                match lane_relay.as_mut() {
                    Some(relay) => relay.0.next_event().await,
                    None => std::future::pending().await,
                }
            } => match event {
                arcen_transport::quic::LaneRelayEvent::ToSession(record) => {
                    let message = crate::resume::record_to_message(record);
                    if send_ws_with_timeout(agent, message, write_timeout).await.is_err() {
                        return RelayOutcome::AgentFailure("session agent IPC send failed".to_string());
                    }
                }
                arcen_transport::quic::LaneRelayEvent::ToDeckControl(record) => {
                    let message = crate::resume::record_to_message(record);
                    if send_ws_with_timeout(client, message, write_timeout).await.is_err() {
                        return RelayOutcome::UnexpectedLoss("client_transport");
                    }
                }
                arcen_transport::quic::LaneRelayEvent::Ended(terminal) => {
                    tracing::warn!(target: SESSION, reason = %terminal, "session lanes ended");
                    return RelayOutcome::UnexpectedLoss("client_lanes");
                }
            },
            changed = async {
                match video_released.as_mut() {
                    Some(released) => released.changed().await,
                    None => std::future::pending().await,
                }
            }, if agent_streaming => {
                let total = match (changed, video_released.as_mut()) {
                    (Ok(()), Some(released)) => *released.borrow_and_update(),
                    _ => {
                        video_released = None;
                        continue;
                    }
                };
                if total > video_released_reported {
                    video_released_reported = total;
                    if let Err(error) = report_video_released(agent, total, write_timeout).await {
                        return RelayOutcome::AgentFailure(error);
                    }
                }
            },
            _ = async {
                match refresh_interval.as_mut() {
                    Some(interval) => {
                        interval.tick().await;
                    }
                    None => std::future::pending().await,
                }
            } => {
                let refresh = resumable
                    .as_ref()
                    .expect("refresh interval requires resumable context")
                    .refresh;
                let grant = match refresh.registry.refresh_grant(refresh.active_session_id) {
                    Ok(grant) => grant,
                    Err(error) => return RelayOutcome::ResumeAuthorityFailure(error),
                };
                if let Err(error) = send_successor_auth_result_or_drain(
                    client,
                    "Resume grant refreshed",
                    &grant.grant,
                    grant.window_secs,
                    false,
                    write_timeout,
                    refresh.registry,
                    refresh.active_session_id,
                )
                .await
                {
                    return RelayOutcome::ResumeAuthorityFailure(error);
                }
            },
            _ = path_signal_tick.tick(), if path_signal_connection.is_some() => {
                if let Some(connection) = path_signal_connection.as_ref() {
                    if connection.close_reason().is_none() {
                        let message = arcen_session::agent_relay::ServiceMessage::PathSignal {
                            session: 0,
                            signal: arcen_transport::observe_quinn_path_signal(
                                &mut path_signal_state,
                                path_signal_started.elapsed(),
                                connection,
                            ),
                        };
                        let text = match serde_json::to_string(&message) {
                            Ok(text) => text,
                            Err(error) => return RelayOutcome::AgentFailure(format!(
                                "path signal encode failed: {error}"
                            )),
                        };
                        if send_ws_with_timeout(agent, Message::Text(text.into()), write_timeout)
                            .await
                            .is_err()
                        {
                            return RelayOutcome::AgentFailure(
                                "session agent IPC path-signal send failed".to_string(),
                            );
                        }
                    }
                }
            }
            incoming = client.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    if AgentControl::is_reserved(text.as_ref())
                        || AgentStreamingReady::is(text.as_ref())
                        || AgentHealth::decode(text.as_ref()).is_some()
                        || AgentAttachmentCommand::is_reserved(text.as_ref())
                        || crate::usb_forward::is_reserved(text.as_ref())
                        || serde_json::from_str::<serde_json::Value>(text.as_ref())
                            .ok()
                            .and_then(|value| value.get("type")?.as_str().map(str::to_owned))
                            .is_some_and(|kind| {
                                arcen_session::agent_relay::ServiceMessage::is_service_type(&kind)
                            })
                    {
                        return RelayOutcome::AgentFailure(
                            "client attempted to send reserved broker-agent control".to_string()
                        );
                    }
                    if send_ws_with_timeout(agent, Message::Text(text), write_timeout).await.is_err() {
                        return RelayOutcome::AgentFailure("session agent IPC send failed".to_string());
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    if send_ws_with_timeout(agent, Message::Binary(bytes), write_timeout).await.is_err() {
                        return RelayOutcome::AgentFailure("session agent IPC send failed".to_string());
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    if send_ws_with_timeout(client, Message::Pong(payload), write_timeout).await.is_err() {
                        return RelayOutcome::UnexpectedLoss("client_transport");
                    }
                }
                // The Deck closed on purpose. The agent is not closed here:
                // the hand-back decides when it goes, after the lock when the
                // desk must stay private until then (shared `hand_back_order`).
                Some(Ok(Message::Close(_))) => return RelayOutcome::ExplicitClose,
                Some(Ok(_)) => {}
                Some(Err(_)) => return RelayOutcome::UnexpectedLoss("client_transport"),
                None => return RelayOutcome::UnexpectedLoss("client_eof"),
            },
            command = async {
                match resumable.as_mut() {
                    Some(resumable) => resumable.commands.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match command {
                    Some(crate::resume::OwnerCommand::BrokerShutdown)
                    | Some(crate::resume::OwnerCommand::Terminal)
                    | None => return RelayOutcome::BrokerShutdown,
                    Some(crate::resume::OwnerCommand::TakenOver) => return RelayOutcome::HandedOver,
                    Some(crate::resume::OwnerCommand::Resume(_)) => {
                        return RelayOutcome::AgentFailure(
                            "resume handoff arrived while attachment was active".to_string()
                        );
                    }
                }
            },
            changed = session_shutdown.changed() => {
                if changed.is_err() || *session_shutdown.borrow() {
                    return RelayOutcome::BrokerShutdown;
                }
            },
            changed = controls.changed(), if agent_streaming => {
                if changed.is_err() {
                    return RelayOutcome::AgentFailure("private agent control channel closed".to_string());
                }
                let control = controls.borrow_and_update().clone();
                if send_json_with_timeout(agent, &control, AgentControl::TYPE, write_timeout).await.is_err() {
                    return RelayOutcome::AgentFailure("session agent control send failed".to_string());
                }
            },
            outgoing = agent.next() => match outgoing {
                Some(Ok(Message::Text(text))) => {
                    if AgentStreamingReady::is(text.as_ref()) {
                        agent_streaming = true;
                        if let Some(refresh) =
                            resumable.as_ref().map(|resumable| resumable.refresh)
                        {
                            let mut interval =
                                tokio::time::interval(resume_refresh_interval(refresh.window_secs));
                            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                            interval.tick().await;
                            refresh_interval = Some(interval);
                        }
                        let control = controls.borrow_and_update().clone();
                        if send_json_with_timeout(agent, &control, AgentControl::TYPE, write_timeout).await.is_err() {
                            return RelayOutcome::AgentFailure("session agent control send failed".to_string());
                        }
                        continue;
                    }
                    if let Some(status) = AgentAttachmentStatus::decode(text.as_ref()).ok().flatten() {
                        if status.state == AgentAttachmentState::HoldsDesk {
                            // Its attachment ended on an error; the Deck is
                            // closed as when the agent closes, and the
                            // hand-back finds the agent holding the desk.
                            let _ = send_ws_with_timeout(client, Message::Close(None), write_timeout).await;
                            return RelayOutcome::AgentFailure(AGENT_HOLDS_DESK.to_string());
                        }
                        return RelayOutcome::AgentFailure(
                            "session agent returned an unexpected attachment status".to_string()
                        );
                    }
                    if let Some(health) = AgentHealth::decode(text.as_ref()) {
                        service_health.record(health.committed);
                        continue;
                    }
                    if let Some(request) = crate::usb_forward::UsbipRequest::decode(text.as_ref()) {
                        usbip.request(request);
                        continue;
                    }
                    let text = match path_signal_connection.as_ref().and_then(|connection| {
                        arcen_observability::health_stats_with_path(text.as_ref(), || {
                            path_quality.sample(path_signal_started.elapsed(), connection)
                        })
                    }) {
                        Some(filled) => filled.into(),
                        None => text,
                    };
                    let Some(message) = route_to_deck(lane_relay.as_mut().map(|relay| &mut relay.0), Message::Text(text)) else {
                        continue;
                    };
                    if send_ws_with_timeout(client, message, write_timeout).await.is_err() {
                        return RelayOutcome::UnexpectedLoss("client_transport");
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    // Video, audio and bulk frames go to their own lanes and
                    // never wait here; only control frames reach the client.
                    let Some(message) = route_to_deck(lane_relay.as_mut().map(|relay| &mut relay.0), Message::Binary(bytes)) else {
                        continue;
                    };
                    if send_ws_with_timeout(client, message, write_timeout).await.is_err() {
                        return RelayOutcome::UnexpectedLoss("client_transport");
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    if send_ws_with_timeout(agent, Message::Pong(payload), write_timeout).await.is_err() {
                        return RelayOutcome::AgentFailure("session agent IPC send failed".to_string());
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    let _ = send_ws_with_timeout(client, Message::Close(frame), write_timeout).await;
                    return RelayOutcome::AgentFailure("session agent closed".to_string());
                }
                Some(Ok(_)) => {}
                Some(Err(_)) => return RelayOutcome::AgentFailure("session agent IPC failed".to_string()),
                None => return RelayOutcome::AgentFailure("session agent IPC closed".to_string()),
            },
            _ = usbip_watch.tick() => usbip.watch(),
            Some(reply) = usbip.next_reply() => {
                let text = match serde_json::to_string(&reply) {
                    Ok(text) => text,
                    Err(error) => return RelayOutcome::AgentFailure(format!("usbip reply encode failed: {error}")),
                };
                if send_ws_with_timeout(agent, Message::Text(text.into()), write_timeout).await.is_err() {
                    return RelayOutcome::AgentFailure("session agent IPC usbip-reply send failed".to_string());
                }
            },
            _ = session_monitor.tick() => {
                let identity = windows_session.clone();
                let sid = native_user_sid.to_string();
                match tokio::task::spawn_blocking(move || {
                    if require_active_session {
                        crate::windows_session::observe_resumable_bound(&identity, &sid)
                    } else {
                        crate::windows_session::observe_bound(&identity, &sid)
                    }
                }).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => return RelayOutcome::NativeSessionEnded(error),
                    Err(_) => return RelayOutcome::NativeSessionEnded(
                        "Windows session monitor task failed".to_string()
                    ),
                }
            },
        }
    }
}

/// Whether a message from a held (detached) attachment's agent leaves the
/// hold standing. Only its committed-health report ([`AgentHealth`]) does:
/// it is information for the service snapshot, and the one line an agent
/// writes on its own clock, so a report that reached the socket around the
/// detach must never cost the Deck its resume. The agent closes its writer
/// before it answers `detached`, so none is expected; the report is dropped,
/// not recorded, because a held session is not streaming. Anything else
/// still ends the hold.
/// The error when the broker's channel is gone inside the attachments: only
/// a stream that failed before it could hand the channel back leaves it so.
fn agent_ipc_gone() -> String {
    "broker-agent IPC was lost with the attachment".to_string()
}

fn held_agent_message_is_harmless(message: &Message) -> bool {
    matches!(message, Message::Text(text) if AgentHealth::decode(text.as_ref()).is_some())
}

/// Tells the agent how many video frames of this attachment the lane relay
/// has released in total.
async fn report_video_released<A>(
    agent: &mut WebSocketStream<A>,
    released: u64,
    timeout: Duration,
) -> Result<(), String>
where
    A: AsyncRead + AsyncWrite + Unpin,
{
    let message = arcen_session::agent_relay::ServiceMessage::VideoReleased {
        session: 0,
        released,
    };
    let text = serde_json::to_string(&message)
        .map_err(|error| format!("video release encode failed: {error}"))?;
    send_ws_with_timeout(agent, Message::Text(text.into()), timeout)
        .await
        .map_err(|_| "session agent IPC video-release send failed".to_string())
}

/// The attachment's lane relay; its counters are logged when it ends.
struct LoggedLaneRelay(arcen_transport::quic::PierLaneRelay);

impl Drop for LoggedLaneRelay {
    fn drop(&mut self) {
        let stats = self.0.stats();
        tracing::info!(
            target: SESSION,
            video_frames = stats.video_frames,
            video_dropped = stats.video_dropped,
            keyframe_requests = stats.keyframe_requests,
            audio_frames = stats.audio_frames,
            audio_dropped = stats.audio_dropped,
            bulk_dropped = stats.bulk_dropped,
            clipboard_failed = stats.clipboard_failed,
            usb_records = stats.usb_records,
            usb_dropped = stats.usb_dropped,
            input_records = stats.input_records,
            microphone_dropped = stats.microphone_dropped,
            refine_records = stats.refine_records,
            refine_dropped = stats.refine_dropped,
            "lane relay ended"
        );
    }
}

/// Hands an agent message to the lane relay; returns it when it belongs on
/// the control lane (or when the transport has no lanes).
fn route_to_deck(
    relay: Option<&mut arcen_transport::quic::PierLaneRelay>,
    message: Message,
) -> Option<Message> {
    let Some(relay) = relay else {
        return Some(message);
    };
    let record = crate::resume::message_to_record(message)?;
    match relay.route_to_deck(record) {
        arcen_transport::quic::RelayRoute::Control(record) => {
            Some(crate::resume::record_to_message(record))
        }
        arcen_transport::quic::RelayRoute::Queued(_)
        | arcen_transport::quic::RelayRoute::Dropped(_) => None,
    }
}

async fn send_json<S, T>(ws: &mut S, value: &T, kind: &'static str) -> Result<(), String>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
    T: serde::Serialize,
{
    send_json_with_timeout(ws, value, kind, WS_WRITE_TIMEOUT).await
}

async fn send_json_with_timeout<S, T>(
    ws: &mut S,
    value: &T,
    kind: &'static str,
    timeout: Duration,
) -> Result<(), String>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
    T: serde::Serialize,
{
    let text = serde_json::to_string(value).map_err(|error| format!("serialize: {error}"))?;
    tokio::time::timeout(timeout, ws.send(Message::Text(text.into())))
        .await
        .map_err(|_| format!("{kind} send timed out"))?
        .map_err(|error| format!("{kind} send failed: {error}"))
}

/// Messages a handshake reader passes over instead of failing on.
///
/// The service starts forwarding live path signals to the session agent as
/// soon as it relays, so one can arrive before a slow Deck's `client_hello`.
/// Only the service sends this type (the relay refuses it from a Deck), and
/// losing one sample during the handshake is harmless.
fn handshake_skips(message_type: &str) -> bool {
    matches!(message_type, "path_signal" | "video_released")
        && arcen_session::agent_relay::ServiceMessage::is_service_type(message_type)
}

async fn recv_typed<S, E, T>(
    ws: &mut S,
    expected_type: &str,
    timeout: Duration,
) -> Result<T, String>
where
    S: Stream<Item = Result<Message, E>> + Unpin,
    E: std::fmt::Display,
    T: DeserializeOwned,
{
    match recv_handshake(ws, expected_type, timeout, false).await? {
        HandshakeRead::Message(message) => Ok(message),
        HandshakeRead::Detached => Err(format!(
            "expected {expected_type} during handshake, received {}",
            AgentAttachmentCommand::TYPE
        )),
    }
}

/// The agent's handshake reader over the broker's socket: as [`recv_typed`],
/// but the broker's own detach is honoured. The broker detaches the agent
/// when the Deck leaves (its transport is lost and the session is held, or
/// a lock-first hand-back begins), and that can happen before the Deck's
/// `client_hello` or `quality_settings` ever reaches the agent: a Deck that
/// resumes and drops again at once. The hello will then never come, so
/// the detach cannot wait for it; it ends this attachment as held
/// ([`HandshakeRead::Detached`]), exactly as a detach while streaming does.
/// Through 0.23.0 it failed the handshake and ended the whole session
/// ("expected client_hello during handshake, received
/// arcen_private_agent_attachment").
async fn recv_attachment_handshake<S, E, T>(
    ws: &mut S,
    expected_type: &str,
    timeout: Duration,
) -> Result<HandshakeRead<T>, String>
where
    S: Stream<Item = Result<Message, E>> + Unpin,
    E: std::fmt::Display,
    T: DeserializeOwned,
{
    recv_handshake(ws, expected_type, timeout, true).await
}

/// What a handshake read returned.
#[derive(Debug, PartialEq, Eq)]
enum HandshakeRead<T> {
    /// The message the handshake waited for.
    Message(T),
    /// The broker detached the agent first: the Deck left.
    Detached,
}

/// What a handshake reader does with one text message of type `actual`
/// while it waits for `expected_type`. `from_broker`: the reader is the
/// session agent's, on the broker's socket, where the broker's private
/// attachment commands are genuine (a Deck cannot send them: the relay
/// refuses the reserved type).
#[derive(Debug, PartialEq, Eq)]
enum HandshakeStep {
    Take,
    PassOver,
    Detach,
    Refuse(String),
}

fn handshake_step(
    text: &str,
    actual: &str,
    expected_type: &str,
    from_broker: bool,
) -> HandshakeStep {
    // The lane relay's own records (a lane that ended before the Deck's
    // hello, 0.23.0 lab run) mean nothing before the agent streams.
    if handshake_skips(actual)
        || (from_broker && arcen_transport::quic::moot_before_streaming(actual))
    {
        return HandshakeStep::PassOver;
    }
    if from_broker && actual == AgentAttachmentCommand::TYPE {
        return match AgentAttachmentCommand::decode(text) {
            Ok(Some(command)) if command.action == AgentAttachmentAction::Detach => {
                HandshakeStep::Detach
            }
            // Validate and Attach are sent only to a detached agent, after
            // it answered `Detached`.
            Ok(Some(command)) => HandshakeStep::Refuse(format!(
                "attachment command {:?} is invalid during the handshake",
                command.action
            )),
            Ok(None) => HandshakeStep::Refuse("malformed attachment command".to_string()),
            Err(error) => HandshakeStep::Refuse(error),
        };
    }
    if actual != expected_type {
        return HandshakeStep::Refuse(format!(
            "expected {expected_type} during handshake, received {actual}"
        ));
    }
    HandshakeStep::Take
}

async fn recv_handshake<S, E, T>(
    ws: &mut S,
    expected_type: &str,
    timeout: Duration,
    from_broker: bool,
) -> Result<HandshakeRead<T>, String>
where
    S: Stream<Item = Result<Message, E>> + Unpin,
    E: std::fmt::Display,
    T: DeserializeOwned,
{
    tokio::time::timeout(timeout, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    // `auth_response` carries the password: wipe the frame.
                    let text = zeroize::Zeroizing::new(text);
                    let envelope: serde_json::Value = serde_json::from_str(text.as_str())
                        .map_err(|error| format!("invalid JSON during handshake: {error}"))?;
                    let actual = envelope
                        .get("type")
                        .and_then(|value| value.as_str())
                        .ok_or_else(|| "handshake message missing type".to_string())?;
                    match handshake_step(text.as_str(), actual, expected_type, from_broker) {
                        HandshakeStep::PassOver => continue,
                        HandshakeStep::Detach => return Ok(HandshakeRead::Detached),
                        HandshakeStep::Refuse(error) => return Err(error),
                        HandshakeStep::Take => {}
                    }
                    return serde_json::from_value(envelope)
                        .map(HandshakeRead::Message)
                        .map_err(|error| format!("invalid {expected_type}: {error}"));
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err("connection closed during handshake".to_string());
                }
                Some(Ok(_)) => continue,
                Some(Err(error)) => return Err(format!("WebSocket receive: {error}")),
            }
        }
    })
    .await
    .map_err(|_| format!("timed out waiting for {expected_type}"))?
}

fn log_state(peer: &str, state: ServerState) {
    tracing::info!(target: SESSION, %peer, state = state.as_str(), "session state");
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_journal_left_off_the_sessions_desktop_is_replayed_behind_a_lock_that_comes_first() {
        use arcen_session::console_session::DepartureScreen;
        // #529: decided by the console's own state only (the agent or its
        // watchdog locked the session, or a secure desktop is still up),
        // never by a file in the user-writable runtime folder.
        assert!(super::journal_left_off_desktop(DepartureScreen::Locked));
        assert!(super::journal_left_off_desktop(
            DepartureScreen::SecureDesktop
        ));
        // A journal on the user's own desktop is the watchdog's to replay.
        assert!(!super::journal_left_off_desktop(DepartureScreen::Desktop));
    }

    #[tokio::test]
    async fn a_held_desk_is_locked_by_the_agent_before_it_is_released() {
        // The lock-first hand-back's agent side, as #529's agent uses it on
        // a secure desktop: released only once the lock is confirmed.
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = std::sync::Arc::clone(&calls);
        super::hold_desk_until_locked(
            move || {
                let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { Ok(n >= 1) }
            },
            1000,
        )
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// Steps `leave_desk` took, in order, with the lines it logged.
    #[derive(Clone, Default)]
    struct ExitSteps(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl ExitSteps {
        fn push(&self, step: &str) {
            self.0.lock().unwrap().push(step.to_string());
        }

        fn taken(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    impl std::io::Write for ExitSteps {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let line = String::from_utf8_lossy(bytes);
            if line.contains("did not lock before the desk was released") {
                self.push("logged: not locked");
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Runs `leave_desk` over `screens` (read in turn) with a lock that
    /// answers `lock` (`None`: never finishes), recording every step.
    async fn leave_desk_steps(
        screens: Vec<DepartureScreen>,
        lock: Option<Result<bool, String>>,
    ) -> Vec<String> {
        let steps = ExitSteps::default();
        let writer = steps.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let _logs = tracing::subscriber::set_default(subscriber);
        let mut screens = screens.into_iter();
        let (locking, displaying, releasing) = (steps.clone(), steps.clone(), steps.clone());
        let ((), ()) = super::leave_desk(
            move || screens.next().expect("a screen to read"),
            move || {
                locking.push("lock");
                async move {
                    match lock {
                        Some(answer) => answer,
                        None => std::future::pending().await,
                    }
                }
            },
            Duration::from_millis(50),
            move |screen| async move { displaying.push(&format!("displays: {}", screen.token())) },
            move || releasing.push("release"),
        )
        .await;
        steps.taken()
    }

    #[tokio::test]
    async fn a_desk_on_a_secure_desktop_is_locked_before_it_is_released() {
        // #545: the secure-desktop exit locks, then hands the displays to
        // the service behind the lock, then releases the desk.
        assert_eq!(
            leave_desk_steps(
                vec![DepartureScreen::SecureDesktop, DepartureScreen::Locked],
                Some(Ok(true)),
            )
            .await,
            ["lock", "displays: locked", "release"]
        );
    }

    #[tokio::test]
    async fn a_desk_whose_session_did_not_lock_is_logged_before_it_is_released() {
        for lock in [Some(Ok(false)), Some(Err("refused".to_string())), None] {
            assert_eq!(
                leave_desk_steps(
                    vec![
                        DepartureScreen::SecureDesktop,
                        DepartureScreen::SecureDesktop
                    ],
                    lock.clone(),
                )
                .await,
                [
                    "lock",
                    "logged: not locked",
                    "displays: secure_desktop",
                    "release"
                ],
                "{lock:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_desk_on_its_own_desktop_is_released_without_a_lock() {
        assert_eq!(
            leave_desk_steps(vec![DepartureScreen::Desktop], None).await,
            ["displays: desktop", "release"]
        );
        assert_eq!(
            leave_desk_steps(vec![DepartureScreen::Locked], None).await,
            ["displays: locked", "release"]
        );
    }

    #[tokio::test]
    async fn a_path_signal_before_client_hello_does_not_fail_the_handshake() {
        use tokio_tungstenite::tungstenite::Message;
        let messages = vec![
            Ok::<Message, String>(Message::Text(
                r#"{"type":"path_signal","session":0,"signal":{}}"#.into(),
            )),
            Ok(Message::Text(r#"{"type":"probe","value":7}"#.into())),
        ];
        let mut stream = futures_util::stream::iter(messages);
        let value: serde_json::Value = recv_typed(&mut stream, "probe", Duration::from_secs(1))
            .await
            .expect("skips path_signal");
        assert_eq!(value["value"], 7);
    }

    #[tokio::test]
    async fn a_detach_before_client_hello_ends_the_attachment_held() {
        // The field failure (0.21.3) and the 0.23.0 lab run: the Deck
        // leaves before its hello is relayed. The lane relay releases held
        // input as the lanes end, and the broker detaches the agent while
        // its handshake waits for `client_hello`. That hello will never
        // come: the release is passed over and the detach ends the
        // attachment held, instead of either failing the session.
        use tokio_tungstenite::tungstenite::Message;
        let detach = serde_json::to_string(&AgentAttachmentCommand::detach()).unwrap();
        let messages = vec![
            Ok::<Message, String>(Message::Text(
                r#"{"type":"path_signal","session":0,"signal":{}}"#.into(),
            )),
            Ok(Message::Text(
                r#"{"type":"key_reset_modifiers","reason":"input_lane_recovery"}"#.into(),
            )),
            Ok(Message::Text(detach.clone().into())),
            Ok(Message::Text(r#"{"type":"client_hello"}"#.into())),
        ];
        let mut stream = futures_util::stream::iter(messages);
        let read: HandshakeRead<serde_json::Value> =
            recv_attachment_handshake(&mut stream, CLIENT_HELLO, Duration::from_secs(1))
                .await
                .expect("a detach is not a handshake failure");
        assert_eq!(read, HandshakeRead::Detached);
        // The detach is applied at once, not passed over: the stream is
        // left at the message after it.
        let next: serde_json::Value = recv_typed(&mut stream, CLIENT_HELLO, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(next["type"], CLIENT_HELLO);

        // The same detach while the agent waits for `quality_settings`.
        let mut stream =
            futures_util::stream::iter(vec![Ok::<Message, String>(Message::Text(detach.into()))]);
        let read: HandshakeRead<serde_json::Value> =
            recv_attachment_handshake(&mut stream, "quality_settings", Duration::from_secs(1))
                .await
                .unwrap();
        assert_eq!(read, HandshakeRead::Detached);
    }

    #[test]
    fn only_the_brokers_detach_is_honoured_during_a_handshake() {
        let text = |command: AgentAttachmentCommand| serde_json::to_string(&command).unwrap();
        let sid = CorrelationId::from_uuid_v4_bytes([7; 16]);
        let kind = AgentAttachmentCommand::TYPE;
        assert_eq!(
            handshake_step(
                &text(AgentAttachmentCommand::detach()),
                kind,
                CLIENT_HELLO,
                true
            ),
            HandshakeStep::Detach
        );
        // Validate and Attach go only to an agent that said it is detached.
        for command in [
            AgentAttachmentCommand::validate(&sid),
            AgentAttachmentCommand::attach(&sid, arcen_protocol::CAPABILITY_TRANSPORT_QUIC),
        ] {
            assert!(matches!(
                handshake_step(&text(command), kind, CLIENT_HELLO, true),
                HandshakeStep::Refuse(_)
            ));
        }
        // On a Deck's own stream the reserved type is never a command.
        assert_eq!(
            handshake_step(
                &text(AgentAttachmentCommand::detach()),
                kind,
                CLIENT_HELLO,
                false
            ),
            HandshakeStep::Refuse(format!(
                "expected {CLIENT_HELLO} during handshake, received {kind}"
            ))
        );
        assert_eq!(
            handshake_step(
                r#"{"type":"video_released","session":0,"released":3}"#,
                "video_released",
                CLIENT_HELLO,
                true
            ),
            HandshakeStep::PassOver
        );
        // The lane relay's own release after a lane ended (the 0.23.0 lab
        // run failed on it before the detach), and its keyframe request.
        for kind in ["key_reset_modifiers", "request_full_frame"] {
            assert_eq!(
                handshake_step(&format!(r#"{{"type":"{kind}"}}"#), kind, CLIENT_HELLO, true),
                HandshakeStep::PassOver,
                "{kind}"
            );
        }
        assert_eq!(
            handshake_step(
                r#"{"type":"client_hello"}"#,
                CLIENT_HELLO,
                CLIENT_HELLO,
                true
            ),
            HandshakeStep::Take
        );
    }

    #[tokio::test]
    async fn an_unexpected_message_still_fails_the_handshake() {
        use tokio_tungstenite::tungstenite::Message;
        let messages = vec![Ok::<Message, String>(Message::Text(
            r#"{"type":"other"}"#.into(),
        ))];
        let mut stream = futures_util::stream::iter(messages);
        let error =
            recv_typed::<_, _, serde_json::Value>(&mut stream, "probe", Duration::from_secs(1))
                .await
                .expect_err("unexpected type fails");
        assert!(error.contains("expected probe during handshake, received other"));
    }

    use super::*;

    fn build_server_hello(
        cfg: &HostConfig,
        display: &DisplayReport,
        plan: &SessionDisplayPlan,
        windows_session: &WindowsSessionIdentity,
        agent_log_path: &str,
        media_plan: &ResolvedMediaPlan,
        microphone_backend_available: bool,
        pen_available: bool,
        region_input_available: bool,
    ) -> ServerHelloMsg {
        build_server_hello_with_aggregate(
            cfg,
            display,
            plan,
            windows_session,
            agent_log_path,
            media_plan,
            Some(media_plan.backend.accelerator_class()),
            microphone_backend_available,
            pen_available,
            region_input_available,
        )
    }

    #[test]
    fn a_display_nvidia_cannot_rebuild_is_served_as_it_is() {
        // A GeForce rendering a virtual display adapter's output: NVAPI does
        // not know the display, and nothing on the host has changed yet.
        let outcome = single_display_reconciliation::<()>(Err(
            crate::display::HeadlessProvisionError::NotApplicable(
                "NvAPI_DISP_GetDisplayIdByDisplayName returned NVAPI status -6 \
                 (NVAPI_NVIDIA_DEVICE_NOT_FOUND)"
                    .to_string(),
            ),
        ));
        assert!(matches!(
            outcome,
            SingleDisplayReconciliation::UseExistingDisplay(reason)
                if reason.contains("NVAPI_NVIDIA_DEVICE_NOT_FOUND")
        ));
    }

    #[test]
    fn a_geforce_is_served_its_displays_modes_by_default_and_refused_when_exact_is_pinned() {
        use arcen_outputs::edid_provisioning::{EdidProvisioning, ProvisioningDecision};
        let geforce =
            EdidProvisioning::from_professional_class("NVIDIA GeForce RTX 5090", Some(false));
        let outcome = single_display_reconciliation::<()>(Err(
            crate::display::HeadlessProvisionError::EdidNotPermitted(geforce.clone()),
        ));
        let SingleDisplayReconciliation::WithoutProvisioning(provisioning) = outcome else {
            panic!("a GeForce is decided without provisioning, not refused as a failure");
        };

        let ProvisioningDecision::ServeAttachedModes(limit) =
            without_provisioning_decision(&provisioning, false)
        else {
            panic!("the default serves the attached display");
        };
        // The dongle offers 1920x1080, not the Deck's 1800x1168.
        let report = DisplayReport {
            requested: DisplaySize {
                width: 1800,
                height: 1168,
            },
            applied: DisplaySize {
                width: 1920,
                height: 1080,
            },
            original: DisplaySize {
                width: 1920,
                height: 1080,
            },
            original_refresh_hz: 60,
            applied_refresh_hz: 60,
            exact: false,
            changed: false,
            retarget_capable: false,
            backend: "unchanged-current-mode-fallback",
            restore_backend: "none",
            device_name: r"\\.\DISPLAY1".to_string(),
            capture_output_index: 0,
            desktop_rect: crate::display::DesktopRect {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
            },
            effective_scale_reports: Vec::new(),
        };
        let resize = display_resize_capability(&report, Some(&limit));
        assert_eq!(resize["reason"], "exact_display_needs_professional_gpu");
        assert_eq!(resize["explanation"], limit.explanation.as_str());

        let ProvisioningDecision::Refuse(error) =
            without_provisioning_decision(&provisioning, true)
        else {
            panic!("pinned deskside requires the exact display");
        };
        assert!(
            error.starts_with(
                "exact display needs a Quadro, RTX Pro or GRID GPU; this host has a GeForce RTX 5090"
            ),
            "{error}"
        );
        assert!(error.contains("nothing on the host was changed"));
    }

    #[test]
    fn an_hdr_request_beyond_the_synthesized_edid_is_tried_on_the_attached_display() {
        let mut request = DisplayRequest::new(5_120, 2_880).expect("5K request");
        request.hdr10 = true;
        request.refresh_hz = 60;
        request.deck_refresh_hz = 60;
        request.hdr_stream_fps = 30;
        assert!(
            hdr_display_refresh(&request, true).is_err(),
            "Arcen's own HDR10 EDID cannot describe 5120x2880"
        );
        assert_eq!(
            hdr_display_refresh(&request, false),
            Ok(60),
            "the attached display's own mode is negotiated instead"
        );
    }

    #[test]
    fn a_failure_while_changing_displays_still_refuses_the_session() {
        let outcome = single_display_reconciliation::<()>(Err(
            crate::display::HeadlessProvisionError::Failed("EDID write failed".to_string()),
        ));
        assert!(matches!(
            outcome,
            SingleDisplayReconciliation::Refuse(error)
                if error == "reconcile NVIDIA headless display: EDID write failed"
        ));
        assert!(matches!(
            single_display_reconciliation(Ok(7_u8)),
            SingleDisplayReconciliation::Reconciled(7)
        ));
    }
    use crate::ColorPolicy;
    use arcen_outputs::windows_topology::{
        AvailableOutput, OutputMode, OutputModeCapability, PhysicalOutputInventory,
    };
    use arcen_protocol::messages::ClientMonitor;
    use std::pin::Pin;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex as StdMutex;
    use std::task::{Context, Poll};

    fn settle_output(index: u32, primary: bool) -> AvailableOutput {
        AvailableOutput {
            adapter_luid: crate::nvapi::AdapterLuid {
                low_part: 10,
                high_part: 20,
            },
            target_id: index,
            monitor_path: None,
            adapter_output_index: index,
            adapter_name: "adapter".to_string(),
            global_index: index,
            device_name: format!(r"\\.\DISPLAY{}", index + 1),
            ccd_output_kind: arcen_outputs::WindowsCcdOutputKind::PhysicalPanel,
            mode_capability: OutputModeCapability::FixedModes(vec![OutputMode {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            }]),
            supported_rotations: vec![arcen_media::Rotation::Degrees0],
            current_x: i32::try_from(index).expect("test index fits i32") * 1920,
            current_y: 0,
            current_width: 1920,
            current_height: 1080,
            current_refresh_hz: 60,
            primary,
        }
    }

    #[test]
    fn previous_topology_settle_requires_expected_count_and_one_primary() {
        let settled =
            PhysicalOutputInventory::new(vec![settle_output(0, true), settle_output(1, false)])
                .expect("settled inventory");
        assert!(physical_topology_settled(&settled, 2).is_ok());

        let stale_extra = PhysicalOutputInventory::new(vec![
            settle_output(0, true),
            settle_output(1, false),
            settle_output(2, false),
        ])
        .expect("stale inventory");
        let error = physical_topology_settled(&stale_extra, 2).unwrap_err();
        assert!(error.contains("expected 2 settled output"), "{error}");

        let no_primary =
            PhysicalOutputInventory::new(vec![settle_output(0, false)]).expect("inventory");
        let error = physical_topology_settled(&no_primary, 1).unwrap_err();
        assert!(error.contains("one primary"), "{error}");
    }

    fn tagged_outbound_video(tag: u8) -> OutboundVideo {
        OutboundVideo {
            monitor_id: 0,
            message: Message::Binary(vec![tag].into()),
            refine: None,
        }
    }

    fn outbound_video_tag(frame: OutboundVideo) -> u8 {
        match frame.message {
            Message::Binary(payload) => payload[0],
            other => panic!("expected binary video, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_mux_holds_frames_while_the_relay_has_one_unreleased() {
        let mux = OutboundVideoMux::new_with_capacity([0], 8).expect("valid mux");
        // The relay's first report activates the limit.
        mux.release_relayed(0);
        assert!(mux.push(0, tagged_outbound_video(1), true).enqueued());
        assert!(mux.push(0, tagged_outbound_video(2), false).enqueued());
        assert_eq!(outbound_video_tag(mux.pop().await.unwrap()), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), mux.pop())
                .await
                .is_err(),
            "one frame already waits in the relay"
        );
        mux.release_relayed(1);
        let next = tokio::time::timeout(Duration::from_secs(1), mux.pop())
            .await
            .expect("a release frees the writer")
            .unwrap();
        assert_eq!(outbound_video_tag(next), 2);
    }

    #[tokio::test]
    async fn frames_sent_before_the_first_report_still_count_as_in_flight() {
        let mux = OutboundVideoMux::new_with_capacity([0], 8).expect("valid mux");
        for tag in 1..=4 {
            assert!(mux.push(0, tagged_outbound_video(tag), tag == 1).enqueued());
        }
        for tag in 1..=3 {
            assert_eq!(outbound_video_tag(mux.pop().await.unwrap()), tag);
        }
        // The relay has released two of the three frames it was handed.
        mux.release_relayed(2);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), mux.pop())
                .await
                .is_err(),
            "the third frame is still in the relay"
        );
        mux.release_relayed(3);
        let next = tokio::time::timeout(Duration::from_secs(1), mux.pop())
            .await
            .expect("the relay caught up")
            .unwrap();
        assert_eq!(outbound_video_tag(next), 4);
    }

    #[tokio::test]
    async fn the_mux_never_holds_frames_for_a_relay_that_never_reports() {
        let mux = OutboundVideoMux::new_with_capacity([0], 8).expect("valid mux");
        for tag in 1..=3 {
            assert!(mux.push(0, tagged_outbound_video(tag), tag == 1).enqueued());
        }
        for tag in 1..=3 {
            let frame = tokio::time::timeout(Duration::from_millis(50), mux.pop())
                .await
                .expect("no release report, no limit")
                .unwrap();
            assert_eq!(outbound_video_tag(frame), tag);
        }
    }

    #[tokio::test]
    async fn frames_held_for_the_relay_age_into_back_pressure() {
        let mux = Arc::new(OutboundVideoMux::new_with_capacity([0], 8).expect("valid mux"));
        mux.apply_backlog_budget(0, 60);
        mux.release_relayed(0);
        assert!(mux.push(0, tagged_outbound_video(1), true).enqueued());
        assert_eq!(outbound_video_tag(mux.pop().await.unwrap()), 1);
        assert!(mux.push(0, tagged_outbound_video(2), false).enqueued());
        assert!(mux.push(0, tagged_outbound_video(3), false).enqueued());
        assert!(mux.wait_for_room(0, Duration::from_millis(1)).await);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !mux.wait_for_room(0, Duration::from_millis(5)).await,
            "two frames older than two frame periods hold the router back"
        );
        let waiter = {
            let mux = Arc::clone(&mux);
            tokio::spawn(async move { mux.wait_for_room(0, Duration::from_secs(1)).await })
        };
        mux.release_relayed(1);
        assert_eq!(outbound_video_tag(mux.pop().await.unwrap()), 2);
        assert!(
            waiter.await.unwrap(),
            "the writer taking a frame frees room"
        );
    }

    #[test]
    fn new_rejects_an_empty_route_set() {
        let error = OutboundVideoMux::new_with_capacity(Vec::<u16>::new(), 1).unwrap_err();
        assert_eq!(error, RosterError::Empty);
    }

    #[test]
    fn new_rejects_a_duplicate_monitor_id() {
        let error = OutboundVideoMux::new_with_capacity([1, 2, 1], 1).unwrap_err();
        assert_eq!(error, RosterError::Duplicate(1));
    }

    #[test]
    fn new_rejects_more_routes_than_the_shared_maximum() {
        // The exact same bound Linux's `MonitorMux` inherits from the shared
        // `arcen_outputs::FairRoster` — one validated-roster policy shared
        // by both hosts, not a Windows-only cap.
        let count =
            u16::try_from(arcen_media::MAX_MULTI_MONITOR_COUNT + 1).expect("bounded monitor count");
        let error = OutboundVideoMux::new_with_capacity(1..=count, 1).unwrap_err();
        assert_eq!(
            error,
            RosterError::TooMany {
                count: usize::from(count),
                limit: arcen_media::MAX_MULTI_MONITOR_COUNT,
            }
        );
    }

    #[tokio::test]
    async fn carrier_a_three_head_baseline_is_strictly_round_robin() {
        let mux = OutboundVideoMux::new_with_capacity([1, 2, 3], 4).expect("valid three-route mux");
        for (monitor_id, first, second) in [(1, 10, 11), (2, 20, 21), (3, 30, 31)] {
            assert!(matches!(
                mux.push(monitor_id, tagged_outbound_video(first), true),
                VideoPushResult::Enqueued { cleared: 0 }
            ));
            assert!(matches!(
                mux.push(monitor_id, tagged_outbound_video(second), false),
                VideoPushResult::Enqueued { cleared: 0 }
            ));
        }

        let mut order = Vec::new();
        for _ in 0..6 {
            order.push(outbound_video_tag(mux.pop().await.unwrap()));
        }
        assert_eq!(order, [10, 20, 30, 11, 21, 31]);
    }

    #[tokio::test]
    async fn carrier_a_closing_one_route_leaves_buffered_siblings_live() {
        // Member failure: one route's own queue closing directly (not
        // through the mux) must not immediately end delivery for a sibling
        // route that still has a buffered frame ready — Windows' `pop()`
        // always finishes scanning every route for a ready frame before it
        // ever concludes "every route is closed", unlike a race that could
        // pick whichever route happens to resolve first.
        let mux = OutboundVideoMux::new_with_capacity([1, 2], 2).expect("valid two-route mux");
        assert!(matches!(
            mux.push(2, tagged_outbound_video(20), true),
            VideoPushResult::Enqueued { cleared: 0 }
        ));
        mux.roster.get(1).expect("known route").close();

        assert_eq!(outbound_video_tag(mux.pop().await.unwrap()), 20);
        assert!(matches!(
            mux.push(1, tagged_outbound_video(10), true),
            VideoPushResult::Closed(_)
        ));
        assert!(matches!(
            mux.push(2, tagged_outbound_video(21), true),
            VideoPushResult::Enqueued { cleared: 0 }
        ));
        mux.close_and_clear_all();
    }

    #[tokio::test]
    async fn close_and_clear_all_discards_every_buffered_frame_instead_of_draining_it() {
        // This is the misuse the atomic operation exists to prevent: the old
        // two-call `clear()`-then-`close()` obligation could be forgotten or
        // reordered by a future caller — e.g. calling only `close()` would
        // still let the writer drain every already-buffered frame first
        // (as the now-removed `close_only` fixture used to prove) instead of
        // ending the session's video stream immediately. There is no longer
        // a plain multi-route `close()` on `OutboundVideoMux` to call by
        // mistake; `close_and_clear_all` is the only whole-mux teardown.
        let mux = OutboundVideoMux::new_with_capacity([1, 2, 3], 2).expect("valid three-route mux");
        for (monitor_id, tag) in [(1, 10), (2, 20), (3, 30)] {
            assert!(matches!(
                mux.push(monitor_id, tagged_outbound_video(tag), true),
                VideoPushResult::Enqueued { cleared: 0 }
            ));
        }

        mux.close_and_clear_all();

        assert!(
            mux.pop().await.is_none(),
            "close_and_clear_all must discard every buffered frame, not drain it"
        );
        assert!(matches!(
            mux.push(2, tagged_outbound_video(41), true),
            VideoPushResult::Closed(_)
        ));
    }

    #[tokio::test]
    async fn close_and_clear_all_is_idempotent() {
        let mux = OutboundVideoMux::new_with_capacity([1, 2], 2).expect("valid two-route mux");
        assert!(matches!(
            mux.push(1, tagged_outbound_video(1), true),
            VideoPushResult::Enqueued { cleared: 0 }
        ));
        mux.close_and_clear_all();
        mux.close_and_clear_all();
        assert!(mux.pop().await.is_none());
    }

    /// A rejection reason is shown to the operator verbatim by the Deck, so it
    /// has to actually arrive and actually help.
    ///
    /// The empty case is the one worth pinning. `TabletModeReason::try_from`
    /// refuses anything over `MAX_TABLET_MODE_REASON_BYTES`, and the call site
    /// ends in `unwrap_or_default()` — so a reason edited past the limit does
    /// not fail loudly, it silently becomes the empty string and the operator
    /// is told nothing at all. The Windows bridge reason is the longest one
    /// here and has the least headroom.
    fn assert_reason_reaches_the_operator(reason: &str) {
        assert!(
            !reason.is_empty(),
            "reason was dropped; it is almost certainly over \
             MAX_TABLET_MODE_REASON_BYTES and was replaced by the default"
        );
        assert!(
            reason.len() <= arcen_protocol::messages::MAX_TABLET_MODE_REASON_BYTES,
            "reason is {} bytes, over the {} the wire allows",
            reason.len(),
            arcen_protocol::messages::MAX_TABLET_MODE_REASON_BYTES
        );
        assert!(
            reason.contains("Tablet support"),
            "a rejection must name the mode the operator should use instead: {reason}"
        );
    }

    fn native_hello(device: Option<arcen_protocol::messages::UsbHardDeviceMsg>) -> ClientHelloMsg {
        ClientHelloMsg {
            usb_hard_v1: device.is_some(),
            usb_hard_device: device,
            ..ClientHelloMsg::default()
        }
    }

    fn native_intuos5() -> arcen_protocol::messages::UsbHardDeviceMsg {
        arcen_protocol::messages::UsbHardDeviceMsg {
            vendor_id: 0x056a,
            product_id: 0x0317,
            bcd_device: 0x0100,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: (0..3)
                .map(|interface| {
                    arcen_protocol::messages::UsbHidReportDescriptorMsg::new(
                        interface,
                        arcen_usb_bridge::WacomIntuos5::report_descriptor(interface).unwrap(),
                    )
                })
                .collect(),
            serial_number: None,
        }
    }

    fn native_requested() -> TabletModeResultMsg {
        TabletModeResultMsg {
            requested: TabletModeMsg::UsbTabletBridge,
            active: TabletModeMsg::UsbTabletBridge,
            accepted: true,
            ..TabletModeResultMsg::default()
        }
    }

    #[test]
    fn native_tablet_needs_only_the_sessions_windows_ink_pen() {
        assert_eq!(native_tablet_availability(true), Ok(()));
        assert_eq!(
            native_tablet_availability(false),
            Err(NATIVE_TABLET_NO_PEN_DEVICE.to_owned())
        );
        for notice in [
            NATIVE_TABLET_NOTICES.dedicated,
            NATIVE_TABLET_NOTICES.generic,
        ] {
            assert!(
                notice.len() <= arcen_protocol::messages::MAX_TABLET_MODE_REASON_BYTES,
                "{notice}"
            );
        }
        assert!(
            NATIVE_TABLET_NO_PEN_DEVICE.len() + "Native tablet (USB bridged) unavailable: ".len()
                <= arcen_protocol::messages::MAX_TABLET_MODE_REASON_BYTES
        );
    }

    #[test]
    fn native_tablet_tells_a_per_device_deck_its_generation_before_the_first_urb() {
        let mut result = native_requested();
        let hello = native_hello(Some(native_intuos5()));
        let tablet = negotiate_native_tablet(&hello, &Ok(()), &mut result).unwrap();
        let (mut attachment, first, generation) = start_native_tablet(Some(&tablet), &result);
        let device = hello.usb_hard_device.as_ref();
        let text = native_tablet_attached_record(attachment.is_active(), device, generation)
            .expect("a per-device Deck hears device 0");
        let record: arcen_protocol::messages::UsbDeviceResultMsg =
            serde_json::from_str(&text).unwrap();
        assert_eq!(record.device, arcen_protocol::messages::HELLO_USB_DEVICE);
        assert!(record.accepted);
        let (header, _) = arcen_protocol::decode_usb_urb_submit(&first.frames[0]).unwrap();
        assert_eq!(
            record.generation.map(std::num::NonZeroU64::get),
            Some(header.generation.get())
        );
        assert_eq!(header.generation, generation);
        assert!(attachment.shutdown().is_some());

        assert!(native_tablet_attached_record(false, device, generation).is_none());
        assert!(native_tablet_attached_record(true, None, generation).is_none());
    }

    #[test]
    fn native_tablet_accepts_an_intuos_or_any_standard_pen_and_publishes_nothing() {
        let mut result = native_requested();
        let tablet =
            negotiate_native_tablet(&native_hello(Some(native_intuos5())), &Ok(()), &mut result)
                .unwrap();
        assert!(result.accepted);
        assert_eq!(result.reason.as_str(), NATIVE_TABLET_NOTICES.dedicated);
        assert!(tablet.published.is_empty(), "this Pier publishes no device");
        assert_eq!(tablet.pen_interface, 0);
        let (mut attachment, first, _) = start_native_tablet(Some(&tablet), &result);
        assert!(attachment.is_active());
        assert_eq!(first.frames.len(), 1, "GET_DESCRIPTOR(Device)");
        assert!(attachment.shutdown().is_some());

        let mut result = native_requested();
        let generic = arcen_protocol::messages::UsbHardDeviceMsg {
            vendor_id: arcen_usb_bridge::GENERIC_PEN_VENDOR_ID,
            product_id: arcen_usb_bridge::GENERIC_PEN_PRODUCT_ID,
            hid_report_descriptors: vec![arcen_protocol::messages::UsbHidReportDescriptorMsg::new(
                0,
                arcen_usb_bridge::descriptor_fixtures::HUION_STYLE_PEN,
            )],
            ..native_intuos5()
        };
        assert!(
            negotiate_native_tablet(&native_hello(Some(generic)), &Ok(()), &mut result).is_some()
        );
        assert_eq!(String::from(result.reason), NATIVE_TABLET_NOTICES.generic);
    }

    #[test]
    fn native_tablet_refusals_say_why_and_keep_the_deck_on_its_own_tablet() {
        let mut result = native_requested();
        let unknown = arcen_protocol::messages::UsbHardDeviceMsg {
            product_id: 0x0001,
            ..native_intuos5()
        };
        assert!(
            negotiate_native_tablet(&native_hello(Some(unknown)), &Ok(()), &mut result).is_none()
        );
        assert!(!result.accepted && result.reconnect_required);
        assert!(String::from(result.reason).contains("056a:0001"));

        let mut result = TabletModeResultMsg {
            accepted: false,
            active: TabletModeMsg::DisabledMouseCompat,
            ..native_requested()
        };
        assert!(negotiate_native_tablet(
            &native_hello(Some(native_intuos5())),
            &native_tablet_availability(false),
            &mut result
        )
        .is_none());
        assert!(String::from(result.reason).contains("Windows Ink pen device"));
    }

    #[test]
    fn windows_tablet_mode_resolution_keeps_native_bridge_explicit() {
        let client = TabletModeCapabilitiesMsg {
            local_termination: InputCapabilityAvailability::Available,
            usb_tablet_bridge: InputCapabilityAvailability::Available,
            disabled_mouse_compat: InputCapabilityAvailability::Available,
        };
        let host = TabletModeCapabilitiesMsg {
            local_termination: InputCapabilityAvailability::Available,
            usb_tablet_bridge: InputCapabilityAvailability::Unavailable,
            disabled_mouse_compat: InputCapabilityAvailability::Available,
        };
        let local =
            resolve_windows_tablet_mode_result(TabletModeMsg::LocalTermination, client, host);
        assert!(local.accepted);
        assert_eq!(local.active, TabletModeMsg::LocalTermination);

        let bridge =
            resolve_windows_tablet_mode_result(TabletModeMsg::UsbTabletBridge, client, host);
        assert!(!bridge.accepted);
        assert_eq!(bridge.active, TabletModeMsg::DisabledMouseCompat);
        assert_reason_reaches_the_operator(bridge.reason.as_str());
        assert!(bridge.reconnect_required);

        let disabled =
            resolve_windows_tablet_mode_result(TabletModeMsg::DisabledMouseCompat, client, host);
        assert!(disabled.accepted);
        assert_eq!(disabled.active, TabletModeMsg::DisabledMouseCompat);

        let unavailable_client = TabletModeCapabilitiesMsg {
            local_termination: InputCapabilityAvailability::Unavailable,
            ..client
        };
        let rejected_local = resolve_windows_tablet_mode_result(
            TabletModeMsg::LocalTermination,
            unavailable_client,
            host,
        );
        assert!(!rejected_local.accepted);
        assert_eq!(rejected_local.active, TabletModeMsg::DisabledMouseCompat);
        assert!(rejected_local.reason.as_str().contains("client did not"));

        // With the Windows Ink pen device, Native tablet is accepted (the
        // Pier reads the bridged pen itself, ADR 0023 amendment).
        let pen_host = TabletModeCapabilitiesMsg {
            usb_tablet_bridge: InputCapabilityAvailability::Available,
            ..host
        };
        let native =
            resolve_windows_tablet_mode_result(TabletModeMsg::UsbTabletBridge, client, pen_host);
        assert!(native.accepted && !native.reconnect_required);
        assert_eq!(native.active, TabletModeMsg::UsbTabletBridge);
        let no_device = resolve_windows_tablet_mode_result(
            TabletModeMsg::UsbTabletBridge,
            TabletModeCapabilitiesMsg {
                usb_tablet_bridge: InputCapabilityAvailability::Unavailable,
                ..client
            },
            pen_host,
        );
        assert!(!no_device.accepted);
        assert_reason_reaches_the_operator(no_device.reason.as_str());
        assert!(no_device.reason.as_str().contains("did not offer"));
        assert!(
            !bridge.reason.as_str().contains("kernel"),
            "no driver is needed"
        );
    }

    #[test]
    fn windows_display_update_protocol_seams_validate_and_preserve_media_contract() {
        let current = test_media_plan(
            EncoderBackend::NativeNvenc,
            arcen_media::VideoCodec::H265,
            arcen_media::ChromaSubsampling::Yuv444,
            1800,
            1168,
            60,
        );
        let update = parse_display_update(
            r#"{"type":"display_update","sequence":7,"width":1396,"height":760,"scale":1.0,"reason":"resize"}"#,
        )
        .expect("display_update");
        assert_eq!(
            validate_display_update(&update, &current).unwrap(),
            DisplaySize {
                width: 1396,
                height: 760,
            }
        );
        assert!(parse_display_update(r#"{"type":"health_ping"}"#).is_none());

        let mut invalid = update.clone();
        invalid.height = 759;
        assert!(validate_display_update(&invalid, &current).is_err());
        invalid = update.clone();
        invalid.width = 1398;
        assert!(validate_display_update(&invalid, &current).is_err());

        let mut resized = current;
        resized.width = 1396;
        resized.height = 760;
        assert!(resize_contract_matches(&current, &resized));
        resized.backend = EncoderBackend::OpenH264;
        assert!(!resize_contract_matches(&current, &resized));

        let result = display_update_result(
            update.sequence,
            true,
            DisplaySize {
                width: 1396,
                height: 760,
            },
            "",
        );
        assert_eq!(
            serde_json::to_string(&result).unwrap(),
            r#"{"type":"display_update_result","sequence":7,"accepted":true,"width":1396,"height":760,"message":""}"#
        );
    }

    #[test]
    fn microphone_warning_limiter_reports_suppressed_count_once_per_interval() {
        let start = std::time::Instant::now();
        let mut limiter = RateLimitedMicrophoneWarning::default();
        assert_eq!(limiter.observe_at(start), Some(0));
        assert_eq!(
            limiter.observe_at(start + std::time::Duration::from_secs(1)),
            None
        );
        assert_eq!(
            limiter.observe_at(start + std::time::Duration::from_secs(9)),
            None
        );
        assert_eq!(
            limiter.observe_at(start + arcen_media::audio::MICROPHONE_STATS_INTERVAL),
            Some(2)
        );
    }

    #[tokio::test]
    async fn microphone_teardown_completes_before_unrelated_awaits() {
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let mut microphone = Some(());
        let stopped = Arc::clone(&calls);
        take_and_stop_microphone(&mut microphone, move |()| async move {
            stopped.lock().unwrap().push("stop");
            tokio::task::yield_now().await;
            stopped.lock().unwrap().push("joined");
            Ok::<_, ()>(())
        })
        .await
        .unwrap();
        assert!(microphone.is_none());
        calls.lock().unwrap().push("other");
        assert_eq!(*calls.lock().unwrap(), ["stop", "joined", "other"]);
    }

    async fn assert_microphone_cleanup_order(trigger: &'static str) {
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let mut microphone = Some(());
        let stopped = Arc::clone(&calls);
        take_and_stop_microphone(&mut microphone, move |()| async move {
            stopped.lock().unwrap().push("stop");
            tokio::task::yield_now().await;
            stopped.lock().unwrap().push("joined");
            Ok::<_, ()>(())
        })
        .await
        .unwrap();
        calls.lock().unwrap().push(trigger);
        assert_eq!(*calls.lock().unwrap(), ["stop", "joined", trigger]);
    }

    #[tokio::test]
    async fn client_microphone_stop_awaits_worker_before_continuing() {
        assert_microphone_cleanup_order("client_stop").await;
    }

    #[tokio::test]
    async fn microphone_playout_failure_awaits_worker_before_disable() {
        assert_microphone_cleanup_order("playout_disable").await;
    }

    #[tokio::test]
    async fn post_acquisition_error_awaits_worker_before_return() {
        assert_microphone_cleanup_order("early_return").await;
    }

    #[test]
    fn detached_cleanup_failure_terminates_before_rebind() {
        let disposition = attachment_disposition(
            true,
            Err(AttachmentError::FatalCleanup(
                "worker did not reap".to_string(),
            )),
        );
        let mut rebinds = 0;
        match disposition {
            AttachmentDisposition::Reattach => rebinds += 1,
            AttachmentDisposition::Terminate(error) => {
                assert_eq!(error, "worker did not reap");
            }
            AttachmentDisposition::Finish(result) => panic!("unexpected result: {result:?}"),
        }
        assert_eq!(rebinds, 0);
    }

    #[test]
    fn production_paths_remain_coupled_to_awaited_microphone_cleanup() {
        let source = include_str!("session.rs");
        let production = source
            .split("#[cfg(test)]")
            .next()
            .expect("production source precedes tests");
        assert_eq!(
            production
                .matches("shutdown_microphone(&mut microphone,")
                .count(),
            7,
            "post-acquisition, mux/clipboard setup, playout, client-stop, and final teardown paths must stay awaited"
        );
        assert!(
            production.contains("take_and_stop_microphone(microphone, |mut microphone| async move")
                && production.contains("microphone.shutdown_wait(stop_reason).await"),
            "the production cleanup wrapper must await the native feeder join"
        );

        let final_cleanup = production
            .rfind("shutdown_microphone(&mut microphone, \"attachment_teardown\")")
            .expect("stream cleanup path");
        let unrelated_cleanup = production[final_cleanup..]
            .find("log_state(peer, ServerState::Draining)")
            .expect("unrelated attachment cleanup")
            + final_cleanup;
        assert!(
            final_cleanup < unrelated_cleanup,
            "microphone teardown must precede unrelated attachment cleanup"
        );

        let disposition = production
            .find("match attachment_disposition(attachment.detached, attachment.result)")
            .expect("attachment disposition");
        let fatal = production[disposition..]
            .find("AttachmentDisposition::Terminate(error)")
            .expect("fatal cleanup disposition")
            + disposition;
        let reattach = production[fatal..]
            .find("await_attachment_command(")
            .expect("reattachment command")
            + fatal;
        assert!(
            fatal < reattach,
            "fatal cleanup must terminate before any reattachment command"
        );
    }

    #[test]
    fn refresh_interval_is_exact_half_window_in_milliseconds() {
        assert_eq!(resume_refresh_interval(1), Duration::from_millis(500));
        assert_eq!(resume_refresh_interval(3), Duration::from_millis(1_500));
        assert_eq!(resume_refresh_interval(7_200), Duration::from_secs(3_600));
        assert_eq!(resume_refresh_interval(0), Duration::from_millis(1));
    }

    #[test]
    fn resumable_write_timeout_is_half_window_capped_by_existing_timeout() {
        assert_eq!(resumable_write_timeout(0), Duration::from_millis(1));
        assert_eq!(resumable_write_timeout(1), Duration::from_millis(500));
        assert_eq!(resumable_write_timeout(3), Duration::from_millis(1_500));
        assert_eq!(resumable_write_timeout(60), WS_WRITE_TIMEOUT);
    }

    #[test]
    fn agent_start_json_contains_no_resume_material() {
        let mut response = AuthResponse::pam("artist", "password");
        response.resume_requested = true;
        response.resume_holder_nonce = Some("holder-secret".to_string());
        response.resume_grant = Some("grant-secret".to_string());
        clear_resume_material(&mut response);

        let cfg = HostConfig {
            capenc_bin: "capenc".to_string(),
            output_selector: crate::display::OutputSelector::GlobalIndex(0),
            output_index: 0,
            codec: VideoCodec::H264,
            chroma: ChromaSubsampling::Yuv420,
            bit_depth: BitDepth::Eight,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt709,
            color_policy: ColorPolicy::DefaultOff,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            qp_map_config: None,
            video_selection: arcen_protocol::messages::VideoSelectionIntent::Exact,
            codec_pinned: false,
            variant_pinned: false,
            auth_video_request: None,
            hdr_served_as_grading: false,
            requested_pipeline: None,
            active_pipeline: None,
            fps: 30,
            fps_ceiling: None,
            deck_display_refresh_hz: None,
            deck_monitor_refresh_hz: Vec::new(),
            frame_rate: None,
            encoder: arcen_media::video::EncoderRequest::Auto,
            audio_enabled: true,
            audio_compressed: false,
            local_playback: arcen_session::pier_config::LocalPlayback::Muted,
            microphone_input_enabled: false,
            clipboard_policy: arcen_media::clipboard::ClipboardPolicy::default(),
            timezone_redirection: false,
            font_smoothing: Default::default(),
            media_foundation_hardware: true,
            media_foundation_codecs: Vec::new(),
            nvenc_codecs: None,
            reconnect_window_secs: 30,
            qos_targets: arcen_telemetry::QosTargets::default(),
            debug_diagnostics: false,
            deskside: crate::deskside::DesksideConfig::default(),
            desk_privacy: arcen_session::console_session::desk_privacy::DeskPrivacyPolicy::default(
            ),
            iddcx: crate::config::WindowsIddCxConfig::default(),
            multi_monitor: crate::config::WindowsMultiMonitorConfig::default(),
            lossless_refinement: true,
            deck_refine: None,
            deck_canvas: None,
            software_cpu_share: arcen_media::canvas::CpuShare::default(),
            hid_forward: arcen_usb_bridge::HidForwardPolicy::default(),
        };
        let start = AgentStart::new(
            "peer".to_string(),
            &cfg,
            response,
            WindowsSessionIdentity {
                session_id: 7,
                user_sid: "S-1-5-21-1000".to_string(),
                user: "artist".to_string(),
                domain: "STUDIO".to_string(),
                state: "active".to_string(),
                launch_backend: "wts".to_string(),
            },
            "agent.log".to_string(),
            &CorrelationId::from_uuid_v4_bytes([7; 16]),
            AgentControl::new(
                1,
                arcen_telemetry::OperationalProfile::Info,
                arcen_telemetry::QosTargets::default(),
                false,
                0,
            ),
            CAPABILITY_TRANSPORT_QUIC,
        );
        let json = serde_json::to_string(&start).unwrap();
        assert!(!json.contains("holder-secret"));
        assert!(!json.contains("grant-secret"));
        assert!(!json.contains("password"));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let auth = &value["auth_response"];
        assert!(auth
            .get("resume_requested")
            .is_none_or(|value| value == false));
        assert!(auth["resume_holder_nonce"].is_null());
        assert!(auth["resume_grant"].is_null());
        assert_eq!(auth["credential"], "");
        assert_eq!(
            value["transport_capability"],
            arcen_protocol::CAPABILITY_TRANSPORT_QUIC
        );
        // The service's backlog choice crosses to the agent, whose own
        // environment is the user's; an older start packet means "budget".
        assert_eq!(
            value["video_backlog_legacy"],
            arcen_media::video::video_backlog_is_legacy_from_env()
        );
        let mut older = value.clone();
        older
            .as_object_mut()
            .unwrap()
            .remove("video_backlog_legacy");
        let older: AgentStart = serde_json::from_value(older).unwrap();
        assert!(!older.video_backlog_legacy);
        let mut legacy = value;
        legacy["video_backlog_legacy"] = serde_json::Value::Bool(true);
        let legacy: AgentStart = serde_json::from_value(legacy).unwrap();
        assert!(legacy.video_backlog_legacy);
    }

    #[tokio::test]
    async fn a_replan_claim_reaches_the_broker_before_the_agent_is_ready() {
        let (broker_io, agent_io) = tokio::io::duplex(4_096);
        let mut broker = WebSocketStream::from_raw_socket(broker_io, Role::Client, None).await;
        let mut agent = WebSocketStream::from_raw_socket(agent_io, Role::Server, None).await;
        let session_log_id = CorrelationId::from_uuid_v4_bytes([9; 16]);
        let agent_side = tokio::spawn(async move {
            let (claims, mut claims_rx) = tokio::sync::mpsc::unbounded_channel();
            let transaction = tokio::task::spawn_blocking(move || {
                claims.send(SetupExtension::Replan).unwrap();
                "lease"
            });
            let lease = forward_setup_claims(&mut agent, transaction, &mut claims_rx)
                .await
                .unwrap();
            assert_eq!(lease, "lease");
            agent
                .send(Message::Text(
                    serde_json::json!({
                        "type": AGENT_SETUP_EXTENSION_TYPE,
                        "extension": "forever",
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            agent
                .send(Message::Text(r#"{"type":"ready"}"#.into()))
                .await
                .unwrap();
        });
        let ready = recv_agent_readiness(&mut broker, &session_log_id)
            .await
            .unwrap();
        assert_eq!(ready, r#"{"type":"ready"}"#);
        agent_side.await.unwrap();
        assert_eq!(
            agent_setup_extension(
                r#"{"type":"windows_session_agent_setup_extension","extension":"replan"}"#
            ),
            Some(Ok(SetupExtension::Replan))
        );
        assert_eq!(agent_setup_extension(r#"{"type":"ready"}"#), None);
    }

    #[tokio::test]
    async fn attachment_status_discards_queued_health_and_media_frames() {
        let (broker_io, agent_io) = tokio::io::duplex(4_096);
        let mut broker = WebSocketStream::from_raw_socket(broker_io, Role::Client, None).await;
        let mut agent = WebSocketStream::from_raw_socket(agent_io, Role::Server, None).await;
        let sender = tokio::spawn(async move {
            agent
                .send(Message::Text(
                    r#"{"type":"health_stats","frames":1}"#.into(),
                ))
                .await
                .unwrap();
            agent.send(Message::Binary(vec![1, 2, 3])).await.unwrap();
            agent
                .send(Message::Text(
                    serde_json::to_string(&AgentAttachmentStatus::detached()).unwrap(),
                ))
                .await
                .unwrap();
        });

        let status = await_agent_attachment_status(
            &mut broker,
            AgentAttachmentState::Detached,
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert!(status.success);
        sender.await.unwrap();
    }

    #[test]
    fn a_same_user_sign_in_takes_over_a_silent_deck_and_never_a_live_one() {
        use arcen_transport::quic::IncumbentOutcome;
        for outcome in [
            IncumbentOutcome::Displaced {
                silent_for: Duration::from_secs(3),
            },
            IncumbentOutcome::AlreadyClosed,
            IncumbentOutcome::NoIncumbent,
        ] {
            assert_eq!(same_user_takeover_admission(outcome), Ok(()), "{outcome:?}");
        }
        for outcome in [IncumbentOutcome::Alive, IncumbentOutcome::OtherOwner] {
            assert_eq!(
                same_user_takeover_admission(outcome),
                Err(SAME_USER_LIVE_ATTACHMENT_REASON),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn resume_auth_route_is_credential_free_and_never_enters_windows_auth() {
        let response = AuthResponse::resume("03".repeat(32), "opaque");
        assert_eq!(
            authentication_route(&response),
            AuthenticationRoute::ResumeRegistry
        );
        assert!(response.username.is_empty());
        assert!(response.credential.is_empty());
        assert!(validate_auth_response(&response).is_err());

        let password = AuthResponse::pam("artist", "password");
        assert_eq!(
            authentication_route(&password),
            AuthenticationRoute::WindowsCredential
        );
    }

    #[test]
    fn resume_advertisement_tracks_wiring_window_and_detached_disclaimer_state() {
        let disclaimer = PreparedDisclaimer::from_bytes(
            arcen_identity::DisclaimerLocale::new("en_US").unwrap(),
            b"Authorized use only",
        )
        .unwrap();
        let initial = build_auth_request(Some(&disclaimer), true, false, None);
        assert!(initial.supports_resume());
        assert_eq!(initial.disclaimer.as_deref(), Some("Authorized use only"));
        assert!(initial.multi_monitor_v1_offer().is_none());
        assert!(!serde_json::to_value(&initial)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("multi_monitor_v1"));

        let detached = build_auth_request(Some(&disclaimer), true, true, None);
        assert!(detached.supports_resume());
        assert!(detached.disclaimer.is_none());

        let disabled = build_auth_request(Some(&disclaimer), false, false, None);
        assert!(!disabled.supports_resume());
        assert!(disabled.disclaimer.is_some());
    }

    #[test]
    fn cp_failure_reason_classes_are_closed_and_safe() {
        use crate::first_login::FirstLoginError;

        assert_eq!(cp_failure_reason_class(&FirstLoginError::Busy), "cp_busy");
        assert_eq!(
            cp_failure_reason_class(&FirstLoginError::NoCredentialProvider),
            "cp_not_ready"
        );
        assert_eq!(
            cp_failure_reason_class(&FirstLoginError::Payload("secret detail".to_string())),
            "cp_payload_invalid"
        );
        assert_eq!(
            cp_failure_reason_class(&FirstLoginError::PushFailed("secret detail".to_string())),
            "cp_push_failed"
        );
        assert_eq!(
            cp_failure_reason_class(&FirstLoginError::SessionTimeout),
            "cp_session_timeout"
        );
        assert_eq!(
            cp_failure_reason_class(&FirstLoginError::SessionProbe("S-1-5-21-...".to_string())),
            "cp_session_probe_failed"
        );
        assert_eq!(
            cp_failure_reason_class(&FirstLoginError::Unsupported),
            "cp_unsupported_platform"
        );
    }

    #[test]
    fn display_policy_names_are_stable() {
        assert_eq!(
            display_policy_name(crate::display::DisplayPolicy::ExactIsolated),
            "exact_isolated"
        );
        assert_eq!(
            display_policy_name(crate::display::DisplayPolicy::Negotiated),
            "negotiated"
        );
    }

    #[test]
    fn stream_interruption_reason_classes_never_carry_the_raw_message() {
        assert_eq!(
            classify_stream_interruption("capenc engine exited"),
            "capture_engine_exit"
        );
        assert_eq!(
            classify_stream_interruption("outbound writer closed"),
            "writer_closed"
        );
        assert_eq!(
            classify_stream_interruption("outbound writer stopped"),
            "writer_task_failed"
        );
        assert_eq!(
            classify_stream_interruption("outbound writer task failed: boom"),
            "writer_task_failed"
        );
        assert_eq!(
            classify_stream_interruption("WebSocket receive failed: boom"),
            "transport_error"
        );
        assert_eq!(
            classify_stream_interruption("audio capture restart exhausted retries"),
            "audio_error"
        );
        assert_eq!(
            classify_stream_interruption("some other failure"),
            "stream_failure"
        );
    }

    #[test]
    fn normal_shutdown_writer_failures_are_expected() {
        assert!(is_expected_shutdown_writer_error("outbound writer stopped"));
        assert!(is_expected_shutdown_writer_error(
            "outbound writer closed before audio barrier"
        ));
        assert!(is_expected_shutdown_barrier_error(
            "outbound writer closed before audio barrier"
        ));
        assert!(is_expected_shutdown_writer_error(
            "WebSocket send failed: WebSocket protocol error: Sending after closing is not allowed"
        ));
        assert!(is_expected_shutdown_writer_error(
            "WebSocket send failed: Trying to work with closed connection"
        ));
        assert!(!is_expected_shutdown_writer_error(
            "WebSocket send failed: connection reset"
        ));
        assert!(!is_expected_shutdown_writer_error(
            "WebSocket send timed out"
        ));
        assert!(!is_expected_shutdown_barrier_error(
            "audio writer barrier timed out"
        ));
    }

    #[test]
    fn session_lifecycle_emitters_never_panic_on_a_disabled_emitter() {
        let emitter = LifecycleEmitter::disabled();
        let correlation_id =
            CorrelationId::parse_uuid("01234567-89ab-4def-8123-456789abcdef").expect("uuid");
        emit_session_auth_ok(
            &emitter,
            correlation_id.clone(),
            "artist",
            "192.0.2.10:5000",
            "existing_session",
            7,
        );
        emit_session_auth_fail(
            &emitter,
            correlation_id.clone(),
            Some("artist"),
            "192.0.2.10:5000",
            "session_bind",
            "bind_error",
        );
        emit_cp_logon_ok(
            &emitter,
            correlation_id.clone(),
            "artist",
            "192.0.2.10:5000",
            7,
        );
        emit_cp_logon_fail(
            &emitter,
            correlation_id.clone(),
            Some("artist"),
            "192.0.2.10:5000",
            &crate::first_login::FirstLoginError::SessionTimeout,
        );
        emit_session_end_or_interrupted(
            &emitter,
            correlation_id.clone(),
            "artist",
            "192.0.2.10:5000",
            &Ok(()),
            10,
            5,
            1,
        );
        emit_session_end_or_interrupted(
            &emitter,
            correlation_id,
            "artist",
            "192.0.2.10:5000",
            &Err("boom".to_string()),
            10,
            5,
            1,
        );
    }

    struct PendingSink;

    impl Sink<Message> for PendingSink {
        type Error = &'static str;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            unreachable!("pending sink never becomes ready")
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn registered_windows_resume() -> (
        Arc<crate::resume::ResumeRegistry>,
        crate::resume::ResumeBindings,
        arcen_identity::ActiveHostSessionId,
    ) {
        let registry = crate::resume::ResumeRegistry::new().unwrap();
        let response = AuthResponse::resume("03".repeat(32), "placeholder");
        let (disclaimer_digest, disclaimer_version) =
            crate::resume::no_disclaimer_binding().unwrap();
        let bindings = crate::resume::ResumeBindings {
            host_identity: arcen_identity::HostIdentity::new("spki-sha256:test-host").unwrap(),
            active_session_id: arcen_identity::ActiveHostSessionId::new("windows-wts:7").unwrap(),
            native_principal: arcen_identity::NativePrincipal::Windows {
                sid: arcen_identity::WindowsSid::new("S-1-5-21-1-2-3-1001").unwrap(),
                wts_session_id: 7,
            },
            holder_nonce: arcen_identity::DeckHolderNonce::new([3; 32]),
            disclaimer_digest,
            disclaimer_version,
            topology: crate::resume::TopologyBinding::from_response(&response).unwrap(),
        };
        let active_session_id = bindings.active_session_id.clone();
        let (owner, _commands) = mpsc::unbounded_channel();
        registry
            .issue_initial(
                bindings.clone(),
                ReconnectPolicy::new(1).unwrap(),
                owner,
                &CorrelationId::from_uuid_v4_bytes([1; 16]),
            )
            .unwrap();
        (registry, bindings, active_session_id)
    }

    struct RecordingSink(Arc<StdMutex<Vec<Message>>>);

    struct RejectingSink;

    impl Sink<Message> for RejectingSink {
        type Error = &'static str;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            Err("rejected")
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Sink<Message> for RecordingSink {
        type Error = &'static str;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.0.lock().unwrap().push(item);
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn closed_clipboard_queue() -> Arc<ClipboardWriterQueue> {
        let queue = ClipboardWriterQueue::new();
        queue.close();
        queue
    }

    fn legacy_pcm_stream() -> ResolvedAudioStream {
        AudioPolicy {
            opus_available: true,
            pcm_available: true,
        }
        .resolve(None, true, 128)
    }

    #[derive(Clone, Default)]
    struct TestCaptureFactory {
        starts: Arc<AtomicUsize>,
        active: Arc<AtomicUsize>,
        clean_shutdowns: Arc<AtomicUsize>,
    }

    struct TestCapture {
        telemetry: Arc<AudioTelemetry>,
        active: Arc<AtomicUsize>,
        clean_shutdowns: Arc<AtomicUsize>,
        stopped: bool,
    }

    impl ManagedAudioCapture for TestCapture {
        fn telemetry(&self) -> AudioTelemetrySnapshot {
            self.telemetry.snapshot()
        }

        fn telemetry_handle(&self) -> Arc<AudioTelemetry> {
            Arc::clone(&self.telemetry)
        }

        async fn shutdown(&mut self) {
            if !self.stopped {
                self.stopped = true;
                self.active.fetch_sub(1, Ordering::SeqCst);
                self.clean_shutdowns.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    impl Drop for TestCapture {
        fn drop(&mut self) {
            if !self.stopped {
                self.active.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    impl AudioCaptureFactory for TestCaptureFactory {
        type Capture = TestCapture;

        fn start(&mut self, queue: Arc<LatestQueue<AudioPacket>>) -> Result<Self::Capture, String> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.active.fetch_add(1, Ordering::SeqCst);
            queue
                .push(AudioPacket {
                    pcm_s16le: [0; crate::audio::CHUNK_BYTES],
                    timestamp_ms: 1,
                })
                .expect("test audio queue must be open");
            Ok(TestCapture {
                telemetry: Arc::new(AudioTelemetry::default()),
                active: Arc::clone(&self.active),
                clean_shutdowns: Arc::clone(&self.clean_shutdowns),
                stopped: false,
            })
        }
    }

    #[test]
    fn shared_header_is_exactly_ten_bytes() {
        let frame = crate::capenc::EncodedFrame {
            data: vec![0xAA, 0xBB],
            keyframe: true,
            timestamp_ms: 0x0102_0304,
            refine: None,
            canvas: false,
        };
        let media_plan = test_media_plan(
            arcen_media::video::EncoderBackend::NativeNvenc,
            arcen_media::VideoCodec::H264,
            arcen_media::ChromaSubsampling::Yuv420,
            1920,
            1080,
            30,
        );
        let message = frame_message(&media_plan, &frame, 0, 0, 0);
        assert_eq!(message.len(), arcen_protocol::VIDEO_HEADER_SIZE + 2);
        assert_eq!(&message[..10], &[3, 1, 0, 1, 1, 2, 3, 4, 0, 0]);
    }

    #[test]
    fn region_header_carries_wire_generation_and_epoch() {
        let frame = crate::capenc::EncodedFrame {
            data: vec![0xAA, 0xBB],
            keyframe: true,
            timestamp_ms: 0x0102_0304,
            refine: None,
            canvas: false,
        };
        let media_plan = test_media_plan(
            arcen_media::video::EncoderBackend::NativeNvenc,
            arcen_media::VideoCodec::H264,
            arcen_media::ChromaSubsampling::Yuv420,
            1920,
            1080,
            30,
        );
        let message = frame_message(&media_plan, &frame, 2, 7, 11);
        let header = arcen_protocol::decode_video_header(&message).expect("region header");
        assert_eq!(header.frame_type, FrameType::RegionVideoH264);
        assert_eq!(header.monitor_id, 2);
        assert_eq!(header.topology_generation, 7);
        assert_eq!(header.stream_epoch, 11);
    }

    #[test]
    fn every_frame_carries_the_resolved_color_contract() {
        let frame = crate::capenc::EncodedFrame {
            data: vec![0xAA, 0xBB],
            keyframe: false,
            timestamp_ms: 0x0102_0304,
            refine: None,
            canvas: false,
        };
        let mut media_plan = test_media_plan(
            arcen_media::video::EncoderBackend::NativeNvenc,
            arcen_media::VideoCodec::H265,
            arcen_media::ChromaSubsampling::Yuv444,
            1920,
            1080,
            30,
        );
        media_plan.video = arcen_media::VideoConfiguration::grading_reference();
        let message = frame_message(&media_plan, &frame, 0, 0, 0);
        let header = arcen_protocol::decode_video_header(&message).expect("video header");
        assert!(!header.is_keyframe());
        assert_eq!(header.bit_depth(), Ok(arcen_protocol::wire::BitDepth::Ten));
        assert_eq!(header.color_range(), arcen_protocol::wire::ColorRange::Full);
        assert_eq!(
            header.color_matrix(),
            Ok(arcen_protocol::wire::ColorMatrix::Bt709)
        );
    }

    #[test]
    fn validates_auth_limits() {
        let mut response = AuthResponse::pam("user", "password");
        response.screen_width = 3600;
        response.screen_height = 2338;
        assert_eq!(
            validate_auth_response(&response).unwrap().monitors[0]
                .request
                .size,
            DisplaySize {
                width: 3600,
                height: 2338
            }
        );

        let response = AuthResponse::pam("user", "password");
        assert!(validate_auth_response(&response).is_err());

        let mut response = AuthResponse::pam("user", "password");
        response.screen_width = 20_000;
        response.screen_height = 1080;
        assert!(validate_auth_response(&response).is_err());

        let mut response = AuthResponse::pam("user", "password");
        response.credential = "x".repeat(4097);
        assert!(validate_auth_response(&response).is_err());

        // LogonUserW stops at a NUL, so `victim\0<random>` would be checked
        // as `victim` while the throttle counted a throwaway account.
        for (username, credential) in [("victim\0x", "password"), ("victim", "\0x")] {
            let mut response = AuthResponse::pam(username, credential);
            response.screen_width = 3600;
            response.screen_height = 2338;
            assert!(validate_auth_response(&response)
                .expect_err("NUL refused")
                .contains("NUL"));
        }
    }

    fn client_monitor(width_px: u32, height_px: u32, is_primary: bool) -> ClientMonitor {
        ClientMonitor {
            id: 42,
            width_px,
            height_px,
            refresh_hz: 75,
            scale: 2.0,
            width_mm: 344.0,
            height_mm: 223.0,
            model: 0x1234,
            serial: 0x5678_9abc,
            is_primary,
            name: "Built-in Display".to_string(),
            ..Default::default()
        }
    }

    fn display_response(mode: &str, monitors: Vec<ClientMonitor>) -> AuthResponse {
        let mut response = AuthResponse::pam("user", "password");
        response.screen_width = 3600;
        response.screen_height = 2338;
        response.displays_mode = mode.to_string();
        response.monitors = monitors;
        response
    }

    fn prepared_disclaimer() -> Arc<PreparedDisclaimer> {
        Arc::new(
            PreparedDisclaimer::from_bytes(
                arcen_identity::DisclaimerLocale::new("en_US").unwrap(),
                b"Authorized use only.",
            )
            .unwrap(),
        )
    }

    #[test]
    fn disclaimer_gate_rejects_every_negative_acknowledgment_before_auth() {
        let disclaimer = prepared_disclaimer();
        let mut response = AuthResponse::pam("user", "password");
        assert!(validate_disclaimer_acknowledgment(Some(disclaimer.clone()), &response).is_err());

        response.disclaimer_acceptance_sha256 = Some("0".repeat(64));
        assert!(validate_disclaimer_acknowledgment(Some(disclaimer.clone()), &response).is_err());

        response.disclaimer_acceptance_sha256 = Some("A".repeat(64));
        assert!(validate_disclaimer_acknowledgment(Some(disclaimer), &response).is_err());
    }

    #[test]
    fn disclaimer_gate_accepts_only_the_exact_digest() {
        let disclaimer = prepared_disclaimer();
        let mut response = AuthResponse::pam("user", "password");
        response.disclaimer_acceptance_sha256 = Some(disclaimer.digest().to_lower_hex());
        let acknowledged = validate_disclaimer_acknowledgment(Some(disclaimer.clone()), &response)
            .expect("matching acknowledgment")
            .expect("acknowledged disclaimer");
        assert_eq!(
            acknowledged.disclaimer.digest().to_lower_hex(),
            disclaimer.digest().to_lower_hex()
        );
        assert!(
            validate_disclaimer_acknowledgment(None, &AuthResponse::pam("user", "password"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn primary_monitor_attributes_feed_the_exact_display_request() {
        let response = display_response("match_layout", vec![client_monitor(3600, 2338, true)]);

        let plan = session_display_plan(&response).unwrap();

        let [monitor] = plan.monitors.as_slice() else {
            panic!("single-display plan expected");
        };
        assert_eq!(
            monitor.request.size,
            DisplaySize::validate(3600, 2338).unwrap()
        );
        assert_eq!(monitor.request.refresh_hz, 75);
        assert_eq!(monitor.request.width_mm, 344.0);
        assert_eq!(monitor.request.height_mm, 223.0);
        assert_eq!(monitor.request.scale, 2.0);
        assert_eq!(monitor.request.product_id, 0x1234);
        assert_eq!(monitor.request.serial, 0x5678_9abc);
        assert_eq!(monitor.client_monitor_id, 42);
        assert!(monitor.is_primary);
        assert_eq!(monitor.name, "Built-in Display");
    }

    #[test]
    fn all_single_display_modes_plan_the_same_primary_mirror() {
        for mode in ["", "single_primary", "windowed", "match_layout"] {
            let response = display_response(mode, vec![client_monitor(3600, 2338, true)]);
            let plan = session_display_plan(&response)
                .unwrap_or_else(|error| panic!("mode {mode:?} must plan: {error}"));
            assert_eq!(plan.monitors.len(), 1, "mode {mode:?}");
            assert_eq!(
                plan.monitors[0].request.size,
                DisplaySize::validate(3600, 2338).unwrap(),
                "mode {mode:?}"
            );
        }
    }

    #[test]
    fn match_layout_with_multiple_monitors_degrades_to_primary_display() {
        let response = display_response(
            "match_layout",
            vec![
                client_monitor(2560, 1440, false),
                client_monitor(3600, 2338, true),
            ],
        );
        let plan = session_display_plan(&response).unwrap();

        assert_eq!(plan.monitors.len(), 1);
        assert_eq!(
            plan.monitors[0].request.size,
            DisplaySize::validate(3600, 2338).unwrap()
        );
        assert_eq!(plan.monitors[0].client_monitor_id, 42);
        let degradation = plan.degradation.as_ref().expect("degradation");
        assert_eq!(degradation.requested_mode, "match_layout");
        assert_eq!(degradation.requested_monitors, 2);
        assert_eq!(degradation.served_mode, "single_primary");
        assert_eq!(degradation.reason, "multi_monitor_match_layout_degraded");
        assert_eq!(
            display_plan_degradation_capability(&plan)["reason"],
            "multi_monitor_match_layout_degraded"
        );
    }

    #[test]
    fn single_primary_with_multiple_monitors_streams_only_the_primary() {
        let response = display_response(
            "single_primary",
            vec![
                client_monitor(2560, 1440, false),
                client_monitor(3600, 2338, true),
            ],
        );
        let plan = session_display_plan(&response).unwrap();
        assert_eq!(plan.monitors.len(), 1);
        assert_eq!(
            plan.monitors[0].request.size,
            DisplaySize::validate(3600, 2338).unwrap()
        );
    }

    #[test]
    fn unknown_display_mode_is_refused() {
        let response = display_response("pick", vec![client_monitor(3600, 2338, true)]);
        let error = session_display_plan(&response).unwrap_err();
        assert!(error.contains("not supported"));
    }

    #[test]
    fn excessive_client_monitor_count_is_refused() {
        let response = display_response(
            "match_layout",
            (0..9)
                .map(|index| {
                    let mut monitor = client_monitor(3600, 2338, index == 0);
                    monitor.id = index;
                    monitor
                })
                .collect(),
        );
        let error = session_display_plan(&response).unwrap_err();
        assert!(error.contains("safety limit"));
    }

    #[test]
    fn primary_monitor_disagreeing_with_session_size_is_refused() {
        let response = display_response("match_layout", vec![client_monitor(2560, 1440, true)]);
        let error = session_display_plan(&response).unwrap_err();
        assert!(error.contains("disagrees with the authenticated session size"));
    }

    #[test]
    fn client_hello_must_repeat_authenticated_dimensions() {
        let authenticated = DisplaySize {
            width: 3600,
            height: 2338,
        };
        let matching = ClientHelloMsg {
            screen_width: 3600,
            screen_height: 2338,
            ..ClientHelloMsg::default()
        };
        assert_eq!(
            validate_client_hello(&matching, authenticated).unwrap(),
            authenticated
        );

        let mismatched = ClientHelloMsg {
            screen_width: 1920,
            screen_height: 1080,
            ..ClientHelloMsg::default()
        };
        assert!(validate_client_hello(&mismatched, authenticated).is_err());

        let odd = ClientHelloMsg {
            screen_width: 3599,
            screen_height: 2338,
            ..ClientHelloMsg::default()
        };
        assert!(validate_client_hello(&odd, authenticated).is_err());
    }

    #[test]
    fn session_log_id_accepts_deck_uuid_and_replaces_invalid_text() {
        let value = "01234567-89ab-4def-8123-456789abcdef";
        let (accepted, replaced) = resolve_session_log_id(Some(value)).unwrap();
        assert_eq!(accepted.as_str(), value);
        assert!(!replaced);

        let (fallback, replaced) = resolve_session_log_id(Some("bad\nsid")).unwrap();
        assert!(replaced);
        CorrelationId::parse_uuid(fallback.to_string()).unwrap();
    }

    #[test]
    fn openh264_display_negotiation_preserves_valid_sizes_and_fits_oversize() {
        assert_eq!(
            openh264_fitted_display_size(DisplaySize {
                width: 1801,
                height: 1169,
            })
            .unwrap(),
            DisplaySize {
                width: 1800,
                height: 1168,
            }
        );
        assert_eq!(
            openh264_fitted_display_size(DisplaySize {
                width: 2560,
                height: 1440,
            })
            .unwrap(),
            DisplaySize {
                width: 2560,
                height: 1440,
            }
        );
        assert_eq!(
            openh264_fitted_display_size(DisplaySize {
                width: 5120,
                height: 2880,
            })
            .unwrap(),
            DisplaySize {
                width: 3840,
                height: 2160,
            }
        );
    }

    #[test]
    fn openh264_refuses_an_oversize_applied_display_before_server_hello() {
        assert!(ensure_openh264_applied_size(DisplaySize {
            width: 3840,
            height: 2160,
        })
        .is_ok());
        let error = ensure_openh264_applied_size(DisplaySize {
            width: 5120,
            height: 2880,
        })
        .unwrap_err();
        assert!(error.contains("OpenH264"));
        assert!(error.contains("5120x2880"));
    }

    #[test]
    fn windows_auto_nvenc_failure_retargets_before_openh264_capture() {
        let requested = DisplaySize {
            width: 5120,
            height: 2880,
        };
        assert_eq!(
            openh264_fallback_retarget_size(requested, requested, true).unwrap(),
            Some(DisplaySize {
                width: 3840,
                height: 2160,
            })
        );
        let fitted = DisplaySize {
            width: 3840,
            height: 2160,
        };
        assert_eq!(
            openh264_fallback_retarget_size(fitted, requested, false).unwrap(),
            None
        );
        assert_eq!(
            capenc_encoder_for_attempt(
                arcen_media::video::EncoderRequest::Auto,
                arcen_media::video::EncoderRequest::NativeNvenc,
            ),
            arcen_media::video::EncoderRequest::Auto
        );
        assert_eq!(
            capenc_encoder_for_attempt(
                arcen_media::video::EncoderRequest::Auto,
                arcen_media::video::EncoderRequest::SoftwareH264,
            ),
            arcen_media::video::EncoderRequest::SoftwareH264
        );
        // Auto that chose Media Foundation hardware names it to capenc, so
        // the child never re-runs NVENC on a non-NVIDIA adapter.
        assert_eq!(
            capenc_encoder_for_attempt(
                arcen_media::video::EncoderRequest::Auto,
                arcen_media::video::EncoderRequest::MediaFoundationHardware,
            ),
            arcen_media::video::EncoderRequest::MediaFoundationHardware
        );
        assert!(exact_nvidia_display(
            arcen_media::video::EncoderRequest::MediaFoundationHardware,
            true
        ));
        assert!(!exact_nvidia_display(
            arcen_media::video::EncoderRequest::MediaFoundationHardware,
            false
        ));
        assert!(!exact_nvidia_display(
            arcen_media::video::EncoderRequest::SoftwareH264,
            true
        ));
        assert!(lab_prefers_media_foundation(Some("prefer")));
        assert!(lab_prefers_media_foundation(Some(" PREFER ")));
        assert!(!lab_prefers_media_foundation(Some("1")));
        assert!(!lab_prefers_media_foundation(None));
        assert!(
            openh264_fallback_retarget_size(requested, requested, false).is_err(),
            "reconnect must not hide a second display modeset"
        );
    }

    #[test]
    fn adaptive_nvenc_codec_order_is_av1_then_hevc_then_h264() {
        let mut config = HostConfig {
            capenc_bin: "capenc".to_string(),
            output_selector: crate::display::OutputSelector::GlobalIndex(0),
            output_index: 0,
            codec: VideoCodec::Av1,
            chroma: ChromaSubsampling::Yuv420,
            bit_depth: BitDepth::Eight,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt709,
            color_policy: ColorPolicy::AlwaysOn,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            qp_map_config: None,
            video_selection: arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance,
            codec_pinned: false,
            variant_pinned: false,
            auth_video_request: None,
            hdr_served_as_grading: false,
            requested_pipeline: None,
            active_pipeline: None,
            fps: 60,
            fps_ceiling: None,
            deck_display_refresh_hz: None,
            deck_monitor_refresh_hz: Vec::new(),
            frame_rate: None,
            encoder: arcen_media::video::EncoderRequest::Auto,
            audio_enabled: true,
            audio_compressed: false,
            local_playback: arcen_session::pier_config::LocalPlayback::Muted,
            microphone_input_enabled: false,
            clipboard_policy: arcen_media::clipboard::ClipboardPolicy::default(),
            timezone_redirection: false,
            font_smoothing: Default::default(),
            media_foundation_hardware: true,
            media_foundation_codecs: Vec::new(),
            nvenc_codecs: None,
            reconnect_window_secs: 0,
            qos_targets: arcen_telemetry::QosTargets::default(),
            debug_diagnostics: false,
            deskside: crate::deskside::DesksideConfig::default(),
            desk_privacy: arcen_session::console_session::desk_privacy::DeskPrivacyPolicy::default(
            ),
            iddcx: crate::config::WindowsIddCxConfig::default(),
            multi_monitor: crate::config::WindowsMultiMonitorConfig::default(),
            lossless_refinement: true,
            deck_refine: None,
            deck_canvas: None,
            software_cpu_share: arcen_media::canvas::CpuShare::default(),
            hid_forward: arcen_usb_bridge::HidForwardPolicy::default(),
        };
        assert_eq!(next_adaptive_nvenc_codec(&config), Some(VideoCodec::H265));
        config.codec = VideoCodec::H265;
        assert_eq!(next_adaptive_nvenc_codec(&config), Some(VideoCodec::H264));
        config.codec = VideoCodec::H264;
        assert_eq!(next_adaptive_nvenc_codec(&config), None);
        config.codec = VideoCodec::H265;
        config.video_selection = arcen_protocol::messages::VideoSelectionIntent::ColorFidelity;
        assert_eq!(next_adaptive_nvenc_codec(&config), None);
    }

    #[tokio::test]
    async fn a_wrapped_hdr_refusal_reaches_the_deck_led_by_its_code() {
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let mut sink = RecordingSink(Arc::clone(&sent));
        // The agent's failure as the broker relays it: the display layer's
        // and the session's context wrap the refusal raised by the HDR wait.
        let refusal = arcen_session::setup_budget::HdrSetupRefusal::NotActivated.message(
            "Windows did not activate HDR on all 1 session display target(s) within 19750ms",
        );
        let wrapped = format!(
            "enable HDR desktop before capture: apply authenticated client display: {refusal}"
        );
        send_session_setup_failure(&mut sink, &wrapped)
            .await
            .unwrap();
        let sent = sent.lock().unwrap();
        let Message::Text(text) = &sent[0] else {
            panic!("expected a text auth result");
        };
        let value: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(value["session_setup_failed"], true);
        let message = value["message"].as_str().unwrap();
        assert!(
            message.starts_with("hdr_not_activated: enable HDR desktop"),
            "{message}"
        );
        assert!(message.ends_with("within 19750ms"), "{message}");
    }

    #[test]
    fn an_sdr_display_runs_at_the_served_rate_where_an_edid_carries_it() {
        use crate::display::{served_display_refresh_hz, DisplayRequest, DisplaySize};
        let size = |width, height| DisplaySize { width, height };
        // A 120 Hz Deck panel served 120 fps on a 60 Hz requested mode.
        assert_eq!(served_display_refresh_hz(120, 60, size(1920, 1080)), 120);
        // Never below the requested mode; never doubled.
        assert_eq!(served_display_refresh_hz(30, 60, size(1920, 1080)), 60);
        assert_eq!(served_display_refresh_hz(60, 30, size(1920, 1080)), 60);
        // A Retina size no EDID timing carries at 120 Hz keeps its mode.
        assert_eq!(served_display_refresh_hz(120, 60, size(3456, 2234)), 60);
        // A live resize into a Retina size fits the refresh again.
        let mut request = DisplayRequest::new(1728, 1116).expect("request");
        request.refresh_hz = 60;
        request.deck_refresh_hz = 60;
        request.sdr_stream_fps = 120;
        assert_eq!(request.refresh_for(request.size), Ok(120));
        assert_eq!(request.refresh_for(size(3456, 2234)), Ok(60));
    }

    #[test]
    fn every_multi_monitor_display_runs_at_its_own_served_rate() {
        use arcen_protocol::messages::{
            AuthMultiMonitorRequestMsg, ClientDisplayId, MonitorQualityIntentMsg,
            MultiMonitorCarrierMsg, RequestedMonitorDescriptorMsg, RequestedMonitorTopologyMsg,
            RotationMsg, SafeAreaPolicyMsg,
        };
        let mut cfg = crate::parse_args_from(
            [
                "--no-config",
                "--tls-cert",
                "host.crt",
                "--tls-key",
                "host.key",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("args")
        .config;
        cfg.requested_pipeline = Some(arcen_media::video::PipelineId::Auto);
        cfg.fps = 120;
        cfg.frame_rate = Some(arcen_media::video::SessionFrameRate {
            fps: 120,
            display_refresh_hz: Some(120),
            basis: arcen_media::video::FrameRateBasis::Display,
        });
        cfg.multi_monitor.nvidia_headless_enabled = Some(true);
        cfg.deck_monitor_refresh_hz = vec![
            ("slow".to_owned(), 30),
            ("fast".to_owned(), 120),
            ("portrait".to_owned(), 120),
            ("retina".to_owned(), 120),
        ];
        let monitor = |id: &str, x: i32, (width_px, height_px): (u32, u32), rotation| {
            RequestedMonitorDescriptorMsg {
                client_display_id: ClientDisplayId::new(id.to_owned()).expect("id"),
                client_monitor_id: x.unsigned_abs(),
                x,
                y: 0,
                width_px,
                height_px,
                logical_width: width_px,
                logical_height: height_px,
                scale: 1.0,
                refresh_hz: 60,
                rotation,
                is_primary: x == 0,
                name: id.to_owned(),
                width_mm: 0.0,
                height_mm: 0.0,
                vendor: 0,
                model: 0,
                serial: 0,
                edid: String::new(),
                color: None,
                safe_area_policy: SafeAreaPolicyMsg::StandardFullscreen,
                quality_intent: MonitorQualityIntentMsg::HostDefault,
            }
        };
        let request = AuthMultiMonitorRequestMsg::new(
            RequestedMonitorTopologyMsg::new(vec![
                monitor("slow", 0, (1920, 1080), RotationMsg::Degrees0),
                monitor("fast", 1920, (1920, 1080), RotationMsg::Degrees0),
                monitor("portrait", 3840, (1080, 1920), RotationMsg::Degrees90),
                monitor("retina", 4920, (3456, 2234), RotationMsg::Degrees0),
            ])
            .expect("topology"),
            vec![MultiMonitorCarrierMsg::MuxedReliableStream],
        )
        .expect("request");

        let served = served_multi_monitor_request(&cfg, &request).expect("served");
        let refresh: Vec<u32> = served
            .requested_topology()
            .monitors()
            .iter()
            .map(|monitor| monitor.refresh_hz)
            .collect();
        // The 30 Hz display keeps the requested mode; the 120 Hz ones run at
        // 120 where an EDID timing carries it, quarter-turned too; a Retina
        // size no timing carries at 120 keeps its mode.
        assert_eq!(refresh, [60, 120, 120, 60]);
        assert_eq!(
            served.requested_topology().monitors()[2].width_px,
            1080,
            "only the refresh changes"
        );
        let refreshes = |cfg: &HostConfig| -> Vec<u32> {
            served_multi_monitor_request(cfg, &request)
                .expect("served")
                .requested_topology()
                .monitors()
                .iter()
                .map(|monitor| monitor.refresh_hz)
                .collect()
        };
        // An IddCx connector runs at most at its own limit.
        cfg.deck_monitor_refresh_hz[1].1 = 144;
        cfg.fps = 144;
        cfg.frame_rate = cfg
            .frame_rate
            .map(|rate| arcen_media::video::SessionFrameRate {
                fps: 144,
                display_refresh_hz: Some(144),
                ..rate
            });
        cfg.multi_monitor.nvidia_headless_enabled = None;
        cfg.iddcx.enabled = true;
        assert_eq!(refreshes(&cfg)[1], crate::iddcx::MAX_REFRESH_HZ);
        // Physical outputs keep the modes they list.
        cfg.iddcx.enabled = false;
        assert_eq!(refreshes(&cfg), [60, 60, 60, 60]);
    }

    #[test]
    fn a_retina_hdr_display_is_created_at_a_refresh_its_link_carries() {
        // A 60 fps host profile still paces HDR at the contract's 30 fps.
        assert_eq!(hdr10_display_refresh_hz(60, 3600, 2260, 60), Ok(30));
        assert_eq!(hdr10_display_refresh_hz(30, 1800, 1130, 60), Ok(60));
        assert!(hdr10_display_refresh_hz(60, 4095, 4095, 60).is_err());
    }

    #[test]
    fn resolved_sdr_pipeline_overrides_client_pq_for_display_hdr() {
        let mut config = HostConfig {
            capenc_bin: "capenc".to_string(),
            output_selector: crate::display::OutputSelector::GlobalIndex(0),
            output_index: 0,
            codec: VideoCodec::H265,
            chroma: ChromaSubsampling::Yuv444,
            bit_depth: BitDepth::Ten,
            color_range: ColorRange::Full,
            color_matrix: ColorMatrix::Bt2020Ncl,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt2020,
            color_policy: ColorPolicy::AlwaysOn,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            qp_map_config: None,
            video_selection: arcen_protocol::messages::VideoSelectionIntent::Exact,
            codec_pinned: false,
            variant_pinned: true,
            auth_video_request: None,
            hdr_served_as_grading: false,
            requested_pipeline: Some(arcen_media::video::PipelineId::Hdr),
            active_pipeline: Some(arcen_protocol::messages::ServedStreamPipeline::Grading),
            fps: 30,
            fps_ceiling: None,
            deck_display_refresh_hz: None,
            deck_monitor_refresh_hz: Vec::new(),
            frame_rate: None,
            encoder: arcen_media::video::EncoderRequest::NativeNvenc,
            audio_enabled: true,
            audio_compressed: false,
            local_playback: arcen_session::pier_config::LocalPlayback::Muted,
            microphone_input_enabled: false,
            clipboard_policy: arcen_media::clipboard::ClipboardPolicy::default(),
            timezone_redirection: false,
            font_smoothing: Default::default(),
            media_foundation_hardware: true,
            media_foundation_codecs: Vec::new(),
            nvenc_codecs: None,
            reconnect_window_secs: 0,
            qos_targets: arcen_telemetry::QosTargets::default(),
            debug_diagnostics: false,
            deskside: crate::deskside::DesksideConfig::default(),
            desk_privacy: arcen_session::console_session::desk_privacy::DeskPrivacyPolicy::default(
            ),
            iddcx: crate::config::WindowsIddCxConfig::default(),
            multi_monitor: crate::config::WindowsMultiMonitorConfig::default(),
            lossless_refinement: true,
            deck_refine: None,
            deck_canvas: None,
            software_cpu_share: arcen_media::canvas::CpuShare::default(),
            hid_forward: arcen_usb_bridge::HidForwardPolicy::default(),
        };

        assert!(
            !resolved_display_hdr_intent(&config),
            "a pinned SDR served pipeline must not enable Windows HDR only because the Deck asked for PQ"
        );
        let mut request = DisplayRequest::new(1800, 1130).expect("display request");
        request.hdr10 = true;
        assert!(!apply_resolved_display_hdr_to_request(
            &config,
            &mut request
        ));
        assert!(!request.desired_hdr);
        assert!(
            !request.hdr10,
            "resolved SDR service must also downgrade the exact-mode EDID"
        );
        config.active_pipeline = Some(arcen_protocol::messages::ServedStreamPipeline::Hdr);
        assert!(resolved_display_hdr_intent(&config));
        config.transfer = arcen_media::TransferCharacteristics::Pq;
        let mut request = DisplayRequest::new(1800, 1130).expect("display request");
        assert!(apply_resolved_display_hdr_to_request(&config, &mut request));
        assert!(request.desired_hdr);
        assert!(
            request.hdr10,
            "resolved HDR service must upgrade an initially-SDR request to the HDR EDID"
        );
    }

    #[test]
    fn server_hello_reports_applied_display_and_backend() {
        let cfg = HostConfig {
            capenc_bin: "capenc".to_string(),
            output_selector: crate::display::OutputSelector::GlobalIndex(2),
            output_index: 2,
            codec: VideoCodec::H265,
            chroma: ChromaSubsampling::Yuv444,
            bit_depth: BitDepth::Eight,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt709,
            color_policy: ColorPolicy::DefaultOff,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            qp_map_config: None,
            video_selection: arcen_protocol::messages::VideoSelectionIntent::Exact,
            codec_pinned: false,
            variant_pinned: false,
            auth_video_request: None,
            hdr_served_as_grading: false,
            requested_pipeline: None,
            active_pipeline: None,
            fps: 30,
            fps_ceiling: None,
            deck_display_refresh_hz: None,
            deck_monitor_refresh_hz: Vec::new(),
            frame_rate: None,
            encoder: arcen_media::video::EncoderRequest::Auto,
            audio_enabled: true,
            audio_compressed: false,
            local_playback: arcen_session::pier_config::LocalPlayback::Muted,
            microphone_input_enabled: false,
            clipboard_policy: arcen_media::clipboard::ClipboardPolicy::default(),
            timezone_redirection: false,
            font_smoothing: Default::default(),
            media_foundation_hardware: true,
            media_foundation_codecs: Vec::new(),
            nvenc_codecs: None,
            reconnect_window_secs: 0,
            qos_targets: arcen_telemetry::QosTargets::default(),
            debug_diagnostics: false,
            deskside: crate::deskside::DesksideConfig::default(),
            desk_privacy: arcen_session::console_session::desk_privacy::DeskPrivacyPolicy::default(
            ),
            iddcx: crate::config::WindowsIddCxConfig::default(),
            multi_monitor: crate::config::WindowsMultiMonitorConfig::default(),
            lossless_refinement: true,
            deck_refine: None,
            deck_canvas: None,
            software_cpu_share: arcen_media::canvas::CpuShare::default(),
            hid_forward: arcen_usb_bridge::HidForwardPolicy::default(),
        };
        let report = DisplayReport {
            requested: DisplaySize {
                width: 3600,
                height: 2338,
            },
            applied: DisplaySize {
                width: 2560,
                height: 1600,
            },
            original: DisplaySize {
                width: 1680,
                height: 1050,
            },
            original_refresh_hz: 59,
            applied_refresh_hz: 60,
            exact: false,
            changed: true,
            retarget_capable: false,
            backend: "change-display-settings-ex-temporary-fallback",
            restore_backend: "set-display-config-plus-exact-devmode",
            device_name: r"\\.\DISPLAY6".to_string(),
            capture_output_index: 1,
            desktop_rect: crate::display::DesktopRect {
                left: 1920,
                top: 0,
                width: 2560,
                height: 1600,
            },
            effective_scale_reports: vec![crate::display::DisplayScaleReport {
                client_display_id: "philips-secondary".to_string(),
                session_monitor_id: 2,
                device_name: r"\\.\DISPLAY6".to_string(),
                requested_scale_percent: 200,
                step_percent: 200,
                effective_dpi_x: 96,
                effective_dpi_y: 96,
                effective_scale_percent: 100,
                matches_requested: false,
                matches_step: false,
            }],
        };

        let identity = WindowsSessionIdentity {
            session_id: 7,
            user_sid: "S-1-5-21-1000".to_string(),
            user: "artist".to_string(),
            domain: "STUDIO".to_string(),
            state: "active".to_string(),
            launch_backend: "wts-query-user-token-create-process-as-user".to_string(),
        };
        let plan = SessionDisplayPlan {
            monitors: vec![MonitorPlan {
                request: {
                    let mut request = DisplayRequest::new(3600, 2338).unwrap();
                    request.scale = 2.0;
                    request
                },
                is_primary: true,
                client_monitor_id: 42,
                name: "Built-in Display".to_string(),
            }],
            degradation: None,
            exact_display_limit: None,
        };
        let native_media = test_media_plan(
            arcen_media::video::EncoderBackend::NativeNvenc,
            arcen_media::VideoCodec::H265,
            arcen_media::ChromaSubsampling::Yuv444,
            report.applied.width,
            report.applied.height,
            30,
        );
        let hello = build_server_hello(
            &cfg,
            &report,
            &plan,
            &identity,
            r"C:\logs\arcen-session-agent.log",
            &native_media,
            false,
            false,
            false,
        );
        assert_eq!((hello.screen_width, hello.screen_height), (2560, 1600));
        assert_eq!(hello.monitors.len(), 1);
        assert_eq!(hello.monitors[0]["id"], 42);
        assert_eq!(hello.monitors[0]["x"], 1920);
        assert_eq!(hello.monitors[0]["width_px"], 2560);
        assert_eq!(hello.monitors[0]["height_px"], 1600);
        assert_eq!(hello.monitors[0]["refresh_hz"], 60);
        assert_eq!(hello.monitors[0]["scale"], 2.0);
        assert_eq!(hello.monitors[0]["is_primary"], true);
        assert_eq!(hello.monitors[0]["name"], "Built-in Display");
        assert_eq!(hello.monitors[0]["capture_output_index"], 1);
        let display = &hello.device_capabilities["display_resolution"];
        assert_eq!(display["requested"]["width"], 3600);
        assert_eq!(display["applied"]["height"], 1600);
        assert_eq!(
            display["backend"],
            "change-display-settings-ex-temporary-fallback"
        );
        assert_eq!(display["exact"], false);
        assert_eq!(display["selected_output_index"], 2);
        assert_eq!(display["capture_output_index"], 1);
        assert_eq!(display["resize"]["available"], false);
        assert_eq!(display["resize"]["reason"], "display_lease_not_exact");
        assert_eq!(display["resize"]["mechanism"], "none");
        assert_eq!(display["resize"]["scope"], "none");
        assert_eq!(display["degradation"]["active"], false);
        assert_eq!(
            display["effective_display_scale"]["source"],
            "GetDpiForMonitor(MDT_EFFECTIVE_DPI)"
        );
        assert_eq!(
            display["effective_display_scale"]["monitors"][0]["client_display_id"],
            "philips-secondary"
        );
        assert_eq!(
            display["effective_display_scale"]["monitors"][0]["requested_scale_percent"],
            200
        );
        assert_eq!(
            display["effective_display_scale"]["monitors"][0]["effective_scale_percent"],
            100
        );
        assert_eq!(
            display["effective_display_scale"]["monitors"][0]["matches_requested"],
            false
        );
        assert!(display["resize"]["explanation"]
            .as_str()
            .expect("resize explanation")
            .contains("exact display lease"));
        assert_eq!(hello.device_capabilities["input"]["available"], true);
        assert_eq!(hello.encoder_backend, "native-nvenc");
        let auto_cfg = HostConfig {
            codec: VideoCodec::H264,
            chroma: ChromaSubsampling::Yuv420,
            video_selection: arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance,
            requested_pipeline: Some(arcen_media::video::PipelineId::Auto),
            ..cfg.clone()
        };
        let auto_media = test_media_plan(
            arcen_media::video::EncoderBackend::NativeNvenc,
            arcen_media::VideoCodec::H264,
            arcen_media::ChromaSubsampling::Yuv420,
            report.applied.width,
            report.applied.height,
            30,
        );
        let all_hardware_hello = build_server_hello_with_aggregate(
            &auto_cfg,
            &report,
            &plan,
            &identity,
            r"C:\logs\arcen-session-agent.log",
            &auto_media,
            Some(arcen_media::video::AcceleratorClass::Hardware),
            false,
            false,
            false,
        );
        assert_eq!(
            all_hardware_hello.active_pipeline,
            Some(arcen_protocol::messages::ServedStreamPipeline::Auto),
            "an all-hardware multi-monitor set keeps the product served truth"
        );
        assert_eq!(all_hardware_hello.encoder_backend, "native-nvenc");
        assert_eq!(all_hardware_hello.encoder_class, "hardware");
        let mixed_backend_hello = build_server_hello_with_aggregate(
            &auto_cfg,
            &report,
            &plan,
            &identity,
            r"C:\logs\arcen-session-agent.log",
            &auto_media,
            Some(arcen_media::video::AcceleratorClass::Software),
            false,
            false,
            false,
        );
        assert_eq!(
            mixed_backend_hello.active_pipeline,
            Some(arcen_protocol::messages::ServedStreamPipeline::Software),
            "a hardware-primary/software-secondary set must report software"
        );
        assert_eq!(mixed_backend_hello.encoder_backend, "software");
        assert_eq!(mixed_backend_hello.encoder_class, "software");
        assert!(
            hello.supports_h264,
            "capability flags describe the resolved backend roster, not only the active codec"
        );
        assert!(hello.supports_h265);
        assert!(!hello.supports_av1);
        assert!(hello.supports_yuv444);
        let mut grading_media = native_media;
        grading_media.video.bit_depth = arcen_media::BitDepth::Ten;
        grading_media.video.range = arcen_media::ColorRange::Full;
        grading_media.video.transfer = arcen_media::TransferCharacteristics::Bt709;
        grading_media.video.primaries = arcen_media::ColorPrimaries::Bt709;
        grading_media.video.matrix = arcen_media::ColorMatrix::Bt709;
        let hdr_requested_cfg = HostConfig {
            requested_pipeline: Some(arcen_media::video::PipelineId::Hdr),
            ..cfg.clone()
        };
        let degraded_pipeline_hello = build_server_hello(
            &hdr_requested_cfg,
            &report,
            &plan,
            &identity,
            r"C:\logs\arcen-session-agent.log",
            &grading_media,
            false,
            false,
            false,
        );
        assert_eq!(
            degraded_pipeline_hello.active_pipeline,
            Some(arcen_protocol::messages::ServedStreamPipeline::Grading)
        );
        assert!(
            !hello.supports_display_update,
            "negotiated/fallback display leases must not advertise live resize"
        );
        let exact_report = DisplayReport {
            exact: true,
            ..report.clone()
        };
        assert!(
            !windows_display_update_supported(&exact_report),
            "exact geometry without a proven retarget backend must not advertise resize"
        );
        let retarget_capable_report = DisplayReport {
            retarget_capable: true,
            backend: "nvidia-nvapi-edid-saved-custom-timing",
            restore_backend: "nvapi-purge-plus-set-display-config-exact",
            ..exact_report
        };
        assert!(windows_display_update_supported(&retarget_capable_report));
        assert_eq!(hello.input_protocol_version, INPUT_PROTOCOL_VERSION);
        assert_eq!(
            hello.input_capabilities.relative_pointer,
            InputCapabilityAvailability::Available
        );
        assert_eq!(
            hello.input_capabilities.host_cursor,
            InputCapabilityAvailability::Available
        );
        assert_eq!(
            hello.input_capabilities.region_input,
            InputCapabilityAvailability::Unavailable
        );
        let region_hello = build_server_hello(
            &cfg,
            &report,
            &plan,
            &identity,
            r"C:\logs\arcen-session-agent.log",
            &native_media,
            false,
            false,
            true,
        );
        assert_eq!(
            region_hello.input_capabilities.region_input,
            InputCapabilityAvailability::Available,
        );
        assert!(region_hello.input_protocol_version >= REGION_INPUT_PROTOCOL_VERSION);
        assert!(supports_region_input_v1(
            region_hello.input_protocol_version,
            region_hello.input_capabilities,
        ));
        assert_eq!(
            hello.input_capabilities.pen,
            InputCapabilityAvailability::Unavailable,
            "pen_available=false must honestly advertise Unavailable, never Unknown"
        );
        assert_eq!(
            hello.input_capabilities.pen_pressure,
            InputCapabilityAvailability::Unavailable
        );
        assert_eq!(
            hello.device_capabilities["input"]["pen_backend"],
            "unavailable"
        );
        assert!(!hello.usb_hard_v1);
        assert_eq!(
            hello.tablet_mode_capabilities.usb_tablet_bridge,
            InputCapabilityAvailability::Unavailable
        );
        assert_eq!(
            hello.audio_output.as_ref().unwrap().codecs,
            vec![AudioCodec::Pcm]
        );
        let compressed_hello = build_server_hello(
            &HostConfig {
                audio_compressed: true,
                local_playback: arcen_session::pier_config::LocalPlayback::Muted,
                ..cfg.clone()
            },
            &report,
            &plan,
            &identity,
            r"C:\logs\arcen-session-agent.log",
            &native_media,
            false,
            false,
            false,
        );
        assert_eq!(
            compressed_hello.audio_output.unwrap().codecs,
            vec![AudioCodec::Opus]
        );

        let mf_cfg = HostConfig {
            codec: VideoCodec::H264,
            chroma: ChromaSubsampling::Yuv420,
            encoder: arcen_media::video::EncoderRequest::SoftwareH264,
            ..cfg
        };
        let mf_media = test_media_plan(
            arcen_media::video::EncoderBackend::OpenH264,
            arcen_media::VideoCodec::H264,
            arcen_media::ChromaSubsampling::Yuv420,
            report.applied.width,
            report.applied.height,
            30,
        );
        let mf_hello = build_server_hello(
            &mf_cfg,
            &report,
            &plan,
            &identity,
            r"C:\logs\mf-session-agent.log",
            &mf_media,
            false,
            false,
            false,
        );
        assert!(mf_hello.supports_h264);
        assert!(!mf_hello.supports_h265);
        assert!(!mf_hello.supports_yuv444);
        assert_eq!(mf_hello.encoder_backend, "openh264-sw-h264");
        assert!(mf_hello.available_encoders.is_empty());

        let openh264_media = test_media_plan(
            arcen_media::video::EncoderBackend::OpenH264,
            arcen_media::VideoCodec::H264,
            arcen_media::ChromaSubsampling::Yuv420,
            1920,
            1080,
            30,
        );
        let openh264_hello = build_server_hello(
            &mf_cfg,
            &report,
            &plan,
            &identity,
            r"C:\logs\openh264-session-agent.log",
            &openh264_media,
            false,
            false,
            false,
        );
        assert_eq!(openh264_hello.encoder_backend, "openh264-sw-h264");
        assert!(openh264_hello.supports_h264);
        assert!(!openh264_hello.supports_h265);
        assert!(!openh264_hello.supports_yuv444);
        assert_eq!(openh264_hello.codec, "h264");
        assert_eq!(openh264_hello.color_caps.advertised_pix_fmt, "yuv420");
        assert_eq!(
            hello.device_capabilities["input"]["selected_output_index"],
            1
        );
        assert_eq!(
            hello.device_capabilities["windows_session"]["session_id"],
            7
        );
        assert_eq!(
            hello.device_capabilities["windows_session"]["account"],
            r"STUDIO\artist"
        );
        assert_eq!(
            hello.device_capabilities["windows_session"]["creation_policy"],
            "existing-session-only"
        );
        assert_eq!(
            hello.device_capabilities["windows_session"]["agent_log"],
            r"C:\logs\arcen-session-agent.log"
        );
        let pen_hello = build_server_hello(
            &mf_cfg,
            &report,
            &plan,
            &identity,
            r"C:\logs\arcen-session-agent.log",
            &native_media,
            false,
            true,
            false,
        );
        for available in [
            pen_hello.input_capabilities.pen,
            pen_hello.input_capabilities.pen_pressure,
            pen_hello.input_capabilities.pen_tilt,
            pen_hello.input_capabilities.pen_rotation,
            pen_hello.input_capabilities.pen_eraser,
            pen_hello.input_capabilities.pen_proximity,
        ] {
            assert_eq!(
                available,
                InputCapabilityAvailability::Available,
                "pen_available=true must advertise every pen sub-capability as Available"
            );
        }
        assert_eq!(
            pen_hello.device_capabilities["input"]["pen_backend"],
            "synthetic_pointer"
        );
        // Native tablet is read here and injected through the same pen
        // device: offered exactly when it exists.
        assert!(pen_hello.usb_hard_v1);
        assert_eq!(
            pen_hello.tablet_mode_capabilities.usb_tablet_bridge,
            InputCapabilityAvailability::Available
        );
    }

    #[test]
    fn region_input_capability_tracks_the_prepared_runtime_adapter() {
        assert_eq!(
            runtime_input_capability(false),
            InputCapabilityAvailability::Unavailable,
        );
        assert_eq!(
            runtime_input_capability(true),
            InputCapabilityAvailability::Available,
        );
    }

    #[test]
    fn multi_monitor_region_input_requires_client_v4_and_explicit_availability() {
        let mut hello = ClientHelloMsg::default();
        assert!(multi_monitor_region_input_negotiated(false, false, &hello));
        assert!(!multi_monitor_region_input_negotiated(true, false, &hello));
        assert!(!multi_monitor_region_input_negotiated(true, true, &hello));

        hello.input_capabilities.region_input = InputCapabilityAvailability::Available;
        hello.input_protocol_version = REGION_INPUT_PROTOCOL_VERSION - 1;
        assert!(!multi_monitor_region_input_negotiated(true, true, &hello));

        hello.input_protocol_version = REGION_INPUT_PROTOCOL_VERSION;
        assert!(multi_monitor_region_input_negotiated(true, true, &hello));
    }

    #[test]
    fn windows_inbound_accepts_every_direct_region_wire_shape_without_legacy_coordinates() {
        fn assert_accepted<T>(
            message: &T,
            expected_type: &'static str,
            tracker: &mut InputSequenceTracker,
        ) where
            T: serde::Serialize + RegionSequencedInput,
        {
            let value = serde_json::to_value(message).expect("serialize region input");
            assert_eq!(value["type"], expected_type);
            assert!(value.get("server_x").is_none());
            assert!(value.get("server_y").is_none());
            assert!(value.get("logical_x").is_some());
            assert!(value.get("logical_y").is_some());

            let parsed = parse_region_input::<T>(
                &serde_json::to_string(&value).expect("serialize region JSON"),
                tracker,
            )
            .expect("Windows inbound parser accepts direct Region* input");
            commit_region_sequence(tracker, parsed.region_sequence());
        }

        let position = arcen_protocol::messages::RegionInputPositionMsg {
            region_generation: 17,
            region_id: 2,
            logical_x: 48_000,
            logical_y: 24_000,
        };
        let metadata = |sequence| arcen_protocol::messages::RegionInputMetadataMsg {
            sequence,
            timestamp_ns: sequence * 1_000,
            coalescable: false,
        };
        let mut tracker = InputSequenceTracker::default();

        assert_accepted(
            &RegionPointerEnterMsg {
                msg_type: REGION_POINTER_ENTER.to_owned(),
                position,
                metadata: metadata(1),
            },
            REGION_POINTER_ENTER,
            &mut tracker,
        );
        assert_accepted(
            &RegionPointerMotionMsg {
                msg_type: REGION_POINTER_MOTION.to_owned(),
                position,
                metadata: metadata(2),
            },
            REGION_POINTER_MOTION,
            &mut tracker,
        );
        assert_accepted(
            &RegionPointerButtonMsg {
                msg_type: REGION_POINTER_BUTTON.to_owned(),
                position,
                button: 3,
                pressed: true,
                metadata: metadata(3),
            },
            REGION_POINTER_BUTTON,
            &mut tracker,
        );
        assert_accepted(
            &RegionPointerScrollMsg {
                msg_type: REGION_POINTER_SCROLL.to_owned(),
                position,
                delta_x: -120,
                delta_y: 240,
                unit: arcen_protocol::messages::ScrollUnitMsg::Line,
                phase: arcen_protocol::messages::ScrollPhaseMsg::None,
                metadata: metadata(4),
            },
            REGION_POINTER_SCROLL,
            &mut tracker,
        );
        assert_accepted(
            &RegionPenEventMsg {
                msg_type: REGION_PEN_EVENT.to_owned(),
                position,
                pressure: 0.75,
                tilt_x_degrees: -15.0,
                tilt_y_degrees: 20.0,
                rotation_degrees: 270.0,
                tool: arcen_protocol::messages::PenToolMsg::Tip,
                in_proximity: true,
                touching: true,
                buttons: 1,
                metadata: metadata(5),
            },
            REGION_PEN_EVENT,
            &mut tracker,
        );
        assert_accepted(
            &RegionPointerLeaveMsg {
                msg_type: REGION_POINTER_LEAVE.to_owned(),
                position,
                metadata: metadata(6),
            },
            REGION_POINTER_LEAVE,
            &mut tracker,
        );
        assert_eq!(tracker.last_nonzero(), 6);
    }

    #[test]
    fn windows_operational_bounds_follow_served_pipeline_truth() {
        let grading_shape = (
            3840,
            2160,
            30,
            arcen_media::ChromaSubsampling::Yuv444,
            arcen_media::BitDepth::Ten,
        );
        assert_eq!(
            arcen_media::video::operational_bitrate_bounds(
                Some(&arcen_protocol::messages::ServedStreamPipeline::Grading),
                grading_shape.0,
                grading_shape.1,
                grading_shape.2,
                grading_shape.3,
                grading_shape.4,
            ),
            arcen_media::video::pipeline_contract(arcen_media::video::PipelineId::Grading)
                .bitrate_bounds(
                    grading_shape.0,
                    grading_shape.1,
                    grading_shape.2,
                    grading_shape.3,
                    grading_shape.4,
                ),
            "an HDR request served as Grading must run the Grading contract"
        );

        let exact_shape = (
            1920,
            1080,
            60,
            arcen_media::ChromaSubsampling::Yuv420,
            arcen_media::BitDepth::Eight,
        );
        assert_eq!(
            arcen_media::video::operational_bitrate_bounds(
                Some(&arcen_protocol::messages::ServedStreamPipeline::Custom),
                exact_shape.0,
                exact_shape.1,
                exact_shape.2,
                exact_shape.3,
                exact_shape.4,
            ),
            (
                arcen_media::video::link_capped_average_bitrate_bps(
                    exact_shape.0,
                    exact_shape.1,
                    exact_shape.2,
                    exact_shape.3,
                    exact_shape.4,
                ),
                arcen_media::video::average_bitrate_bps(
                    exact_shape.0,
                    exact_shape.1,
                    exact_shape.2,
                    exact_shape.3,
                    exact_shape.4,
                ),
            ),
            "Exact/custom Windows sessions keep the legacy bounds"
        );

        assert_eq!(
            arcen_media::video::operational_bitrate_bounds(
                Some(&arcen_protocol::messages::ServedStreamPipeline::Software),
                exact_shape.0,
                exact_shape.1,
                30,
                exact_shape.3,
                exact_shape.4,
            ),
            arcen_media::video::pipeline_contract(arcen_media::video::PipelineId::Software)
                .bitrate_bounds(
                    exact_shape.0,
                    exact_shape.1,
                    30,
                    exact_shape.3,
                    exact_shape.4
                ),
            "software fallback uses the Software contract"
        );
    }

    #[test]
    fn display_update_requires_exact_retarget_capability_not_nvenc() {
        let report = DisplayReport {
            requested: DisplaySize {
                width: 1920,
                height: 1080,
            },
            applied: DisplaySize {
                width: 1920,
                height: 1080,
            },
            original: DisplaySize {
                width: 1920,
                height: 1080,
            },
            original_refresh_hz: 60,
            applied_refresh_hz: 60,
            exact: true,
            changed: false,
            retarget_capable: false,
            backend: "change-display-settings-ex-temporary",
            restore_backend: "set-display-config-plus-exact-devmode",
            device_name: r"\\.\DISPLAY1".to_string(),
            capture_output_index: 0,
            desktop_rect: crate::display::DesktopRect {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
            },
            effective_scale_reports: Vec::new(),
        };
        assert!(!windows_display_update_supported(&report));
        let unavailable = windows_display_update_availability(&report);
        assert_eq!(unavailable.reason, "display_backend_cannot_retarget");
        assert!(unavailable
            .rejection_message()
            .contains("NVAPI custom timings"));

        let negotiated = DisplayReport {
            exact: false,
            ..report.clone()
        };
        let negotiated_availability = windows_display_update_availability(&negotiated);
        assert!(!negotiated_availability.supported);
        assert_eq!(negotiated_availability.reason, "display_lease_not_exact");

        let capable = DisplayReport {
            retarget_capable: true,
            backend: "nvidia-nvapi-edid-saved-custom-timing",
            restore_backend: "nvapi-purge-plus-set-display-config-exact",
            ..report
        };
        assert!(windows_display_update_supported(&capable));
        assert_eq!(
            display_resize_capability(&capable, None),
            serde_json::json!({
                "available": true,
                "reason": "available",
                "explanation": "live resize is available using NVAPI custom timings with verified rollback",
                "mechanism": "nvapi_custom_timing",
                "scope": "arbitrary_custom_timing",
            })
        );
        let cds_exact = DisplayReport {
            backend: "change-display-settings-ex-temporary",
            restore_backend: "set-display-config-plus-exact-devmode",
            retarget_capable: false,
            ..capable.clone()
        };
        assert_eq!(
            display_resize_capability(&cds_exact, None),
            serde_json::json!({
                "available": false,
                "reason": "display_backend_cannot_retarget",
                "explanation": "display backend cannot retarget because it did not prove NVAPI custom timings with verified rollback capability",
                "mechanism": "none",
                "scope": "none",
            })
        );

        for (name, backend, codec, chroma) in [
            (
                "native-nvenc",
                EncoderBackend::NativeNvenc,
                arcen_media::VideoCodec::H265,
                arcen_media::ChromaSubsampling::Yuv444,
            ),
            (
                "openh264",
                EncoderBackend::OpenH264,
                arcen_media::VideoCodec::H264,
                arcen_media::ChromaSubsampling::Yuv420,
            ),
        ] {
            let media = test_media_plan(backend, codec, chroma, 1920, 1080, 30);
            assert!(
                resize_encoder_for(&media).is_some(),
                "{name} must be recreatable for live resize"
            );
            assert!(
                windows_display_update_supported(&capable),
                "{name} must not gate display retarget support"
            );
        }
    }

    #[test]
    fn repeated_client_cursor_preference_must_match_authenticated_setup() {
        let local = ClientHelloMsg::default();
        assert!(validate_client_cursor(&local, CursorMode::Local).is_ok());
        assert!(validate_client_cursor(&local, CursorMode::Host).is_err());
        let host = ClientHelloMsg {
            cursor_preference: CursorMode::Host,
            ..ClientHelloMsg::default()
        };
        assert!(validate_client_cursor(&host, CursorMode::Host).is_ok());
    }

    #[test]
    fn display_settle_precedes_capture_reinit_and_forced_idr() {
        let cfg = HostConfig {
            capenc_bin: "capenc".to_string(),
            output_selector: crate::display::OutputSelector::GlobalIndex(2),
            output_index: 2,
            codec: VideoCodec::H265,
            chroma: ChromaSubsampling::Yuv444,
            bit_depth: BitDepth::Eight,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt709,
            color_policy: ColorPolicy::DefaultOff,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            qp_map_config: None,
            video_selection: arcen_protocol::messages::VideoSelectionIntent::Exact,
            codec_pinned: false,
            variant_pinned: false,
            auth_video_request: None,
            hdr_served_as_grading: false,
            requested_pipeline: None,
            active_pipeline: None,
            fps: 60,
            fps_ceiling: None,
            deck_display_refresh_hz: None,
            deck_monitor_refresh_hz: Vec::new(),
            frame_rate: None,
            encoder: arcen_media::video::EncoderRequest::Auto,
            audio_enabled: true,
            audio_compressed: false,
            local_playback: arcen_session::pier_config::LocalPlayback::Muted,
            microphone_input_enabled: false,
            clipboard_policy: arcen_media::clipboard::ClipboardPolicy::default(),
            timezone_redirection: false,
            font_smoothing: Default::default(),
            media_foundation_hardware: true,
            media_foundation_codecs: Vec::new(),
            nvenc_codecs: None,
            reconnect_window_secs: 0,
            qos_targets: arcen_telemetry::QosTargets::default(),
            debug_diagnostics: false,
            deskside: crate::deskside::DesksideConfig::default(),
            desk_privacy: arcen_session::console_session::desk_privacy::DeskPrivacyPolicy::default(
            ),
            iddcx: crate::config::WindowsIddCxConfig::default(),
            multi_monitor: crate::config::WindowsMultiMonitorConfig::default(),
            lossless_refinement: true,
            deck_refine: None,
            deck_canvas: None,
            software_cpu_share: arcen_media::canvas::CpuShare::default(),
            hid_forward: arcen_usb_bridge::HidForwardPolicy::default(),
        };
        let report = DisplayReport {
            requested: DisplaySize {
                width: 3600,
                height: 2338,
            },
            applied: DisplaySize {
                width: 2560,
                height: 1600,
            },
            original: DisplaySize {
                width: 1680,
                height: 1050,
            },
            original_refresh_hz: 59,
            applied_refresh_hz: 60,
            exact: false,
            changed: true,
            retarget_capable: false,
            backend: "change-display-settings-ex-temporary-fallback",
            restore_backend: "set-display-config-plus-exact-devmode",
            device_name: r"\\.\DISPLAY6".to_string(),
            capture_output_index: 1,
            desktop_rect: crate::display::DesktopRect {
                left: 1920,
                top: 0,
                width: 2560,
                height: 1600,
            },
            effective_scale_reports: Vec::new(),
        };
        let events = Arc::new(StdMutex::new(vec!["display-settled"]));
        let input_events = Arc::clone(&events);
        let capture_events = Arc::clone(&events);
        let idr_events = Arc::clone(&events);
        let expected_rect = report.desktop_rect;

        let _ = start_capture_after_display(
            &cfg,
            &report,
            &crate::display::ResolvedOutput {
                global_index: report.capture_output_index,
                adapter_name: "NVIDIA GRID V100D-16Q".to_string(),
                adapter_output_index: 0,
                device_name: report.device_name.clone(),
                vendor_id: 0x10de,
                desktop_rect: report.desktop_rect,
            },
            CursorMode::Host,
            &CorrelationId::from_uuid_v4_bytes([0; 16]),
            move |output_index, rect| {
                assert_eq!(output_index, 1);
                assert_eq!(rect, expected_rect);
                input_events.lock().unwrap().push("input-remapped");
                Ok(())
            },
            move |capture_cfg| {
                assert_eq!(capture_cfg.output_index, 1);
                assert_eq!(capture_cfg.fps, 60);
                capture_events.lock().unwrap().push("capture-reinitialized");
                Ok(((), ()))
            },
            move |_| idr_events.lock().unwrap().push("idr-requested"),
        )
        .unwrap();

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "display-settled",
                "input-remapped",
                "capture-reinitialized",
                "idr-requested"
            ]
        );
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "mutates the live Windows display and exercises native capture/input/audio"]
    async fn live_native_pipeline_round_trip() {
        assert_eq!(
            std::env::var("ARCEN_LIVE_PIPELINE_TEST").as_deref(),
            Ok("1"),
            "set ARCEN_LIVE_PIPELINE_TEST=1 to authorize the live native pipeline smoke"
        );
        crate::logging::init(
            arcen_telemetry::OperationalProfile::Debug,
            crate::logging::COMPONENT_SESSION_AGENT,
            None,
            false,
        )
        .expect("live test logging");
        let capenc_bin = std::env::var("ARCEN_LIVE_CAPENC_BIN")
            .unwrap_or_else(|_| r"C:\arcen\target\release\arcen-capenc.exe".to_string());
        let mut request = DisplayRequest::new(3600, 2338).unwrap();
        request.refresh_hz = 60;
        request.width_mm = 344.0;
        request.height_mm = 223.0;
        request.scale = 2.0;
        request.product_id = 0x3600;
        request.serial = 0x2338;
        let manager = DisplayManager::default();
        let mut display = tokio::task::spawn_blocking(move || {
            manager.acquire(
                crate::display::OutputSelector::GlobalIndex(0),
                request,
                crate::display::DisplayPolicy::ExactIsolated,
                crate::eventlog::random_correlation_id(),
            )
        })
        .await
        .unwrap()
        .unwrap();
        let report = display.report().clone();
        assert!(report.exact, "live pipeline requires an exact NVAPI lease");
        assert_eq!(report.applied, DisplaySize::validate(3600, 2338).unwrap());

        let mut injector = Injector::new(report.capture_output_index, report.desktop_rect).unwrap();
        let mut pointer = arcen_protocol::messages::MouseMoveMsg::default();
        pointer.x = 0.5;
        pointer.y = 0.5;
        pointer.sequence = 1;
        injector.move_abs(&pointer);

        for (codec, chroma) in [
            (VideoCodec::H264, ChromaSubsampling::Yuv420),
            (VideoCodec::H265, ChromaSubsampling::Yuv444),
        ] {
            let (mut capenc, frames, media_plan) = Capenc::spawn(CapencConfig {
                binary: capenc_bin.clone(),
                output_index: report.capture_output_index,
                adapter_name: None,
                adapter_output_index: None,
                device_name: Some(report.device_name.clone()),
                codec,
                chroma,
                bit_depth: BitDepth::Eight,
                color_range: ColorRange::Limited,
                color_matrix: ColorMatrix::Bt709,
                transfer: arcen_media::TransferCharacteristics::Bt709,
                color_primaries: arcen_media::ColorPrimaries::Bt709,
                intent: arcen_media::EncodeIntent::default(),
                motion_priority: arcen_media::video::MotionPriority::Detail,
                qp_map: arcen_media::video::QpMapPolicy::default(),
                debug_diagnostics: false,
                encoder_max_bitrate_bps: None,
                fps: 30,
                width: report.applied.width,
                height: report.applied.height,
                encoder: None,
                cursor_mode: CursorMode::Local,
                pad_to_even: false,
                session_log_id: CorrelationId::from_uuid_v4_bytes([0; 16]),
                refine: None,
                canvas: None,
            })
            .await
            .unwrap();
            assert_eq!(crate::capenc::protocol_codec(media_plan.video.codec), codec);
            assert_eq!(
                crate::capenc::protocol_chroma(media_plan.video.chroma),
                chroma
            );
            capenc.request_keyframe("live_native_pipeline_round_trip");
            let frame = tokio::time::timeout(Duration::from_secs(20), frames.pop())
                .await
                .expect("timed out waiting for native encoded frame")
                .expect("capture engine exited without a frame");
            println!(
                "live video smoke: codec={} chroma={} bytes={} keyframe={}",
                crate::codec_name(codec),
                crate::chroma_name(chroma),
                frame.data.len(),
                frame.keyframe
            );
            assert!(!frame.data.is_empty());
            assert!(frame.keyframe, "fresh capture must begin with an IDR");
            capenc.shutdown().await;
        }

        let audio_queue = Arc::new(LatestQueue::new(crate::audio::QUEUE_CAPACITY));
        let mut audio = AudioCapture::start(Arc::clone(&audio_queue)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let telemetry = audio.telemetry();
        println!("live audio smoke: {telemetry:?}");
        assert_eq!(telemetry.capture_errors, 0);
        assert!(
            telemetry.packets > 0 || telemetry.idle_periods > 0,
            "WASAPI must either capture rendered audio or report an idle endpoint"
        );
        audio.shutdown().await;
        injector.close();

        tokio::task::spawn_blocking(move || display.restore())
            .await
            .unwrap()
            .unwrap();
        assert!(!crate::recovery::default_path().exists());
    }

    #[test]
    fn inconsistent_settled_geometry_blocks_capture_start() {
        let cfg = HostConfig {
            capenc_bin: "capenc".to_string(),
            output_selector: crate::display::OutputSelector::GlobalIndex(0),
            output_index: 0,
            codec: VideoCodec::H264,
            chroma: ChromaSubsampling::Yuv420,
            bit_depth: BitDepth::Eight,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt709,
            color_policy: ColorPolicy::DefaultOff,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            qp_map_config: None,
            video_selection: arcen_protocol::messages::VideoSelectionIntent::Exact,
            codec_pinned: false,
            variant_pinned: false,
            auth_video_request: None,
            hdr_served_as_grading: false,
            requested_pipeline: None,
            active_pipeline: None,
            fps: 30,
            fps_ceiling: None,
            deck_display_refresh_hz: None,
            deck_monitor_refresh_hz: Vec::new(),
            frame_rate: None,
            encoder: arcen_media::video::EncoderRequest::Auto,
            audio_enabled: false,
            audio_compressed: false,
            local_playback: arcen_session::pier_config::LocalPlayback::Muted,
            microphone_input_enabled: false,
            clipboard_policy: arcen_media::clipboard::ClipboardPolicy::default(),
            timezone_redirection: false,
            font_smoothing: Default::default(),
            media_foundation_hardware: true,
            media_foundation_codecs: Vec::new(),
            nvenc_codecs: None,
            reconnect_window_secs: 0,
            qos_targets: arcen_telemetry::QosTargets::default(),
            debug_diagnostics: false,
            deskside: crate::deskside::DesksideConfig::default(),
            desk_privacy: arcen_session::console_session::desk_privacy::DeskPrivacyPolicy::default(
            ),
            iddcx: crate::config::WindowsIddCxConfig::default(),
            multi_monitor: crate::config::WindowsMultiMonitorConfig::default(),
            lossless_refinement: true,
            deck_refine: None,
            deck_canvas: None,
            software_cpu_share: arcen_media::canvas::CpuShare::default(),
            hid_forward: arcen_usb_bridge::HidForwardPolicy::default(),
        };
        let report = DisplayReport {
            requested: DisplaySize {
                width: 1920,
                height: 1080,
            },
            applied: DisplaySize {
                width: 1920,
                height: 1080,
            },
            original: DisplaySize {
                width: 1680,
                height: 1050,
            },
            original_refresh_hz: 59,
            applied_refresh_hz: 60,
            exact: true,
            changed: true,
            retarget_capable: false,
            backend: "change-display-settings-ex-temporary",
            restore_backend: "set-display-config-plus-exact-devmode",
            device_name: r"\\.\DISPLAY6".to_string(),
            capture_output_index: 0,
            desktop_rect: crate::display::DesktopRect {
                left: 0,
                top: 0,
                width: 1680,
                height: 1050,
            },
            effective_scale_reports: Vec::new(),
        };

        let error = start_capture_after_display(
            &cfg,
            &report,
            &crate::display::ResolvedOutput {
                global_index: report.capture_output_index,
                adapter_name: "NVIDIA GRID V100D-16Q".to_string(),
                adapter_output_index: 0,
                device_name: report.device_name.clone(),
                vendor_id: 0x10de,
                desktop_rect: report.desktop_rect,
            },
            CursorMode::Local,
            &CorrelationId::from_uuid_v4_bytes([0; 16]),
            |_, _| Ok(()),
            |_| Ok(((), ())),
            |_| {},
        )
        .unwrap_err();

        assert!(error.contains("selected-output geometry"));
    }

    #[test]
    fn shared_health_ping_produces_shared_health_pong() {
        let ping = HealthPingMsg {
            timestamp_ms: 1_700_000_000_000,
            sequence: 42,
            client_state: "streaming".to_string(),
            ..HealthPingMsg::default()
        };
        let reply = health_pong_reply(&serde_json::to_string(&ping).unwrap()).unwrap();
        let pong: HealthPongMsg = serde_json::from_str(&reply).unwrap();
        assert_eq!(pong.msg_type, HEALTH_PONG);
        assert_eq!(pong.ping_timestamp_ms, ping.timestamp_ms);
        assert_eq!(pong.sequence, ping.sequence);
        assert_eq!(pong.server_state, ServerState::Streaming.as_str());
    }

    #[test]
    fn health_ping_consumes_optional_client_telemetry() {
        let action = health_ping_action(
            r#"{
                "type":"health_ping",
                "timestamp_ms":1700000000000,
                "sequence":42,
                "client_state":"streaming",
                "client_telemetry":{
                    "qos":{
                        "frames_decoded":9,
                        "sample_window_secs":2,
                        "sample_age_ms":100
                    },
                    "network":{
                        "interface_kind":"wifi",
                        "scope":"lan",
                        "link_mbps":100,
                        "mtu":1500
                    }
                }
            }"#,
        );
        let telemetry = action.client_telemetry.expect("client telemetry");
        let qos = telemetry.qos.expect("client QoS");
        assert_eq!(qos.frames_decoded, Some(9));
        assert_eq!(qos.sample_age_ms, Some(100));
        let network = telemetry.network.expect("client network");
        assert_eq!(network.link_mbps(), Some(100));
        assert_eq!(network.mtu(), Some(1_500));
        assert!(action.reply.is_some());
    }

    #[test]
    fn one_sequence_tracker_orders_keyboard_absolute_relative_button_and_wheel() {
        let mut tracker = InputSequenceTracker::default();
        let absolute = MouseMoveMsg {
            sequence: 10,
            ..MouseMoveMsg::default()
        };
        assert!(parse_input::<MouseMoveMsg>(
            &serde_json::to_string(&absolute).unwrap(),
            &mut tracker
        )
        .is_some());

        let key = KeyEventMsg {
            sequence: 11,
            ..KeyEventMsg::default()
        };
        assert!(
            parse_input::<KeyEventMsg>(&serde_json::to_string(&key).unwrap(), &mut tracker)
                .is_some()
        );

        let relative = MouseMoveRelativeMsg {
            sequence: 12,
            ..MouseMoveRelativeMsg::default()
        };
        assert!(parse_input::<MouseMoveRelativeMsg>(
            &serde_json::to_string(&relative).unwrap(),
            &mut tracker
        )
        .is_some());

        let stale_button = MouseButtonMsg {
            sequence: 11,
            ..MouseButtonMsg::default()
        };
        assert!(parse_input::<MouseButtonMsg>(
            &serde_json::to_string(&stale_button).unwrap(),
            &mut tracker
        )
        .is_none());
        assert_eq!(tracker.last_nonzero(), 12);

        let wheel = MouseScrollMsg {
            sequence: 13,
            ..MouseScrollMsg::default()
        };
        assert!(parse_input::<MouseScrollMsg>(
            &serde_json::to_string(&wheel).unwrap(),
            &mut tracker
        )
        .is_some());
        assert!(parse_input::<MouseButtonMsg>(
            &serde_json::to_string(&MouseButtonMsg::default()).unwrap(),
            &mut tracker
        )
        .is_some());
        assert_eq!(tracker.last_nonzero(), 13);
    }

    #[test]
    fn region_sequence_preflight_is_atomic_with_global_input_ordering() {
        let mut tracker = InputSequenceTracker::default();
        assert!(parse_input::<KeyEventMsg>(
            &serde_json::to_string(&KeyEventMsg {
                sequence: 10,
                ..KeyEventMsg::default()
            })
            .unwrap(),
            &mut tracker,
        )
        .is_some());

        let enter = RegionPointerEnterMsg {
            msg_type: REGION_POINTER_ENTER.to_owned(),
            position: arcen_protocol::messages::RegionInputPositionMsg {
                region_generation: 7,
                region_id: 1,
                logical_x: 0,
                logical_y: 0,
            },
            metadata: arcen_protocol::messages::RegionInputMetadataMsg {
                sequence: 11,
                timestamp_ns: 0,
                coalescable: false,
            },
        };
        let parsed = parse_region_input::<RegionPointerEnterMsg>(
            &serde_json::to_string(&enter).unwrap(),
            &tracker,
        )
        .expect("valid region preflight");
        assert_eq!(tracker.last_nonzero(), 10);
        commit_region_sequence(&mut tracker, parsed.metadata.sequence);
        assert_eq!(tracker.last_nonzero(), 11);

        let invalid_generation = RegionPointerEnterMsg {
            position: arcen_protocol::messages::RegionInputPositionMsg {
                region_generation: 0,
                ..enter.position
            },
            metadata: arcen_protocol::messages::RegionInputMetadataMsg {
                sequence: 12,
                ..enter.metadata
            },
            ..enter.clone()
        };
        assert!(parse_region_input::<RegionPointerEnterMsg>(
            &serde_json::to_string(&invalid_generation).unwrap(),
            &tracker,
        )
        .is_none());
        assert_eq!(tracker.last_nonzero(), 11);

        assert!(parse_region_input::<RegionPointerEnterMsg>(
            &serde_json::to_string(&enter).unwrap(),
            &tracker,
        )
        .is_none());
        assert_eq!(tracker.last_nonzero(), 11);
    }

    #[tokio::test]
    async fn slow_client_write_has_a_hard_deadline() {
        let result = send_ws_with_timeout(
            &mut PendingSink,
            Message::Binary(vec![1, 2, 3].into()),
            Duration::from_millis(5),
        )
        .await;
        assert_eq!(result.unwrap_err(), "WebSocket send timed out");
    }

    #[tokio::test]
    async fn refresh_successor_send_failure_drains_and_reopens_after_cleanup() {
        let (registry, bindings, active_session_id) = registered_windows_resume();
        let successor = registry.refresh_grant(&active_session_id).unwrap();
        assert_eq!(
            send_successor_auth_result_or_drain(
                &mut PendingSink,
                "Resume grant refreshed",
                &successor.grant,
                successor.window_secs,
                false,
                Duration::from_millis(5),
                &registry,
                &active_session_id,
            )
            .await
            .unwrap_err(),
            crate::resume::ResumeRegistryError::SuccessorDelivery
        );
        assert!(!registry.resume_handshake_available().unwrap());

        registry.complete_drain(&active_session_id).unwrap();
        let (owner, _commands) = mpsc::unbounded_channel();
        assert!(registry
            .issue_initial(
                bindings,
                ReconnectPolicy::new(1).unwrap(),
                owner,
                &CorrelationId::from_uuid_v4_bytes([2; 16]),
            )
            .is_ok());
    }

    #[tokio::test]
    async fn resumed_successor_send_failure_drains_instead_of_redetaching() {
        let (registry, bindings, active_session_id) = registered_windows_resume();
        let successor = registry.refresh_grant(&active_session_id).unwrap();
        assert_eq!(
            send_successor_auth_result_or_drain(
                &mut PendingSink,
                "OK",
                &successor.grant,
                successor.window_secs,
                true,
                Duration::from_millis(5),
                &registry,
                &active_session_id,
            )
            .await
            .unwrap_err(),
            crate::resume::ResumeRegistryError::SuccessorDelivery
        );
        assert!(!registry.resume_handshake_available().unwrap());
        assert_eq!(
            registry.mark_detached(&active_session_id).unwrap_err(),
            crate::resume::ResumeRegistryError::SlotUnavailable
        );

        registry.complete_drain(&active_session_id).unwrap();
        let (owner, _commands) = mpsc::unbounded_channel();
        assert!(registry
            .issue_initial(
                bindings,
                ReconnectPolicy::new(1).unwrap(),
                owner,
                &CorrelationId::from_uuid_v4_bytes([2; 16]),
            )
            .is_ok());
    }

    #[tokio::test]
    async fn stalled_auth_has_a_hard_deadline() {
        let result = authenticate_with_deadline(
            Duration::from_millis(5),
            std::future::pending::<Result<bool, crate::auth::CheckError>>(),
        )
        .await;
        // A check Windows did not finish is not a wrong password (#562).
        let error = result.unwrap_err();
        assert_eq!(error.detail, "Windows authentication timed out");
        assert_eq!(
            error.deck_reason,
            arcen_session::credential_check::SIGN_IN_SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn closed_queues_stop_writer_without_waiting_for_client_io() {
        let video = Arc::new(
            OutboundVideoMux::new_with_capacity([0], 1)
                .expect("valid single-route outbound video mux"),
        );
        let audio = Arc::new(LatestQueue::new(1));
        video.close_and_clear_all();
        audio.close();
        let (control_tx, control_rx) = mpsc::channel(1);
        drop(control_tx);
        let writer = writer_loop(
            futures_util::sink::drain(),
            video,
            audio,
            closed_clipboard_queue(),
            control_rx,
            Arc::new(AudioSendState::default()),
            Arc::new(WriterVideoStats::default()),
            Arc::default(),
        );
        let result = tokio::time::timeout(Duration::from_millis(50), writer)
            .await
            .expect("writer must observe queue closure");
        assert!(result.is_ok());
    }

    /// Exact still image (ADR 0016 R2): a frame's fences and barriers are
    /// written immediately before it, and tiles after everything else.
    #[tokio::test]
    async fn the_writer_puts_refinement_records_right_before_their_frame() {
        let video =
            Arc::new(OutboundVideoMux::new_with_capacity([0], 2).expect("valid single-route mux"));
        let carry: crate::capenc::RefineCarry = Arc::new(StdMutex::new(
            arcen_protocol::refine::carry::RefineVideoCarry::new(),
        ));
        carry
            .lock()
            .unwrap()
            .push(0, [vec![FrameType::RefineBarrier as u8, 1]]);
        let (lane_tx, lane_rx) = mpsc::channel(2);
        lane_tx
            .send(vec![FrameType::RefineTiles as u8, 9])
            .await
            .unwrap();
        video.set_refine_lane(Some(lane_rx));
        assert!(matches!(
            video.push(
                0,
                OutboundVideo {
                    monitor_id: 0,
                    message: Message::Binary(vec![FrameType::VideoH264 as u8, 1].into()),
                    refine: Some(crate::capenc::RefineTag {
                        carry: Arc::clone(&carry),
                        seq: 0,
                    }),
                },
                true,
            ),
            VideoPushResult::Enqueued { cleared: 0 }
        ));
        let audio = Arc::new(LatestQueue::new(1));
        audio.close();
        let (_control_tx, control_rx) = mpsc::channel(1);
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let writer = writer_loop(
            RecordingSink(Arc::clone(&sent)),
            video,
            audio,
            closed_clipboard_queue(),
            control_rx,
            Arc::new(AudioSendState::default()),
            Arc::new(WriterVideoStats::default()),
            Arc::default(),
        );
        // The writer keeps waiting for more; what it wrote so far is what
        // matters.
        let _ = tokio::time::timeout(Duration::from_millis(200), writer).await;
        let kinds: Vec<u8> = sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|message| match message {
                Message::Binary(bytes) => bytes.first().copied(),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                FrameType::RefineBarrier as u8,
                FrameType::VideoH264 as u8,
                FrameType::RefineTiles as u8,
            ]
        );
        assert!(carry.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn writer_video_stats_count_only_successful_writes() {
        let video = Arc::new(
            OutboundVideoMux::new_with_capacity([0], 1)
                .expect("valid single-route outbound video mux"),
        );
        assert!(matches!(
            video.push(
                0,
                OutboundVideo {
                    monitor_id: 0,
                    message: Message::Binary(vec![FrameType::VideoH264 as u8, 1, 2, 3].into()),
                    refine: None,
                },
                true,
            ),
            VideoPushResult::Enqueued { cleared: 0 }
        ));
        let audio = Arc::new(LatestQueue::new(1));
        audio.close();
        let (control_tx, control_rx) = mpsc::channel(1);
        drop(control_tx);
        let rejected_stats = Arc::new(WriterVideoStats::default());

        assert!(writer_loop(
            RejectingSink,
            video,
            audio,
            closed_clipboard_queue(),
            control_rx,
            Arc::new(AudioSendState::default()),
            Arc::clone(&rejected_stats),
            Arc::default(),
        )
        .await
        .result
        .is_err());
        assert_eq!(rejected_stats.snapshot(), (0, 0));

        let video = Arc::new(
            OutboundVideoMux::new_with_capacity([0], 1)
                .expect("valid single-route outbound video mux"),
        );
        assert!(matches!(
            video.push(
                0,
                OutboundVideo {
                    monitor_id: 0,
                    message: Message::Binary(vec![FrameType::VideoH264 as u8, 1, 2, 3].into()),
                    refine: None,
                },
                true,
            ),
            VideoPushResult::Enqueued { cleared: 0 }
        ));
        let audio = Arc::new(LatestQueue::new(1));
        audio.close();
        let (control_tx, control_rx) = mpsc::channel(1);
        drop(control_tx);
        let delivered_stats = Arc::new(WriterVideoStats::default());

        let writer = tokio::spawn(writer_loop(
            futures_util::sink::drain(),
            Arc::clone(&video),
            audio,
            closed_clipboard_queue(),
            control_rx,
            Arc::new(AudioSendState::default()),
            Arc::clone(&delivered_stats),
            Arc::default(),
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            while delivered_stats.snapshot() != (1, 4) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("writer must record the delivered video frame");
        video.close_and_clear_all();
        writer.await.unwrap().unwrap();
        assert_eq!(delivered_stats.snapshot(), (1, 4));
    }

    #[tokio::test]
    async fn awaiting_idr_keeps_control_audio_and_shutdown_independent() {
        let video = Arc::new(
            OutboundVideoMux::new_with_capacity([0], 1)
                .expect("valid single-route outbound video mux"),
        );
        assert!(matches!(
            video.push(
                0,
                OutboundVideo {
                    monitor_id: 0,
                    message: Message::Binary(vec![FrameType::VideoH264 as u8, 1].into()),
                    refine: None,
                },
                false,
            ),
            VideoPushResult::Enqueued { cleared: 0 }
        ));
        assert!(matches!(
            video.push(
                0,
                OutboundVideo {
                    monitor_id: 0,
                    message: Message::Binary(vec![FrameType::VideoH264 as u8, 2].into()),
                    refine: None,
                },
                false,
            ),
            VideoPushResult::Dropped {
                recovery_started: true,
                idr_request: true,
                ..
            }
        ));
        assert!(video.awaiting_keyframe());

        let audio = Arc::new(LatestQueue::new(1));
        audio
            .push(AudioPacket {
                pcm_s16le: [0; crate::audio::CHUNK_BYTES],
                timestamp_ms: 7,
            })
            .unwrap();
        let (control_tx, control_rx) = mpsc::channel(1);
        control_tx
            .send(WriterControl::Message(Message::Text("health".into())))
            .await
            .unwrap();
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let audio_state = Arc::new(AudioSendState::default());
        audio_state.activate(Arc::new(AudioTelemetry::default()), legacy_pcm_stream());
        let writer = tokio::spawn(writer_loop(
            RecordingSink(Arc::clone(&sent)),
            Arc::clone(&video),
            Arc::clone(&audio),
            closed_clipboard_queue(),
            control_rx,
            audio_state,
            Arc::new(WriterVideoStats::default()),
            Arc::default(),
        ));

        tokio::time::timeout(Duration::from_millis(100), async {
            loop {
                if sent.lock().unwrap().len() == 2 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("control and audio must remain responsive");

        let sent = sent.lock().unwrap();
        assert!(sent
            .iter()
            .any(|message| matches!(message, Message::Text(_))));
        assert!(sent.iter().any(
            |message| matches!(message, Message::Binary(bytes) if bytes[0] == FrameType::Audio as u8)
        ));
        assert!(
            !sent.iter().any(
                |message| matches!(message, Message::Binary(bytes) if bytes[0] == FrameType::VideoH264 as u8)
            ),
            "no unsafe P-frame may reach the writer before IDR"
        );
        drop(sent);

        video.close_and_clear_all();
        audio.close();
        drop(control_tx);
        tokio::time::timeout(Duration::from_millis(100), writer)
            .await
            .expect("closed queues must stop the writer")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn audio_result_barrier_precedes_activation_and_binary_media() {
        let video = Arc::new(
            OutboundVideoMux::new_with_capacity([0], 1)
                .expect("valid single-route outbound video mux"),
        );
        let audio = Arc::new(LatestQueue::new(1));
        let (control_tx, control_rx) = mpsc::channel(2);
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let audio_state = Arc::new(AudioSendState::default());
        let writer = tokio::spawn(writer_loop(
            RecordingSink(Arc::clone(&sent)),
            Arc::clone(&video),
            Arc::clone(&audio),
            closed_clipboard_queue(),
            control_rx,
            Arc::clone(&audio_state),
            Arc::new(WriterVideoStats::default()),
            Arc::default(),
        ));
        let policy = AudioPolicy {
            opus_available: true,
            pcm_available: true,
        };
        let peer = policy.capabilities();
        let stream = policy.resolve(Some(&peer), true, 128);

        writer_audio_result_barrier(&control_tx, stream.result().expect("audio-v1 result"))
            .await
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);

        audio_state.activate(Arc::new(AudioTelemetry::default()), stream);
        audio
            .push(AudioPacket {
                pcm_s16le: [0; crate::audio::CHUNK_BYTES],
                timestamp_ms: 7,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_millis(100), async {
            while sent.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("audio media must be sent");
        let sent_messages = sent.lock().unwrap();
        assert!(matches!(sent_messages[0], Message::Text(_)));
        assert!(matches!(
            &sent_messages[1],
            Message::Binary(bytes) if bytes[1] == AudioCodec::Opus as u8
        ));
        drop(sent_messages);

        video.close_and_clear_all();
        audio.close();
        drop(control_tx);
        writer.await.unwrap().unwrap();
    }

    #[test]
    fn critical_control_mailbox_is_bounded() {
        let (control_tx, _control_rx) = mpsc::channel(1);
        assert!(control_tx
            .try_send(WriterControl::Message(Message::Close(None)))
            .is_ok());
        assert!(matches!(
            control_tx.try_send(WriterControl::Message(Message::Close(None))),
            Err(mpsc::error::TrySendError::Full(_))
        ));
    }

    #[tokio::test]
    async fn client_disabled_never_starts_audio_or_queues_packets() {
        let queue = Arc::new(LatestQueue::new(crate::audio::QUEUE_CAPACITY));
        let factory = TestCaptureFactory::default();
        let starts = Arc::clone(&factory.starts);
        let active = Arc::clone(&factory.active);
        let mut runtime = AudioRuntime::with_factory(true, Arc::clone(&queue), factory);

        runtime.set_client_enabled(false, None).await.unwrap();

        assert_eq!(starts.load(Ordering::SeqCst), 0);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(queue.len(), 0);
        assert!(!runtime.send_state().is_enabled());
    }

    #[tokio::test]
    async fn client_enabled_starts_audio_and_makes_packets_sendable() {
        let queue = Arc::new(LatestQueue::new(crate::audio::QUEUE_CAPACITY));
        let factory = TestCaptureFactory::default();
        let starts = Arc::clone(&factory.starts);
        let active = Arc::clone(&factory.active);
        let clean_shutdowns = Arc::clone(&factory.clean_shutdowns);
        let mut runtime = AudioRuntime::with_factory(true, Arc::clone(&queue), factory);

        runtime.set_client_enabled(true, None).await.unwrap();

        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(active.load(Ordering::SeqCst), 1);
        assert_eq!(queue.len(), 1);
        assert!(runtime.send_state().is_enabled());

        runtime.set_client_enabled(false, None).await.unwrap();
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(clean_shutdowns.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn host_disabled_overrides_client_audio_request() {
        let queue = Arc::new(LatestQueue::new(crate::audio::QUEUE_CAPACITY));
        let factory = TestCaptureFactory::default();
        let starts = Arc::clone(&factory.starts);
        let mut runtime = AudioRuntime::with_factory(false, Arc::clone(&queue), factory);

        runtime.set_client_enabled(true, None).await.unwrap();

        assert_eq!(starts.load(Ordering::SeqCst), 0);
        assert_eq!(queue.len(), 0);
        assert!(!runtime.send_state().is_enabled());
    }

    #[tokio::test]
    async fn quality_updates_stop_restart_and_cleanly_shutdown_audio() {
        let queue = Arc::new(LatestQueue::new(crate::audio::QUEUE_CAPACITY));
        let factory = TestCaptureFactory::default();
        let starts = Arc::clone(&factory.starts);
        let active = Arc::clone(&factory.active);
        let clean_shutdowns = Arc::clone(&factory.clean_shutdowns);
        let mut runtime = AudioRuntime::with_factory(true, Arc::clone(&queue), factory);

        runtime.set_client_enabled(true, None).await.unwrap();
        runtime.set_client_enabled(false, None).await.unwrap();
        assert_eq!(queue.len(), 0);
        assert!(!runtime.send_state().is_enabled());

        runtime.set_client_enabled(true, None).await.unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 2);
        assert_eq!(active.load(Ordering::SeqCst), 1);

        runtime.set_client_enabled(false, None).await.unwrap();
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(clean_shutdowns.load(Ordering::SeqCst), 2);
        assert_eq!(queue.len(), 0);
        assert!(!runtime.send_state().is_enabled());
    }

    #[tokio::test]
    async fn disabled_audio_state_suppresses_queued_packets() {
        let video = Arc::new(
            OutboundVideoMux::new_with_capacity([0], 1)
                .expect("valid single-route outbound video mux"),
        );
        let audio = Arc::new(LatestQueue::new(1));
        audio
            .push(AudioPacket {
                pcm_s16le: [0; crate::audio::CHUNK_BYTES],
                timestamp_ms: 7,
            })
            .unwrap();
        video.close_and_clear_all();
        audio.close();
        let (control_tx, control_rx) = mpsc::channel(1);
        drop(control_tx);
        let sent = Arc::new(StdMutex::new(Vec::new()));

        writer_loop(
            RecordingSink(Arc::clone(&sent)),
            video,
            audio,
            closed_clipboard_queue(),
            control_rx,
            Arc::new(AudioSendState::default()),
            Arc::new(WriterVideoStats::default()),
            Arc::default(),
        )
        .await
        .unwrap();

        assert!(sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn disable_barrier_drains_writer_before_clean_capture_shutdown() {
        let video = Arc::new(
            OutboundVideoMux::new_with_capacity([0], 1)
                .expect("valid single-route outbound video mux"),
        );
        let audio = Arc::new(LatestQueue::new(crate::audio::QUEUE_CAPACITY));
        let factory = TestCaptureFactory::default();
        let active = Arc::clone(&factory.active);
        let clean_shutdowns = Arc::clone(&factory.clean_shutdowns);
        let mut runtime = AudioRuntime::with_factory(true, Arc::clone(&audio), factory);
        runtime.set_client_enabled(true, None).await.unwrap();

        video.close_and_clear_all();
        let (control_tx, control_rx) = mpsc::channel(1);
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let writer = tokio::spawn(writer_loop(
            RecordingSink(Arc::clone(&sent)),
            video,
            Arc::clone(&audio),
            closed_clipboard_queue(),
            control_rx,
            runtime.send_state(),
            Arc::new(WriterVideoStats::default()),
            Arc::default(),
        ));

        runtime
            .set_client_enabled(false, Some(&control_tx))
            .await
            .unwrap();
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(clean_shutdowns.load(Ordering::SeqCst), 1);
        assert_eq!(audio.len(), 0);

        let sent_before_disable_completed = sent.lock().unwrap().len();
        audio
            .push(AudioPacket {
                pcm_s16le: [0; crate::audio::CHUNK_BYTES],
                timestamp_ms: 2,
            })
            .unwrap();
        audio.close();
        drop(control_tx);
        writer.await.unwrap().unwrap();
        assert_eq!(sent.lock().unwrap().len(), sent_before_disable_completed);
    }

    #[test]
    fn shared_audio_header_is_exactly_eight_bytes_and_pcm_tagged() {
        let payload = [0x34, 0x12, 0x78, 0x56];
        let message = audio_message(AudioCodec::Pcm, 0x0102_0304, &payload);
        assert_eq!(message.len(), arcen_protocol::AUDIO_HEADER_SIZE + 4);
        assert_eq!(&message[..8], &[0x10, 0x01, 0, 0, 1, 2, 3, 4]);
        assert_eq!(&message[8..], payload);
    }

    #[test]
    fn audio_wire_encoder_preserves_legacy_pcm_and_emits_bounded_v1_opus() {
        let policy = AudioPolicy {
            opus_available: true,
            pcm_available: true,
        };
        let packet = AudioPacket {
            pcm_s16le: std::array::from_fn(|index| (index % 251) as u8),
            timestamp_ms: 0x1122_3344,
        };
        let state = AudioSendState::default();
        let mut encoder = AudioWireEncoder::default();

        state.set_stream(policy.resolve(None, true, 128));
        let (legacy, legacy_bytes) = encoder
            .encode(&packet, &state)
            .expect("legacy encode")
            .expect("legacy frame");
        assert_eq!(&legacy[..8], &[0x10, 0x01, 0, 0, 0x11, 0x22, 0x33, 0x44]);
        assert_eq!(&legacy[8..], packet.pcm_s16le);
        assert_eq!(legacy_bytes, crate::audio::CHUNK_BYTES);

        let peer = policy.capabilities();
        state.set_stream(policy.resolve(Some(&peer), true, 128));
        let (opus, encoded_bytes) = encoder
            .encode(&packet, &state)
            .expect("Opus encode")
            .expect("Opus frame");
        assert_eq!(&opus[..8], &[0x10, 0x00, 0, 0, 0x11, 0x22, 0x33, 0x44]);
        assert_eq!(
            encoded_bytes,
            opus.len() - arcen_protocol::AUDIO_HEADER_SIZE
        );
        assert!((1..=MAX_OPUS_PACKET_BYTES).contains(&encoded_bytes));

        let mut decoder = arcen_media::audio::OpusDecoder::new().expect("decoder");
        let mut decoded = [0i16; 1_920];
        decoder
            .decode(&opus[arcen_protocol::AUDIO_HEADER_SIZE..], &mut decoded)
            .expect("decode host packet");

        state.set_stream(policy.resolve(Some(&peer), true, 64));
        encoder
            .encode(&packet, &state)
            .expect("bitrate update")
            .expect("updated frame");
        assert_eq!(
            encoder.opus.as_ref().expect("encoder").bitrate(),
            arcen_media::audio::AudioBitrateTier::Kbps64
        );
        state.set_stream(policy.resolve(Some(&peer), false, 64));
        assert!(encoder.encode(&packet, &state).expect("disable").is_none());
        assert!(encoder.opus.is_none());
    }

    #[test]
    fn audio_wire_encoder_recreates_after_three_consecutive_failures() {
        let policy = AudioPolicy {
            opus_available: true,
            pcm_available: true,
        };
        let peer = policy.capabilities();
        let state = AudioSendState::default();
        state.set_stream(policy.resolve(Some(&peer), true, 128));
        let packet = AudioPacket {
            pcm_s16le: [0; crate::audio::CHUNK_BYTES],
            timestamp_ms: 1,
        };
        let mut encoder = AudioWireEncoder::default();
        encoder
            .encode(&packet, &state)
            .expect("configure")
            .expect("first frame");
        // An encoder that has failed: packets are a fixed audio-v1 size, so
        // a short packet can no longer be the way to fail one.
        encoder.opus = None;

        for _ in 0..3 {
            assert!(matches!(
                encoder.encode(&packet, &state),
                Err(AudioEncodeFailure::Transient)
            ));
        }
        assert!(encoder.opus.is_some());
        assert_eq!(encoder.consecutive_failures, 0);
    }

    #[tokio::test]
    async fn audio_backpressure_drops_oldest_without_consuming_video_capacity() {
        let audio = LatestQueue::new(2);
        let packet = |timestamp_ms| AudioPacket {
            pcm_s16le: [0; crate::audio::CHUNK_BYTES],
            timestamp_ms,
        };
        assert!(audio.push(packet(1)).unwrap().is_none());
        assert!(audio.push(packet(2)).unwrap().is_none());
        assert_eq!(audio.push(packet(3)).unwrap().unwrap().timestamp_ms, 1);

        let video = VideoQueue::new(1);
        assert!(matches!(
            video.push(
                OutboundVideo {
                    monitor_id: 0,
                    message: Message::Binary(vec![7].into()),
                    refine: None,
                },
                false,
            ),
            VideoPushResult::Enqueued { cleared: 0 }
        ));
        assert_eq!(audio.pop().await.unwrap().timestamp_ms, 2);
        assert_eq!(video.len(), 1);
    }

    /// Audio wins over video when both are ready, and the writer survives the
    /// audio queue closing under it.
    ///
    /// This asserted the opposite until now — video first — because that is
    /// what the writer did when the Windows Pier was migrated. #121 then
    /// deliberately put audio ahead of video in the host writer loops on both
    /// platforms, to stop sustained video load starving the audio sender
    /// (an earlier fix). The behaviour changed; this test did not, and it went on failing
    /// unnoticed because the Windows CI job was dying several steps earlier on
    /// a missing cl.exe.
    ///
    /// Audio is the stream that cannot absorb delay: a late packet is an
    /// audible dropout, whereas a frame arriving a moment later is not visible.
    /// So the ordering is deliberate and this test now pins it, rather than
    /// pinning the pre-#121 behaviour nothing implements.
    #[tokio::test]
    async fn writer_prioritizes_ready_audio_and_survives_audio_closure() {
        let video = Arc::new(
            OutboundVideoMux::new_with_capacity([0], 1)
                .expect("valid single-route outbound video mux"),
        );
        let audio = Arc::new(LatestQueue::new(1));
        assert!(matches!(
            video.push(
                0,
                OutboundVideo {
                    monitor_id: 0,
                    message: Message::Binary(vec![FrameType::VideoH264 as u8].into()),
                    refine: None,
                },
                true,
            ),
            VideoPushResult::Enqueued { cleared: 0 }
        ));
        audio
            .push(AudioPacket {
                pcm_s16le: [0; crate::audio::CHUNK_BYTES],
                timestamp_ms: 7,
            })
            .unwrap();
        audio.close();
        let (control_tx, control_rx) = mpsc::channel(1);
        drop(control_tx);
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let audio_state = Arc::new(AudioSendState::default());
        audio_state.activate(Arc::new(AudioTelemetry::default()), legacy_pcm_stream());

        let writer = tokio::spawn(writer_loop(
            RecordingSink(Arc::clone(&sent)),
            Arc::clone(&video),
            audio,
            closed_clipboard_queue(),
            control_rx,
            audio_state,
            Arc::new(WriterVideoStats::default()),
            Arc::default(),
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            while sent.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("audio and video must both reach the writer");
        video.close_and_clear_all();
        writer.await.unwrap().unwrap();

        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(
            matches!(&sent[0], Message::Binary(bytes) if bytes[0] == FrameType::Audio as u8),
            "audio must be sent before video when both are ready (see #115/#121)"
        );
        assert!(
            matches!(&sent[1], Message::Binary(bytes) if bytes[0] == FrameType::VideoH264 as u8)
        );
    }

    #[test]
    fn broker_lease_rejects_a_concurrent_authenticated_agent() {
        let lease = BrokerAgentLease::new(
            arcen_telemetry::OperationalProfile::Info,
            arcen_telemetry::QosTargets::default(),
        );
        let first = lease.try_acquire().expect("first agent owns display");
        let error = lease.try_acquire().unwrap_err();
        assert!(
            error.contains("already owned by another authenticated session"),
            "{error}"
        );
        // The old message said only "retry after it disconnects", which gave no
        // hint that the wait is bounded by a configurable resume window rather
        // than by the other user's behaviour. Assert the setting is named, so
        // it cannot quietly go missing again.
        assert!(error.contains("auth.reconnect_window_secs"), "{error}");
        drop(first);
        assert!(lease.try_acquire().is_ok());
    }

    #[test]
    fn broker_lease_does_not_leak_admission_when_the_display_is_unavailable() {
        // Regression: `try_acquire` used to take the admission lease first and
        // the display permit second. `SessionAdmissionLease` has no `Drop`
        // impl — the capacity-one slot is freed only by an explicit
        // `complete()` — so when the display permit was unavailable the early
        // return discarded the lease without releasing it, and the Pier then
        // refused every subsequent session until the service was restarted.
        // `try_acquire` runs before credential verification, so an
        // unauthenticated peer could drive it.
        let lease = BrokerAgentLease::new(
            arcen_telemetry::OperationalProfile::Info,
            arcen_telemetry::QosTargets::default(),
        );

        // Occupy the display directly, which leaves admission free and
        // reproduces the exact state the old ordering leaked in.
        let display_holder = Arc::clone(&lease.slot)
            .try_acquire_owned()
            .expect("display slot is initially free");

        let error = lease.try_acquire().unwrap_err();
        assert!(
            error.contains("already owned by another authenticated session"),
            "{error}"
        );

        // The failed attempt must not have consumed admission capacity.
        drop(display_holder);
        assert!(
            lease.try_acquire().is_ok(),
            "a failed display acquisition leaked the admission lease"
        );
    }

    #[tokio::test]
    async fn broker_lease_releases_when_agent_owner_task_is_aborted() {
        let lease = Arc::new(BrokerAgentLease::new(
            arcen_telemetry::OperationalProfile::Info,
            arcen_telemetry::QosTargets::default(),
        ));
        let worker_lease = Arc::clone(&lease);
        let (acquired_tx, acquired_rx) = oneshot::channel();
        let owner = tokio::spawn(async move {
            let _permit = worker_lease.try_acquire().expect("agent lease");
            let _ = acquired_tx.send(());
            std::future::pending::<()>().await;
        });
        acquired_rx.await.expect("agent acquired broker lease");
        assert!(lease.try_acquire().is_err());

        owner.abort();
        let _ = owner.await;
        assert!(
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if lease.try_acquire().is_ok() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_ok(),
            "task cancellation must release the broker-owned agent lease"
        );
    }

    #[test]
    fn broker_restart_cannot_leave_a_stale_process_local_lease() {
        let previous_broker = BrokerAgentLease::new(
            arcen_telemetry::OperationalProfile::Info,
            arcen_telemetry::QosTargets::default(),
        );
        let permit = previous_broker.try_acquire().expect("old broker lease");
        drop(permit);
        drop(previous_broker);

        let restarted_broker = BrokerAgentLease::new(
            arcen_telemetry::OperationalProfile::Info,
            arcen_telemetry::QosTargets::default(),
        );
        assert!(restarted_broker.try_acquire().is_ok());
    }

    #[test]
    fn only_a_sign_in_that_failed_after_its_credential_was_dispatched_is_guarded() {
        use crate::first_login::FirstLoginError;
        for error in [
            FirstLoginError::Unconfirmed("no push acknowledgement".to_string()),
            FirstLoginError::SessionTimeout,
            FirstLoginError::SessionProbe("WTS query failed".to_string()),
        ] {
            assert!(first_login_may_still_complete(&error), "{error}");
        }
        for error in [
            FirstLoginError::Busy,
            FirstLoginError::NoCredentialProvider,
            FirstLoginError::Payload("too long".to_string()),
            FirstLoginError::PushFailed("did not arm the pushed credential".to_string()),
            FirstLoginError::PushFailed("disconnected before push".to_string()),
            FirstLoginError::Unsupported,
        ] {
            assert!(!first_login_may_still_complete(&error), "{error}");
        }
    }

    fn far_deadline() -> std::time::Instant {
        std::time::Instant::now() + FAILED_FIRST_LOGIN_GUARD
    }

    #[test]
    fn a_retry_that_fails_before_its_dispatch_rearms_the_earlier_watch() {
        use crate::windows_session::LockOutcome;
        let sid = "S-1-5-21-1-2-3-1001";
        let watches = std::sync::Mutex::new(FailedSignInWatches::default());
        let started = std::time::Instant::now();
        let original_deadline = started + FAILED_FIRST_LOGIN_GUARD;
        // Attempt 1 failed Unconfirmed: its watch runs to the original deadline.
        watches.lock().unwrap().start(1, sid, original_deadline);
        // The retry pauses it as it starts to bind...
        let retry = watches.lock().unwrap().pause_account(sid);
        assert!(watches.lock().unwrap().live.is_empty());
        // ...and fails before its own dispatch (busy, no provider ready, a
        // refused bind): its hold drops uncommitted, 10 s later.
        let mut spawned = Vec::new();
        rearm_released_watches(
            &watches,
            retry,
            sid,
            started + Duration::from_secs(10),
            |watch, generation| spawned.push((watch, generation)),
        );
        assert_eq!(spawned.len(), 1);
        let (watch, generation) = spawned.remove(0);
        assert_eq!(watch.deadline, original_deadline, "the rest of its time");
        // Windows completes attempt 1: the re-armed watch locks it.
        let mut outcomes = vec![LockOutcome::AlreadySecured, LockOutcome::Locked];
        let (end, locks) = run_watch_script(&watches, generation, &mut outcomes, |_| {});
        assert_eq!(end, FailedSignInWatchEnd::Locked(LockOutcome::Locked));
        assert_eq!(locks, 2);

        // Nothing is re-armed once its time has run out.
        watches.lock().unwrap().start(1, sid, started);
        let late = watches.lock().unwrap().pause_account(sid);
        rearm_released_watches(
            &watches,
            late,
            sid,
            started + Duration::from_secs(1),
            |_, _| panic!("an expired watch was re-armed"),
        );
    }

    #[test]
    fn a_sign_in_that_gives_up_rearms_nothing_under_a_later_one_that_bound() {
        let sid = "S-1-5-21-1-2-3-1001";
        let watches = std::sync::Mutex::new(FailedSignInWatches::default());
        watches.lock().unwrap().start(1, sid, far_deadline());
        // X pauses W; Y starts while X is still running, then binds session 1.
        let x = watches.lock().unwrap().pause_account(sid);
        let y = watches.lock().unwrap().pause_account(sid);
        watches.lock().unwrap().bound(1, sid);
        // X then fails (busy, a refused bind) and drops: nothing is re-armed.
        rearm_released_watches(&watches, x, sid, std::time::Instant::now(), |_, _| {
            panic!("an earlier sign-in re-armed a watch under the one that bound")
        });
        rearm_released_watches(&watches, y, sid, std::time::Instant::now(), |_, _| {
            panic!("the bound session's watch came back")
        });
        assert!(watches.lock().unwrap().live.is_empty());
        assert!(watches.lock().unwrap().paused.is_empty());

        // X drops first instead: Y owns W now, so X re-arms nothing either,
        // and Y re-arms W only if it ends without binding.
        watches.lock().unwrap().start(1, sid, far_deadline());
        let x = watches.lock().unwrap().pause_account(sid);
        let y = watches.lock().unwrap().pause_account(sid);
        rearm_released_watches(&watches, x, sid, std::time::Instant::now(), |_, _| {
            panic!("a watch was re-armed under a later sign-in still running")
        });
        let mut rearmed = 0;
        rearm_released_watches(&watches, y, sid, std::time::Instant::now(), |_, _| {
            rearmed += 1
        });
        assert_eq!(rearmed, 1, "the last sign-in that gave up re-arms it");

        // A sign-in that dispatched its own credential on session 1 replaces
        // the paused watch there, and still re-arms one on another session.
        watches.lock().unwrap().live.clear();
        watches.lock().unwrap().start(2, sid, far_deadline());
        watches.lock().unwrap().start(1, sid, far_deadline());
        let z = watches.lock().unwrap().pause_account(sid);
        watches.lock().unwrap().start(1, sid, far_deadline());
        let mut sessions = Vec::new();
        rearm_released_watches(&watches, z, sid, std::time::Instant::now(), |watch, _| {
            sessions.push(watch.windows_session_id)
        });
        assert_eq!(sessions, [2]);
    }

    #[test]
    fn a_later_sign_in_that_fails_fast_hands_its_watch_to_the_earlier_one() {
        let sid = "S-1-5-21-1-2-3-1001";
        let watches = std::sync::Mutex::new(FailedSignInWatches::default());
        watches.lock().unwrap().start(1, sid, far_deadline());
        // X pauses W and is still binding; Y, a later sign-in of the same
        // account, takes W over and fails fast (busy, a refused bind).
        let x = watches.lock().unwrap().pause_account(sid);
        let y = watches.lock().unwrap().pause_account(sid);
        rearm_released_watches(&watches, y, sid, std::time::Instant::now(), |_, _| {
            panic!("a sign-in that failed fast re-armed a watch while another still binds")
        });
        assert!(watches.lock().unwrap().live.is_empty());
        assert_eq!(watches.lock().unwrap().paused.len(), 1, "X holds W now");
        // X binds session 1: W is dropped, and X's end re-arms nothing.
        watches.lock().unwrap().bound(1, sid);
        rearm_released_watches(&watches, x, sid, std::time::Instant::now(), |_, _| {
            panic!("the bound session's watch came back")
        });
        let watches = watches.lock().unwrap();
        assert!(watches.live.is_empty());
        assert!(watches.paused.is_empty());
        assert!(watches.active.is_empty(), "no sign-in left registered");
    }

    #[test]
    fn the_last_sign_in_to_give_up_rearms_the_watch_in_either_order() {
        let sid = "S-1-5-21-1-2-3-1001";
        for later_ends_first in [true, false] {
            let watches = std::sync::Mutex::new(FailedSignInWatches::default());
            watches.lock().unwrap().start(1, sid, far_deadline());
            let x = watches.lock().unwrap().pause_account(sid);
            let y = watches.lock().unwrap().pause_account(sid);
            let (first, last) = if later_ends_first { (y, x) } else { (x, y) };
            rearm_released_watches(&watches, first, sid, std::time::Instant::now(), |_, _| {
                panic!("re-armed while another sign-in still runs")
            });
            let mut rearmed = 0;
            rearm_released_watches(&watches, last, sid, std::time::Instant::now(), |_, _| {
                rearmed += 1
            });
            assert_eq!(rearmed, 1);
            assert!(watches.lock().unwrap().active.is_empty());
        }
    }

    #[test]
    fn a_watch_started_while_a_newer_sign_in_runs_waits_for_it() {
        let sid = "S-1-5-21-1-2-3-1001";
        let watches = std::sync::Mutex::new(FailedSignInWatches::default());
        let x = watches.lock().unwrap().pause_account(sid);
        let y = watches.lock().unwrap().pause_account(sid);
        // X, the older sign-in, fails after its dispatch while Y still runs:
        // its watch is registered paused, never live.
        let generation = watches
            .lock()
            .unwrap()
            .start_watch(Some(x), 1, sid, far_deadline());
        assert_eq!(generation, None);
        assert!(watches.lock().unwrap().live.is_empty());
        rearm_released_watches(&watches, x, sid, std::time::Instant::now(), |_, _| {
            panic!("live while a newer sign-in may still bind")
        });
        assert!(watches.lock().unwrap().live.is_empty());
        // Y ends without binding: only now does the watch go live.
        let mut rearmed = Vec::new();
        rearm_released_watches(
            &watches,
            y,
            sid,
            std::time::Instant::now(),
            |watch, generation| rearmed.push((watch.windows_session_id, generation)),
        );
        assert_eq!(rearmed.len(), 1);
        let (session, generation) = rearmed[0];
        assert!(watches.lock().unwrap().is_current(session, sid, generation));
    }

    #[test]
    fn a_takeover_that_unlocks_after_another_sign_in_started_a_watch_is_not_locked() {
        use crate::windows_session::LockOutcome;
        let sid = "S-1-5-21-1-2-3-1001";
        let watches = std::sync::Mutex::new(FailedSignInWatches::default());
        // Y bound S1 and waits for the agent slot to take it over.
        let y = watches.lock().unwrap().pause_account(sid);
        // X arrives, finds S1 locked, and its unlock fails after dispatch.
        let x = watches.lock().unwrap().pause_account(sid);
        assert_eq!(
            watches
                .lock()
                .unwrap()
                .start_watch(Some(x), 1, sid, far_deadline()),
            None
        );
        rearm_released_watches(&watches, x, sid, std::time::Instant::now(), |_, _| {
            panic!("re-armed under the takeover")
        });
        // Y's takeover unlocks S1 and its agent runs: it commits S1 and ends.
        watches.lock().unwrap().bound(1, sid);
        rearm_released_watches(&watches, y, sid, std::time::Instant::now(), |_, _| {
            panic!("the takeover's session got a watch back")
        });
        {
            let watches = watches.lock().unwrap();
            assert!(watches.live.is_empty() && watches.paused.is_empty());
            assert!(watches.active.is_empty());
        }
        // Nothing current is left to lock the unlocked session.
        let mut outcomes = vec![LockOutcome::Locked];
        let (end, locks) = run_watch_script(&watches, 1, &mut outcomes, |_| {});
        assert_eq!(end, FailedSignInWatchEnd::Cancelled);
        assert_eq!(locks, 0);
    }

    #[test]
    fn a_late_failure_never_watches_a_served_session_live_and_holds_it_for_the_hand_back() {
        let sid = "S-1-5-21-1-2-3-1001";
        let watches = std::sync::Mutex::new(FailedSignInWatches::default());
        // X and Y sign in; Y's agent runs in S1: S1 is served, Y's hold ends.
        let x = watches.lock().unwrap().pause_account(sid);
        let y = watches.lock().unwrap().pause_account(sid);
        watches.lock().unwrap().serve(1, sid);
        rearm_released_watches(&watches, y, sid, std::time::Instant::now(), |_, _| {
            panic!("nothing to re-arm")
        });
        // X then fails after its dispatch: no watch on the served session,
        // live or paused; it is held for the hand-back.
        assert_eq!(
            watches
                .lock()
                .unwrap()
                .start_watch(Some(x), 1, sid, far_deadline()),
            None
        );
        {
            let watches = watches.lock().unwrap();
            assert!(watches.live.is_empty() && watches.paused.is_empty());
            assert_eq!(watches.held_for_served.len(), 1);
        }
        // A paused watch on it that a third sign-in Z ends up holding is
        // held too, never re-armed live.
        let z = watches.lock().unwrap().pause_account(sid);
        watches
            .lock()
            .unwrap()
            .paused
            .insert(watch_key(1, sid), (far_deadline(), z));
        rearm_released_watches(&watches, x, sid, std::time::Instant::now(), |_, _| {
            panic!("re-armed while another sign-in runs")
        });
        rearm_released_watches(&watches, z, sid, std::time::Instant::now(), |_, _| {
            panic!("re-armed a watch on a served session")
        });
        {
            let watches = watches.lock().unwrap();
            assert!(watches.live.is_empty() && watches.paused.is_empty());
            assert_eq!(watches.held_for_served.len(), 1);
        }
        // A new attachment that binds S1 drops what was held for it.
        watches.lock().unwrap().serve(1, sid);
        assert!(watches.lock().unwrap().held_for_served.is_empty());
        let now = std::time::Instant::now();
        assert_eq!(watches.lock().unwrap().unserve(1, sid, now), None);
        assert_eq!(watches.lock().unwrap().unserve(1, sid, now), None);
        assert!(watches.lock().unwrap().served.is_empty());
    }

    #[test]
    fn a_failed_unlock_of_a_served_locked_session_is_watched_after_its_hand_back() {
        use crate::windows_session::LockOutcome;
        let sid = "S-1-5-21-1-2-3-1001";
        let watches = std::sync::Mutex::new(FailedSignInWatches::default());
        let started = std::time::Instant::now();
        let deadline = started + FAILED_FIRST_LOGIN_GUARD;
        // Y's Deck is served in S1, which is locked (a desk lock, a resume
        // hold). X's unlock of S1 fails after its dispatch.
        watches.lock().unwrap().serve(1, sid);
        let x = watches.lock().unwrap().pause_account(sid);
        assert_eq!(
            watches
                .lock()
                .unwrap()
                .start_watch(Some(x), 1, sid, deadline),
            None
        );
        rearm_released_watches(&watches, x, sid, started, |_, _| {
            panic!("live while the session is served")
        });
        // Y's hand-back: its lock finds S1 locked already. The held watch
        // goes live with the rest of its original time.
        let (watch, generation) = watches
            .lock()
            .unwrap()
            .unserve(1, sid, started + Duration::from_secs(10))
            .expect("re-armed at the hand-back");
        assert_eq!(watch.deadline, deadline);
        // Windows then completes X's unlock: the watch locks the console.
        let mut outcomes = vec![LockOutcome::AlreadySecured, LockOutcome::Locked];
        let (end, locks) = run_watch_script(&watches, generation, &mut outcomes, |_| {});
        assert_eq!(end, FailedSignInWatchEnd::Locked(LockOutcome::Locked));
        assert_eq!(locks, 2);

        // A held watch whose time ran out by the hand-back is dropped.
        watches.lock().unwrap().serve(1, sid);
        watches.lock().unwrap().start_watch(None, 1, sid, started);
        assert_eq!(
            watches
                .lock()
                .unwrap()
                .unserve(1, sid, started + Duration::from_secs(1)),
            None
        );
        assert!(watches.lock().unwrap().held_for_served.is_empty());
    }

    #[test]
    fn a_session_served_twice_stays_served_until_both_are_handed_back() {
        let sid = "S-1-5-21-1-2-3-1001";
        let mut watches = FailedSignInWatches::default();
        let now = std::time::Instant::now();
        watches.serve(1, sid);
        watches.serve(1, sid);
        assert_eq!(watches.start_watch(None, 1, sid, far_deadline()), None);
        assert_eq!(watches.unserve(1, sid, now), None, "one is still served");
        assert!(watches.live.is_empty());
        assert!(
            watches.unserve(1, sid, now).is_some(),
            "live after the last"
        );
    }

    #[test]
    fn a_join_refused_before_its_agent_runs_leaves_the_watch_to_lock_the_session() {
        // existing_session commits only once its agent runs: a retry that
        // joined the unlocked session (`Bound`) and was refused before its
        // agent never commits, so the watch it paused comes back and locks
        // the session nobody serves.
        let sid = "S-1-5-21-1-2-3-1001";
        let watches = std::sync::Mutex::new(FailedSignInWatches::default());
        watches.lock().unwrap().start(1, sid, far_deadline());
        let retry = watches.lock().unwrap().pause_account(sid);
        let mut rearmed = 0;
        rearm_released_watches(&watches, retry, sid, std::time::Instant::now(), |_, _| {
            rearmed += 1
        });
        assert_eq!(rearmed, 1);
        // The same retry whose agent ran commits first: nothing comes back.
        let retry = watches.lock().unwrap().pause_account(sid);
        watches.lock().unwrap().bound(1, sid);
        rearm_released_watches(&watches, retry, sid, std::time::Instant::now(), |_, _| {
            panic!("a served session got its watch back")
        });
    }

    fn run_watch_script(
        watches: &std::sync::Mutex<FailedSignInWatches>,
        generation: u64,
        outcomes: &mut Vec<crate::windows_session::LockOutcome>,
        mut between_polls: impl FnMut(&std::sync::Mutex<FailedSignInWatches>),
    ) -> (FailedSignInWatchEnd, usize) {
        let start = std::time::Instant::now();
        let clock = std::cell::Cell::new(start);
        let mut locks = 0usize;
        let end = run_failed_sign_in_watch(
            watches,
            FailedSignInWatch {
                windows_session_id: 1,
                user_sid: "S-1-5-21-1-2-3-1001",
                generation,
            },
            start + FAILED_FIRST_LOGIN_GUARD,
            || {
                locks += 1;
                Ok(if outcomes.is_empty() {
                    crate::windows_session::LockOutcome::AlreadySecured
                } else {
                    outcomes.remove(0)
                })
            },
            || clock.get(),
            |step| {
                clock.set(clock.get() + step);
                between_polls(watches);
            },
        );
        (end, locks)
    }

    #[test]
    fn a_retry_ends_the_watch_of_a_failed_sign_in_before_it_can_lock() {
        use crate::windows_session::LockOutcome;
        let watches = std::sync::Mutex::new(FailedSignInWatches::default());
        let generation = watches
            .lock()
            .unwrap()
            .start(1, "S-1-5-21-1-2-3-1001", far_deadline());
        // The first poll finds the session still locked; then the Deck
        // retries (its bind cancels the account's watches) and the retry
        // unlocks the session, which the watch must leave alone.
        let mut outcomes = vec![LockOutcome::AlreadySecured, LockOutcome::Locked];
        let mut retried = false;
        let (end, locks) = run_watch_script(&watches, generation, &mut outcomes, |watches| {
            if !retried {
                retried = true;
                assert_eq!(
                    watches.lock().unwrap().pause_account("s-1-5-21-1-2-3-1001"),
                    2
                );
            }
        });
        assert_eq!(end, FailedSignInWatchEnd::Cancelled);
        assert_eq!(locks, 1, "no lock attempt after the retry started");
        assert!(watches.lock().unwrap().live.is_empty());
    }

    #[test]
    fn a_failed_sign_in_watch_locks_once_and_then_ends() {
        use crate::windows_session::LockOutcome;
        let watches = std::sync::Mutex::new(FailedSignInWatches::default());
        let generation = watches
            .lock()
            .unwrap()
            .start(1, "S-1-5-21-1-2-3-1001", far_deadline());
        let mut outcomes = vec![
            LockOutcome::AlreadySecured,
            LockOutcome::Locked,
            LockOutcome::Locked,
        ];
        let (end, locks) = run_watch_script(&watches, generation, &mut outcomes, |_| {});
        assert_eq!(end, FailedSignInWatchEnd::Locked(LockOutcome::Locked));
        assert_eq!(locks, 2, "the watch ends after the one lock it performed");
        assert!(watches.lock().unwrap().live.is_empty());

        // A newer failure's watch for the same session is not ended by an
        // older one finishing, and a watch with nothing to lock expires.
        let older = watches
            .lock()
            .unwrap()
            .start(1, "S-1-5-21-1-2-3-1001", far_deadline());
        let newer = watches
            .lock()
            .unwrap()
            .start(1, "S-1-5-21-1-2-3-1001", far_deadline());
        watches
            .lock()
            .unwrap()
            .finish(1, "S-1-5-21-1-2-3-1001", older);
        assert!(watches
            .lock()
            .unwrap()
            .is_current(1, "S-1-5-21-1-2-3-1001", newer));
        let (end, _) = run_watch_script(&watches, newer, &mut Vec::new(), |_| {});
        assert_eq!(end, FailedSignInWatchEnd::Expired);
    }

    #[test]
    fn a_takeover_locked_by_the_departing_deck_unlocks_only_its_own_session() {
        use crate::windows_session::BindStatus;
        assert!(unlocks_taken_over_session(Some(&BindStatus::Locked(1)), 1));
        assert!(!unlocks_taken_over_session(Some(&BindStatus::Locked(2)), 1));
        assert!(!unlocks_taken_over_session(
            Some(&BindStatus::NoSession(1)),
            1
        ));
        assert!(!unlocks_taken_over_session(
            Some(&BindStatus::Rejected("another account", None)),
            1
        ));
        assert!(!unlocks_taken_over_session(None, 1));
    }

    #[test]
    fn broker_log_control_keeps_reopen_sticky_across_profile_changes() {
        let lease = BrokerAgentLease::new(
            arcen_telemetry::OperationalProfile::Info,
            arcen_telemetry::QosTargets::default(),
        );
        lease.request_log_reopen();
        lease.request_profile(
            arcen_telemetry::OperationalProfile::Debug,
            arcen_telemetry::QosTargets::default(),
            false,
        );

        let control = lease.controls.borrow().clone();
        assert_eq!(
            control.profile_level,
            u8::from(arcen_telemetry::OperationalProfile::Debug)
        );
        assert!(!control.use_configured_filter);
        assert_eq!(control.reopen_generation, 1);
        assert_eq!(
            lease.current_profile(),
            arcen_telemetry::OperationalProfile::Debug
        );
    }

    #[tokio::test]
    async fn resume_registry_remains_draining_until_agent_and_timezone_cleanup_complete() {
        let (registry, bindings, active_session_id) = registered_windows_resume();
        let cleanup_calls = Arc::new(AtomicUsize::new(0));
        let observed_calls = Arc::clone(&cleanup_calls);

        finish_resume_cleanup(&registry, &active_session_id, || async {
            observed_calls.fetch_add(1, Ordering::AcqRel);
            assert!(!registry.resume_handshake_available().unwrap());
            let (owner, _commands) = mpsc::unbounded_channel();
            assert_eq!(
                registry
                    .issue_initial(
                        bindings.clone(),
                        ReconnectPolicy::new(1).unwrap(),
                        owner,
                        &CorrelationId::from_uuid_v4_bytes([2; 16]),
                    )
                    .unwrap_err(),
                crate::resume::ResumeRegistryError::Busy
            );
            tokio::task::yield_now().await;
        })
        .await
        .unwrap();

        assert_eq!(cleanup_calls.load(Ordering::Acquire), 1);
        let (owner, _commands) = mpsc::unbounded_channel();
        assert!(registry
            .issue_initial(
                bindings,
                ReconnectPolicy::new(1).unwrap(),
                owner,
                &CorrelationId::from_uuid_v4_bytes([3; 16]),
            )
            .is_ok());
    }

    #[tokio::test]
    async fn agent_teardown_completes_before_timezone_restore() {
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let agent_calls = Arc::clone(&calls);
        let timezone_calls = Arc::clone(&calls);

        finish_agent_then_timezone(
            move || async move {
                tokio::task::yield_now().await;
                agent_calls.lock().expect("calls").push("agent");
            },
            move || timezone_calls.lock().expect("calls").push("timezone"),
        )
        .await;

        assert_eq!(*calls.lock().expect("calls"), ["agent", "timezone"]);
    }

    #[test]
    fn quic_transport_requires_and_accepts_the_quic_capability() {
        let input = [CAPABILITY_TRANSPORT_QUIC.to_string()];
        assert_eq!(
            negotiate_client_transport(&input, CAPABILITY_TRANSPORT_QUIC),
            Some(CAPABILITY_TRANSPORT_QUIC.to_string())
        );
        assert!(negotiate_client_transport(&[], CAPABILITY_TRANSPORT_QUIC).is_none());
    }

    mod color_negotiation {
        use super::*;
        use crate::ColorPolicy;
        use arcen_media::video::{cap_bit_depth_to_client, resolve_client_color_request};

        /// An elevated ceiling distinct on every axis from the conservative
        /// baseline, so a test asserting "the ceiling was served" cannot be
        /// confused with "the baseline was served".
        fn elevated_ceiling() -> ColorCeiling {
            ColorCeiling {
                bit_depth: BitDepth::Ten,
                color_range: ColorRange::Full,
                color_matrix: ColorMatrix::Bt2020Ncl,
            }
        }

        /// A client that claims every decode capability, so tests about
        /// policy precedence are not incidentally also testing the
        /// capability cross-check.
        fn permissive_client() -> ClientColorRequest {
            ClientColorRequest {
                bit_depth: None,
                color_range: None,
                color_matrix: None,
                supports_main10: true,
                supports_main12: true,
                supports_full_range: true,
                supports_identity_matrix: true,
            }
        }

        #[test]
        fn always_on_forces_the_ceiling_regardless_of_a_lesser_client_request() {
            let request = ClientColorRequest {
                bit_depth: Some(BitDepth::Eight),
                color_range: Some(ColorRange::Limited),
                color_matrix: Some(ColorMatrix::Bt709),
                ..permissive_client()
            };
            assert_eq!(
                resolve_client_color_request(ColorPolicy::AlwaysOn, elevated_ceiling(), request),
                (BitDepth::Ten, ColorRange::Full, ColorMatrix::Bt2020Ncl)
            );
        }

        #[test]
        fn always_off_forces_the_conservative_baseline_regardless_of_a_greater_client_request() {
            let request = ClientColorRequest {
                bit_depth: Some(BitDepth::Twelve),
                color_range: Some(ColorRange::Full),
                color_matrix: Some(ColorMatrix::Bt2020Ncl),
                ..permissive_client()
            };
            assert_eq!(
                resolve_client_color_request(ColorPolicy::AlwaysOff, elevated_ceiling(), request),
                (BitDepth::Eight, ColorRange::Limited, ColorMatrix::Bt709)
            );
        }

        #[test]
        fn default_on_defaults_to_the_ceiling_but_honours_an_explicit_lesser_request() {
            let no_request = permissive_client();
            assert_eq!(
                resolve_client_color_request(
                    ColorPolicy::DefaultOn,
                    elevated_ceiling(),
                    no_request
                ),
                (BitDepth::Ten, ColorRange::Full, ColorMatrix::Bt2020Ncl)
            );
            let explicit_request = ClientColorRequest {
                bit_depth: Some(BitDepth::Eight),
                color_range: Some(ColorRange::Limited),
                color_matrix: Some(ColorMatrix::Bt601),
                ..permissive_client()
            };
            assert_eq!(
                resolve_client_color_request(
                    ColorPolicy::DefaultOn,
                    elevated_ceiling(),
                    explicit_request
                ),
                (BitDepth::Eight, ColorRange::Limited, ColorMatrix::Bt601)
            );
        }

        #[test]
        fn default_off_defaults_conservative_but_lets_a_client_negotiate_up_to_the_ceiling() {
            let no_request = permissive_client();
            assert_eq!(
                resolve_client_color_request(
                    ColorPolicy::DefaultOff,
                    elevated_ceiling(),
                    no_request
                ),
                (BitDepth::Eight, ColorRange::Limited, ColorMatrix::Bt709)
            );
            let explicit_request = ClientColorRequest {
                bit_depth: Some(BitDepth::Ten),
                color_range: Some(ColorRange::Full),
                color_matrix: Some(ColorMatrix::Bt2020Ncl),
                ..permissive_client()
            };
            assert_eq!(
                resolve_client_color_request(
                    ColorPolicy::DefaultOff,
                    elevated_ceiling(),
                    explicit_request
                ),
                (BitDepth::Ten, ColorRange::Full, ColorMatrix::Bt2020Ncl)
            );
        }

        #[test]
        fn client_capability_cross_check_overrides_every_policy_including_always_on() {
            // `AlwaysOn` would otherwise force the ten-bit/full-range
            // ceiling, but a client that never claimed either capability in
            // `client_hello` must not receive them regardless of policy: the
            // cross-check is an absolute ceiling, not one more policy input.
            let request = ClientColorRequest {
                bit_depth: None,
                color_range: None,
                color_matrix: None,
                supports_main10: false,
                supports_main12: false,
                supports_full_range: false,
                supports_identity_matrix: false,
            };
            assert_eq!(
                resolve_client_color_request(ColorPolicy::AlwaysOn, elevated_ceiling(), request),
                (BitDepth::Eight, ColorRange::Limited, ColorMatrix::Bt2020Ncl)
            );
        }

        #[test]
        fn bit_depth_cap_steps_down_one_level_at_a_time_rather_than_collapsing_to_eight() {
            assert_eq!(
                cap_bit_depth_to_client(BitDepth::Twelve, true, false),
                BitDepth::Ten,
                "no twelve-bit support but ten-bit support must land on ten, not eight"
            );
            assert_eq!(
                cap_bit_depth_to_client(BitDepth::Twelve, false, false),
                BitDepth::Eight
            );
            assert_eq!(
                cap_bit_depth_to_client(BitDepth::Twelve, true, true),
                BitDepth::Twelve
            );
            assert_eq!(
                cap_bit_depth_to_client(BitDepth::Ten, false, true),
                BitDepth::Eight,
                "supports_main12 alone cannot license ten-bit"
            );
        }

        #[test]
        fn client_capability_cross_check_caps_full_range_and_identity_matrix() {
            let ceiling = ColorCeiling {
                bit_depth: BitDepth::Eight,
                color_range: ColorRange::Full,
                color_matrix: ColorMatrix::Identity,
            };
            let request = ClientColorRequest {
                bit_depth: None,
                color_range: None,
                color_matrix: None,
                supports_main10: true,
                supports_main12: true,
                supports_full_range: false,
                supports_identity_matrix: false,
            };
            assert_eq!(
                resolve_client_color_request(ColorPolicy::AlwaysOn, ceiling, request),
                (BitDepth::Eight, ColorRange::Limited, ColorMatrix::Bt709)
            );
        }

        #[test]
        fn unrecognised_token_is_modelled_as_no_preference_and_still_obeys_policy() {
            // The caller maps an unparsable `quality_settings` token to
            // `None` (after logging it distinctly) rather than a silent
            // hardcoded default -- `None` must still flow through the same
            // policy precedence as a genuinely absent field, not bypass it.
            let unparsed = ClientColorRequest {
                bit_depth: None, // stands in for `BitDepth::from_token("garbled")`
                color_range: None,
                color_matrix: None,
                ..permissive_client()
            };
            assert_eq!(
                resolve_client_color_request(ColorPolicy::AlwaysOn, elevated_ceiling(), unparsed),
                (BitDepth::Ten, ColorRange::Full, ColorMatrix::Bt2020Ncl),
                "always-on must still force its ceiling for an unrecognised token"
            );
            assert_eq!(
                resolve_client_color_request(ColorPolicy::DefaultOff, elevated_ceiling(), unparsed),
                (BitDepth::Eight, ColorRange::Limited, ColorMatrix::Bt709),
                "default-off must still fall back to the conservative baseline"
            );
        }

        #[test]
        fn client_with_only_wire_default_colour_fields_reproduces_todays_behaviour() {
            // A client sending exactly the wire defaults (`"8"`/`"limited"`/
            // `"bt709"` -- what every client that predates this feature
            // sends) against an untouched host configuration (`DefaultOff`,
            // and a ceiling that is itself already the conservative
            // baseline) must resolve to exactly the pre-existing behaviour.
            let untouched_ceiling = ColorCeiling {
                bit_depth: BitDepth::Eight,
                color_range: ColorRange::Limited,
                color_matrix: ColorMatrix::Bt709,
            };
            let wire_default_request = ClientColorRequest {
                bit_depth: Some(BitDepth::Eight),
                color_range: Some(ColorRange::Limited),
                color_matrix: Some(ColorMatrix::Bt709),
                supports_main10: false,
                supports_main12: false,
                supports_full_range: false,
                supports_identity_matrix: false,
            };
            assert_eq!(
                resolve_client_color_request(
                    ColorPolicy::DefaultOff,
                    untouched_ceiling,
                    wire_default_request
                ),
                (BitDepth::Eight, ColorRange::Limited, ColorMatrix::Bt709)
            );
        }

        #[test]
        fn identity_matrix_below_444_is_rejected_as_incoherent() {
            let plan = test_media_plan(
                arcen_media::video::EncoderBackend::NativeNvenc,
                arcen_media::VideoCodec::H265,
                arcen_media::ChromaSubsampling::Yuv420,
                3840,
                2160,
                60,
            );
            let video = arcen_media::VideoConfiguration {
                codec: arcen_media::VideoCodec::H265,
                chroma: arcen_media::ChromaSubsampling::Yuv420,
                bit_depth: BitDepth::Eight,
                range: ColorRange::Limited,
                matrix: ColorMatrix::Identity,
                primaries: arcen_media::ColorPrimaries::Bt709,
                transfer: arcen_media::TransferCharacteristics::Bt709,
            };
            assert!(!color_contract_is_servable(video, &plan));
        }

        #[test]
        fn twelve_bit_is_rejected_on_a_backend_without_a_twelve_bit_path() {
            // NVENC's contract has no 12-bit entry at all -- no NVIDIA GPU
            // encodes 12-bit at any subsampling.
            let plan = test_media_plan(
                arcen_media::video::EncoderBackend::NativeNvenc,
                arcen_media::VideoCodec::H265,
                arcen_media::ChromaSubsampling::Yuv444,
                3840,
                2160,
                60,
            );
            let video = arcen_media::VideoConfiguration {
                codec: arcen_media::VideoCodec::H265,
                chroma: arcen_media::ChromaSubsampling::Yuv444,
                bit_depth: BitDepth::Twelve,
                range: ColorRange::Full,
                matrix: ColorMatrix::Bt709,
                primaries: arcen_media::ColorPrimaries::Bt709,
                transfer: arcen_media::TransferCharacteristics::Bt709,
            };
            assert!(!color_contract_is_servable(video, &plan));
        }

        #[test]
        fn coherent_and_backend_supported_contract_is_servable() {
            let plan = test_media_plan(
                arcen_media::video::EncoderBackend::NativeNvenc,
                arcen_media::VideoCodec::H265,
                arcen_media::ChromaSubsampling::Yuv444,
                3840,
                2160,
                60,
            );
            let video = arcen_media::VideoConfiguration {
                codec: arcen_media::VideoCodec::H265,
                chroma: arcen_media::ChromaSubsampling::Yuv444,
                bit_depth: BitDepth::Ten,
                range: ColorRange::Full,
                matrix: ColorMatrix::Bt709,
                primaries: arcen_media::ColorPrimaries::Bt709,
                transfer: arcen_media::TransferCharacteristics::Bt709,
            };
            assert!(color_contract_is_servable(video, &plan));
        }
    }
}
#[cfg(test)]
fn test_media_plan(
    backend: arcen_media::video::EncoderBackend,
    codec: arcen_media::VideoCodec,
    chroma: arcen_media::ChromaSubsampling,
    width: u32,
    height: u32,
    fps: u32,
) -> ResolvedMediaPlan {
    let software = matches!(
        backend,
        arcen_media::video::EncoderBackend::MediaFoundationHardware
            | arcen_media::video::EncoderBackend::OpenH264
    );
    ResolvedMediaPlan {
        backend,
        video: arcen_media::VideoConfiguration {
            codec,
            chroma,
            bit_depth: arcen_media::BitDepth::Eight,
            range: arcen_media::ColorRange::Limited,
            matrix: arcen_media::ColorMatrix::Bt709,
            primaries: arcen_media::ColorPrimaries::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
        },
        width,
        height,
        fps,
        cursor_mode: CursorMode::Local,
        cursor_in_video: false,
        // Derived from the backend's declared contract rather than restated,
        // so this test helper cannot drift from what the backend can do.
        codecs: if software {
            arcen_media::CodecSet::from_slice(&[arcen_media::VideoCodec::H264])
        } else {
            arcen_media::CodecSet::from_slice(&[
                arcen_media::VideoCodec::H264,
                arcen_media::VideoCodec::H265,
            ])
        },
        chroma: if software {
            arcen_media::ChromaSet::from_slice(&[arcen_media::ChromaSubsampling::Yuv420])
        } else {
            arcen_media::ChromaSet::from_slice(&[
                arcen_media::ChromaSubsampling::Yuv420,
                arcen_media::ChromaSubsampling::Yuv444,
            ])
        },
        bit_depths: backend.contract().bit_depths,
        ranges: backend.contract().ranges,
    }
}
fn validate_direct_transport(value: &str) -> Result<&'static str, String> {
    match value {
        CAPABILITY_TRANSPORT_QUIC => Ok(CAPABILITY_TRANSPORT_QUIC),
        _ => Err("direct transport capability is invalid".to_string()),
    }
}

fn multi_monitor_region_input_negotiated(
    multi_monitor_active: bool,
    region_input_available: bool,
    client_hello: &ClientHelloMsg,
) -> bool {
    !multi_monitor_active
        || (region_input_available
            && supports_region_input_v1(
                client_hello.input_protocol_version,
                client_hello.input_capabilities,
            ))
}

fn negotiate_client_transport(
    client_capabilities: &[String],
    active_transport: &'static str,
) -> Option<String> {
    if client_capabilities.is_empty() {
        return None;
    }
    let sanitized = sanitize_transport_capabilities(client_capabilities);
    negotiate_transport(&sanitized, &[active_transport]).map(str::to_string)
}

#[cfg(test)]
mod held_input_release_tests {
    use super::*;

    #[test]
    fn only_the_relay_release_releases_everything() {
        let relay = KeyResetModifiersMsg {
            reason: arcen_transport::quic::RELAY_INPUT_RELEASE_REASON.to_owned(),
            ..KeyResetModifiersMsg::default()
        };
        assert!(releases_all_held_input(&relay));
        let deck = KeyResetModifiersMsg {
            reason: "focus_lost".to_owned(),
            ..KeyResetModifiersMsg::default()
        };
        assert!(!releases_all_held_input(&deck));
        assert!(!releases_all_held_input(&KeyResetModifiersMsg::default()));
    }
}

#[cfg(test)]
mod desk_privacy_tests {
    use super::*;
    use arcen_session::console_session::desk_privacy::{
        DeskPrivacyPlan, DeskPrivacyRefusal, DeskPrivacyStatus,
    };

    /// A desk that stops being private while the writer queue is full is
    /// told once the queue has room, never dropped.
    #[test]
    fn a_desk_privacy_update_the_full_queue_refused_is_sent_at_the_next_try() {
        crate::deskside::begin_desk_privacy(Some(DeskPrivacyPlan::BestEffort));
        assert_eq!(
            crate::deskside::desk_privacy_hello_status(),
            Some(DeskPrivacyStatus::Blanked)
        );
        assert_eq!(
            crate::deskside::desk_privacy_shortfall(DeskPrivacyRefusal::DeskMonitorLit),
            Ok(())
        );
        let (control, mut writer) = mpsc::channel(1);
        control
            .try_send(WriterControl::Message(Message::Text("busy".into())))
            .unwrap();
        tell_desk_privacy(&control);
        assert_eq!(
            crate::deskside::desk_privacy_pending(),
            Some(DeskPrivacyStatus::ScreensVisible)
        );
        drop(writer.try_recv().unwrap());
        tell_desk_privacy(&control);
        assert_eq!(crate::deskside::desk_privacy_pending(), None);
        let Ok(WriterControl::Message(Message::Text(text))) = writer.try_recv() else {
            panic!("the update was not queued");
        };
        assert!(text.as_str().contains("screens_visible"), "{text}");
        crate::deskside::begin_desk_privacy(None);
    }
}

#[cfg(test)]
mod lane_relay_tests {
    //! The broker relay on isolated lanes (ADR 0014): the grant precedes the
    //! agent's first message, Deck input reaches the agent on its own lane,
    //! audio keeps arriving while the Deck never reads video, and a dropped
    //! video frame asks the agent for a keyframe.

    use super::*;
    use arcen_protocol::lanes::{LaneEndpoint, LaneRole, SessionRecord};
    use arcen_transport::quic::{
        accept_attachment, accept_session_lanes, connect_session_lanes, session_record_bytes,
        DirectQuicDialParams, LaneRuntimeConfig, PeerLaneEvent, PeerLaneReader, SessionLane,
        SessionLaneSocket,
    };

    const STEP: Duration = Duration::from_secs(5);

    fn configs() -> (quinn::ServerConfig, quinn::ClientConfig) {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let mut server = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap();
        server.alpn_protocols = vec![arcen_transport::quic::DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
        let mut server = quinn::ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(server).unwrap(),
        ));
        server.transport_config(arcen_transport::quic::lane_transport_config_arc(
            &arcen_transport::BoundedTransportPolicy::default(),
            LaneEndpoint::Pier,
        ));
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.der().clone()).unwrap();
        let mut client = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.alpn_protocols = vec![arcen_transport::quic::DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
        let mut client = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(client).unwrap(),
        ));
        client.transport_config(arcen_transport::quic::lane_transport_config_arc(
            &arcen_transport::BoundedTransportPolicy::default(),
            LaneEndpoint::Deck,
        ));
        (server, client)
    }

    fn video(keyframe: bool) -> Vec<u8> {
        let mut frame = encode_video_header(VideoHeader {
            frame_type: FrameType::VideoH265,
            codec: VideoCodec::H265,
            chroma: ChromaSubsampling::Yuv420,
            flags: if keyframe {
                arcen_protocol::wire::VIDEO_KEYFRAME_FLAG
            } else {
                0
            },
            timestamp_ms: 0,
            monitor_id: 0,
            topology_generation: 0,
            stream_epoch: 0,
        });
        frame.resize(frame.len() + 256 * 1024, 0x42);
        frame
    }

    async fn deck_text(control: &mut SessionLane) -> String {
        match tokio::time::timeout(STEP, control.reader.next_record())
            .await
            .expect("in time")
            .expect("record")
        {
            SessionRecord::Text(text) => text,
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_broker_relay_puts_each_role_on_its_lane_and_audio_outruns_a_stalled_video_lane() {
        let (server_config, client_config) = configs();
        let server =
            quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = server.local_addr().unwrap();
        let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let accepting = server.clone();
        let accept = tokio::spawn(async move {
            let connection = accepting.accept().await.unwrap().await.unwrap();
            accept_session_lanes(connection, LaneRuntimeConfig::new(LaneEndpoint::Pier), STEP)
                .await
                .unwrap()
        });
        let (deck, mut deck_control) = connect_session_lanes(
            DirectQuicDialParams {
                endpoint: client.clone(),
                client_config,
                remote_addr: address,
                server_name: "localhost",
            },
            LaneRuntimeConfig::new(LaneEndpoint::Deck),
        )
        .await
        .unwrap();
        let (pier, pier_control) = accept.await.unwrap();
        let mut socket =
            crate::resume::DirectSessionSocket::quic(SessionLaneSocket::new(pier, pier_control));
        let lanes = socket.lanes();

        let (broker_end, agent_end) = tokio::io::duplex(64 * 1024);
        let mut agent = WebSocketStream::from_raw_socket(agent_end, Role::Server, None).await;
        let relay = tokio::spawn(async move {
            let mut broker = WebSocketStream::from_raw_socket(broker_end, Role::Client, None).await;
            let (_controls_tx, mut controls) = watch::channel(AgentControl::new(
                1,
                arcen_telemetry::OperationalProfile::Info,
                arcen_telemetry::QosTargets::default(),
                false,
                0,
            ));
            let (_shutdown_tx, mut shutdown) = watch::channel(false);
            let identity = WindowsSessionIdentity {
                session_id: 7,
                user_sid: "S-1-5-21-1000".to_string(),
                user: "artist".to_string(),
                domain: "STUDIO".to_string(),
                state: "active".to_string(),
                launch_backend: "wts".to_string(),
            };
            let outcome = relay_one_attachment(
                &mut socket,
                &mut broker,
                &identity,
                "S-1-5-21-1000",
                &mut controls,
                None,
                &mut shutdown,
                lanes,
                None,
                false,
                &arcen_observability::ServiceHealth::new(),
                std::process::id(),
            )
            .await;
            matches!(outcome, RelayOutcome::ExplicitClose)
        });

        // The grant precedes everything the agent says for this attachment.
        agent
            .send(Message::Text(r#"{"type":"server_hello"}"#.into()))
            .await
            .unwrap();
        let grant = deck_text(&mut deck_control).await;
        assert!(grant.contains("lane_attachment"), "{grant}");
        accept_attachment(&deck, &serde_json::from_str(&grant).unwrap()).unwrap();
        assert!(deck_text(&mut deck_control).await.contains("server_hello"));

        // Deck input reaches the agent on its own lane.
        let input =
            SessionLane::split(deck.open_lane(LaneRole::InputCursor).await.unwrap()).unwrap();
        input
            .sender
            .send(session_record_bytes(&SessionRecord::Text(
                r#"{"type":"key_event","key":4,"down":true}"#.to_owned(),
            )))
            .await
            .unwrap();
        let delivered = tokio::time::timeout(STEP, agent.next())
            .await
            .expect("in time")
            .expect("message")
            .expect("valid");
        assert!(matches!(&delivered, Message::Text(text) if text.contains("key_event")));

        // The agent finished its handshake: from here the relay reports the
        // video frames it releases.
        agent
            .send(Message::Text(
                serde_json::to_string(&AgentStreamingReady {
                    msg_type: AgentStreamingReady::TYPE.to_string(),
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();

        // The Deck never reads video; audio still arrives, frame after frame.
        let mut audio = PeerLaneReader::new(&deck, LaneRole::AudioOutput);
        agent.send(Message::Binary(video(true))).await.unwrap();
        for index in 0..120_u32 {
            agent.send(Message::Binary(video(false))).await.unwrap();
            if index % 6 == 0 {
                let mut frame = encode_audio_header(AudioHeader {
                    codec: AudioCodec::Opus,
                    timestamp_ms: index,
                })
                .to_vec();
                frame.extend_from_slice(&[7; 60]);
                agent.send(Message::Binary(frame)).await.unwrap();
                let frame = loop {
                    match tokio::time::timeout(Duration::from_secs(1), audio.next())
                        .await
                        .expect("audio is not held behind video")
                        .expect("audio lane")
                    {
                        PeerLaneEvent::Frame(frame) => break frame,
                        PeerLaneEvent::Opened { .. } | PeerLaneEvent::Lost { .. } => {}
                    }
                };
                assert!(arcen_protocol::wire::is_audio_frame(&frame));
            }
        }
        let mut asked = false;
        let mut released = 0_u64;
        while let Ok(Some(Ok(message))) =
            tokio::time::timeout(Duration::from_millis(500), agent.next()).await
        {
            if let Message::Text(text) = &message {
                if let Ok(arcen_session::agent_relay::ServiceMessage::VideoReleased {
                    released: total,
                    ..
                }) = serde_json::from_str(text)
                {
                    assert!(total > released, "a running count only grows");
                    released = total;
                    continue;
                }
            }
            if matches!(&message, Message::Text(text) if text.contains(REQUEST_FULL_FRAME)) {
                asked = true;
                break;
            }
        }
        assert!(
            asked,
            "a dropped video frame must ask the agent for a keyframe"
        );
        assert!(
            released > 0,
            "the relay reports the video frames it is done with"
        );

        // A close from the Deck ends the attachment explicitly.
        deck_control
            .sender
            .send(session_record_bytes(&SessionRecord::Close(None)))
            .await
            .unwrap();
        assert!(tokio::time::timeout(STEP, relay).await.unwrap().unwrap());
    }
    /// The service's minute `HEALTH_SNAPSHOT` read `unavailable` while a
    /// session streamed critical: the agent's health never reached the
    /// broker. Now the agent reports its committed state, the broker keeps
    /// it, and the Deck never sees the report.
    #[tokio::test]
    async fn the_broker_keeps_the_agents_committed_health_for_the_service_snapshot() {
        let (deck_end, client_end) = tokio::io::duplex(64 * 1024);
        let (broker_end, agent_end) = tokio::io::duplex(64 * 1024);
        let mut deck = WebSocketStream::from_raw_socket(deck_end, Role::Client, None).await;
        let mut agent = WebSocketStream::from_raw_socket(agent_end, Role::Server, None).await;
        let service_health = Arc::new(arcen_observability::ServiceHealth::new());
        let relay_health = Arc::clone(&service_health);
        let relay = tokio::spawn(async move {
            let mut client = WebSocketStream::from_raw_socket(client_end, Role::Server, None).await;
            let mut broker = WebSocketStream::from_raw_socket(broker_end, Role::Client, None).await;
            let (_controls_tx, mut controls) = watch::channel(AgentControl::new(
                1,
                arcen_telemetry::OperationalProfile::Info,
                arcen_telemetry::QosTargets::default(),
                false,
                0,
            ));
            let (_shutdown_tx, mut shutdown) = watch::channel(false);
            let identity = WindowsSessionIdentity {
                session_id: 7,
                user_sid: "S-1-5-21-1000".to_string(),
                user: "artist".to_string(),
                domain: "STUDIO".to_string(),
                state: "active".to_string(),
                launch_backend: "wts".to_string(),
            };
            let outcome = relay_one_attachment(
                &mut client,
                &mut broker,
                &identity,
                "S-1-5-21-1000",
                &mut controls,
                None,
                &mut shutdown,
                None,
                None,
                false,
                &relay_health,
                std::process::id(),
            )
            .await;
            matches!(outcome, RelayOutcome::ExplicitClose)
        });

        assert_eq!(service_health.take(), None, "no session has reported");
        let report = serde_json::to_string(&AgentHealth::new(Some(
            arcen_telemetry::HealthState::Degraded,
        )))
        .unwrap();
        agent.send(Message::Text(report.clone())).await.unwrap();
        agent
            .send(Message::Text(r#"{"type":"server_hello"}"#.into()))
            .await
            .unwrap();
        let first = tokio::time::timeout(STEP, deck.next())
            .await
            .expect("in time")
            .expect("message")
            .expect("valid");
        assert!(
            matches!(&first, Message::Text(text) if text.contains("server_hello")),
            "the health report stays with the broker: {first:?}"
        );
        assert_eq!(
            service_health.take(),
            Some(arcen_telemetry::HealthState::Degraded)
        );

        // A Deck may not speak for the agent.
        deck.send(Message::Text(report)).await.unwrap();
        assert!(!tokio::time::timeout(STEP, relay).await.unwrap().unwrap());
    }
    /// A health tick racing a detach: a report written before, and one
    /// after, the agent's `detached` answer. The broker still reaches the
    /// hold, and a report while held leaves the hold standing; any other
    /// agent data still ends it.
    #[tokio::test]
    async fn a_health_report_racing_a_detach_never_ends_the_hold() {
        let (broker_end, agent_end) = tokio::io::duplex(64 * 1024);
        let mut agent = WebSocketStream::from_raw_socket(agent_end, Role::Server, None).await;
        let mut broker = WebSocketStream::from_raw_socket(broker_end, Role::Client, None).await;
        let report = serde_json::to_string(&AgentHealth::new(Some(
            arcen_telemetry::HealthState::Degraded,
        )))
        .unwrap();
        for text in [
            report.clone(),
            serde_json::to_string(&AgentAttachmentStatus::detached()).unwrap(),
            report.clone(),
        ] {
            agent.send(Message::Text(text)).await.unwrap();
        }
        let status =
            await_agent_attachment_status(&mut broker, AgentAttachmentState::Detached, STEP)
                .await
                .expect("the report before the answer is passed over");
        assert_eq!(status.state, AgentAttachmentState::Detached);
        let late = tokio::time::timeout(STEP, broker.next())
            .await
            .expect("in time")
            .expect("message")
            .expect("valid");
        assert!(
            held_agent_message_is_harmless(&late),
            "a late report leaves the hold standing: {late:?}"
        );
        for ends_the_hold in [
            Message::Text(r#"{"type":"health_stats","fps_actual":30.0}"#.to_owned()),
            Message::Text(r#"{"kind":"arcen_private_agent_health"}"#.to_owned()),
            Message::Binary(vec![1, 2, 3]),
        ] {
            assert!(
                !held_agent_message_is_harmless(&ends_the_hold),
                "{ends_the_hold:?}"
            );
        }
    }

    /// A session agent that answers every detach with `detached`; its task
    /// returns whether the broker closed it (it must not, while the desk
    /// waits for the lock).
    fn held_agent(
        mut agent: WebSocketStream<tokio::io::DuplexStream>,
    ) -> (Arc<AtomicU32>, tokio::task::JoinHandle<bool>) {
        let detaches = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&detaches);
        let task = tokio::spawn(async move {
            while let Some(Ok(message)) = agent.next().await {
                match message {
                    Message::Text(text) => {
                        let detach = AgentAttachmentCommand::decode(text.as_ref())
                            .ok()
                            .flatten()
                            .is_some_and(|command| command.action == AgentAttachmentAction::Detach);
                        if detach {
                            seen.fetch_add(1, Ordering::SeqCst);
                            let status =
                                serde_json::to_string(&AgentAttachmentStatus::detached()).unwrap();
                            if agent.send(Message::Text(status)).await.is_err() {
                                return false;
                            }
                        }
                    }
                    Message::Close(_) => return true,
                    _ => {}
                }
            }
            false
        });
        (detaches, task)
    }

    /// A lock that is refused `refusals` times, then locks; counts asks.
    fn refused_then_locked(
        refusals: u32,
    ) -> (
        Arc<AtomicU32>,
        impl FnMut() -> std::future::Ready<Result<crate::windows_session::LockOutcome, String>>,
    ) {
        let asked = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&asked);
        let lock = move || {
            let ask = counter.fetch_add(1, Ordering::SeqCst);
            std::future::ready(if ask < refusals {
                Err("the session lock helper exited with 1".to_string())
            } else {
                Ok(crate::windows_session::LockOutcome::Locked)
            })
        };
        (asked, lock)
    }

    async fn held_agent_pair() -> (
        WebSocketStream<tokio::io::DuplexStream>,
        Arc<AtomicU32>,
        tokio::task::JoinHandle<bool>,
    ) {
        let (broker_end, agent_end) = tokio::io::duplex(64 * 1024);
        let agent = WebSocketStream::from_raw_socket(agent_end, Role::Server, None).await;
        let broker = WebSocketStream::from_raw_socket(broker_end, Role::Client, None).await;
        let (detaches, task) = held_agent(agent);
        (broker, detaches, task)
    }

    /// `privacy.desk = "required"`: the desk gets nothing back before the
    /// session locks; the agent holds it, asked to stop streaming once.
    #[tokio::test]
    async fn a_required_desk_gets_nothing_back_before_its_session_locks() {
        let (mut broker, detaches, agent) = held_agent_pair().await;
        let (_stop, mut shutdown) = watch::channel(false);
        let (asked, lock) = refused_then_locked(3);
        let locked = lock_before_agent_exit(
            &mut broker,
            7,
            WaitingDesk::Required,
            Departure::DeckLeft,
            &mut shutdown,
            lock,
            |_| {},
            1_000,
        )
        .await;
        assert_eq!(
            locked,
            LockFirstEnd::Locked,
            "locked while the agent held the desk"
        );
        assert_eq!(asked.load(Ordering::SeqCst), 4);
        assert_eq!(detaches.load(Ordering::SeqCst), 1);
        drop(broker);
        assert!(!agent.await.unwrap(), "the wait never closes the agent");
    }

    /// A required desk whose session never locks stays dark with its input
    /// blocked (the agent is never closed); the lock is asked for again at a
    /// bounded rate, faster within the first minute, until the Pier stops.
    #[tokio::test]
    async fn a_required_desk_whose_session_never_locks_is_never_given_back() {
        let (mut broker, detaches, agent) = held_agent_pair().await;
        let (stop, mut shutdown) = watch::channel(false);
        let (asked, lock) = refused_then_locked(u32::MAX);
        let holds = std::sync::Mutex::new(Vec::new());
        let gave_up = {
            let wait = lock_before_agent_exit(
                &mut broker,
                7,
                WaitingDesk::Required,
                Departure::DeckLeft,
                &mut shutdown,
                lock,
                |held| holds.lock().unwrap().push(held),
                100,
            );
            tokio::pin!(wait);
            // 150 s of the schedule: past the minute's grace, into the slower
            // re-asks of a held desk.
            assert!(
                tokio::time::timeout(Duration::from_millis(1_500), &mut wait)
                    .await
                    .is_err(),
                "a required desk is never given back unlocked"
            );
            let asks = asked.load(Ordering::SeqCst);
            assert!(
                (6..=20).contains(&asks),
                "bounded, not a tight loop: {asks}"
            );
            assert_eq!(detaches.load(Ordering::SeqCst), 1);
            stop.send(true).unwrap();
            wait.await
        };
        assert_eq!(
            gave_up,
            LockFirstEnd::Released,
            "a stopping Pier gives the wait up"
        );
        // The slot said why it was held, once.
        assert_eq!(*holds.lock().unwrap(), [true]);
        drop(broker);
        assert!(!agent.await.unwrap(), "the agent was never closed");
    }

    /// `privacy.desk = "required"`: an agent whose attachments ended on an
    /// error (a desk check refused the desk while streaming) or because the
    /// broker went away locks its own session and gives the desk back only
    /// once the lock is confirmed.
    #[tokio::test]
    async fn a_required_agent_leaving_on_a_desk_refusal_or_broker_loss_locks_before_the_desk_returns(
    ) {
        let asked = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&asked);
        tokio::time::timeout(
            STEP,
            hold_desk_until_locked(
                move || {
                    let ask = counter.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(if ask < 3 {
                        Err("LockWorkStation refused".to_string())
                    } else {
                        Ok(true)
                    })
                },
                1_000,
            ),
        )
        .await
        .expect("returns once the session is locked");
        assert_eq!(asked.load(Ordering::SeqCst), 4);
    }

    /// A required agent whose session never locks never gives the desk back.
    #[tokio::test]
    async fn a_required_agent_whose_session_never_locks_keeps_the_desk() {
        let asked = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&asked);
        let held = tokio::time::timeout(
            Duration::from_millis(1_500),
            hold_desk_until_locked(
                move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Err::<bool, _>("refused".to_string()))
                },
                100,
            ),
        )
        .await;
        assert!(held.is_err(), "never returns while unlocked");
        let asks = asked.load(Ordering::SeqCst);
        assert!(
            (6..=20).contains(&asks),
            "bounded, not a tight loop: {asks}"
        );
    }

    /// Every way out of the agent's attachments (`?`, a desk-watch refusal,
    /// a closed broker channel) passes the lock before the desk is restored.
    #[test]
    fn the_agent_restores_the_desk_only_after_the_required_lock() {
        let source = include_str!("session.rs");
        let production = &source[..source.find("#[cfg(test)]").expect("tests")];
        let attachments = production
            .find("let attachments: Result<Result<(), String>, String> = async {")
            .expect("attachments block");
        let hold = production[attachments..]
            .find("hold_desk_reporting(")
            .expect("hold")
            + attachments;
        let restore = production[hold..]
            .find("display.restore_with_advanced_color")
            .expect("restore")
            + hold;
        let hooks = production[hold..].find("hooks.shutdown()").expect("hooks") + hold;
        let early_return = production[attachments..hold].find("attachments?");
        assert!(early_return.is_none(), "no early return before the lock");
        assert!(hold < restore && hold < hooks);
    }

    /// "on" and "off": one ask; a refusal hands the desk back as before.
    #[tokio::test]
    async fn a_desk_that_is_not_required_is_asked_once() {
        let (mut broker, _detaches, _agent) = held_agent_pair().await;
        let (_stop, mut shutdown) = watch::channel(false);
        let (asked, lock) = refused_then_locked(u32::MAX);
        let locked = lock_before_agent_exit(
            &mut broker,
            7,
            WaitingDesk::Private,
            Departure::DeckLeft,
            &mut shutdown,
            lock,
            |_| {},
            1_000,
        )
        .await;
        assert_eq!(locked, LockFirstEnd::Released);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// A Pier that stops asks once: the stop path stays fast.
    #[tokio::test]
    async fn a_stopping_pier_asks_a_refusing_session_once() {
        let (mut broker, _detaches, _agent) = held_agent_pair().await;
        let (_stop, mut shutdown) = watch::channel(false);
        let (asked, lock) = refused_then_locked(u32::MAX);
        let locked = tokio::time::timeout(
            STEP,
            lock_before_agent_exit(
                &mut broker,
                7,
                WaitingDesk::Required,
                Departure::HostStopping,
                &mut shutdown,
                lock,
                |_| {},
                1,
            ),
        )
        .await
        .expect("no wait while stopping");
        assert_eq!(locked, LockFirstEnd::Released);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// An agent whose channel is gone has not confirmed that it holds the
    /// desk: nothing is asked here. Under `required` it may still hold the
    /// desk for a lock it was refused, so it is kept until the Pier itself
    /// has locked the session; any other desk is handed back as usual.
    #[tokio::test]
    async fn a_failed_agent_cannot_hold_the_desk_for_the_lock() {
        let (broker_end, agent_side) = tokio::io::duplex(64 * 1024);
        drop(agent_side);
        let mut broker = WebSocketStream::from_raw_socket(broker_end, Role::Client, None).await;
        let (_stop, mut shutdown) = watch::channel(false);
        let (asked, lock) = refused_then_locked(0);
        let locked = lock_before_agent_exit(
            &mut broker,
            7,
            WaitingDesk::Required,
            Departure::AgentFailed,
            &mut shutdown,
            lock,
            |_| {},
            1,
        )
        .await;
        assert_eq!(locked, LockFirstEnd::AgentUnconfirmed);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(
            agent_end(WaitingDesk::Required, locked, false),
            AgentEnd::AfterLock
        );
        assert_eq!(
            agent_end(WaitingDesk::Private, locked, false),
            AgentEnd::Now
        );
    }

    /// The re-review's case: `privacy.desk = "required"`, the agent's
    /// attachment ended on an error, and both its own lock attempt and the
    /// broker's are refused for a while (`LockWorkStation` and
    /// `WTSDisconnectSession` both refused). The agent tells the broker that
    /// it holds the desk and answers the detach. The broker keeps it and
    /// keeps asking past the 15 s it used to wait for an answer, and neither
    /// side lets the desk go before the session is locked.
    #[tokio::test]
    async fn a_required_agent_that_ended_on_an_error_holds_the_desk_until_the_broker_locks() {
        let (broker_end, agent_side) = tokio::io::duplex(64 * 1024);
        let mut agent = WebSocketStream::from_raw_socket(agent_side, Role::Server, None).await;
        let mut broker = WebSocketStream::from_raw_socket(broker_end, Role::Client, None).await;
        let locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let agent_sees = Arc::clone(&locked);
        let agent_checks = Arc::clone(&locked);
        let agent_asked = Arc::new(AtomicU32::new(0));
        let agent_counter = Arc::clone(&agent_asked);
        let released_locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let released = Arc::clone(&released_locked);
        let agent_task = tokio::spawn(async move {
            hold_desk_reporting(
                move || {
                    agent_counter.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Ok(agent_sees.load(Ordering::SeqCst)))
                },
                1_000,
                Some(&mut agent),
            )
            .await;
            // The desk is released only after the hold returns.
            released.store(agent_checks.load(Ordering::SeqCst), Ordering::SeqCst);
            agent
        });
        let broker_asked = Arc::new(AtomicU32::new(0));
        let broker_counter = Arc::clone(&broker_asked);
        let broker_locks = Arc::clone(&locked);
        let (_stop, mut shutdown) = watch::channel(false);
        // Refused for 120 s of the schedule, past the minute's grace and far
        // past the 15 s the broker used to wait for an answer; then locked.
        let end = tokio::time::timeout(
            Duration::from_secs(5),
            lock_before_agent_exit(
                &mut broker,
                7,
                WaitingDesk::Required,
                Departure::AgentFailed,
                &mut shutdown,
                move || {
                    let ask = broker_counter.fetch_add(1, Ordering::SeqCst);
                    if ask >= 14 {
                        broker_locks.store(true, Ordering::SeqCst);
                        std::future::ready(Ok(crate::windows_session::LockOutcome::Locked))
                    } else {
                        std::future::ready(Err("LockWorkStation refused".to_string()))
                    }
                },
                |_| {},
                1_000,
            ),
        )
        .await
        .expect("the broker locks once the session will");
        assert_eq!(
            end,
            LockFirstEnd::Locked,
            "the agent confirmed it holds the desk"
        );
        assert_eq!(agent_end(WaitingDesk::Required, end, false), AgentEnd::Now);
        assert!(broker_asked.load(Ordering::SeqCst) >= 15);
        let mut agent = tokio::time::timeout(STEP, agent_task)
            .await
            .expect("the agent leaves once the session is locked")
            .unwrap();
        assert!(
            released_locked.load(Ordering::SeqCst),
            "the agent released the desk only behind the lock"
        );
        assert!(agent_asked.load(Ordering::SeqCst) >= 2);
        // The broker read the report, then the answer to its detach.
        drop(broker);
        let _ = agent.close(None).await;
    }

    #[test]
    fn an_agent_holding_the_desk_answers_a_detach_but_not_a_validation() {
        let holds = AgentAttachmentStatus::holds_desk();
        assert!(status_answers(&holds, &AgentAttachmentState::Detached));
        assert!(!status_answers(&holds, &AgentAttachmentState::Validated));
        assert!(status_answers(
            &AgentAttachmentStatus::detached(),
            &AgentAttachmentState::Detached
        ));
    }

    /// An agent that reports it holds the desk ends the relay: the Deck is
    /// closed, as when an agent closes, and the hand-back finds it holding.
    #[tokio::test]
    async fn the_relay_ends_when_the_agent_reports_it_holds_the_desk() {
        let (deck_end, client_end) = tokio::io::duplex(64 * 1024);
        let (broker_end, agent_end) = tokio::io::duplex(64 * 1024);
        let mut deck = WebSocketStream::from_raw_socket(deck_end, Role::Client, None).await;
        let mut agent = WebSocketStream::from_raw_socket(agent_end, Role::Server, None).await;
        let relay = tokio::spawn(async move {
            let mut client = WebSocketStream::from_raw_socket(client_end, Role::Server, None).await;
            let mut broker = WebSocketStream::from_raw_socket(broker_end, Role::Client, None).await;
            let (_controls_tx, mut controls) = watch::channel(AgentControl::new(
                1,
                arcen_telemetry::OperationalProfile::Info,
                arcen_telemetry::QosTargets::default(),
                false,
                0,
            ));
            let (_shutdown_tx, mut shutdown) = watch::channel(false);
            let identity = WindowsSessionIdentity {
                session_id: 7,
                user_sid: "S-1-5-21-1000".to_string(),
                user: "artist".to_string(),
                domain: "STUDIO".to_string(),
                state: "active".to_string(),
                launch_backend: "wts".to_string(),
            };
            let outcome = relay_one_attachment(
                &mut client,
                &mut broker,
                &identity,
                "S-1-5-21-1000",
                &mut controls,
                None,
                &mut shutdown,
                None,
                None,
                false,
                &arcen_observability::ServiceHealth::new(),
                std::process::id(),
            )
            .await;
            matches!(outcome, RelayOutcome::AgentFailure(reason) if reason == AGENT_HOLDS_DESK)
        });
        let report = serde_json::to_string(&AgentAttachmentStatus::holds_desk()).unwrap();
        agent.send(Message::Text(report.into())).await.unwrap();
        assert!(tokio::time::timeout(STEP, relay)
            .await
            .expect("in time")
            .unwrap());
        let closed = tokio::time::timeout(STEP, deck.next())
            .await
            .expect("in time");
        assert!(
            matches!(closed, Some(Ok(Message::Close(_))) | None),
            "{closed:?}"
        );
    }

    /// The broker's wiring of the shared `agent_end` (#585): under
    /// `required`, an agent that did not confirm it holds the desk (its
    /// channel is gone) is kept while the broker itself asks for the lock,
    /// and the hand-back counts as locked first. Any other desk, and a
    /// stopping Pier, hand back in the usual order without asking.
    #[tokio::test]
    async fn an_unconfirmed_agent_under_required_is_kept_until_the_broker_locks() {
        async fn gone_agent() -> WebSocketStream<tokio::io::DuplexStream> {
            let (broker_end, agent_side) = tokio::io::duplex(64 * 1024);
            drop(agent_side);
            WebSocketStream::from_raw_socket(broker_end, Role::Client, None).await
        }
        let (_stop, mut shutdown) = watch::channel(false);
        let (asked, lock) = refused_then_locked(2);
        let holds = std::sync::Mutex::new(Vec::new());
        let locked_first = tokio::time::timeout(
            STEP,
            lock_first_hand_back(
                &mut gone_agent().await,
                7,
                WaitingDesk::Required,
                Departure::AgentFailed,
                &mut shutdown,
                lock,
                |held| holds.lock().unwrap().push(held),
                1_000,
            ),
        )
        .await
        .expect("locks within the schedule");
        assert!(
            locked_first,
            "the session locked before the agent was ended"
        );
        // Once at once, then twice on the schedule.
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert_eq!(*holds.lock().unwrap(), [true, false]);

        for (desk, departure) in [
            (WaitingDesk::Private, Departure::AgentFailed),
            (WaitingDesk::Required, Departure::HostStopping),
        ] {
            let (asked, lock) = refused_then_locked(0);
            let locked_first = lock_first_hand_back(
                &mut gone_agent().await,
                7,
                desk,
                departure,
                &mut shutdown,
                lock,
                |_| {},
                1_000,
            )
            .await;
            assert!(!locked_first, "{desk:?} {departure:?}");
            assert_eq!(asked.load(Ordering::SeqCst), 0, "{desk:?} {departure:?}");
        }
    }

    /// A stop requested while a required lock is waited for ends the wait
    /// at once, instead of sleeping out the pause (up to 30 s) into the
    /// service's drain, which would abort the hand-back.
    #[tokio::test]
    async fn a_requested_stop_ends_the_required_lock_wait_at_once() {
        let (stop, mut shutdown) = watch::channel(false);
        let (asked, lock) = refused_then_locked(u32::MAX);
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop.send(true).unwrap();
            stop
        });
        let started = std::time::Instant::now();
        let locked = tokio::time::timeout(
            STEP,
            keep_locking_required(7, Departure::AgentFailed, &mut shutdown, lock, 1),
        )
        .await
        .expect("returns at the stop, not after the 5 s pause");
        assert!(!locked);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "no lock is asked after the stop"
        );
        drop(stopper.await.unwrap());
    }

    /// GAP-044 option A: a lost transport's hold locks the session; a
    /// session already locked or taken off the console is secured, one that
    /// is no longer on the console is not, and a refusal is an error.
    #[tokio::test]
    async fn a_held_session_is_locked_as_its_transport_is_lost() {
        use crate::windows_session::LockOutcome;
        for (outcome, secured) in [
            (Ok(LockOutcome::Locked), true),
            (Ok(LockOutcome::AlreadySecured), true),
            (Ok(LockOutcome::Disconnected), true),
            (Ok(LockOutcome::Elsewhere), false),
            (Err("LockWorkStation refused".to_string()), false),
        ] {
            let label = format!("{outcome:?}");
            let asked = Arc::new(AtomicU32::new(0));
            let counter = Arc::clone(&asked);
            let got = lock_held_session(7, move || {
                counter.fetch_add(1, Ordering::SeqCst);
                std::future::ready(outcome)
            })
            .await;
            assert_eq!(got, secured, "{label}");
            assert_eq!(asked.load(Ordering::SeqCst), 1, "{label}");
        }
    }
}

#[cfg(test)]
mod keep_session_displays_tests {
    use std::cell::Cell;

    use arcen_outputs::windows_topology::TopologyDrift;

    use super::keep_displays_with;

    fn moved() -> TopologyDrift {
        TopologyDrift {
            displaced: vec![arcen_media::SessionMonitorId::new(2).expect("monitor id")],
            ..TopologyDrift::default()
        }
    }

    // Applying the layout again can make Windows turn HDR off: an HDR
    // session whose displays lost it ends with the proof's reason, as the
    // setup does, instead of streaming SDR under an HDR contract.
    #[test]
    fn an_hdr_session_that_loses_hdr_after_the_layout_is_applied_again_ends() {
        let proved = Cell::new(false);
        let result = keep_displays_with(
            || Ok(Some(moved())),
            || Ok(Some(moved())),
            || {
                proved.set(true);
                Err("hdr_not_activated: display 2 is SDR".to_string())
            },
            true,
        );
        assert!(
            proved.get(),
            "the colour state must be proved after the re-apply"
        );
        assert_eq!(
            result,
            Err("hdr_not_activated: display 2 is SDR".to_string())
        );
    }

    #[test]
    fn an_sdr_session_goes_on_when_the_colour_proof_fails() {
        let result = keep_displays_with(
            || Ok(Some(moved())),
            || Ok(Some(moved())),
            || Err("display 2 reads back as HDR".to_string()),
            false,
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn nothing_is_applied_or_proved_while_the_desktop_is_the_plan_or_unreadable() {
        for read in [
            Ok(None),
            Err("QueryDisplayConfig: access denied".to_string()),
        ] {
            let result = keep_displays_with(
                || read,
                || panic!("nothing to apply"),
                || panic!("nothing to prove"),
                true,
            );
            assert_eq!(result, Ok(()));
        }
    }

    #[test]
    fn a_layout_that_cannot_be_applied_again_ends_the_attachment() {
        let result = keep_displays_with(
            || Ok(Some(moved())),
            || Err("the session desktop did not keep its layout".to_string()),
            || panic!("nothing to prove"),
            false,
        );
        assert!(result
            .expect_err("refused")
            .contains("could not be applied again"));
    }
}

#[cfg(test)]
mod read_outputs_within_tests {
    use super::read_outputs_within;
    use crate::multi_monitor_gate::OutputInventoryError;
    use std::time::Duration;

    // #613: a re-plan read the displays while the virtual display adapter
    // was restarting, found none and refused the session; the adapter
    // listed them again a moment later.
    #[test]
    fn an_unreadable_read_is_tried_again_until_the_outputs_come_back() {
        let mut reads = 0;
        let read = read_outputs_within(Duration::from_secs(5), Duration::from_millis(1), || {
            reads += 1;
            if reads < 3 {
                Err(OutputInventoryError::Unreadable(
                    "DXGI lists no output".into(),
                ))
            } else {
                Ok(reads)
            }
        });
        assert!(matches!(read, Ok(3)));
    }

    #[test]
    fn the_wait_is_bounded_and_no_outputs_is_final() {
        let mut reads = 0;
        let read = read_outputs_within(Duration::from_millis(20), Duration::from_millis(5), || {
            reads += 1;
            Err::<(), _>(OutputInventoryError::Unreadable("still restarting".into()))
        });
        assert!(matches!(read, Err(OutputInventoryError::Unreadable(_))));
        assert!(reads > 1);

        let mut reads = 0;
        let read = read_outputs_within(Duration::from_secs(5), Duration::from_millis(1), || {
            reads += 1;
            Err::<(), _>(OutputInventoryError::NoOutputs("none".into()))
        });
        assert!(matches!(read, Err(OutputInventoryError::NoOutputs(_))));
        assert_eq!(reads, 1);
    }
}
